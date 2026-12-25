"""HTTP handler: MCP endpoint, admin API, OAuth pages, remote desktop.

Split from gateway.py (step 5 modularization); make_handler binds
cfg/audit/guard/admin/registry as Handler class attributes.
"""
import base64
import hashlib
import json
import re
import socket
import threading
import time
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

from gateway_common import VERSION, log
from gateway_hosts import WSConnection, WS_GUID
from gateway_remote import RemoteSessions
from gateway_terminal import TerminalSessions
from gateway_tools import MAX_BODY

from gateway_http_admin import AdminRoutes
from gateway_http_mcp import McpRoutes
from gateway_http_oauth import OAuthRoutes, _ensure_oauth_token, _oauth_page  # noqa: F401


def make_handler(cfg, audit, guard, admin, registry=None):
    remote = RemoteSessions(cfg)
    terminals = TerminalSessions()
    active_tunnels = {}
    tunnels_lock = threading.Lock()

    class Handler(OAuthRoutes, AdminRoutes, McpRoutes, BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        server_version = f"omni-agent-remote/{VERSION}"

        def log_message(self, fmt, *args):
            log(f"{self.client_address[0]} {fmt % args}")

        def _send_json(self, code, obj, extra_headers=None):
            body = json.dumps(obj, ensure_ascii=False).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            headers = dict(extra_headers or {})
            # Sliding admin session: refresh cookie when renewed,
            # unless the handler set its own Set-Cookie (login/logout).
            sid = getattr(self, "_admin_cookie_refresh", "")
            if sid and "Set-Cookie" not in headers:
                headers["Set-Cookie"] = (
                    f"lgw_admin={sid}; Path=/admin; HttpOnly; "
                    f"Secure; SameSite=Strict; Max-Age=43200")
            for k, v in headers.items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(body)

        def _rpc_error(self, code, rpc_code, message, req_id=None):
            self._send_json(code, {
                "jsonrpc": "2.0", "id": req_id,
                "error": {"code": rpc_code, "message": message},
            })

        def _client_ip(self):
            # Behind OpenResty on loopback: trust X-Real-IP only from local proxy
            if self.client_address[0] in ("127.0.0.1", "::1"):
                real = self.headers.get("X-Real-IP")
                if real:
                    return real.strip()
            return self.client_address[0]

        def _base_url(self):
            host = self._safe_host()
            if host:
                proto = ""
                if self.client_address[0] in ("127.0.0.1", "::1"):
                    proto = self.headers.get("X-Forwarded-Proto", "")
                if proto not in ("http", "https"):
                    proto = "http" if host.startswith(
                        ("127.0.0.1", "localhost")) else "https"
                return f"{proto}://{host}"
            if self.cfg.public_url:
                return self.cfg.public_url.rstrip("/").removesuffix("/mcp")
            return ""

        def _www_authenticate(self):
            base = self._base_url()
            if base:
                return (f'Bearer resource_metadata="{base}'
                        f'/.well-known/oauth-protected-resource/mcp", '
                        f'scope="mcp"')
            return 'Bearer realm="omni-agent-remote"'

        def _send_html(self, code, body):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'none'; style-src 'unsafe-inline'; "
                "frame-ancestors 'none'; base-uri 'none'")
            self.end_headers()
            self.wfile.write(data)

        def _redirect(self, url):
            if "\r" in url or "\n" in url:
                self._send_json(400, {"error": "invalid redirect"})
                return
            self.send_response(302)
            self.send_header("Location", url)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def do_GET(self):
            path = self.path.split("?")[0].rstrip("/")
            if path in ("/healthz", "/health"):
                self._send_json(200, {"ok": True})
            elif path in ("/.well-known/oauth-authorization-server",
                          "/.well-known/openid-configuration"):
                self._oauth_metadata()
            elif path in ("/.well-known/oauth-protected-resource",
                          "/.well-known/oauth-protected-resource/mcp"):
                self._oauth_protected_resource()
            elif path == "/oauth/authorize":
                self._oauth_authorize_get()
            elif path == "/mcp":
                # No server-initiated SSE stream; but answer unauthenticated
                # probes with 401 + resource_metadata so OAuth clients can
                # discover the authorization server.
                try:
                    token = self.guard.check(self._client_ip(),
                                        self.headers.get("Authorization"))
                except PermissionError:
                    token = None
                if token is None:
                    self._send_json(
                        401, {"error": "missing or invalid bearer token"},
                        {"WWW-Authenticate": self._www_authenticate()})
                else:
                    self._send_json(
                        405, {"error": "stateless server; POST JSON-RPC"},
                        {"Allow": "POST"})
            elif path == "/agent":
                self._agent_ws()
            elif path == "/remote-tunnel":
                self._remote_tunnel_ws()
            elif path == "/client.ps1":
                self._serve_file(self.cfg.client_ps1)
            elif path == "/client.py":
                self._serve_file(str(Path(__file__).parent / "agent.py"))
            elif path == "/install.sh":
                self._serve_install_sh()
            elif path == "/uninstall.sh":
                self._serve_uninstall_sh()
            elif path == "/update.sh":
                self._serve_install_sh()
            elif path == "/install.ps1":
                self._serve_install()
            elif path == "/uninstall.ps1":
                self._serve_uninstall()
            elif path == "/downloads/manifest.json":
                vendor = Path(__file__).parent / "vendor"
                wheels = sorted(vendor.glob("windows_mcp-*.whl"))
                wheel = wheels[-1] if wheels else None
                wmcp_version = ""
                wheel_sha = ""
                if wheel:
                    wmcp_version = wheel.name.split("-")[1].replace("_", ".")
                    wheel_sha = hashlib.sha256(
                        wheel.read_bytes()).hexdigest()
                client = Path(self.cfg.client_ps1)
                client_version = ""
                client_sha = ""
                if client.exists():
                    text = client.read_text(errors="ignore")
                    client_sha = hashlib.sha256(
                        client.read_bytes()).hexdigest()
                    for line in text.splitlines():
                        if "ClientVersion" in line and "'" in line:
                            client_version = line.split("'")[1]
                            break
                exe = vendor / "windows-mcp.exe"
                exe_sha = ""
                if exe.is_file():
                    stamp = exe.stat().st_mtime
                    if getattr(self, "_exe_sha_stamp", None) != stamp:
                        h = hashlib.sha256()
                        with open(exe, "rb") as f:
                            for chunk in iter(lambda: f.read(1 << 20), b""):
                                h.update(chunk)
                        type(self)._exe_sha = h.hexdigest()
                        type(self)._exe_sha_stamp = stamp
                    exe_sha = type(self)._exe_sha
                exe_ver_file = vendor / "windows-mcp-version.txt"
                exe_version = (exe_ver_file.read_text().strip()
                               if exe_ver_file.is_file() else "")
                mac_client = Path(__file__).parent / "agent.py"
                mac_ver = ""
                if mac_client.is_file():
                    for line in mac_client.read_text(errors="ignore").splitlines():
                        if line.startswith("CLIENT_VERSION"):
                            mac_ver = line.split('"')[1]
                            break
                def _sha(p):
                    if not p.is_file():
                        return ""
                    h = hashlib.sha256()
                    with open(p, "rb") as f:
                        for chunk in iter(lambda: f.read(1 << 20), b""):
                            h.update(chunk)
                    return h.hexdigest()
                mac_ver_file = vendor / "macos-mcp-version.txt"
                self._send_json(200, {
                    "mac_client_version": mac_ver,
                    "mac_client_sha256": _sha(mac_client),
                    "macos_mcp_version": (mac_ver_file.read_text().strip()
                                          if mac_ver_file.is_file() else ""),
                    "macos_mcp_binary": bool(
                        (vendor / "macos-mcp-arm64").is_file()),
                    "macos_mcp_arm64_sha256": _sha(
                        vendor / "macos-mcp-arm64"),
                    "macos_mcp_x86_64_sha256": _sha(
                        vendor / "macos-mcp-x86_64"),
                    "windows_mcp_exe": "windows-mcp.exe" if exe.is_file() else "",
                    "windows_mcp_exe_sha256": exe_sha,
                    "windows_mcp_exe_version": exe_version,
                    "client_version": client_version,
                    "client_sha256": client_sha,
                    "windows_mcp_version": wmcp_version,
                    "wheel": wheel.name if wheel else "",
                    "wheel_sha256": wheel_sha,
                    "gateway_version": VERSION,
                    "ffmpeg_exe": ("ffmpeg.exe" if
                                   (vendor / "ffmpeg.exe").is_file()
                                   else ""),
                    "ffmpeg_sha256": _sha(vendor / "ffmpeg.exe"),
                    "ffmpeg_version": (
                        (vendor / "ffmpeg-version.txt").read_text().strip()
                        if (vendor / "ffmpeg-version.txt").is_file()
                        else ""),
                    # Native streamer (preferred over ffmpeg when
                    # present): hot bitrate/fps, no gear-change
                    # reconnect. Client pre-downloads like ffmpeg.
                    "streamer_exe": ("streamer.exe" if
                                     (vendor / "streamer.exe").is_file()
                                     else ""),
                    "streamer_sha256": _sha(vendor / "streamer.exe"),
                    "streamer_version": (
                        (vendor / "streamer-version.txt").read_text().strip()
                        if (vendor / "streamer-version.txt").is_file()
                        else ""),
                    "secure_helper_exe": (
                        "secure-helper.exe"
                        if (vendor / "secure-helper.exe").is_file() else ""),
                    "secure_helper_sha256": _sha(vendor / "secure-helper.exe"),
                    "secure_helper_version": (
                        (vendor / "secure-helper-version.txt").read_text().strip()
                        if (vendor / "secure-helper-version.txt").is_file()
                        else ""),
                    "secure_helper_protocol": 1,
                    "secure_helper_signature": (
                        (vendor / "secure-helper.sig").read_text().strip()
                        if (vendor / "secure-helper.sig").is_file()
                        else ""),
                    "secure_helper_public_key": (
                        (vendor / "secure-helper.pub").read_text().strip()
                        if (vendor / "secure-helper.pub").is_file()
                        else ""),
                    "streamer_mac_version": (
                        (vendor / "streamer-mac-version.txt").read_text().strip()
                        if (vendor / "streamer-mac-version.txt").is_file()
                        else ""),
                    "streamer_mac_arm64": (
                        "streamer-mac-arm64"
                        if (vendor / "streamer-mac-arm64").is_file()
                        else ""),
                    "streamer_mac_arm64_sha256": _sha(vendor / "streamer-mac-arm64"),
                    "streamer_mac_x86_64": (
                        "streamer-mac-x86_64"
                        if (vendor / "streamer-mac-x86_64").is_file()
                        else ""),
                    "streamer_mac_x86_64_sha256": _sha(vendor / "streamer-mac-x86_64"),
                    # Terminal P2P helper (termrtc): agent pre-downloads
                    # like streamer-mac; absent asset = relay only.
                    "termrtc_version": (
                        (vendor / "termrtc-version.txt").read_text().strip()
                        if (vendor / "termrtc-version.txt").is_file()
                        else ""),
                    "termrtc_linux_amd64": (
                        "termrtc-linux-amd64"
                        if (vendor / "termrtc-linux-amd64").is_file()
                        else ""),
                    "termrtc_linux_amd64_sha256": _sha(
                        vendor / "termrtc-linux-amd64"),
                    "termrtc_linux_arm64": (
                        "termrtc-linux-arm64"
                        if (vendor / "termrtc-linux-arm64").is_file()
                        else ""),
                    "termrtc_linux_arm64_sha256": _sha(
                        vendor / "termrtc-linux-arm64"),
                    "termrtc_macos_arm64": (
                        "termrtc-macos-arm64"
                        if (vendor / "termrtc-macos-arm64").is_file()
                        else ""),
                    "termrtc_macos_arm64_sha256": _sha(
                        vendor / "termrtc-macos-arm64"),
                    "termrtc_macos_x86_64": (
                        "termrtc-macos-x86_64"
                        if (vendor / "termrtc-macos-x86_64").is_file()
                        else ""),
                    "termrtc_macos_x86_64_sha256": _sha(
                        vendor / "termrtc-macos-x86_64"),
                    "termrtc_windows_amd64": (
                        "termrtc-windows-amd64.exe"
                        if (vendor / "termrtc-windows-amd64.exe").is_file()
                        else ""),
                    "termrtc_windows_amd64_sha256": _sha(
                        vendor / "termrtc-windows-amd64.exe"),
                })
            elif path == "/update.ps1":
                proto = self.headers.get("X-Forwarded-Proto", "https")
                host = self.headers.get("Host", "")
                body = (
                    "# McpGatewayAgent one-click update: re-runs the "
                    "installer without an enrollment code, keeping the "
                    "existing registration.\n"
                    f"irm '{proto}://{host}/install.ps1' | iex\n"
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type",
                                 "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif path.startswith("/shots/"):
                name = path[len("/shots/"):]
                shots = (Path(self.cfg.tokens_file).parent / "shots").resolve()
                target = (shots / name).resolve()
                if (name.rsplit(".",1)[-1] in ("png","jpg") and "/" not in name
                        and target.parent == shots and target.is_file()
                        and time.time() - target.stat().st_mtime <= 3600):
                    self._serve_file(str(target), "image/jpeg" if name.endswith(".jpg") else "image/png")
                else:
                    self._send_json(404, {"error": "screenshot expired"})
            elif path.startswith("/files/"):
                from urllib.parse import quote, unquote
                name = unquote(path[len("/files/"):])
                files = (Path(self.cfg.tokens_file).parent / "files").resolve()
                target = (files / name).resolve()
                if ("/" not in name and "\\" not in name
                        and target.parent == files and target.is_file()
                        and time.time() - target.stat().st_mtime <= 3600):
                    self._serve_file(str(target),
                                     "application/octet-stream")
                else:
                    self._send_json(404, {"error": "file expired"})
            elif path.startswith("/downloads/"):
                name = path[len("/downloads/"):]
                vendor = Path(__file__).parent / "vendor"
                target = (vendor / name).resolve()
                if (name and "/" not in name and "\\" not in name
                        and target.parent == vendor.resolve()
                        and target.is_file()):
                    self._serve_file(str(target),
                                     "application/octet-stream")
                else:
                    self._send_json(404, {"error": "not found"})
            elif path in ("/static/remote.js", "/static/remote.css",
                          "/static/terminal.js", "/static/xterm.js",
                          "/static/xterm.css", "/static/xterm-addon-fit.js"):
                # Remote-desktop frontend, split out of admin.html (step 1).
                # Whitelist only; no-store like the admin page so a stale
                # cached remote.js never pairs with a newer streamer.
                name = path.rsplit("/", 1)[1]
                target = Path(__file__).parent / name
                if name.startswith("xterm"):
                    target = Path(__file__).parent / "vendor" / name
                ctype = ("text/javascript; charset=utf-8"
                         if name.endswith(".js")
                         else "text/css; charset=utf-8")
                try:
                    body = target.read_bytes()
                except Exception:
                    self._send_json(404, {"error": "file not available"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.send_header("X-Content-Type-Options", "nosniff")
                self.end_headers()
                self.wfile.write(body)
            elif path in ("/admin", "") and self.path.startswith("/admin"):
                self._admin_page()
            elif path == "/admin/api/terminal/ws":
                self._terminal_ws()
            elif path.startswith("/admin/api/"):
                self._admin_api("GET", path)
            else:
                self._send_json(405, {"error": "method not allowed; POST MCP JSON-RPC to /mcp"},
                                {"Allow": "POST"})

        def _serve_file(self, filepath,
                        content_type="text/plain; charset=utf-8"):
            try:
                body = Path(filepath).read_bytes()
            except Exception:
                self._send_json(404, {"error": "file not available"})
                return
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _safe_host(self):
            host = (self.headers.get("Host") or "").strip()
            if not re.fullmatch(r"[A-Za-z0-9.\-]+(:[0-9]{1,5})?", host):
                return None
            return host

        def _serve_install(self):
            from urllib.parse import urlparse, parse_qs
            qs = parse_qs(urlparse(self.path).query)
            code = (qs.get("code") or [""])[0]
            if code and not re.fullmatch(r"[A-Za-z0-9_\-]{1,128}", code):
                self._send_json(400, {"error": "invalid code"})
                return
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            ws_proto = "wss" if proto == "https" else "ws"
            try:
                script = Path(self.cfg.install_ps1).read_text(encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "installer not available"})
                return
            script = (script
                      .replace("__SERVER__", f"{ws_proto}://{host}/agent")
                      .replace("__CODE__", code)
                      .replace("__CLIENT_URL__",
                               f"{proto}://{host}/client.ps1"))
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_uninstall(self):
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            try:
                script = Path(self.cfg.uninstall_ps1).read_text(encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "uninstaller not available"})
                return
            script = script.replace("__SERVER_HTTPS__", f"{proto}://{host}")
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_install_sh(self):
            from urllib.parse import urlparse, parse_qs
            qs = parse_qs(urlparse(self.path).query)
            code = (qs.get("code") or [""])[0]
            if code and not re.fullmatch(r"[A-Za-z0-9_\-]{1,128}", code):
                self._send_json(400, {"error": "invalid code"})
                return
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            ws_proto = "wss" if proto == "https" else "ws"
            try:
                script = (Path(__file__).parent / "install.sh").read_text(
                    encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "installer not available"})
                return
            script = (script
                      .replace("__SERVER__", f"{ws_proto}://{host}/agent")
                      .replace("__CODE__", code)
                      .replace("__CLIENT_URL__",
                               f"{proto}://{host}/client.py"))
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_uninstall_sh(self):
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            try:
                script = (Path(__file__).parent / "uninstall.sh").read_text(
                    encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "uninstaller not available"})
                return
            script = script.replace("__SERVER_HTTPS__", f"{proto}://{host}")
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _agent_ws(self):
            if self.registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            key = self.headers.get("Sec-WebSocket-Key", "")
            if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
                self._send_json(400, {"error": "websocket upgrade required"})
                return
            accept = base64.b64encode(hashlib.sha1(
                (key + WS_GUID).encode()).digest()).decode()
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            self.close_connection = True
            ip = self._client_ip()
            ws = WSConnection(self.connection)
            agent = None
            try:
                self.connection.settimeout(30)
                _, payload = ws.recv_message()
                hello = json.loads(payload.decode())
                if hello.get("type") == "enroll":
                    found = self.registry.redeem_enroll_code(hello.get("code", ""))
                    if not found:
                        ws.send_json({"type": "error",
                                      "message": "invalid or expired enroll code"})
                        return
                    record, credential = self.registry.register_host(
                        found.get("name_hint") or hello.get("hostname", ""),
                        hello.get("hostname", ""), hello.get("username", ""))
                    ws.send_json({"type": "enrolled", "host_id": record["id"],
                                  "host_name": record["name"],
                                  "credential": credential})
                    self.audit.write({"event": "host_enrolled", "ip": ip,
                                 "host": record["name"]})
                elif hello.get("type") == "hello":
                    record = self.registry.authenticate(
                        hello.get("host_id", ""), hello.get("credential", ""))
                    if not record:
                        ws.send_json({"type": "error",
                                      "message": "invalid host credential"})
                        return
                    if record.get("disabled"):
                        ws.send_json({"type": "error",
                                      "message": "host disabled by owner"})
                        return
                    ws.send_json({"type": "hello_ok",
                                  "host_name": record["name"]})
                else:
                    ws.send_json({"type": "error",
                                  "message": "expected hello or enroll"})
                    return
                agent = self.registry.attach(
                    record, ws, hello.get("services") or [],
                    hello.get("os"), hostname=hello.get("hostname"),
                    username=hello.get("username"))
                self.audit.write({"event": "host_connected", "ip": ip,
                             "host": record["name"]})
                self.registry.notify("host_connected", host=record["name"], ip=ip)
                log(f"agent host connected: {record['name']} from {ip}")
                self.connection.settimeout(None)
                while True:
                    _, payload = ws.recv_message()
                    msg = json.loads(payload.decode())
                    if msg.get("type") in ("res", "term_data", "term_exit"):
                        agent.deliver(msg)
                    elif msg.get("type") == "ping":
                        agent.last_seen = time.time()
                        ws.send_json({"type": "pong"})
                    elif msg.get("type") == "stream_progress":
                        agent.last_seen = time.time()
                        agent.stream_progress = {
                            "phase": str(msg.get("phase") or "idle")[:32],
                            "file": str(msg.get("file") or "")[:64],
                            "bytes": int(msg.get("bytes") or 0),
                            "total": int(msg.get("total") or 0),
                            "pct": int(msg.get("pct") if msg.get("pct") is not None else -1),
                            "speed_bps": int(msg.get("speed_bps") or 0),
                            "version": str(msg.get("version") or "")[:32],
                            "ts": time.time(),
                        }
            except Exception as e:
                log(f"agent ws closed ({ip}): {e}")
            finally:
                if agent:
                    self.terminals.close_for_agent(agent)
                    self.registry.detach(agent)
                    self.audit.write({"event": "host_disconnected", "ip": ip,
                                 "host": agent.record["name"]})
                    self.registry.notify("host_disconnected",
                                    host=agent.record["name"], ip=ip)
                ws.close()

        def _remote_tunnel_ws(self):
            """443 relay for PCs that cannot reach RTSP 8554 directly.

            Independent WSS connection (the agent RPC channel is
            request/response and must not block). First frame is a JSON
            hello bound to one live remote session + its publish key;
            after that, binary frames are raw RTSP/TCP bytes forwarded
            ONLY to the local MediaMTX RTSP port (config-fixed target,
            never client-chosen)."""
            key = self.headers.get("Sec-WebSocket-Key", "")
            if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
                self._send_json(400, {"error": "websocket upgrade required"})
                return
            accept = base64.b64encode(hashlib.sha1(
                (key + WS_GUID).encode()).digest()).decode()
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            self.close_connection = True
            ip = self._client_ip()
            ws = WSConnection(self.connection)
            upstream = None
            rec = None
            try:
                self.connection.settimeout(15)
                _, payload = ws.recv_message()
                hello = json.loads(payload.decode())
                if hello.get("type") != "tunnel_hello":
                    ws.send_json({"type": "error",
                                  "message": "expected tunnel_hello"})
                    return
                rec = self.remote.authorize_tunnel(
                    hello.get("session_id", ""),
                    hello.get("publish_key", ""), hello.get("path", ""))
                if rec is None:
                    self.audit.write({"event": "remote_tunnel_denied",
                                 "ip": ip})
                    ws.send_json({"type": "error",
                                  "message": "invalid or expired session"})
                    return
                with self.tunnels_lock:
                    if rec["id"] in self.active_tunnels:
                        ws.send_json({"type": "error",
                                      "message": "tunnel already active"})
                        return
                    self.active_tunnels[rec["id"]] = ws
                upstream = socket.create_connection(
                    (self.cfg.remote_tunnel_target_host,
                     self.cfg.remote_tunnel_target_port), timeout=10)
                upstream.settimeout(30)
                ws.send_json({"type": "tunnel_ok", "path": rec["path"]})
                self.audit.write({"event": "remote_tunnel_open", "ip": ip,
                             "host": rec["host"], "channel": "relay443"})
                self.connection.settimeout(None)

                def pump_up():
                    # also enforces session stop/expiry mid-stream
                    try:
                        while True:
                            if self.remote.get(rec["id"]) is None:
                                break
                            try:
                                data = upstream.recv(65536)
                            except socket.timeout:
                                continue
                            if not data:
                                break
                            ws.send_binary(data)
                    except Exception:
                        pass
                    finally:
                        ws.close()

                threading.Thread(target=pump_up, daemon=True).start()
                while True:
                    opcode, payload = ws.recv_message()
                    if opcode == 0x2 and payload:
                        upstream.sendall(payload)
            except Exception as e:
                log(f"remote tunnel closed ({ip}): {e}")
            finally:
                if rec is not None:
                    with self.tunnels_lock:
                        if self.active_tunnels.get(rec["id"]) is ws:
                            del self.active_tunnels[rec["id"]]
                    self.audit.write({"event": "remote_tunnel_close",
                                 "ip": ip, "host": rec["host"],
                                 "channel": "relay443"})
                if upstream is not None:
                    try:
                        upstream.close()
                    except Exception:
                        pass
                ws.close()

        def do_DELETE(self):
            self._send_json(405, {"error": "stateless server; no session to delete"},
                            {"Allow": "POST"})

        def do_OPTIONS(self):
            path = self.path.split("?")[0].rstrip("/")
            if path in ("/mcp", "/oauth/token", "/oauth/register",
                        "/oauth/revoke"):
                self.send_response(204)
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Access-Control-Allow-Methods",
                                 "POST, GET, OPTIONS")
                self.send_header(
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Mcp-Session-Id, "
                    "MCP-Protocol-Version")
                self.send_header("Access-Control-Max-Age", "86400")
                self.send_header("Content-Length", "0")
                self.end_headers()
            else:
                self._send_json(405, {"error": "method not allowed"})

        def do_POST(self):
            path = self.path.split("?")[0].rstrip("/")
            if path == "/oauth/register":
                self._oauth_register()
                return
            if path == "/oauth/authorize":
                self._oauth_authorize_post()
                return
            if path == "/oauth/token":
                self._oauth_token()
                return
            if path == "/oauth/revoke":
                self._oauth_revoke()
                return
            if path == "/api/host/unregister":
                body = self._read_json_body()
                record = (self.registry.authenticate(body.get("host_id", ""),
                                                body.get("credential", ""))
                          if self.registry else None)
                if not record:
                    self._send_json(401, {"error": "invalid host credential"})
                    return
                self.registry.revoke(record["name"])
                self.audit.write({"event": "host_unregistered",
                             "ip": self._client_ip(),
                             "host": record["name"]})
                self._send_json(200, {"ok": True})
                return
            if path == "/internal/mediamtx/auth":
                # MediaMTX runs beside the gateway (same compose network);
                # never accept this callback from the public internet,
                # even though keys are long random strings.
                import ipaddress
                try:
                    peer = ipaddress.ip_address(self.client_address[0])
                    local = peer.is_loopback or peer.is_private
                except ValueError:
                    local = False
                if not local:
                    self._send_json(403, {"ok": False})
                    return
                body = self._read_json_body()
                ok = self.remote.authorize(
                    str(body.get("action", "")), str(body.get("path", "")),
                    str(body.get("user", "")),
                    str(body.get("password", "")))
                self._send_json(200 if ok else 401, {"ok": ok})
                return
            if path.startswith("/admin/api/"):
                self._admin_api("POST", path)
                return
            host_name = None
            if path not in ("/mcp", ""):
                self._send_json(404, {"error": "not found; MCP endpoint is /mcp "
                                               "(pick a PC with device_id)"})
                return
            if self.cfg.disabled_file and Path(self.cfg.disabled_file).exists():
                self._send_json(503, {"error": "gateway disabled by owner"})
                return
            origin = self.headers.get("Origin")
            if origin and origin not in self.cfg.allowed_origins:
                self._send_json(403, {"error": "origin not allowed"})
                return
            ip = self._client_ip()
            try:
                token = self.guard.check(ip, self.headers.get("Authorization"))
            except PermissionError:
                self._send_json(429, {"error": "too many failed auth attempts; retry later"})
                return
            if token is None:
                self.audit.write({"event": "auth_fail", "ip": ip})
                self._send_json(401, {"error": "missing or invalid bearer token"},
                                {"WWW-Authenticate":
                                 self._www_authenticate()})
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                self._send_json(400, {"error": "bad content-length"})
                return
            if length <= 0 or length > MAX_BODY:
                self._send_json(413, {"error": "body size not accepted"})
                return
            try:
                req = json.loads(self.rfile.read(length))
                if not isinstance(req, dict):
                    raise ValueError("not an object")
            except Exception:
                self._rpc_error(400, -32700, "parse error")
                return
            # token may be bound to a host; URL host wins, mismatch denied
            bound = token.get("host")
            if bound and host_name and bound != host_name:
                self._send_json(403, {"error": "token not allowed for this host"})
                return
            self._dispatch(req, token, ip, host_name or bound)

    Handler.cfg = cfg
    Handler.audit = audit
    Handler.guard = guard
    Handler.admin = admin
    Handler.registry = registry
    Handler.remote = remote
    Handler.terminals = terminals
    Handler.active_tunnels = active_tunnels
    Handler.tunnels_lock = tunnels_lock
    return Handler
