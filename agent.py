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
import uuid
import urllib.error
from pathlib import Path
from urllib.parse import urlparse, quote

CLIENT_VERSION = "0.2.9"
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
        try:
            # Tiny terminal echo frames must not wait on Nagle.
            raw.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except Exception:
            pass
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

    def recv_frame(self):
        payload = b""
        msg_opcode = None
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
            if masked and data:
                key = (mask * (len(data) // 4 + 1))[:len(data)]
                data = (int.from_bytes(data, "big")
                        ^ int.from_bytes(key, "big")).to_bytes(
                            len(data), "big")
            if opcode == 0x9:  # ping -> pong
                self._send_frame(0xA, data)
                continue
            if opcode == 0xA:  # pong
                continue
            if opcode == 0x8:
                raise ConnectionError("close frame")
            if msg_opcode is None and opcode != 0:
                msg_opcode = opcode
            payload += data
            if fin:
                return msg_opcode or 0x1, payload

    def recv_text(self):
        _, payload = self.recv_frame()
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
        key = (mask * (len(data) // 4 + 1))[:len(data)] if data else b""
        masked = (int.from_bytes(data, "big")
                  ^ int.from_bytes(key, "big")).to_bytes(
                      len(data), "big") if data else b""
        with self.send_lock:
            self.sock.sendall(header + mask + masked)

    def send_binary(self, data):
        self._send_frame(0x2, data)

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
_mcp_lock = threading.Lock()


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
    # Desktop MCP session state is shared; concurrent RPC workers must
    # not interleave initialize/retry on it.
    with _mcp_lock:
        return _mcp_call_locked(method, params)


def _mcp_call_locked(method, params):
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


_dsh_jobs_lock = threading.Lock()
_dsh_jobs = {}


def _run_dsh_prompt(url, key, body_bytes, session_id, job_id):
    # Runs in a background daemon thread; never touches _active_ws so
    # heartbeats and concurrent RPCs stay responsive with zero interleaving.
    log(f"dsh prompt async started job_id={job_id} session_id={session_id}")
    req = urllib.request.Request(
        url, data=body_bytes,
        headers={"X-API-Key": key, "Content-Type": "application/json"},
        method="POST")
    status = "done"
    err = None
    try:
        with urllib.request.urlopen(req, timeout=300) as resp:
            resp.read()
        log(f"dsh prompt async done job_id={job_id} session_id={session_id}")
    except Exception as e:
        status = "error"
        err = str(e)
        log(f"dsh prompt async failed job_id={job_id} session_id={session_id}: {e}")
    finally:
        with _dsh_jobs_lock:
            _dsh_jobs[job_id] = {
                "session_id": session_id, "status": status, "error": err,
                "finished_at": time.time(),
            }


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
        if not sid:
            raise RuntimeError("session_id required for prompt")
        message = params.get("message")
        if not message:
            raise RuntimeError("message required for prompt")
        raw_sid = str(params.get("session_id") or "")
        job_id = uuid.uuid4().hex[:8]
        url = f"{base}/api/v1/sessions/{sid}/prompt-stream"
        body_bytes = json.dumps({"prompt": str(message)}).encode("utf-8")
        with _dsh_jobs_lock:
            # Keep only recent finished records so memory stays bounded.
            if len(_dsh_jobs) > 200:
                finished = sorted(
                    (k for k, v in _dsh_jobs.items() if v.get("status") != "running"),
                    key=lambda k: _dsh_jobs[k].get("finished_at", 0))
                for old_k in finished[:len(_dsh_jobs) - 100]:
                    _dsh_jobs.pop(old_k, None)
            _dsh_jobs[job_id] = {
                "session_id": raw_sid, "status": "running", "error": None,
                "started_at": time.time(),
            }
        t = threading.Thread(
            target=_run_dsh_prompt,
            args=(url, key, body_bytes, raw_sid, job_id),
            daemon=True)
        t.start()
        payload = {
            "ok": True,
            "status": "accepted",
            "async": True,
            "job_id": job_id,
            "session_id": raw_sid,
            "message": "Task dispatched to DSH asynchronously. Use dsh action=read/stats/todos to check progress.",
        }
        return {"content": [{"type": "text", "text": json.dumps(payload, ensure_ascii=False)}],
                "isError": False}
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


# --- remote desktop streamer (macOS) ---------------------------------------

_active_ws = None
_stream_lock = threading.Lock()
_stream = None
_STREAMER_NAME = "streamer-mac"


def _mac_arch():
    m = platform.machine().lower()
    return "arm64" if m in ("arm64", "aarch64") else "x86_64"


def _downloads_base(override=""):
    if override:
        return override.rstrip("/")
    server = CONFIG.get("server", "")
    base = server.replace("wss://", "https://").replace("ws://", "http://")
    return base[:-len("/agent")] if base.endswith("/agent") else base.rstrip("/")


def _send_progress(phase, file_name="", version=""):
    ws = _active_ws
    if ws is None:
        return
    try:
        ws.send_json({
            "type": "stream_progress",
            "phase": phase,
            "file": file_name,
            "version": version,
        })
    except Exception:
        pass


def _file_sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _ensure_streamer_mac(downloads_base=""):
    if IS_LINUX:
        raise RuntimeError("remote desktop streamer is not supported on linux")
    base = _downloads_base(downloads_base)
    exe = BASE_DIR / _STREAMER_NAME
    ver_file = BASE_DIR / "streamer-mac-version.txt"
    arch = _mac_arch()
    asset_key = f"streamer_mac_{arch}"
    sha_key = f"streamer_mac_{arch}_sha256"
    manifest = None
    try:
        with urllib.request.urlopen(base + "/downloads/manifest.json", timeout=20) as r:
            manifest = json.loads(r.read())
    except Exception as e:
        log(f"streamer manifest check failed: {e}")
    if manifest:
        asset_name = manifest.get(asset_key) or ""
        remote_sha = (manifest.get(sha_key) or "").lower()
        remote_ver = manifest.get("streamer_mac_version") or ""
        need_dl = False
        if asset_name:
            if not exe.is_file():
                need_dl = True
            elif remote_sha and _file_sha256(exe).lower() != remote_sha:
                need_dl = True
        if need_dl:
            _send_progress("downloading", asset_name, remote_ver)
            tmp = BASE_DIR / f"{_STREAMER_NAME}.download"
            urllib.request.urlretrieve(f"{base}/downloads/{asset_name}", str(tmp))
            _send_progress("verifying", asset_name, remote_ver)
            actual = _file_sha256(tmp).lower()
            if remote_sha and actual != remote_sha:
                tmp.unlink(missing_ok=True)
                raise RuntimeError("streamer-mac sha256 mismatch")
            tmp.replace(exe)
            os.chmod(exe, 0o755)
            subprocess.run(["xattr", "-dr", "com.apple.quarantine", str(exe)],
                           capture_output=True)
            if remote_ver:
                ver_file.write_text(remote_ver)
            log(f"streamer-mac updated ({remote_ver or arch})")
    if not exe.is_file():
        raise RuntimeError(
            "未找到 macOS 推流组件 streamer-mac（请先在网关部署 streamer-mac-"
            f"{arch}）"
        )
    return exe


def _probe_tcp(host, port, timeout_sec=3.0):
    try:
        with socket.create_connection((host, int(port)), timeout=timeout_sec):
            return True
    except Exception:
        return False


class _RelayTunnel:
    """Bridges local TCP RTSP/TCP connections over WSS /remote-tunnel."""

    def __init__(self, tunnel_url, session_id, publish_key, path):
        self.tunnel_url = tunnel_url
        self.session_id = session_id
        self.publish_key = publish_key
        self.path = path
        self.server = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.server.bind(("127.0.0.1", 0))
        self.server.listen(1)
        self.port = self.server.getsockname()[1]
        self.closed = False
        self.ws = None
        self.conn = None
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        try:
            self.server.settimeout(20)
            conn, _ = self.server.accept()
            self.conn = conn
            ws = WSClient(self.tunnel_url)
            ws.connect()
            ws.send_json({
                "type": "tunnel_hello",
                "session_id": self.session_id,
                "publish_key": self.publish_key,
                "path": self.path,
            })
            self.ws = ws

            def tcp_to_ws():
                try:
                    while not self.closed:
                        data = conn.recv(16384)
                        if not data:
                            break
                        ws.send_binary(data)
                except Exception:
                    pass
                finally:
                    self.close()

            threading.Thread(target=tcp_to_ws, daemon=True).start()
            while not self.closed:
                opcode, payload = ws.recv_frame()
                if opcode == 0x2 and payload:
                    conn.sendall(payload)
        except Exception as e:
            if not self.closed:
                log(f"relay tunnel error: {e}")
        finally:
            self.close()

    def close(self):
        if self.closed:
            return
        self.closed = True
        for obj in (self.conn, self.ws, self.server):
            if obj is not None:
                try:
                    obj.close()
                except Exception:
                    pass


def _write_stream_cmd(state, obj):
    proc = state.get("proc")
    if proc is None or proc.poll() is not None:
        return False
    line = (json.dumps(obj, separators=(",", ":")) + "\n").encode("utf-8")
    with state["write_lock"]:
        proc.stdin.write(line)
        proc.stdin.flush()
    return True


def _remote_mode(params, key="mode"):
    mode = str((params or {}).get(key) or "").strip().lower()
    return mode if mode in ("control", "watch") else "control"


def _apply_stream_mode(state, params):
    """Apply gateway-issued mode/capability to the streamer.

    Capability is the ceiling: a watch-capability session stays in
    watch even if a later request asks for control.
    """
    capability = _remote_mode(params, "capability")
    mode = "watch" if capability == "watch" else _remote_mode(params)
    state["capability"] = capability
    state["mode"] = mode
    return _write_stream_cmd(state, {
        "cmd": "set", "mode": mode, "capability": capability})


def stop_stream():
    global _stream
    with _stream_lock:
        state = _stream
        _stream = None
    if not state:
        return {"ok": True}
    proc = state.get("proc")
    try:
        if proc and proc.poll() is None:
            _write_stream_cmd(state, {"cmd": "stop"})
            proc.wait(timeout=3)
    except Exception:
        try:
            if proc and proc.poll() is None:
                proc.kill()
        except Exception:
            pass
    tunnel = state.get("tunnel")
    if tunnel:
        tunnel.close()
    return {"ok": True}


def start_stream(params):
    global _stream
    if IS_LINUX:
        raise RuntimeError("remote desktop is not supported on linux")
    stop_stream()
    rtsp_url = str(params.get("rtsp_url") or "")
    if not rtsp_url.startswith("rtsp://"):
        raise RuntimeError("bad rtsp_url")
    exe = _ensure_streamer_mac(str(params.get("downloads_base") or ""))
    u = urlparse(rtsp_url)
    probe_ms = int(params.get("probe_timeout_ms") or 3000)
    direct_ok = _probe_tcp(u.hostname or "", u.port or 8554, max(0.5, probe_ms / 1000.0))
    tunnel = None
    if direct_ok:
        channel = "direct"
        use_rtsp = rtsp_url
        start_fps = int(params.get("fps") or 30)
        start_kbps = int(params.get("bitrate_kbps") or 2500)
    else:
        tunnel_url = str(params.get("tunnel_url") or "")
        if not tunnel_url:
            raise RuntimeError("RTSP unreachable and no relay tunnel_url provided")
        channel = "relay443"
        tunnel = _RelayTunnel(
            tunnel_url,
            str(params.get("session_id") or ""),
            str(params.get("publish_key") or ""),
            str(params.get("path") or ""),
        )
        auth = f"{u.username}:{u.password}@" if u.username else ""
        use_rtsp = f"rtsp://{auth}127.0.0.1:{tunnel.port}{u.path}"
        start_fps = int(params.get("relay_fps") or 15)
        start_kbps = int(params.get("relay_bitrate_kbps") or 600)

    _send_progress("starting", _STREAMER_NAME, "")
    width = int(params.get("width") or 1280)
    height = int(params.get("height") or 800)
    cmd = [
        str(exe),
        "--rtsp-url", use_rtsp,
        "--width", str(width),
        "--height", str(height),
        "--max-width", "1920",
        "--fps", str(start_fps),
        "--bitrate-kbps", str(start_kbps),
        "--max-bitrate-kbps", "12000",
        "--max-fps", "60",
    ]
    mode = _remote_mode(params)
    capability = _remote_mode(params, "capability")
    if capability == "watch":
        mode = "watch"
    cmd += ["--remote-mode", mode, "--remote-capability", capability]
    if channel == "relay443":
        cmd.append("--tcp")

    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        bufsize=0,
    )
    state = {
        "proc": proc,
        "tunnel": tunnel,
        "write_lock": threading.Lock(),
        "started": False,
        "error": "",
        "error_code": "",
        "encoder": "",
        "transport": "",
        "channel": channel,
        "real_w": width,
        "real_h": height,
        "stream_w": width,
        "stream_h": height,
        "fps": start_fps,
        "bitrate_kbps": start_kbps,
        "mode": mode,
        "capability": capability,
        "webrtc_answer": "",
        "webrtc_error": "",
        "webrtc_ev": threading.Event(),
    }

    def _reader(pipe, is_err=False):
        for raw in iter(pipe.readline, b""):
            line = raw.decode("utf-8", "replace").strip()
            if not line:
                continue
            log(f"streamer: {line}")
            if is_err:
                continue
            try:
                j = json.loads(line)
            except Exception:
                continue
            ev = j.get("event")
            if ev == "started":
                state["encoder"] = str(j.get("encoder") or "")
                state["transport"] = str(j.get("transport") or "")
                if int(j.get("width") or 0) > 0:
                    state["stream_w"] = int(j["width"])
                if int(j.get("height") or 0) > 0:
                    state["stream_h"] = int(j["height"])
                if int(j.get("real_w") or 0) > 0:
                    state["real_w"] = int(j["real_w"])
                if int(j.get("real_h") or 0) > 0:
                    state["real_h"] = int(j["real_h"])
                if int(j.get("fps") or 0) > 0:
                    state["fps"] = int(j["fps"])
                if int(j.get("bitrate_kbps") or 0) > 0:
                    state["bitrate_kbps"] = int(j["bitrate_kbps"])
                state["started"] = True
            elif ev == "error":
                state["error"] = str(j.get("message") or "streamer error")
                state["error_code"] = str(j.get("code") or "")
            elif ev in ("qos", "status"):
                if int(j.get("fps") or 0) > 0:
                    state["fps"] = int(j["fps"])
                if int(j.get("bitrate_kbps") or 0) > 0:
                    state["bitrate_kbps"] = int(j["bitrate_kbps"])
                if int(j.get("enc_w") or 0) > 0:
                    state["stream_w"] = int(j["enc_w"])
                if int(j.get("enc_h") or 0) > 0:
                    state["stream_h"] = int(j["enc_h"])
            elif ev == "webrtc_answer":
                state["webrtc_answer"] = str(j.get("sdp") or "")
                state["webrtc_ev"].set()
            elif ev == "webrtc_error":
                state["webrtc_error"] = str(j.get("error") or "webrtc failed")
                state["webrtc_ev"].set()

    threading.Thread(target=_reader, args=(proc.stdout, False), daemon=True).start()
    threading.Thread(target=_reader, args=(proc.stderr, True), daemon=True).start()

    deadline = time.time() + 15.0
    while time.time() < deadline:
        if state["started"]:
            with _stream_lock:
                _stream = state
            return {
                "ok": True,
                "encoder": f"native:{state['encoder']}",
                "channel": channel,
                "transport": state["transport"],
                "fps": state["fps"],
                "bitrate_kbps": state["bitrate_kbps"],
                "tier": 0,
                "gpu_path": True,
                "real_w": state["real_w"],
                "real_h": state["real_h"],
                "stream_w": state["stream_w"],
                "stream_h": state["stream_h"],
                "mode": state["mode"],
                "capability": state["capability"],
                "mode_applied": True,
            }
        if proc.poll() is not None or state["error"]:
            break
        time.sleep(0.15)

    err = state["error"] or "streamer-mac exited before started"
    if state["error_code"]:
        err = f"[{state['error_code']}] {err}"
    try:
        if proc.poll() is None:
            proc.kill()
    except Exception:
        pass
    if tunnel:
        tunnel.close()
    raise RuntimeError(err)


def stream_status():
    with _stream_lock:
        state = _stream
    if not state:
        return {"running": False}
    proc = state.get("proc")
    running = proc is not None and proc.poll() is None
    return {
        "running": running,
        "channel": state["channel"],
        "encoder": f"native:{state['encoder']}",
        "fps": state["fps"],
        "bitrate_kbps": state["bitrate_kbps"],
        "stream_w": state["stream_w"],
        "stream_h": state["stream_h"],
        "real_w": state["real_w"],
        "real_h": state["real_h"],
        "mode": state.get("mode", "control"),
        "capability": state.get("capability", "control"),
    }


def stream_feedback(params):
    with _stream_lock:
        state = _stream
    if not state:
        return {"ok": False, "error": "streamer not running"}
    ms = int(params.get("lag_ms") or params.get("ms") or 0)
    ok = _write_stream_cmd(state, {"cmd": "lag", "ms": ms})
    return {"ok": ok, "fps": state["fps"], "bitrate_kbps": state["bitrate_kbps"]}


def stream_set(params):
    with _stream_lock:
        state = _stream
    if not state:
        return {"ok": False, "error": "streamer not running"}
    cmd = {"cmd": "set"}
    for k in ("bitrate_kbps", "fps", "auto_qos", "max_width"):
        if k in params and params[k] is not None:
            cmd[k] = params[k]
    mode_applied = False
    if params.get("mode") is not None or \
            params.get("capability") is not None:
        capability = _remote_mode(params, "capability")
        mode = "watch" if capability == "watch" else _remote_mode(params)
        state["capability"] = capability
        state["mode"] = mode
        cmd["mode"] = mode
        cmd["capability"] = capability
        mode_applied = True
    ok = _write_stream_cmd(state, cmd)
    return {"ok": ok, "mode_applied": bool(ok and mode_applied),
            "mode": state.get("mode", "control"),
            "capability": state.get("capability", "control")}


def stream_input(params):
    with _stream_lock:
        state = _stream
    if not state:
        return {"ok": False, "error": "native streamer not running"}
    events = params.get("events") or []
    if state.get("mode") == "watch":
        # Defense in depth (gateway already refuses): only safety
        # releases pass in watch, everything else is dropped here.
        releases = [ev for ev in events if isinstance(ev, dict)
                    and ev.get("type") in ("key_up", "up")]
        if len(releases) != len(events):
            if releases:
                _write_stream_cmd(
                    state, {"cmd": "input", "events": releases})
            return {"ok": False, "error": "watch mode: input denied"}
        events = releases
    ok = _write_stream_cmd(state, {"cmd": "input", "events": events})
    return {"ok": ok}


def webrtc_offer(params):
    with _stream_lock:
        state = _stream
    if not state:
        return {"ok": False, "error": "native streamer not running"}
    sdp = str(params.get("sdp") or "")
    if not sdp:
        return {"ok": False, "error": "missing sdp"}
    if params.get("mode") is not None or \
            params.get("capability") is not None:
        _apply_stream_mode(state, params)
    state["webrtc_answer"] = ""
    state["webrtc_error"] = ""
    state["webrtc_ev"].clear()
    if not _write_stream_cmd(state, {"cmd": "webrtc_offer", "sdp": sdp}):
        return {"ok": False, "error": "streamer exited"}
    if not state["webrtc_ev"].wait(timeout=10.0):
        return {"ok": False, "error": "webrtc answer timed out"}
    if state["webrtc_error"]:
        return {"ok": False, "error": state["webrtc_error"]}
    return {"ok": True, "sdp": state["webrtc_answer"]}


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
    # macOS native streamer pre-download/update (best effort)
    if not IS_LINUX:
        try:
            _ensure_streamer_mac(base)
        except Exception as e:
            log(f"streamer-mac predownload failed: {e}")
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



# --- web terminal (PTY) -----------------------------------------------------
# Gateway opens a PTY shell here; output streams back as term_data
# frames on the same WebSocket (send_lock keeps frames intact and the
# reader thread never blocks the RPC main loop).

_term_sessions = {}
_term_lock = threading.Lock()
TERM_MAX_SESSIONS = 4
TERM_CHUNK = 32 * 1024


def _term_send(obj):
    ws = _active_ws
    if ws is not None:
        try:
            ws.send_json(obj)
        except Exception:
            pass


def term_open(params):
    import fcntl
    import pty
    import struct as _struct
    import termios
    session_id = str(params.get("session_id") or "")
    if not session_id:
        raise RuntimeError("session_id required")
    cols = max(20, min(int(params.get("cols") or 80), 400))
    rows = max(5, min(int(params.get("rows") or 24), 200))
    with _term_lock:
        if len(_term_sessions) >= TERM_MAX_SESSIONS:
            raise RuntimeError("too many terminal sessions on this device")
        if session_id in _term_sessions:
            raise RuntimeError("terminal session already exists")
    shell = os.environ.get("SHELL") or ("/bin/zsh" if not IS_LINUX
                                        else "/bin/bash")
    if not os.path.exists(shell):
        shell = "/bin/sh"
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ,
                _struct.pack("HHHH", rows, cols, 0, 0))
    env = dict(os.environ)
    env["TERM"] = "xterm-256color"
    env.setdefault("LANG", "en_US.UTF-8")
    proc = subprocess.Popen(
        [shell, "-l"], stdin=slave, stdout=slave, stderr=slave,
        start_new_session=True, env=env, cwd=str(Path.home()))
    os.close(slave)
    sess = {"proc": proc, "master": master, "rtc": None,
            "rtc_open": False, "rtc_lock": threading.Lock()}
    with _term_lock:
        _term_sessions[session_id] = sess
    log(f"terminal opened {session_id} shell={shell}")

    def reader():
        try:
            while True:
                try:
                    data = os.read(master, TERM_CHUNK)
                except OSError:
                    break
                if not data:
                    break
                if not _term_rtc_send(sess, data):
                    _term_send({"type": "term_data",
                                "session_id": session_id,
                                "data": base64.b64encode(data).decode()})
        finally:
            code = None
            try:
                code = proc.wait(timeout=2)
            except Exception:
                pass
            with _term_lock:
                _term_sessions.pop(session_id, None)
            try:
                os.close(master)
            except Exception:
                pass
            _term_rtc_stop(sess)
            _term_send({"type": "term_exit", "session_id": session_id,
                        "code": code})
            log(f"terminal closed {session_id} code={code}")

    threading.Thread(target=reader, daemon=True).start()
    return {"ok": True, "shell": shell}


def term_input(msg):
    sess = _term_sessions.get(str(msg.get("session_id") or ""))
    if not sess:
        return
    try:
        data = base64.b64decode(msg.get("data") or "")
    except Exception:
        return
    if len(data) > 64 * 1024:
        return
    try:
        os.write(sess["master"], data)
    except OSError:
        pass


def term_resize(msg):
    import fcntl
    import struct as _struct
    import termios
    sess = _term_sessions.get(str(msg.get("session_id") or ""))
    if not sess:
        return
    cols = max(20, min(int(msg.get("cols") or 80), 400))
    rows = max(5, min(int(msg.get("rows") or 24), 200))
    try:
        fcntl.ioctl(sess["master"], termios.TIOCSWINSZ,
                    _struct.pack("HHHH", rows, cols, 0, 0))
    except OSError:
        pass


def term_close(msg):
    sess = _term_sessions.get(str(msg.get("session_id") or ""))
    if not sess:
        return
    _term_rtc_stop(sess)
    # Do not close master here: the reader thread owns it and closes
    # it in its finally; a double close can hit a reused fd (helper
    # pipes) and break unrelated I/O. SIGHUP ends the shell, the
    # reader then sees EOF and cleans up.
    try:
        os.killpg(os.getpgid(sess["proc"].pid), 1)  # SIGHUP: interactive shells ignore SIGTERM
    except Exception:
        try:
            sess["proc"].terminate()
        except Exception:
            pass


def term_close_all():
    with _term_lock:
        sessions = list(_term_sessions.values())
    for sess in sessions:
        _term_rtc_stop(sess)
        try:
            os.killpg(os.getpgid(sess["proc"].pid), 1)  # SIGHUP: interactive shells ignore SIGTERM
        except Exception:
            try:
                sess["proc"].terminate()
            except Exception:
                pass


# --- web terminal P2P (termrtc helper) -------------------------------------
# Browser <-> this agent direct WebRTC DataChannel for terminal bytes,
# so keystroke echo skips the gateway round trips. The helper binary
# (termrtc, str0m like streamer P2P) is pre-downloaded from the gateway
# like streamer-mac; any failure leaves the relay path untouched.

def _termrtc_asset():
    m = platform.machine().lower()
    arch = "arm64" if m in ("arm64", "aarch64") else "amd64"
    if IS_LINUX:
        return f"termrtc_linux_{arch}", "termrtc"
    return f"termrtc_macos_{'arm64' if arch == 'arm64' else 'x86_64'}", "termrtc"


_termrtc_dl_lock = threading.Lock()
_termrtc_dl_at = 0.0


def _termrtc_download(base, asset_key, exe):
    """Blocking download; only ever run on a background thread so a
    slow/stalled transfer can never wedge RPC/heartbeat handling."""
    manifest = None
    try:
        with urllib.request.urlopen(base + "/downloads/manifest.json",
                                    timeout=15) as r:
            manifest = json.loads(r.read())
    except Exception as e:
        log(f"termrtc manifest check failed: {e}")
        return
    asset_name = manifest.get(asset_key) or ""
    remote_sha = (manifest.get(asset_key + "_sha256") or "").lower()
    if not asset_name:
        return
    if exe.is_file() and remote_sha and \
            _file_sha256(exe).lower() == remote_sha:
        return
    tmp = BASE_DIR / f"{exe.name}.download"
    with urllib.request.urlopen(f"{base}/downloads/{asset_name}",
                                timeout=60) as r, open(tmp, "wb") as f:
        while True:
            chunk = r.read(256 * 1024)
            if not chunk:
                break
            f.write(chunk)
    if remote_sha and _file_sha256(tmp).lower() != remote_sha:
        tmp.unlink(missing_ok=True)
        raise RuntimeError("termrtc sha256 mismatch")
    tmp.replace(exe)
    os.chmod(exe, 0o755)
    if not IS_LINUX:
        subprocess.run(["xattr", "-dr", "com.apple.quarantine", str(exe)],
                       capture_output=True)
    log(f"termrtc updated ({manifest.get('termrtc_version')})")


def _ensure_termrtc(downloads_base=""):
    """Never blocks: existing helper is used as-is (update check runs
    in background); a missing helper downloads in background and the
    caller stays on relay until a later offer finds it ready."""
    global _termrtc_dl_at
    base = _downloads_base(downloads_base)
    asset_key, exe_name = _termrtc_asset()
    exe = BASE_DIR / exe_name
    now = time.time()
    with _termrtc_dl_lock:
        if now - _termrtc_dl_at > 300:
            _termrtc_dl_at = now

            def bg():
                try:
                    _termrtc_download(base, asset_key, exe)
                except Exception as e:
                    log(f"termrtc download failed: {e}")
            threading.Thread(target=bg, daemon=True).start()
    if not exe.is_file():
        raise RuntimeError("termrtc helper downloading, retry shortly")
    return exe


def _term_rtc_send(sess, data):
    """PTY output via DataChannel if open; False -> caller uses relay."""
    with sess["rtc_lock"]:
        proc = sess.get("rtc")
        if not proc or not sess.get("rtc_open"):
            return False
        try:
            line = json.dumps({
                "cmd": "data",
                "data": base64.b64encode(data).decode()}) + "\n"
            proc.stdin.write(line.encode())
            proc.stdin.flush()
            return True
        except Exception:
            sess["rtc_open"] = False
            return False


def _term_rtc_stop(sess):
    with sess["rtc_lock"]:
        proc = sess.pop("rtc", None)
        sess["rtc_open"] = False
    if proc:
        try:
            proc.stdin.write(b'{"cmd":"close"}\n')
            proc.stdin.flush()
        except Exception:
            pass
        try:
            proc.terminate()
        except Exception:
            pass


def term_webrtc_offer(params):
    session_id = str(params.get("session_id") or "")
    sdp = str(params.get("sdp") or "")
    sess = _term_sessions.get(session_id)
    if not sess:
        return {"ok": False, "error": "terminal session not found"}
    if not sdp or len(sdp) > 65536:
        return {"ok": False, "error": "bad sdp"}
    try:
        exe = _ensure_termrtc(str(params.get("downloads_base") or ""))
    except Exception as e:
        return {"ok": False, "error": str(e)}
    _term_rtc_stop(sess)
    proc = subprocess.Popen(
        [str(exe)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL)
    answer = {}
    answered = threading.Event()

    def rtc_reader():
        try:
            for raw in iter(proc.stdout.readline, b""):
                try:
                    ev = json.loads(raw.decode(errors="ignore"))
                except Exception:
                    continue
                kind = ev.get("event")
                if kind == "answer":
                    answer["sdp"] = ev.get("sdp") or ""
                    answered.set()
                elif kind == "error":
                    answer["error"] = ev.get("error") or "termrtc error"
                    answered.set()
                elif kind == "open":
                    with sess["rtc_lock"]:
                        if sess.get("rtc") is proc:
                            sess["rtc_open"] = True
                    log(f"terminal p2p open {session_id}")
                elif kind == "data":
                    try:
                        data = base64.b64decode(ev.get("data") or "")
                    except Exception:
                        continue
                    if 0 < len(data) <= 64 * 1024:
                        try:
                            os.write(sess["master"], data)
                        except OSError:
                            pass
                elif kind == "diag":
                    log(f"terminal p2p diag {ev.get('message') or ''}")
                elif kind in ("state", "closed"):
                    if ev.get("state") == "disconnected" or kind == "closed":
                        with sess["rtc_lock"]:
                            if sess.get("rtc") is proc:
                                sess["rtc_open"] = False
                        log(f"terminal p2p closed {session_id}")
        except Exception:
            pass
        finally:
            answered.set()
            with sess["rtc_lock"]:
                if sess.get("rtc") is proc:
                    sess["rtc_open"] = False

    with sess["rtc_lock"]:
        sess["rtc"] = proc
        sess["rtc_open"] = False
    threading.Thread(target=rtc_reader, daemon=True).start()
    try:
        proc.stdin.write((json.dumps({"cmd": "offer", "sdp": sdp})
                          + "\n").encode())
        proc.stdin.flush()
    except Exception as e:
        _term_rtc_stop(sess)
        return {"ok": False, "error": f"termrtc write failed: {e}"}
    if not answered.wait(timeout=12) or not answer.get("sdp"):
        _term_rtc_stop(sess)
        return {"ok": False,
                "error": answer.get("error") or "termrtc answer timed out"}
    return {"ok": True, "sdp": answer["sdp"]}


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
    if method == "start_stream":
        return start_stream(params)
    if method == "stop_stream":
        return stop_stream()
    if method == "stream_status":
        return stream_status()
    if method == "stream_feedback":
        return stream_feedback(params)
    if method == "stream_set":
        return stream_set(params)
    if method in ("stream_input", "remote_input"):
        return stream_input(params)
    if method == "webrtc_offer":
        return webrtc_offer(params)
    if method == "term_open":
        return term_open(params)
    if method == "term_webrtc_offer":
        return term_webrtc_offer(params)
    raise RuntimeError(f"unknown method {method}")


import queue as _queue

# RPC concurrency: a single serial worker let one long exec (up to
# 300s) queue every later RPC behind it, so gateway_status timed out
# while the heartbeat still showed the device online. Now status
# methods run on a dedicated fast lane, everything else on a bounded
# worker pool with a bounded queue: overload is an immediate explicit
# error, never unbounded pile-up. Requests carry the gateway timeout
# as deadline_ms; one that sat in queue past its deadline is answered
# as expired instead of executing stale work nobody waits for.
RPC_WORKERS = 8
RPC_QUEUE_MAX = 32
RPC_FAST_METHODS = frozenset({"ping", "stream_status"})
_rpc_queue = _queue.Queue(maxsize=RPC_QUEUE_MAX)
_rpc_fast_queue = _queue.Queue(maxsize=64)
# Methods that mutate shared client state stay serialized with each
# other even on the pool (config file, self-update). Desktop MCP has
# its own lock in mcp_call; stream/terminal state lock internally.
_rpc_state_lock = threading.Lock()
RPC_SERIAL_METHODS = frozenset({"set_config", "update"})


def _rpc_reply(ws, msg, ok, payload):
    body = {"type": "res", "id": msg.get("id"), "ok": ok}
    body["result" if ok else "error"] = payload
    try:
        ws.send_json(body)
    except Exception:
        pass


def _rpc_run(ws, msg, queued_at):
    deadline_ms = msg.get("deadline_ms")
    if deadline_ms:
        waited = time.monotonic() - queued_at
        if waited * 1000 >= float(deadline_ms):
            _rpc_reply(ws, msg, False,
                       f"rpc {msg.get('method')} expired in queue after "
                       f"{waited:.1f}s (deadline {int(deadline_ms)}ms), "
                       "not executed")
            return
    try:
        if msg.get("method") in RPC_SERIAL_METHODS:
            with _rpc_state_lock:
                result = handle(msg.get("method"), msg.get("params"))
        else:
            result = handle(msg.get("method"), msg.get("params"))
        _rpc_reply(ws, msg, True, result)
    except Exception as e:
        _rpc_reply(ws, msg, False, str(e))


def _rpc_worker(q):
    while True:
        ws, msg, queued_at = q.get()
        try:
            _rpc_run(ws, msg, queued_at)
        finally:
            q.task_done()


def rpc_submit(ws, msg):
    """Queue one gateway RPC; False means rejected (queue full)."""
    q = (_rpc_fast_queue if msg.get("method") in RPC_FAST_METHODS
         else _rpc_queue)
    try:
        q.put_nowait((ws, msg, time.monotonic()))
        return True
    except _queue.Full:
        _rpc_reply(ws, msg, False,
                   f"rpc queue full ({q.maxsize} waiting), "
                   f"{msg.get('method')} rejected; retry later")
        return False


def _rpc_start():
    threading.Thread(target=_rpc_worker, args=(_rpc_fast_queue,),
                     daemon=True, name="rpc-fast").start()
    for i in range(RPC_WORKERS):
        threading.Thread(target=_rpc_worker, args=(_rpc_queue,),
                         daemon=True, name=f"rpc-{i}").start()


def main():
    global _active_ws
    load_config()
    _rpc_start()
    backoff = 2
    while True:
        ws = WSClient(CONFIG["server"])
        try:
            ws.connect()
            _active_ws = ws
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
                elif t == "term_input":
                    term_input(msg)
                elif t == "term_resize":
                    term_resize(msg)
                elif t == "term_close":
                    term_close(msg)
                elif t == "req":
                    # RPCs run off this receive loop (fast lane +
                    # bounded pool): a long ssh_exec must not queue
                    # terminal input or gateway_status behind it.
                    rpc_submit(ws, msg)
        except Exception as e:
            log(f"connection lost: {e}; retry in {backoff}s")
            _active_ws = None
            term_close_all()
            stop_stream()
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
