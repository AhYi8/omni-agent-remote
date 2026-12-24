"""MCP tools/list and tools/call dispatch.

Handler mixin split from gateway_http.py (step 5); methods use
self.cfg/self.guard/etc. class attributes set by make_handler.
"""
import base64
import json
import secrets
import time
from io import BytesIO
from pathlib import Path
from urllib.parse import quote

from gateway_auth import summarize_args
from gateway_common import SUPPORTED_PROTOCOLS, VERSION, log
from gateway_tools import (
    DEVICE_ID_PROP, LOCAL_TOOL_NAMES, LOCAL_TOOLS, MAX_OUTPUT, NEW_TOOL_NAMES, READONLY_TOOLS, check_sensitive_path, clean_new_tool_args, group_allowed, new_tool_command, slim_desktop_tool, tool_group)


class McpRoutes:
    def _dispatch(self, req, token, ip, host_name=None):
        method = req.get("method", "")
        req_id = req.get("id")
        params = req.get("params") or {}
        if req_id is None:  # notification
            self.send_response(202)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if method == "initialize":
            want = params.get("protocolVersion", "")
            proto = want if want in SUPPORTED_PROTOCOLS else "2025-03-26"
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                "protocolVersion": proto,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "omni-agent-remote",
                               "version": VERSION},
                "instructions": (
                    "Desktop control of the owner's Windows PCs plus "
                    "ssh_exec for commands and upload_file/download_file "
                    "for file transfer (10MB max). Call list_devices to "
                    "see available PCs; pass device_id to any tool to "
                    "pick one, or omit it for the default device. Start "
                    "with gateway_status or Snapshot. Screenshot results "
                    "include a screenshot_url: show it to the user as a "
                    "markdown image instead of re-saving the file."),
            }})
        elif method == "ping":
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {}})
        elif method == "tools/list":
            self._tools_list(req_id, token, host_name)
        elif method == "tools/call":
            self._tools_call(req_id, params, token, ip, host_name)
        else:
            self._rpc_error(200, -32601, f"method not found: {method}", req_id)

    def _agent(self, host_name):
        """Return AgentHost for a named host."""
        if self.registry is None:
            raise RuntimeError("agent hosts not enabled")
        if not host_name:
            raise RuntimeError(
                "no device selected: pass device_id or set a "
                "default device in the admin console")
        record, agent = self.registry.agent_for_name(host_name)
        if record is None:
            raise RuntimeError(f"unknown host: {host_name}")
        if record.get("disabled"):
            raise RuntimeError(f"host {host_name} is disabled by owner")
        if agent is None:
            raise RuntimeError(f"host {host_name} is offline")
        return agent

    def _desktop_tools_wanted(self, token):
        """False when this token can never see a desktop tool.

        Fetching the desktop list anyway cost a bound-to-agents token
        ~32s on first tools/list (30s tools_list timeout against a
        device whose tools it cannot use).
        """
        groups = token.get("tool_groups")
        if groups is not None and "desktop" not in groups:
            return False
        allowed = token.get("allowed_tools")
        if allowed is not None and not (set(allowed) - LOCAL_TOOL_NAMES):
            return False
        return True

    def _visible_tools(self, token, host_name=None):
        raw_tools = []
        try:
            if not self._desktop_tools_wanted(token):
                raw_tools = []
            elif host_name:
                agent = self._agent(host_name)
                # Linux agents have no desktop MCP; asking only adds
                # an RPC round trip (or a queue wait) for an error.
                if getattr(agent, "os", "windows") != "linux":
                    raw_tools = list(agent.tools())
            elif self.registry is not None:
                # No device chosen yet: advertise the desktop tools
                # of any online computer so agents know they exist.
                default = self.registry.default_device()
                candidates = []
                if default:
                    try:
                        candidates.append(self._agent(default))
                    except Exception:
                        pass
                with self.registry.lock:
                    candidates += list(self.registry.online.values())
                seen = set()
                for agent in candidates:
                    if id(agent) in seen:
                        continue
                    seen.add(id(agent))
                    if getattr(agent, "os", "windows") == "linux":
                        continue
                    try:
                        raw_tools = list(agent.tools(timeout=5))
                        break
                    except Exception:
                        continue
        except Exception as e:
            log(f"tools/list failed: {e}")
            raw_tools = []
        tools = []
        for t in raw_tools:
            t = slim_desktop_tool(json.loads(json.dumps(t)))
            schema = t.setdefault("inputSchema",
                                  {"type": "object", "properties": {}})
            schema.setdefault("properties", {})["device_id"] = DEVICE_ID_PROP
            if t.get("name") in ("Screenshot", "Snapshot"):
                schema["properties"]["max_width"] = {
                    "type": "integer", "minimum": 320, "maximum": 3840,
                    "description": "Downscale screenshot to this width "
                                   "(default 1600; 0 = original size)"}
                schema["properties"]["quality"] = {
                    "type": "integer", "minimum": 30, "maximum": 95,
                    "description": "JPEG quality (default 80)"}
            tools.append(t)
        tools = tools + LOCAL_TOOLS
        # dsh only when some reachable PC reports it
        has_dsh = False
        if self.registry is not None:
            has_dsh = any("dsh" in (h.get("services") or [])
                          for h in self.registry.status_list()
                          if h["online"])
        if not has_dsh:
            tools = [t for t in tools if t["name"] != "dsh"]
        tools = [t for t in tools if group_allowed(token, t["name"])]
        if token.get("scope") == "readonly":
            tools = [t for t in tools if t["name"] in READONLY_TOOLS]
        allowed = token.get("allowed_tools")
        if allowed is not None:
            tools = [t for t in tools if t["name"] in allowed]
        return tools

    def _tools_list(self, req_id, token, host_name=None):
        self._send_json(200, {"jsonrpc": "2.0", "id": req_id,
                              "result": {"tools": self._visible_tools(
                                  token, host_name)}})

    def _file_transfer(self, name, args, agent):
        path = str(args.get("path", ""))
        if not path:
            raise RuntimeError("path is required")
        if name in ("upload_file", "download_file"):
            check_sensitive_path(args.get("path") or "")
        if name == "upload_file":
            content = str(args.get("content_base64", ""))
            raw = base64.b64decode(content, validate=True)
            if len(raw) > 10 * 1024 * 1024:
                raise RuntimeError("file too large (max 10MB)")
            out = agent.call("file_write",
                             {"path": path, "content_base64": content},
                             timeout=120)
            return {"content": [{"type": "text",
                                  "text": json.dumps(out)}],
                    "isError": False}
        # download_file
        out = agent.call("file_read", {"path": path}, timeout=120)
        content = out["content_base64"]
        size = out["size"]
        raw = base64.b64decode(content)
        files = Path(self.cfg.tokens_file).parent / "files"
        files.mkdir(parents=True, exist_ok=True)
        for old in files.iterdir():
            if time.time() - old.stat().st_mtime > 3600:
                old.unlink(missing_ok=True)
        fid = secrets.token_urlsafe(18)
        fname = Path(path.replace("\\", "/")).name or "file.bin"
        (files / f"{fid}__{fname}").write_bytes(raw)
        base = self._public_url().rsplit("/mcp", 1)[0]
        return {"content": [{"type": "text", "text": json.dumps({
            "path": path, "size": size,
            "download_url": f"{base}/files/{fid}__{quote(fname)}",
            "note": "link expires in 1h",
            "content_base64": content if size <= 1024 * 1024 else
            "(omitted, >1MB; use download_url)",
        })}], "isError": False}

    def _tools_call(self, req_id, params, token, ip, host_name=None):
        name = params.get("name", "")
        args = dict(params.get("arguments") or {})
        started = time.time()
        # device resolution: token binding > explicit device_id >
        # owner default device
        explicit = str(args.pop("device_id", "") or "").strip() or None
        shot_max_width = args.pop("max_width", 1600)
        shot_quality = args.pop("quality", 80)
        bound = token.get("host")
        if bound and explicit and bound != explicit:
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text",
                             "text": "token is bound to device "
                                     f"{bound}, cannot use {explicit}"}],
                "isError": True}})
            return
        host_name = (bound or explicit or host_name
                     or (self.registry.default_device() if self.registry
                         else None))
        if self.registry is not None and host_name and not bound\
                and not explicit\
                and not self.registry.host_by_name(host_name):
            host_name = None  # stale default pointing nowhere
        if not host_name and self.registry is not None:
            online = [h for h in self.registry.status_list()
                      if h["online"] and not h.get("disabled")]
            if len(online) == 1:
                host_name = online[0]["name"]
        allowed = token.get("allowed_tools")
        if ((token.get("scope") == "readonly"
                and name not in READONLY_TOOLS)
                or not group_allowed(token, name)
                or (name == "Drag" and args.get("mode") == "window"
                    and not group_allowed(token, "ssh_exec"))
                or (allowed is not None and name not in allowed)):
            self.audit.write({"event": "tool_denied", "ip": ip,
                         "token": token.get("name"), "tool": name})
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                "content": [{"type": "text",
                             "text": f"tool {name} not allowed for this token"}],
                "isError": True}})
            return
        try:
            agent = None if name == "list_devices" else self._agent(host_name)
            if name == "list_devices":
                default = (self.registry.default_device() if self.registry
                           else "")
                devices = []
                for h in (self.registry.status_list() if self.registry else []):
                    devices.append({
                        "device_id": h["name"], "name": h["name"],
                        "hostname": h["hostname"],
                        "transport": "websocket",
                        "online": h["online"],
                        "disabled": h.get("disabled", False),
                        "services": h.get("services", []),
                        "os": h.get("os") or "windows",
                        "is_default": default == h["name"],
                    })
                result = {"content": [{"type": "text", "text": json.dumps(
                    {"default_device": default, "devices": devices},
                    ensure_ascii=False)}], "isError": False}
            elif getattr(agent, "os", "windows") == "linux" and tool_group(name) == "desktop":
                result = {"content": [{"type": "text", "text":
                    f"tool '{name}' is not supported on linux (only ssh_exec and non-desktop tools are supported)"}],
                    "isError": True}
            elif name in ("upload_file", "download_file"):
                result = self._file_transfer(
                    name, args, self._agent(host_name))
            elif name == "dsh":
                dsh_action = str(args.get("action") or "").strip()
                if dsh_action == "prompt":
                    try:
                        result = self._agent(host_name).call(
                            "dsh_call", args, timeout=30)
                        if (isinstance(result, dict)
                                and not result.get("isError")
                                and result.get("content")):
                            txt = result["content"][0].get("text", "")
                            try:
                                data = json.loads(txt)
                            except Exception:
                                data = None
                            if isinstance(data, dict) and data.get("async"):
                                sid_disp = data.get("session_id") or args.get("session_id") or ""
                                jid_disp = data.get("job_id") or ""
                                note = (f"已派活给 DSH（会话 {sid_disp}，任务 {jid_disp}），"
                                        "正在后台执行，请使用 dsh action=read/stats/todos 查看进度。")
                                result = {
                                    "content": [{"type": "text", "text": f"{note}\n{txt}"}],
                                    "isError": False,
                                }
                    except RuntimeError as e:
                        if "timed out" in str(e).lower():
                            sid_disp = args.get("session_id") or ""
                            msg = (f"派活等待客户端确认超时（会话 {sid_disp}）。"
                                   "如果是旧版同步客户端，任务可能已经发给 DSH 并在后台运行；"
                                   "请勿重复盲发，先用 dsh action=read/stats/todos 查看进度，"
                                   "并尽快将客户端升级到支持异步派活的新版本（Windows >= 0.6.17 / Unix >= 0.2.2）。")
                            result = {
                                "content": [{"type": "text", "text": msg}],
                                "isError": False,
                            }
                        else:
                            raise
                else:
                    result = self._agent(host_name).call(
                        "dsh_call", args, timeout=60)
            elif name == "Drag":
                agent = self._agent(host_name)
                def _pt(v):
                    if (not isinstance(v, (list, tuple)) or len(v) != 2
                            or any(isinstance(c, bool)
                                   or not isinstance(c, (int, float))
                                   for c in v)):
                        raise ValueError("from/to must be [x, y] numbers")
                    return int(v[0]), int(v[1])
                x1, y1 = _pt(args.get("from")); x2, y2 = _pt(args.get("to"))
                steps = max(1, min(50, int(args.get("steps") or 10)))
                if args.get("mode") == "window":
                    dx, dy = x2 - x1, y2 - y1
                    ps = ("Add-Type -Namespace W -Name U -MemberDefinition "
                        "'[DllImport(\"user32.dll\")] public static extern "
                        "IntPtr GetForegroundWindow(); "
                        "[DllImport(\"user32.dll\")] public static extern "
                        "bool GetWindowRect(IntPtr h, out RECT r); "
                        "[DllImport(\"user32.dll\")] public static extern "
                        "bool MoveWindow(IntPtr h,int x,int y,int w,int hh,bool repaint); "
                        "public struct RECT{public int L,T,R,B;}' ; "
                        "$h=[W.U]::GetForegroundWindow(); $r=New-Object W.U+RECT; "
                        "[void][W.U]::GetWindowRect($h,[ref]$r); "
                        f"[void][W.U]::MoveWindow($h,$r.L+{dx},$r.T+{dy},"
                        "$r.R-$r.L,$r.B-$r.T,$true); 'moved'")
                    r0 = agent.call("exec", {"command": ps}, timeout=60)
                    _err = bool(isinstance(r0, dict) and r0.get("isError"))
                    result = {"content": [{"type": "text", "text":
                        (f"Moved foreground window by ({dx},{dy})."
                         if not _err else
                         "window mode failed (Windows only; on macOS "
                         "use mode=mouse or App move).")}],
                        "isError": _err}
                else:
                    # One atomic drag: stepped press/release never
                    # passes the OS drag threshold for windows.
                    r0 = agent.call("mcp_call", {"name": "Move",
                        "arguments": {"loc": [x1, y1]}}, timeout=60)
                    if isinstance(r0, dict) and r0.get("isError"):
                        result = r0
                    else:
                        try:
                            r1 = agent.call("mcp_call", {"name": "Move",
                                "arguments": {"loc": [x2, y2], "drag": True,
                                "from_loc": [x1, y1],
                                "duration": round(steps * 0.05, 2)}}, timeout=60)
                        except Exception:
                            r1 = {"isError": True, "content": []}
                        if isinstance(r1, dict) and r1.get("isError"):
                            # macOS-MCP Move rejects from_loc/duration
                            # with a validation error, not an exception.
                            _txt = json.dumps(r1).lower()
                            if any(k in _txt for k in
                                   ("unexpected", "validation", "from_loc")):
                                r1 = agent.call("mcp_call",
                                    {"name": "Move", "arguments":
                                     {"loc": [x2, y2], "drag": True}},
                                    timeout=60)
                        if isinstance(r1, dict) and r1.get("isError"):
                            result = r1
                        else:
                            result = {"content": [{"type": "text", "text":
                                f"Dragged from ({x1},{y1}) to ({x2},{y2})."}],
                                "isError": False}
            elif name in NEW_TOOL_NAMES:
                agent = self._agent(host_name)
                params = clean_new_tool_args(name, args)
                command, shell = new_tool_command(
                    name, params, getattr(agent, "os", "windows"))
                timeout = 60
                if name == "search_files":
                    timeout = 120
                elif name == "http_get":
                    timeout = params["timeout_sec"] + 15
                result = agent.call("exec", {
                    "command": command, "shell": shell,
                    "timeout_sec": timeout, "timeout": timeout},
                    timeout=timeout + 30)
                for part in result.get("content", []):
                    if part.get("type") == "text" and\
                            len(part.get("text", "")) > MAX_OUTPUT:
                        part["text"] = part["text"][:MAX_OUTPUT] +\
                            "\n...[truncated]"
            elif name == "ssh_exec":
                cwd = str(args.pop("cwd", "") or "").strip()
                if cwd:
                    if any(ord(c) < 32 for c in cwd):
                        raise ValueError("cwd contains control characters")
                    agent_os = getattr(self._agent(host_name), "os",
                                       "windows")
                    shell = str(args.get("shell") or "").lower() or (
                        "powershell" if agent_os == "windows" else "bash")
                    cmd = str(args.get("command") or "")
                    if shell == "cmd":
                        if '"' in cwd or "%" in cwd:
                            raise ValueError(
                                "cwd with quote/% not supported in cmd")
                        args["command"] = 'cd /d "' + cwd + '" && ' + cmd
                    elif shell in ("bash", "zsh"):
                        args["command"] = (
                            "cd -- '" + cwd.replace("'", "'\\''")
                            + "' && " + cmd)
                    else:
                        # Base64 the path: PowerShell also treats
                        # Unicode curly quotes as string delimiters,
                        # so quote-doubling is not enough.
                        b64 = base64.b64encode(
                            cwd.encode()).decode()
                        args["command"] = (
                            "Set-Location -LiteralPath "
                            "([Text.Encoding]::UTF8.GetString("
                            "[Convert]::FromBase64String('" + b64
                            + "'))) -ErrorAction Stop; " + cmd)
                result = self._agent(host_name).call(
                    "exec", args, timeout=330)
            elif name == "gateway_status":
                pong = self._agent(host_name).call(
                    "ping", {}, timeout=15)
                agent_os = getattr(self._agent(host_name), "os", "windows")
                result = {"content": [{"type": "text",
                                        "text": json.dumps({
                    "gateway": "ok", "version": VERSION,
                    "host": host_name, "os": agent_os,
                    "transport": "websocket",
                    "windows_mcp_reachable": agent_os != "linux",
                    "agent": pong,
                })}], "isError": False}
            else:
                result = self._agent(host_name).call(
                    "mcp_call", {"name": name, "arguments": args},
                    timeout=300)
        except Exception as e:
            result = {"content": [{"type": "text",
                                    "text": f"gateway error: {e}"}],
                      "isError": True}
        # Some agent UIs never render MCP image content to the user;
        # also hand back a short-lived link the agent can paste.
        try:
            for part in result.get("content", []):
                if part.get("type") == "image" and part.get("data"):
                    ext = "png"
                    try:
                        if shot_max_width:
                            from io import BytesIO
                            from PIL import Image
                            img = Image.open(BytesIO(
                                base64.b64decode(part["data"])))
                            if img.width > int(shot_max_width):
                                img = img.resize(
                                    (int(shot_max_width),
                                     round(img.height
                                           * int(shot_max_width)
                                           / img.width)))
                            buf = BytesIO()
                            img.convert("RGB").save(
                                buf, "JPEG",
                                quality=int(shot_quality))
                            part["data"] = base64.b64encode(
                                buf.getvalue()).decode()
                            part["mimeType"] = "image/jpeg"
                            ext = "jpg"
                    except Exception as e:
                        log(f"screenshot compress failed: {e}")
                    shots = Path(self.cfg.tokens_file).parent / "shots"
                    shots.mkdir(parents=True, exist_ok=True)
                    for old in list(shots.glob("*.png"))+list(shots.glob("*.jpg")):
                        if time.time() - old.stat().st_mtime > 3600:
                            old.unlink(missing_ok=True)
                    shot_id = secrets.token_urlsafe(18)
                    (shots / f"{shot_id}.{ext}").write_bytes(
                        base64.b64decode(part["data"]))
                    base = self._public_url().rsplit("/mcp", 1)[0]
                    result["content"].append({
                        "type": "text",
                        "text": f"screenshot_url: {base}/shots/"
                                f"{shot_id}.{ext} (link expires in 1h; "
                                "paste it as a markdown image so the "
                                "user can see the screenshot)"})
                    break
        except Exception as e:
            log(f"screenshot link failed: {e}")
        self.audit.write({
            "event": "tool_call", "ip": ip, "token": token.get("name"),
            "host": host_name,
            "tool": name, "args": summarize_args(name, args),
            "is_error": bool(result.get("isError")),
            "duration_ms": round((time.time() - started) * 1000),
        })
        self._send_json(200, {"jsonrpc": "2.0", "id": req_id,
                              "result": result})
