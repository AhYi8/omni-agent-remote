"""Admin console page and /admin/api dispatch.

Handler mixin split from gateway_http.py (step 5); methods use
self.cfg/self.guard/etc. class attributes set by make_handler.
"""
import hashlib
import hmac
import json
import secrets
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

from gateway_auth import summarize_args
from gateway_common import (
    STARTED_AT, STATE_LOCK, VERSION, atomic_write_json, log)
from gateway_remote import (
    REMOTE_DIRECT_FPS, REMOTE_DIRECT_KBPS, REMOTE_RELAY_FPS, REMOTE_RELAY_KBPS, REMOTE_STREAM_H, REMOTE_STREAM_W, REMOTE_TIERS, RemoteSessionConflict, RemoteSessionLimit, choose_remote_channel, clean_remote_events, normalize_remote_mode, remote_session_allows_control, remote_session_mode, remote_session_mode_version, remote_tier)
from gateway_tools import LOCAL_TOOLS, MAX_BODY, TOOL_GROUPS


class AdminRoutes:
    def _admin_page(self):
        if not self.admin.enabled():
            self._send_json(404, {"error": "admin console not configured"})
            return
        try:
            body = Path(self.cfg.admin_html).read_bytes()
        except Exception:
            self._send_json(500, {"error": "admin page missing"})
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.end_headers()
        self.wfile.write(body)

    def _read_json_body(self):
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            return {}
        if length <= 0 or length > MAX_BODY:
            return {}
        try:
            body = json.loads(self.rfile.read(length))
            return body if isinstance(body, dict) else {}
        except Exception:
            return {}

    def _remote_push_mode(self, agent, rec):
        """Tell the agent/streamer the session's current mode.

        Returns True when the agent acknowledged. Old agents ignore
        the mode fields in stream_set (or reject unknown params);
        the gateway still enforces HTTP input itself, and the caller
        reports permission_enforced=False so the UI/audit never claim
        streamer enforcement that did not happen.
        """
        if agent is None:
            return False
        try:
            out = agent.call("stream_set", {
                "mode": remote_session_mode(rec),
                "capability": normalize_remote_mode(
                    rec.get("capability")),
                "mode_version": remote_session_mode_version(rec),
            }, timeout=10) or {}
        except Exception:
            return False
        return bool(out.get("ok")) and bool(out.get("mode_applied"))

    def _admin_api(self, method, path):
        if not self.admin.enabled():
            self._send_json(404, {"error": "admin console not configured"})
            return
        ip = self._client_ip()
        if path == "/admin/api/login" and method == "POST":
            body = self._read_json_body()
            try:
                res = self.admin.login(ip, str(body.get("password", "")))
            except PermissionError:
                self._send_json(429, {"error": "登录失败次数过多，稍后再试"})
                return
            if res is None:
                self.audit.write({"event": "admin_login_fail", "ip": ip})
                self._send_json(401, {"error": "密码错误"})
                return
            sid, csrf = res
            self.audit.write({"event": "admin_login", "ip": ip})
            self._send_json(200, {"ok": True, "csrf": csrf}, {
                "Set-Cookie": f"lgw_admin={sid}; Path=/admin; HttpOnly; "
                              f"Secure; SameSite=Strict; Max-Age=43200"})
            return
        sid, sess = self.admin.session(self.headers.get("Cookie"))
        if sess is None:
            self._send_json(401, {"error": "未登录"})
            return
        if sess.pop("_renewed", None):
            self._admin_cookie_refresh = sid
        if method == "POST" and not hmac.compare_digest(
                self.headers.get("X-Admin-CSRF", ""), sess["csrf"]):
            self._send_json(403, {"error": "CSRF 校验失败"})
            return
        body = self._read_json_body() if method == "POST" else {}
        try:
            self._admin_dispatch(method, path, body, ip, sid, sess)
        except Exception as e:
            log(f"admin api error {path}: {e}")
            self._send_json(500, {"error": str(e)})

    def _audit_entries(self, limit=5000):
        entries = []
        if self.cfg.audit_log and Path(self.cfg.audit_log).exists():
            with open(self.cfg.audit_log, "rb") as f:
                f.seek(0, 2)
                size = f.tell()
                f.seek(max(0, size - 2 * 1024 * 1024))
                raw = f.read().decode(errors="ignore")
            lines = raw.splitlines()[-limit:]
            for line in lines:
                try:
                    entries.append(json.loads(line))
                except Exception:
                    pass
        return entries

    def _public_url(self):
        """Derive MCP endpoint from the Host the admin was reached on,
        so a user-managed domain/reverse-proxy just works."""
        host = (self.headers.get("Host") or "").strip()
        if host and not host.startswith(("127.0.0.1", "localhost")):
            proto = self.headers.get("X-Forwarded-Proto", "https")
            return f"{proto}://{host}/mcp"
        return self.cfg.public_url

    def _cert_info(self):
        if not self.cfg.cert_path or not Path(self.cfg.cert_path).exists():
            return None
        try:
            out = subprocess.run(
                ["openssl", "x509", "-in", self.cfg.cert_path,
                 "-noout", "-enddate"],
                capture_output=True, text=True, timeout=10).stdout.strip()
            return {"enddate": out.split("=", 1)[-1]}
        except Exception:
            return None

    def _admin_dispatch(self, method, path, body, ip, sid, session_rec=None):
        if path == "/admin/api/logout":
            self.admin.logout(sid)
            self._send_json(200, {"ok": True}, {
                "Set-Cookie": "lgw_admin=; Path=/admin; HttpOnly; "
                              "Secure; SameSite=Strict; Max-Age=0"})
        elif path == "/admin/api/status" and method == "GET":
            entries = self._audit_entries()
            today = time.strftime("%Y-%m-%d")
            todays = [e for e in entries
                      if str(e.get("ts", "")).startswith(today)]
            self._send_json(200, {
                "csrf": session_rec["csrf"] if session_rec else "",
                "version": VERSION,
                "uptime_sec": round(time.time() - STARTED_AT),
                "disabled": bool(self.cfg.disabled_file
                                 and Path(self.cfg.disabled_file).exists()),
                "tools_count": 18 + len(LOCAL_TOOLS),
                "public_url": self._public_url(),
                "cert": self._cert_info(),
                "tokens": [{"name": t["name"], "scope": t["scope"],
                            "host": t.get("host", ""),
                            "token": t.get("token", ""),
                            "last_used": t.get("last_used", ""),
                            "ip_allowlist": t.get("ip_allowlist", []),
                            "allowed_tools": t.get("allowed_tools"),
                            "tool_groups": t.get("tool_groups"),
                            "expires_at": t.get("expires_at"),
                            "created": t.get("created", "")}
                           for t in self.cfg.tokens()],
                "hosts": self.registry.status_list() if self.registry else [],
                "default_device": (self.registry.default_device()
                                   if self.registry else ""),
                "webhook_url": (self.registry.webhook_url()
                                if self.registry else ""),
                "stats": {
                    "today_calls": sum(
                        1 for e in todays if e.get("event") == "tool_call"),
                    "today_errors": sum(
                        1 for e in todays if e.get("event") == "tool_call"
                        and e.get("is_error")),
                    "today_auth_fails": sum(
                        1 for e in todays
                        if e.get("event") in ("auth_fail",
                                              "admin_login_fail")),
                },
            })
        elif path == "/admin/api/audit" and method == "GET":
            entries = self._audit_entries()
            self._send_json(200, {"entries": entries[-200:][::-1]})
        elif path == "/admin/api/tokens" and method == "POST":
            name = str(body.get("name", "")).strip()
            scope = body.get("scope", "full")
            if not name or scope not in ("full", "readonly"):
                self._send_json(400, {"error": "名字为空或 scope 不合法"})
                return
            records = self.cfg.tokens()
            if any(r["name"] == name for r in records):
                self._send_json(409, {"error": "同名 token 已存在"})
                return
            token = "lgw_" + secrets.token_urlsafe(32)
            rec = {
                "name": name, "scope": scope,
                "sha256": hashlib.sha256(token.encode()).hexdigest(),
                "token": token,
                "created": time.strftime("%Y-%m-%dT%H:%M:%S%z")}
            if str(body.get("host", "")).strip():
                rec["host"] = str(body["host"]).strip()
            days = int(body.get("expires_days") or 0)
            if days > 0:
                rec["expires_at"] = time.time() + days * 86400
            allow = [c.strip() for c in
                     str(body.get("ip_allowlist", "")).split(",")
                     if c.strip()]
            if allow:
                import ipaddress
                try:
                    for c in allow:
                        ipaddress.ip_network(c, strict=False)
                except ValueError:
                    self._send_json(400, {"error": "IP 白名单格式不对，用 IP 或 CIDR，逗号分隔"})
                    return
                rec["ip_allowlist"] = allow
            with STATE_LOCK:
                records = self.cfg.tokens()
                records.append(rec)
                atomic_write_json(self.cfg.tokens_file, records)
            self.audit.write({"event": "admin_token_add", "ip": ip,
                         "name": name, "scope": scope})
            self._send_json(200, {"ok": True, "token": token})
        elif path == "/admin/api/tokens/revoke" and method == "POST":
            name = str(body.get("name", ""))
            with STATE_LOCK:
                doomed = [r for r in self.cfg.tokens()
                          if r["name"] == name]
                records = [r for r in self.cfg.tokens() if r["name"] != name]
                atomic_write_json(self.cfg.tokens_file, records)
            for r in doomed:
                self.guard.oauth.purge_token(name, r.get("sha256", ""))
            self.audit.write({"event": "admin_token_revoke", "ip": ip,
                         "name": name})
            self._send_json(200, {"ok": True})
        elif path == "/admin/api/tokens/config" and method == "POST":
            name = str(body.get("name", ""))
            records = self.cfg.tokens()
            rec = next((r for r in records if r["name"] == name), None)
            if rec is None:
                self._send_json(404, {"error": "token 不存在"})
                return
            scope = body.get("scope", rec["scope"])
            if scope not in ("full", "readonly"):
                self._send_json(400, {"error": "scope 不合法"})
                return
            rec["scope"] = scope
            host = str(body.get("host", "")).strip()
            if host:
                rec["host"] = host
            else:
                rec.pop("host", None)
            allow = [c.strip() for c in
                     str(body.get("ip_allowlist", "")).split(",")
                     if c.strip()]
            if allow:
                import ipaddress
                try:
                    for c in allow:
                        ipaddress.ip_network(c, strict=False)
                except ValueError:
                    self._send_json(400, {"error": "IP 白名单格式不对"})
                    return
                rec["ip_allowlist"] = allow
            else:
                rec.pop("ip_allowlist", None)
            if "expires_days" in body:
                days = int(body.get("expires_days") or 0)
                if days > 0:
                    rec["expires_at"] = time.time() + days * 86400
                elif days == 0:
                    rec.pop("expires_at", None)
            if "tool_groups" in body:
                groups = body["tool_groups"]
                if groups is None:
                    rec.pop("tool_groups", None)
                else:
                    rec["tool_groups"] = [g for g in groups
                                          if g in TOOL_GROUPS]
            if "allowed_tools" in body:
                tools = body["allowed_tools"]
                if tools is None:
                    rec.pop("allowed_tools", None)
                else:
                    rec["allowed_tools"] = [str(t) for t in tools]
            with STATE_LOCK:
                fresh = self.cfg.tokens()
                target = next((r for r in fresh
                               if r["name"] == name), None)
                if target is not None:
                    for k in ("scope", "host", "ip_allowlist",
                              "expires_at", "tool_groups",
                              "allowed_tools"):
                        if k in rec:
                            target[k] = rec[k]
                        else:
                            target.pop(k, None)
                    atomic_write_json(self.cfg.tokens_file, fresh)
            self.audit.write({"event": "admin_token_config", "ip": ip,
                         "name": name})
            self._send_json(200, {"ok": True})
        elif path == "/admin/api/toggle" and method == "POST":
            disabled = bool(body.get("disabled"))
            if disabled:
                Path(self.cfg.disabled_file).write_text("disabled by admin\n")
            elif self.cfg.disabled_file and Path(self.cfg.disabled_file).exists():
                Path(self.cfg.disabled_file).unlink()
            self.audit.write({"event": "admin_toggle", "ip": ip,
                         "disabled": disabled})
            self._send_json(200, {"ok": True, "disabled": disabled})
        elif path == "/admin/api/tool" and method == "POST":
            name = str(body.get("name", ""))
            args = body.get("arguments") or {}
            host_name = str(body.get("host", "")).strip() or None
            started = time.time()
            agent = self._agent(host_name)
            if name == "ssh_exec":
                result = agent.call("exec", args, timeout=330)
            elif name == "gateway_status":
                pong = agent.call("ping", {}, timeout=15)
                result = {"content": [{"type": "text",
                                        "text": json.dumps(
                    {"host": host_name, "transport": "websocket",
                     "agent": pong})}],
                    "isError": False}
            else:
                result = agent.call(
                    "mcp_call", {"name": name, "arguments": args},
                    timeout=300)
            self.audit.write({
                "event": "admin_tool", "ip": ip, "tool": name,
                "host": host_name or "",
                "args": summarize_args(name, args),
                "is_error": bool(result.get("isError")),
                "duration_ms": round((time.time() - started) * 1000)})
            self._send_json(200, {"result": result})
        elif path == "/admin/api/hosts/enroll" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            code = self.registry.create_enroll_code(
                str(body.get("name", "")).strip())
            host_hdr = (self.headers.get("Host") or "").strip()
            proto = self.headers.get("X-Forwarded-Proto", "https")
            install_url = (f"{proto}://{host_hdr}/install.ps1"
                           f"?code={code}")
            install_sh_url = (f"{proto}://{host_hdr}/install.sh"
                              f"?code={code}")
            self.audit.write({"event": "admin_enroll_code", "ip": ip})
            self._send_json(200, {
                "ok": True, "code": code, "expires_in_sec": 600,
                "install_command": (
                    f"powershell -ExecutionPolicy Bypass -Command "
                    f"\"irm '{install_url}' | iex\""),
                "install_command_mac": (
                    f"curl -fsSL '{install_sh_url}' | bash"),
            })
        elif path == "/admin/api/hosts/revoke" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            ok = self.registry.revoke(name)
            if ok and self.registry.default_device() == name:
                self.registry.set_default_device("")
            self.audit.write({"event": "admin_host_revoke", "ip": ip,
                         "host": name})
            self._send_json(200, {"ok": ok})
        elif path == "/admin/api/hosts/update" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            record, agent = self.registry.agent_for_name(name)
            if record is None:
                self._send_json(404, {"error": "未知设备"})
                return
            if agent is None:
                self._send_json(409, {"error": "设备离线，下次连入时会自动更新"})
                return
            try:
                out = agent.call("update", {}, timeout=180)
            except Exception as e:
                out = {"note": f"更新指令已下发或连接已断开重连中: {e}"}
            self.audit.write({"event": "admin_host_update", "ip": ip,
                         "host": name})
            self._send_json(200, {"ok": True, "result": out})
        elif path == "/admin/api/secure/status" and method == "GET":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            out = {}
            targets = []
            for h in self.registry.status_list():
                if not h.get("online") or h.get("os") != "windows":
                    continue
                _, agent = self.registry.agent_for_name(h["name"])
                if agent is not None:
                    targets.append((h["name"], agent))

            def query(item):
                name, agent = item
                try:
                    st = agent.call("secure_status", {}, timeout=2.5)
                    return name, st if isinstance(st, dict) else {"state": "unknown"}
                except Exception:
                    return name, {"state": "unknown"}

            if targets:
                with ThreadPoolExecutor(max_workers=min(8, len(targets))) as pool:
                    for name, st in pool.map(query, targets):
                        out[name] = st
            self._send_json(200, {"ok": True, "hosts": out})
        elif path == "/admin/api/secure/enable" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            record, agent = self.registry.agent_for_name(name)
            if record is None:
                self._send_json(404, {"error": "未知设备"})
                return
            if agent is None:
                self._send_json(409, {"error": "设备离线，无法发起管理员安装"})
                return
            try:
                out = agent.call("enable_secure_helper", {}, timeout=30)
            except Exception as e:
                self._send_json(502, {"error": f"发起管理员安装失败: {e}"})
                return
            self.audit.write({"event": "admin_secure_enable", "ip": ip,
                         "host": name})
            self._send_json(200, {"ok": True, "result": out})
        elif path == "/admin/api/hosts/config" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            record, agent = self.registry.agent_for_name(name)
            if record is None:
                self._send_json(404, {"error": "未知设备"})
                return
            if agent is None:
                self._send_json(409, {"error": "设备离线，无法读取/下发配置"})
                return
            try:
                if body.get("action") == "set":
                    push_cfg = {k: str(v) for k, v in
                           (body.get("config") or {}).items()
                           if k in ("dsh_api_key", "dsh_url",
                                    "windows_mcp_url",
                                    "windows_mcp_auth")}
                    out = agent.call("set_config", push_cfg, timeout=30)
                    if isinstance(out, dict) and "services" in out:
                        self.registry.update_services(name, out["services"])
                    self.audit.write({"event": "admin_host_config",
                                 "ip": ip, "host": name,
                                 "keys": sorted(push_cfg)})
                else:
                    out = agent.call("get_config", {}, timeout=30)
            except Exception as e:
                self._send_json(502, {"error": f"客户端无响应: {e}"})
                return
            self._send_json(200, {"ok": True, "result": out})
        elif path == "/admin/api/hosts/toggle" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            disabled = bool(body.get("disabled"))
            ok = self.registry.set_disabled(name, disabled)
            self.audit.write({"event": "admin_host_toggle", "ip": ip,
                         "host": name, "disabled": disabled})
            self._send_json(200, {"ok": ok, "disabled": disabled})
        elif path == "/admin/api/hosts/rename" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", ""))
            new_name = str(body.get("new_name", ""))
            ok, cleaned, err = self.registry.rename(name, new_name)
            if not ok:
                code = 404 if err == "未知设备" else 400
                self._send_json(code, {"error": err})
                return
            self.audit.write({"event": "admin_host_rename", "ip": ip,
                              "host": name, "new_name": cleaned})
            self._send_json(200, {"ok": True, "name": cleaned})
        elif path == "/admin/api/default-device" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("name", "")).strip()
            if name and not self.registry.host_by_name(name):
                self._send_json(400, {"error": "未知设备"})
                return
            self.registry.set_default_device(name)
            self.audit.write({"event": "admin_default_device", "ip": ip,
                         "host": name})
            self._send_json(200, {"ok": True, "default_device": name})
        elif path == "/admin/api/webhook" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            url = str(body.get("url", "")).strip()
            if url and not url.startswith(("http://", "https://")):
                self._send_json(400, {"error": "webhook 必须是 http(s) 地址"})
                return
            self.registry.save_settings(webhook_url=url)
            if body.get("test") and url:
                self.registry.notify("webhook_test")
            self._send_json(200, {"ok": True})
        elif path == "/admin/api/password" and method == "POST":
            if not self.admin.check_password(str(body.get("current", ""))):
                self._send_json(401, {"error": "当前密码错误"})
                return
            new = str(body.get("new", ""))
            if len(new) < 8:
                self._send_json(400, {"error": "新密码至少 8 位"})
                return
            self.admin.set_password(new)
            self.audit.write({"event": "admin_password_change", "ip": ip})
            self._send_json(200, {"ok": True})

        elif path == "/admin/api/remote/start" and method == "POST":
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            name = str(body.get("host", "")).strip()
            record, agent = self.registry.agent_for_name(name)
            if record is None:
                self._send_json(404, {"error": "未知设备"})
                return
            if record.get("disabled"):
                self._send_json(403, {"error": "设备已停用"})
                return
            if agent is None:
                self._send_json(409, {"error": "设备离线"})
                return
            if (record.get("os") or "windows") not in ("windows", "macos"):
                self._send_json(400, {"error":
                    "远程桌面目前支持 Windows / macOS 电脑"})
                return
            mode = normalize_remote_mode(body.get("mode"), default="")
            if body.get("mode") is not None and mode not in (
                    "control", "watch"):
                self._send_json(400, {"error": "bad mode"})
                return
            pane_id = str(body.get("pane_id") or "").strip()
            if pane_id and (len(pane_id) > 64 or not all(
                    c.isalnum() or c in "-_" for c in pane_id)):
                self._send_json(400, {"error": "bad pane_id"})
                return
            # Admin sessions are issued with control capability; the
            # current mode may start at watch and switch instantly.
            # Watch-capability sessions (future share links) can never
            # raise themselves to control via /remote/mode.
            # Multi-pane: different devices in parallel, one pane per
            # device; same pane_id reopening or replace=true replaces
            # that device's old session instead of conflicting.
            try:
                rec = self.remote.create(
                    name, record["id"], mode=mode or "control",
                    capability="control", pane_id=pane_id,
                    replace=body.get("replace") is True)
            except RemoteSessionConflict as e:
                existing = e.existing
                self.audit.write({
                    "event": "remote_start_conflict", "ip": ip,
                    "host": name, "device": name, "pane_id": pane_id,
                    "existing_session_id": existing.get("id", ""),
                    "existing_pane_id": existing.get("pane_id", "")})
                self._send_json(409, {
                    "error": (f"设备「{name}」已在另一个分屏中打开，"
                              "同一台设备只能开一个分屏；请先关闭那个"
                              "分屏，或直接在原分屏里操作。"),
                    "code": "device_conflict", "host": name,
                    "device": name,
                    "existing_session_id": existing.get("id", ""),
                    "existing_pane_id": existing.get("pane_id", "")})
                return
            except RemoteSessionLimit as e:
                self.audit.write({
                    "event": "remote_start_limit", "ip": ip,
                    "host": name, "device": name, "pane_id": pane_id,
                    "active_sessions": e.active, "limit": e.limit})
                self._send_json(409, {
                    "error": (f"同时打开的远程分屏已达上限 {e.limit} 个，"
                              "请先关闭不用的分屏。"),
                    "code": "session_limit", "host": name,
                    "device": name, "active_sessions": e.active,
                    "session_limit": e.limit})
                return
            host_hdr = (self.headers.get("Host") or "").strip()
            rtsp_host = self.cfg.remote_rtsp_host or\
                host_hdr.split(":")[0]
            rtsp_url = (f"rtsp://publisher:{rec['publish_key']}"
                        f"@{rtsp_host}:{self.cfg.remote_rtsp_port}"
                        f"/{rec['path']}")
            proto = self.headers.get("X-Forwarded-Proto", "https")
            base = f"{proto}://{host_hdr}"
            ws_proto = "wss" if proto == "https" else "ws"
            try:
                out = agent.call("start_stream", {
                    "rtsp_url": rtsp_url,
                    "downloads_base": base,
                    "width": REMOTE_STREAM_W,
                    "height": REMOTE_STREAM_H,
                    "fps": REMOTE_DIRECT_FPS,
                    "bitrate_kbps": REMOTE_DIRECT_KBPS,
                    # 443 auto-fallback: client probes RTSP 3s, else
                    # tunnels RTSP bytes over wss://<host>/remote-tunnel
                    "probe_timeout_ms": 3000,
                    "tier": remote_tier(body.get("tier", 0))["tier"],
                    "tiers": REMOTE_TIERS,
                    "relay_fps": REMOTE_RELAY_FPS,
                    "relay_bitrate_kbps": REMOTE_RELAY_KBPS,
                    "tunnel_url": f"{ws_proto}://{host_hdr}/remote-tunnel",
                    "session_id": rec["id"],
                    "mode": rec["mode"],
                    "capability": rec["capability"],
                    "mode_version": rec["mode_version"],
                    "publish_key": rec["publish_key"],
                    "path": rec["path"],
                }, timeout=300)
            except Exception as e:
                agent.stream_progress = None
                self.remote.delete(rec["id"])
                self.audit.write({"event": "remote_start_fail", "ip": ip,
                             "host": name, "device": name,
                             "session_id": rec["id"],
                             "pane_id": rec.get("pane_id", ""),
                             "error": str(e)[:200]})
                self._send_json(502, {"error":
                    f"电脑启动推流失败（客户端可能还没更新）: {e}"})
                return
            agent.stream_progress = None
            real_w = int((out or {}).get("real_w") or 0)
            real_h = int((out or {}).get("real_h") or 0)
            channel = str((out or {}).get("channel") or "direct")
            if channel not in ("direct", "relay443"):
                channel = "direct"
            fps = int((out or {}).get("fps") or
                      choose_remote_channel(channel == "direct")["fps"])
            kbps = int((out or {}).get("bitrate_kbps") or
                       choose_remote_channel(
                           channel == "direct")["bitrate_kbps"])
            tier = remote_tier((out or {}).get("tier", 0))["tier"]
            stream_w = int((out or {}).get("stream_w") or 0)
            stream_h = int((out or {}).get("stream_h") or 0)
            self.remote.update(rec["id"], real_w=real_w, real_h=real_h,
                          encoder=str((out or {}).get("encoder", "")),
                          channel=channel, fps=fps, bitrate_kbps=kbps,
                          tier=tier, stream_w=stream_w,
                          stream_h=stream_h, reason="")
            # Re-assert mode on the streamer before the browser can
            # open P2P or send HTTP input with this session.
            permission_enforced = self._remote_push_mode(agent, rec)
            self.audit.write({"event": "remote_start", "ip": ip,
                         "host": name, "device": name,
                         "session_id": rec["id"],
                         "pane_id": rec.get("pane_id", ""),
                         "replace": body.get("replace") is True,
                         "active_sessions": len(self.remote.list()),
                         "channel": channel,
                         "mode": rec["mode"],
                         "capability": rec["capability"],
                         "mode_version": rec["mode_version"],
                         "permission_enforced": permission_enforced,
                         "fps": fps, "bitrate_kbps": kbps,
                         "encoder": str((out or {}).get("encoder", ""))})
            self._send_json(200, {
                "ok": True, "session_id": rec["id"], "host": name,
                "device": name, "pane_id": rec.get("pane_id", ""),
                "active_sessions": len(self.remote.list()),
                "session_limit": self.remote.max_sessions,
                "path": rec["path"],
                "whep_url": f"{self.cfg.remote_whep_base}/{rec['path']}/whep",
                "view_user": "viewer", "view_key": rec["view_key"],
                "expires_at": rec["expires_at"],
                "real_w": real_w, "real_h": real_h,
                "encoder": str((out or {}).get("encoder", "")),
                "channel": channel, "fps": fps,
                "bitrate_kbps": kbps, "tier": tier,
                "stream_w": stream_w, "stream_h": stream_h,
                "mode": rec["mode"], "capability": rec["capability"],
                "mode_version": rec["mode_version"],
                "permission_enforced": permission_enforced,
            })
        elif path == "/admin/api/remote/progress" and method == "POST":
            if self.registry is None:
                self._send_json(200, {"phase": "idle"})
                return
            name = str(body.get("host", "")).strip()
            _, agent = self.registry.agent_for_name(name)
            p = getattr(agent, "stream_progress", None) if agent else None
            if not p or (time.time() - p.get("ts", 0)) > 15:
                self._send_json(200, {"phase": "idle"})
                return
            self._send_json(200, p)
        elif path == "/admin/api/remote/list" and method == "POST":
            # Live panes for the multi-pane layout. Never includes
            # publish/view keys.
            sessions = [{
                "session_id": r["id"], "host": r["host"],
                "device": r["host"], "pane_id": r.get("pane_id", ""),
                "mode": remote_session_mode(r),
                "capability": normalize_remote_mode(
                    r.get("capability")),
                "mode_version": remote_session_mode_version(r),
                "channel": r.get("channel", ""),
                "created_at": r.get("created_at", 0),
                "expires_at": r.get("expires_at", 0),
            } for r in self.remote.list()]
            self._send_json(200, {
                "ok": True, "sessions": sessions,
                "count": len(sessions),
                "session_limit": self.remote.max_sessions})
        elif path == "/admin/api/remote/status" and method == "POST":
            rec = self.remote.get(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            status = {"ok": True, "session_id": rec["id"],
                      "host": rec["host"], "device": rec["host"],
                      "pane_id": rec.get("pane_id", ""),
                      "tier": rec.get("tier", 0),
                      "stream_w": rec.get("stream_w", 0),
                      "stream_h": rec.get("stream_h", 0),
                      "fps": rec.get("fps", 0),
                      "bitrate_kbps": rec.get("bitrate_kbps", 0),
                      "channel": rec.get("channel", ""),
                      "encoder": rec.get("encoder", ""),
                      "mode": remote_session_mode(rec),
                      "capability": normalize_remote_mode(
                          rec.get("capability")),
                      "mode_version":
                          remote_session_mode_version(rec),
                      "reason": rec.get("reason", "")}
            if self.registry is not None:
                _, agent = self.registry.agent_for_name(rec["host"])
                if agent is not None:
                    try:
                        out = agent.call("stream_status", {},
                                         timeout=15) or {}
                        if out.get("streaming"):
                            status.update({
                                "tier": remote_tier(
                                    out.get("tier", 0))["tier"],
                                "stream_w": int(
                                    out.get("stream_w") or 0),
                                "stream_h": int(
                                    out.get("stream_h") or 0),
                                "fps": int(out.get("fps") or 0),
                                "bitrate_kbps": int(
                                    out.get("bitrate_kbps") or 0),
                                "channel": str(
                                    out.get("channel") or ""),
                                "encoder": str(
                                    out.get("encoder") or ""),
                                "speed": out.get("speed"),
                                "reason": str(out.get("reason") or ""),
                            })
                            self.remote.update(
                                rec["id"], tier=status["tier"],
                                stream_w=status["stream_w"],
                                stream_h=status["stream_h"],
                                fps=status["fps"],
                                bitrate_kbps=status["bitrate_kbps"],
                                reason=status["reason"])
                    except Exception:
                        pass  # old client: stored values stand
            self._send_json(200, status)
        elif path == "/admin/api/remote/stop" and method == "POST":
            rec = self.remote.delete(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            if self.registry is not None:
                _, agent = self.registry.agent_for_name(rec["host"])
                if agent is not None:
                    try:
                        agent.call("stop_stream", {}, timeout=30)
                    except Exception:
                        pass
            self.audit.write({"event": "remote_stop", "ip": ip,
                         "host": rec["host"], "device": rec["host"],
                         "session_id": rec["id"],
                         "pane_id": rec.get("pane_id", ""),
                         "mode": remote_session_mode(rec),
                         "capability": normalize_remote_mode(
                             rec.get("capability")),
                         "channel": rec.get("channel", "")})
            self._send_json(200, {"ok": True})
        elif path == "/admin/api/remote/feedback" and method == "POST":
            # Browser-measured end-to-end lag (jitter-buffer delay
            # / frozen picture): forward to the client monitor,
            # which steps the tier down (bitrate first) or flips
            # UDP publish to TCP on stall.
            rec = self.remote.get(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            action = str(body.get("action", ""))
            if action not in ("downgrade", "stall", "sample"):
                self._send_json(400, {"error": "bad action"})
                return
            try:
                lag_ms = max(0, min(int(body.get("lag_ms") or 0),
                                    60000))
            except (TypeError, ValueError):
                lag_ms = 0
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            _, agent = self.registry.agent_for_name(rec["host"])
            if agent is None:
                self._send_json(409, {"error": "设备离线"})
                return
            try:
                out = agent.call("stream_feedback",
                                 {"action": action, "lag_ms": lag_ms},
                                 timeout=15) or {}
            except Exception:
                out = {}  # old client without feedback: ignore
            if action != "sample":
                self.audit.write({"event": "remote_feedback", "ip": ip,
                             "host": rec["host"], "device": rec["host"],
                             "session_id": rec["id"],
                             "pane_id": rec.get("pane_id", ""),
                             "action": action,
                             "lag_ms": lag_ms})
            self._send_json(200, {"ok": True,
                                  "tier": out.get("tier"),
                                  "transport": out.get("transport")})
        elif path == "/admin/api/remote/webrtc_offer" and method == "POST":
            rec = self.remote.get(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            sdp = str(body.get("sdp", ""))
            if not sdp or len(sdp) > 65536:
                self._send_json(400, {"error": "bad sdp"})
                return
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            _, agent = self.registry.agent_for_name(rec["host"])
            if agent is None:
                self._send_json(409, {"error": "设备离线"})
                return
            try:
                out = agent.call("webrtc_offer", {
                    "sdp": sdp,
                    "mode": remote_session_mode(rec),
                    "capability": normalize_remote_mode(
                        rec.get("capability")),
                    "mode_version": remote_session_mode_version(rec),
                }, timeout=15) or {}
            except Exception as e:
                self._send_json(502, {"error": f"webrtc offer failed: {e}"})
                return
            if not out.get("ok") or not out.get("sdp"):
                self._send_json(502, {"error": str(out.get("error") or "no answer")})
                return
            self._send_json(200, {
                "ok": True, "sdp": out["sdp"],
                "session_id": rec["id"],
                "mode": remote_session_mode(rec),
                "capability": normalize_remote_mode(
                    rec.get("capability")),
                "mode_version": remote_session_mode_version(rec)})
        elif path == "/admin/api/terminal/webrtc_offer" and method == "POST":
            # Terminal P2P signaling only: gateway never sees the
            # DataChannel bytes. Session must be a live terminal
            # session opened by this admin (term_ready session_id).
            session = self.terminals.get(str(body.get("session_id", "")))
            if session is None or session.closed:
                self._send_json(404, {"error": "终端会话不存在或已结束"})
                return
            sdp = str(body.get("sdp", ""))
            if not sdp or len(sdp) > 65536:
                self._send_json(400, {"error": "bad sdp"})
                return
            try:
                proto = self.headers.get("X-Forwarded-Proto", "https")
                host_hdr = (self.headers.get("Host") or "").strip()
                out = session.agent.call(
                    "term_webrtc_offer",
                    {"session_id": session.id, "sdp": sdp,
                     "downloads_base": f"{proto}://{host_hdr}"},
                    timeout=20) or {}
            except Exception as e:
                self.audit.write({"event": "terminal_p2p", "ip": ip,
                                  "host": session.device,
                                  "channel": "relay",
                                  "error": str(e)[:200]})
                self._send_json(502, {"error": f"直连信令失败：{e}"})
                return
            if not out.get("ok") or not out.get("sdp"):
                self.audit.write({"event": "terminal_p2p", "ip": ip,
                                  "host": session.device,
                                  "channel": "relay",
                                  "error": str(out.get("error") or "")[:200]})
                self._send_json(502, {"error": str(
                    out.get("error") or "设备不支持终端直连")})
                return
            session.channel = "p2p-signaled"
            self.audit.write({"event": "terminal_p2p", "ip": ip,
                              "host": session.device, "channel": "p2p"})
            self._send_json(200, {"ok": True, "sdp": out["sdp"]})
        elif path == "/admin/api/remote/mode" and method == "POST":
            # Instant control<->watch switch without reconnecting.
            # The gateway record is authoritative for HTTP input; the
            # agent/streamer copy is authoritative for DataChannel.
            mode = normalize_remote_mode(body.get("mode"), default="")
            if mode not in ("control", "watch"):
                self._send_json(400, {"error": "bad mode"})
                return
            rec, err = self.remote.set_mode(
                body.get("session_id", ""), mode)
            if err == "not_found" or rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            if err == "watch_capability":
                self.audit.write({
                    "event": "remote_mode_denied", "ip": ip,
                    "host": rec["host"], "device": rec["host"],
                    "session_id": rec["id"],
                    "pane_id": rec.get("pane_id", ""), "mode": "watch",
                    "capability": "watch", "requested": mode})
                self._send_json(403, {
                    "error": "只读会话不能切换为操控模式",
                    "session_id": rec["id"], "host": rec["host"],
                    "device": rec["host"],
                    "pane_id": rec.get("pane_id", ""),
                    "mode": "watch", "capability": "watch",
                    "mode_version":
                        remote_session_mode_version(rec)})
                return
            permission_enforced = False
            if self.registry is not None:
                _, agent = self.registry.agent_for_name(rec["host"])
                permission_enforced = self._remote_push_mode(agent, rec)
            self.audit.write({
                "event": "remote_mode", "ip": ip, "host": rec["host"],
                "device": rec["host"], "session_id": rec["id"],
                "pane_id": rec.get("pane_id", ""),
                "mode": rec["mode"], "capability": rec["capability"],
                "mode_version": remote_session_mode_version(rec),
                "permission_enforced": permission_enforced})
            self._send_json(200, {
                "ok": True, "session_id": rec["id"],
                "host": rec["host"], "device": rec["host"],
                "pane_id": rec.get("pane_id", ""),
                "mode": rec["mode"],
                "capability": rec["capability"],
                "mode_version": remote_session_mode_version(rec),
                "permission_enforced": permission_enforced})
        elif path == "/admin/api/remote/set" and method == "POST":
            rec = self.remote.get(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            _, agent = self.registry.agent_for_name(rec["host"])
            if agent is None:
                self._send_json(409, {"error": "设备离线"})
                return
            params = {}
            if body.get("bitrate_kbps") is not None:
                try:
                    params["bitrate_kbps"] = max(300, min(int(body["bitrate_kbps"]), 20000))
                except (TypeError, ValueError):
                    self._send_json(400, {"error": "bad bitrate_kbps"})
                    return
            if body.get("fps") is not None:
                try:
                    params["fps"] = max(5, min(int(body["fps"]), 60))
                except (TypeError, ValueError):
                    self._send_json(400, {"error": "bad fps"})
                    return
            if body.get("auto_qos") is not None:
                params["auto_qos"] = bool(body["auto_qos"])
            if body.get("max_width") is not None:
                try:
                    mw = int(body["max_width"])
                    params["max_width"] = 0 if mw <= 0 else max(640, min(mw, 3840))
                except (TypeError, ValueError):
                    self._send_json(400, {"error": "bad max_width"})
                    return
            try:
                out = agent.call("stream_set", params, timeout=10) or {}
            except Exception as e:
                self._send_json(502, {"error": f"stream_set failed: {e}"})
                return
            self._send_json(200, {"ok": bool(out.get("ok")),
                                  "error": out.get("error")})
        elif path == "/admin/api/remote/input" and method == "POST":
            rec = self.remote.get(body.get("session_id", ""))
            if rec is None:
                self._send_json(404, {"error": "会话不存在或已过期"})
                return
            raw_events = body.get("events")
            release_only = (
                isinstance(raw_events, list) and bool(raw_events) and
                all(isinstance(ev, dict) and
                    ev.get("type") in ("key_up", "up")
                    for ev in raw_events))
            if not remote_session_allows_control(rec) and not release_only:
                # Server-side watch enforcement: a tampered frontend
                # posting input directly is refused here, before any
                # event reaches the agent. Release-only batches
                # (key_up/up) still pass so switching to watch can
                # never leave a key or mouse button stuck down.
                # Audit is throttled so a
                # flooding client cannot fill the audit log.
                now = time.time()
                if now - float(rec.get("denied_audit_at") or 0) > 60:
                    self.remote.update(rec["id"], denied_audit_at=now)
                    self.audit.write({
                        "event": "remote_input_denied", "ip": ip,
                        "host": rec["host"], "device": rec["host"],
                        "session_id": rec["id"],
                        "pane_id": rec.get("pane_id", ""),
                        "mode": "watch",
                        "capability": normalize_remote_mode(
                            rec.get("capability"))})
                self._send_json(403, {
                    "error": "观看模式禁止操控输入", "mode": "watch"})
                return
            if not rec.get("real_w") or not rec.get("real_h"):
                self._send_json(409, {"error": "推流还没就绪"})
                return
            try:
                events = clean_remote_events(
                    body.get("events"), rec["real_w"], rec["real_h"])
            except ValueError as e:
                self._send_json(400, {"error": str(e)})
                return
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            _, agent = self.registry.agent_for_name(rec["host"])
            if agent is None:
                self._send_json(409, {"error": "设备离线"})
                return
            try:
                agent.call("remote_input", {"events": events},
                           timeout=15)
            except Exception as e:
                self._send_json(502, {"error": f"操控失败: {e}"})
                return
            self._send_json(200, {"ok": True, "applied": len(events)})
        else:
            self._send_json(404, {"error": "unknown admin api"})

    # -- web terminal (browser WS <-> agent PTY) ----------------------
    def _terminal_ws(self):
        """Admin-only terminal. Auth: admin cookie + CSRF in query
        (browsers cannot set headers on WebSocket). Audit records
        open/close only, never terminal content."""
        import base64 as _b64
        import hashlib as _hashlib
        from urllib.parse import parse_qs, urlparse
        from gateway_hosts import WSConnection, WS_GUID
        from gateway_terminal import IDLE_TIMEOUT, clean_size, decode_input
        if not self.admin.enabled() or self.registry is None:
            self._send_json(404, {"error": "终端未启用"})
            return
        query = parse_qs(urlparse(self.path).query)
        device = (query.get("device") or [""])[0]
        csrf = (query.get("csrf") or [""])[0]
        sid, sess = self.admin.session(self.headers.get("Cookie"))
        if sess is None:
            self._send_json(401, {"error": "未登录"})
            return
        if not hmac.compare_digest(csrf, sess["csrf"]):
            self._send_json(403, {"error": "CSRF 校验失败"})
            return
        record, agent = self.registry.agent_for_name(device)
        if record is None:
            self._send_json(404, {"error": "设备不存在"})
            return
        if agent is None or record.get("disabled"):
            self._send_json(409, {"error": "设备不在线，开不了终端"})
            return
        key = self.headers.get("Sec-WebSocket-Key", "")
        if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
            self._send_json(400, {"error": "websocket upgrade required"})
            return
        accept = _b64.b64encode(_hashlib.sha1(
            (key + WS_GUID).encode()).digest()).decode()
        self.send_response(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True
        ip = self._client_ip()
        ws = WSConnection(self.connection)
        session = None
        try:
            self.connection.settimeout(15)
            _, payload = ws.recv_message()
            hello = json.loads(payload.decode())
            if hello.get("type") != "term_open":
                ws.send_json({"type": "term_error",
                              "message": "先发 term_open"})
                return
            cols, rows = clean_size(hello.get("cols"), hello.get("rows"))
            session = self.terminals.open(device, agent, ws)
            agent.term_sessions[session.id] = session
            try:
                agent.call("term_open",
                           {"session_id": session.id, "cols": cols,
                            "rows": rows}, timeout=20)
            except Exception as e:
                agent.term_sessions.pop(session.id, None)
                self.terminals.remove(session.id)
                session = None
                ws.send_json({"type": "term_error",
                              "message": f"这台设备开终端失败：{e}"})
                return
            self.audit.write({"event": "terminal_open", "ip": ip,
                              "host": device})
            ws.send_json({"type": "term_ready", "device": device,
                          "os": agent.os, "session_id": session.id})
            # Short poll: recv is buffered (partial frames survive a
            # timeout) and sendall to a stuck browser fails fast
            # instead of wedging the agent loop via the sender queue.
            self.connection.settimeout(5)
            while not session.closed:
                try:
                    _, payload = ws.recv_message()
                except TimeoutError:
                    if time.time() - session.last_input > IDLE_TIMEOUT:
                        ws.send_json({"type": "term_notice",
                                      "message": "半小时没操作，终端已自动关闭"})
                        break
                    continue
                msg = json.loads(payload.decode())
                kind = msg.get("type")
                if kind == "term_input":
                    data = decode_input(msg.get("data"))
                    if data is None:
                        continue
                    session.last_input = time.time()
                    agent.ws.send_json({
                        "type": "term_input", "session_id": session.id,
                        "data": _b64.b64encode(data).decode()})
                elif kind == "term_resize":
                    cols, rows = clean_size(msg.get("cols"),
                                            msg.get("rows"))
                    agent.ws.send_json({
                        "type": "term_resize", "session_id": session.id,
                        "cols": cols, "rows": rows})
                elif kind == "term_close":
                    break
        except Exception as e:
            log(f"terminal ws closed ({ip}): {e}")
        finally:
            if session is not None:
                agent.term_sessions.pop(session.id, None)
                self.terminals.remove(session.id)
                try:
                    agent.ws.send_json({"type": "term_close",
                                        "session_id": session.id})
                except Exception:
                    pass
                self.audit.write({"event": "terminal_close", "ip": ip,
                                  "host": device,
                                  "channel": getattr(session, "channel",
                                                     "relay")})
            ws.close()
