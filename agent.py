#!/usr/bin/env python3
"""Omni Agent Remote Unix client (macOS & Linux): single file, stdlib only.

Connects out to the gateway over WSS and serves RPCs: shell exec,
file transfer, DSH bridge, config get/set, self update, and on macOS
desktop MCP proxy (macOS-MCP on 127.0.0.1:8765).
"""
import base64
import hashlib
import json
import os
import platform
import socket
import ssl
import struct
import subprocess
import sys
import threading
import time
import urllib.request
import urllib.error
from pathlib import Path
from urllib.parse import urlparse, quote

CLIENT_VERSION = "0.1.3"
IS_LINUX = sys.platform.startswith("linux")
OS_NAME = "linux" if IS_LINUX else "macos"
BASE_DIR = (Path.home() / ".local" / "share" / "McpGatewayAgent") if IS_LINUX else (
    Path.home() / "Library" / "Application Support" / "McpGatewayAgent"
)
CONFIG_PATH = BASE_DIR / "config.json"
LOG_PATH = BASE_DIR / "agent.log"
CONFIG = {}


def log(msg):
    line = f"{time.strftime('%Y-%m-%d %H:%M:%S')} {msg}"
    try:
        BASE_DIR.mkdir(parents=True, exist_ok=True)
        if LOG_PATH.exists() and LOG_PATH.stat().st_size > 5 * 1024 * 1024:
            LOG_PATH.replace(LOG_PATH.with_suffix(".log.1"))
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(line + "\n")
    except Exception:
        pass


def load_config():
    global CONFIG
    CONFIG = json.loads(CONFIG_PATH.read_text(encoding="utf-8"))
    return CONFIG


def save_config():
    tmp = CONFIG_PATH.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(CONFIG, indent=2), encoding="utf-8")
    os.chmod(tmp, 0o600)
    tmp.replace(CONFIG_PATH)


# --- minimal RFC6455 client ------------------------------------------------

class WSClient:
    def __init__(self, url):
        u = urlparse(url)
        self.host = u.hostname
        self.port = u.port or (443 if u.scheme == "wss" else 80)
        self.path = u.path or "/"
        self.tls = u.scheme == "wss"
        self.sock = None
        self.send_lock = threading.Lock()
        self.buf = b""

    def connect(self):
        raw = socket.create_connection((self.host, self.port), timeout=20)
        if self.tls:
            ctx = ssl.create_default_context()
            raw = ctx.wrap_socket(raw, server_hostname=self.host)
        self.sock = raw
        key = base64.b64encode(os.urandom(16)).decode()
        req = (f"GET {self.path} HTTP/1.1\r\nHost: {self.host}\r\n"
               "Upgrade: websocket\r\nConnection: Upgrade\r\n"
               f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n")
        self.sock.sendall(req.encode())
        resp = b""
        while b"\r\n\r\n" not in resp:
            chunk = self.sock.recv(4096)
            if not chunk:
                raise ConnectionError("handshake closed")
            resp += chunk
        if b" 101" not in resp.split(b"\r\n", 1)[0]:
            raise ConnectionError(f"handshake failed: {resp[:120]!r}")
        self.buf = resp.split(b"\r\n\r\n", 1)[1]
        self.sock.settimeout(None)

    def _read_exact(self, n):
        while len(self.buf) < n:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise ConnectionError("closed")
            self.buf += chunk
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv_text(self):
        payload = b""
        while True:
            h = self._read_exact(2)
            fin, opcode = h[0] & 0x80, h[0] & 0x0F
            masked, length = h[1] & 0x80, h[1] & 0x7F
            if length == 126:
                length = struct.unpack(">H", self._read_exact(2))[0]
            elif length == 127:
                length = struct.unpack(">Q", self._read_exact(8))[0]
            if length > 32 * 1024 * 1024:
                raise ConnectionError("message too large")
            mask = self._read_exact(4) if masked else b""
            data = self._read_exact(length) if length else b""
            if masked:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x9:  # ping -> pong
                self._send_frame(0xA, data)
                continue
            if opcode == 0x8:
                raise ConnectionError("close frame")
            payload += data
            if fin:
                return payload.decode("utf-8", "replace")

    def _send_frame(self, opcode, data):
        mask = os.urandom(4)
        header = bytes([0x80 | opcode])
        n = len(data)
        if n < 126:
            header += bytes([0x80 | n])
        elif n < 65536:
            header += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            header += bytes([0x80 | 127]) + struct.pack(">Q", n)
        masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
        with self.send_lock:
            self.sock.sendall(header + mask + masked)

    def send_json(self, obj):
        self._send_frame(0x1, json.dumps(obj).encode())

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass


# --- local MCP proxy --------------------------------------------------------

_mcp_session = None
_mcp_init_done = False


def _mcp_post(payload):
    global _mcp_session
    url = CONFIG.get("windows_mcp_url") or "http://127.0.0.1:8765/mcp"
    headers = {"Content-Type": "application/json",
               "Accept": "application/json, text/event-stream"}
    auth = CONFIG.get("windows_mcp_auth") or ""
    if auth:
        headers["Authorization"] = f"Bearer {auth}"
    if _mcp_session:
        headers["Mcp-Session-Id"] = _mcp_session
    req = urllib.request.Request(url, data=json.dumps(payload).encode(),
                                 headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=120) as resp:
            sid = resp.headers.get("Mcp-Session-Id")
            if sid:
                _mcp_session = sid
            text = resp.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        text = e.read().decode("utf-8", "replace")
        if e.code >= 400 and "session" in text.lower():
            raise ConnectionError("session expired")
    for line in text.splitlines():
        if line.startswith("data:"):
            return json.loads(line[5:].strip())
    return json.loads(text)


def _mcp_init():
    global _mcp_init_done, _mcp_session
    _mcp_session = None
    _mcp_post({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": "2025-03-26", "capabilities": {},
        "clientInfo": {"name": "mcp-gateway-agent", "version": CLIENT_VERSION}}})
    try:
        _mcp_post({"jsonrpc": "2.0", "method": "notifications/initialized"})
    except Exception:
        pass
    _mcp_init_done = True


READONLY = {"Snapshot", "Scrape", "Wait", "ControlStatus", "DisplayInventory"}


def mcp_call(method, params):
    global _mcp_init_done
    if not _mcp_init_done:
        _mcp_init()
    payload = {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
    try:
        resp = _mcp_post(payload)
    except Exception:
        name = (params or {}).get("name", "")
        if method == "tools/list" or name in READONLY:
            _mcp_init_done = False
            _mcp_init()
            resp = _mcp_post(payload)
        else:
            raise
    if "error" in resp:
        raise RuntimeError(json.dumps(resp["error"]))
    return resp.get("result")


# --- exec / files / dsh ------------------------------------------------------

def do_exec(params):
    cmd = params.get("command", "")
    shell = (params.get("shell") or ("bash" if IS_LINUX else "zsh")).lower()
    timeout = max(1, min(300, int(params.get("timeout") or 60)))
    if shell == "zsh" and os.path.exists("/bin/zsh"):
        exe = "/bin/zsh"
    elif shell == "sh" or not os.path.exists("/bin/bash"):
        exe = "/bin/sh"
    else:
        exe = "/bin/bash"
    try:
        p = subprocess.run([exe, "-lc", cmd], capture_output=True,
                           text=True, errors="replace", timeout=timeout)
        out, err, code = p.stdout, p.stderr, p.returncode
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b"").decode("utf-8", "replace") if isinstance(e.stdout, bytes) else (e.stdout or "")
        err, code = "timeout", -1
    text = f"exit_code: {code}\n--- stdout ---\n{out[:200000]}"
    if err.strip():
        text += f"\n--- stderr ---\n{err[:50000]}"
    return {"content": [{"type": "text", "text": text}],
            "isError": code != 0}


def do_dsh(params):
    action = params.get("action", "status")
    base = (CONFIG.get("dsh_url") or "http://127.0.0.1:31800").rstrip("/")
    key = CONFIG.get("dsh_api_key") or ""
    if not key:
        raise RuntimeError("dsh_api_key not configured")
    sid = quote(str(params.get("session_id") or ""), safe="")
    wid = quote(str(params.get("workspace_id") or ""), safe="")
    limit = params.get("limit") or 50
    method, body = "GET", None
    if action == "status":
        path = "/api/v1/system/status"
    elif action == "workspaces":
        path = "/api/v1/workspaces"
    elif action == "create_workspace":
        if not params.get("path"):
            raise RuntimeError("path required")
        path, method = "/api/v1/workspaces", "POST"
        body = {"path": params["path"]}
        if params.get("title"):
            body["title"] = params["title"]
    elif action == "sessions":
        qs = []
        if wid:
            qs.append(f"workspaceId={wid}")
        if params.get("search"):
            qs.append(f"search={quote(str(params['search']))}")
        path = "/api/v1/sessions" + ("?" + "&".join(qs) if qs else "")
    elif action == "create_session":
        path, method = "/api/v1/sessions", "POST"
        body = {}
        if wid:
            body["workspaceId"] = params["workspace_id"]
        if params.get("title"):
            body["title"] = params["title"]
    elif action == "delete_session":
        path, method = f"/api/v1/sessions/{sid}", "DELETE"
    elif action == "read":
        path = f"/api/v1/sessions/{sid}/history?limit={limit}"
    elif action in ("questions", "todos", "stats"):
        path = f"/api/v1/sessions/{sid}/{action}"
    elif action == "prompt":
        path, method = f"/api/v1/sessions/{sid}/prompt-stream", "POST"
        body = {"prompt": params.get("message", "")}
    else:
        raise RuntimeError(f"unknown dsh action {action}")
    req = urllib.request.Request(
        base + path,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"X-API-Key": key, "Content-Type": "application/json"},
        method=method)
    with urllib.request.urlopen(req, timeout=300) as resp:
        text = resp.read().decode("utf-8", "replace")
    if action == "sessions" and params.get("limit"):
        try:
            data = json.loads(text)
            if isinstance(data.get("data"), list):
                data["data"] = data["data"][:int(limit)]
                text = json.dumps(data, ensure_ascii=False)
        except Exception:
            pass
    return {"content": [{"type": "text", "text": text[:200000]}],
            "isError": False}


def test_dsh():
    if not CONFIG.get("dsh_api_key"):
        return False
    try:
        base = (CONFIG.get("dsh_url") or "http://127.0.0.1:31800").rstrip("/")
        req = urllib.request.Request(base + "/api/v1/system/status",
                                     headers={"X-API-Key": CONFIG["dsh_api_key"]})
        with urllib.request.urlopen(req, timeout=3) as resp:
            return resp.status == 200
    except Exception:
        return False


def services():
    return ["dsh"] if test_dsh() else []


# --- update ------------------------------------------------------------------

def do_update():
    server = CONFIG.get("server", "")
    base = server.replace("wss://", "https://").replace("ws://", "http://")
    base = base[:-len("/agent")] if base.endswith("/agent") else base
    with urllib.request.urlopen(base + "/downloads/manifest.json", timeout=20) as r:
        manifest = json.loads(r.read())
    result = {"client_version": CLIENT_VERSION, "up_to_date": True}
    # macOS-MCP binary update (installer-managed, macOS only)
    ver_file = BASE_DIR / "wmcp-version.txt"
    cur = ver_file.read_text().strip() if ver_file.exists() else ""
    mac_ver = manifest.get("macos_mcp_version") or ""
    exe = BASE_DIR / "macos-mcp"
    if not IS_LINUX and cur and mac_ver and manifest.get("macos_mcp_binary") and (
            tuple(map(int, mac_ver.split("."))) > tuple(map(int, cur.split(".")))
            or not exe.exists()):
        arch = "arm64" if platform.machine() == "arm64" else "x86_64"
        name = f"macos-mcp-{arch}"
        tmp = BASE_DIR / "macos-mcp.download"
        tmp.write_bytes(urllib.request.urlopen(f"{base}/downloads/{name}", timeout=300).read())
        sha = manifest.get(f"macos_mcp_{arch}_sha256") or ""
        if not sha or hashlib.sha256(tmp.read_bytes()).hexdigest() != sha:
            tmp.unlink(missing_ok=True)
            raise RuntimeError("macos-mcp hash mismatch")
        subprocess.run(["launchctl", "bootout",
                        f"gui/{os.getuid()}/com.mcp-gateway.macos-mcp"],
                       capture_output=True)
        subprocess.run(["pkill", "-f", str(exe)], capture_output=True)
        time.sleep(2)
        tmp.replace(exe)
        os.chmod(exe, 0o755)
        ver_file.write_text(mac_ver)
        plist = Path.home() / "Library/LaunchAgents/com.mcp-gateway.macos-mcp.plist"
        subprocess.run(["launchctl", "bootstrap", f"gui/{os.getuid()}",
                        str(plist)], capture_output=True)
        log(f"macos-mcp updated {cur} -> {mac_ver}")
        result["macos_mcp_version"] = mac_ver
    # client self update
    new_ver = manifest.get("mac_client_version") or ""
    if new_ver and tuple(map(int, new_ver.split("."))) > tuple(
            map(int, CLIENT_VERSION.split("."))):
        tmp = BASE_DIR / "agent.py.new"
        tmp.write_bytes(urllib.request.urlopen(base + "/client.py", timeout=60).read())
        sha = manifest.get("mac_client_sha256") or ""
        if not sha or hashlib.sha256(tmp.read_bytes()).hexdigest() != sha:
            tmp.unlink(missing_ok=True)
            raise RuntimeError("client hash mismatch")
        (BASE_DIR / "agent.py").replace(BASE_DIR / "agent.py.bak")
        tmp.replace(BASE_DIR / "agent.py")
        log(f"client updated {CLIENT_VERSION} -> {new_ver}, exiting")
        os._exit(1)  # launchd KeepAlive restarts us
    return result


# --- RPC dispatch --------------------------------------------------------------

def handle(method, params):
    params = params or {}
    if method == "ping":
        return {"pong": True, "version": CLIENT_VERSION}
    if method == "tools_list":
        if IS_LINUX:
            raise RuntimeError("desktop MCP is not supported on linux")
        return mcp_call("tools/list", {})
    if method == "mcp_call":
        if IS_LINUX:
            raise RuntimeError("desktop MCP is not supported on linux")
        name = params.get("name")
        # macOS-MCP has no Screenshot tool; Snapshot covers it
        args = dict(params.get("arguments") or {})
        if name == "Screenshot":
            name = "Snapshot"
            args.setdefault("use_vision", True)
        return mcp_call("tools/call", {"name": name,
                                       "arguments": args})
    if method == "exec":
        return do_exec(params)
    if method == "dsh_call":
        return do_dsh(params)
    if method == "file_write":
        path = Path(params["path"]).expanduser()
        data = base64.b64decode(params["content_base64"])
        if len(data) > 10 * 1024 * 1024:
            raise RuntimeError("file too large (max 10MB)")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return {"path": str(path), "size": len(data)}
    if method == "file_read":
        path = Path(params["path"]).expanduser()
        if path.stat().st_size > 10 * 1024 * 1024:
            raise RuntimeError("file too large (max 10MB)")
        data = path.read_bytes()
        return {"path": str(path), "size": len(data),
                "content_base64": base64.b64encode(data).decode()}
    if method == "get_config":
        mask = lambda v: "********" if v else ""
        return {"server": CONFIG.get("server", ""),
                "host_id": CONFIG.get("host_id", ""),
                "credential": mask(CONFIG.get("credential")),
                "windows_mcp_url": CONFIG.get("windows_mcp_url", ""),
                "windows_mcp_auth": mask(CONFIG.get("windows_mcp_auth")),
                "dsh_url": CONFIG.get("dsh_url", ""),
                "dsh_api_key": mask(CONFIG.get("dsh_api_key")),
                "services": services(), "client_version": CLIENT_VERSION,
                "os": OS_NAME}
    if method == "set_config":
        for k in ("dsh_api_key", "dsh_url", "windows_mcp_url",
                  "windows_mcp_auth"):
            if k in params:
                CONFIG[k] = str(params[k])
        save_config()
        log(f"config updated via admin; services: {services()}")
        return {"ok": True, "services": services()}
    if method == "update":
        return do_update()
    raise RuntimeError(f"unknown method {method}")


def main():
    load_config()
    backoff = 2
    while True:
        ws = WSClient(CONFIG["server"])
        try:
            ws.connect()
            hostname = platform.node()
            username = os.environ.get("USER", "")
            if CONFIG.get("host_id") and CONFIG.get("credential"):
                ws.send_json({"type": "hello", "host_id": CONFIG["host_id"],
                              "credential": CONFIG["credential"],
                              "hostname": hostname, "username": username,
                              "os": OS_NAME, "services": services()})
            else:
                ws.send_json({"type": "enroll", "code": CONFIG.get("code", ""),
                              "hostname": hostname, "username": username,
                              "os": OS_NAME, "services": services()})
            def keepalive():
                while True:
                    time.sleep(30)
                    try:
                        ws.send_json({"type": "ping"})
                    except Exception:
                        return
            threading.Thread(target=keepalive, daemon=True).start()
            while True:
                msg = json.loads(ws.recv_text())
                t = msg.get("type")
                if t == "enrolled":
                    CONFIG["host_id"] = msg["host_id"]
                    CONFIG["credential"] = msg["credential"]
                    CONFIG["code"] = ""
                    save_config()
                    log("enrolled")
                elif t == "hello_ok":
                    log(f"connected; services: {services()}")
                    backoff = 2
                    threading.Thread(target=_safe_update, daemon=True).start()
                elif t == "error":
                    log(f"server error: {(msg.get('message') or msg.get('error'))}")
                    raise ConnectionError(msg.get("message") or "server error")
                elif t == "req":
                    try:
                        result = handle(msg.get("method"), msg.get("params"))
                        ws.send_json({"type": "res", "id": msg.get("id"),
                                      "ok": True, "result": result})
                    except Exception as e:
                        ws.send_json({"type": "res", "id": msg.get("id"),
                                      "ok": False, "error": str(e)})
        except Exception as e:
            log(f"connection lost: {e}; retry in {backoff}s")
            ws.close()
            time.sleep(backoff)
            backoff = min(60, backoff * 2)
            try:
                load_config()
            except Exception:
                pass


def _safe_update():
    try:
        do_update()
    except Exception as e:
        log(f"update check failed: {e}")


if __name__ == "__main__":
    main()
