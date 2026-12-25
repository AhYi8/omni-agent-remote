#!/usr/bin/env python3
"""Remote-desktop tests: session auth, coord mapping, input events,
admin gating, MediaMTX auth callback, with a fake WS agent."""
import hashlib
import json
import os
import re
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
sys.path.insert(0, str(Path(__file__).parent.parent))
import gateway as gw  # noqa: E402
from test_agent_ws import ws_connect, ws_recv, ws_send  # noqa: E402
import test_agent_ws  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
TMP = Path("/tmp/mcp-gateway-remote-test")
TMP.mkdir(exist_ok=True)
PORT = 18798
test_agent_ws.PORT = PORT

RECEIVED = []


def unit_tests():
    # Windows client: ffmpeg pre-downloads in background on connect,
    # not on first remote-desktop click (static check; no pwsh here)
    agent = (ROOT / "agent.ps1").read_text(encoding="utf-8")
    # Version-agnostic: source of truth is agent-src/01-header.ps1;
    # generated agent.ps1 must carry the same version (catches a bump
    # without rebuild) and never regress below the floor this feature
    # shipped in. Normal release bumps need no test edit.
    _hdr = (ROOT / "agent-src" / "01-header.ps1").read_text(encoding="utf-8")
    _m = re.search(r"\$script:ClientVersion = '(\d+)\.(\d+)\.(\d+)'", _hdr)
    assert _m, "ClientVersion assignment not found in agent-src header"
    assert tuple(map(int, _m.groups())) >= (0, 6, 25), _m.group(0)
    assert f"$script:ClientVersion = '{'.'.join(_m.groups())}'" in agent
    # PS5.1 without BOM parses as GBK: agent.ps1 must stay pure ASCII
    # (non-ASCII once crashed every updated client on startup)
    raw = (ROOT / "agent.ps1").read_bytes()
    assert all(b < 128 for b in raw), "agent.ps1 has non-ASCII bytes"
    # half-second keyframe interval so WHEP reconnects show a picture
    # quickly at every tier (both stream-start and tier-restart paths)
    assert "$gop = [Math]::Max(1, $Fps)" in agent
    assert "$gop = [Math]::Max(1, [int]$t.fps)" in agent
    assert "[Math]::Max(15," not in agent
    # admin: tier/resolution change or a frozen picture auto-reconnects
    # WHEP playback without dropping the control session
    admin = (ROOT / "admin.html").read_text(encoding="utf-8")
    # remote-desktop frontend split into remote.js/remote.css (step 1);
    # admin.html loads them via the gateway /static whitelist route
    assert "/static/remote.js" in admin and "/static/remote.css" in admin
    remote_js = (ROOT / "remote.js").read_text(encoding="utf-8")
    for frag in ("remoteConnectWhep", "remoteReconnectSoon",
                 "remoteWatchStall", "requestVideoFrameCallback",
                 "cur.failSince", "jitterBufferTarget = 0",
                 "playoutDelayHint = 0", "remoteCheckLag",
                 "remoteFeedback", "jitterBufferDelay",
                 "/admin/api/remote/feedback",
                 "画面卡住了", "正在重新连接画面"):
        assert frag in remote_js, frag
    assert "function Start-FfmpegPredownload" in agent
    assert agent.count("Start-FfmpegPredownload ((") == 2  # enrolled+hello_ok
    assert "[runspacefactory]::CreateRunspace()" in agent
    assert "ffmpeg predownload failed (retry next connect)" in agent
    # Linux support: ssh/file tools work, desktop MCP is disabled
    cmd_linux, shell_linux = gw.new_tool_command(
        "list_dir", {"path": "/tmp", "limit": 10}, "linux")
    assert shell_linux == "bash" and "python3 -" in cmd_linux
    assert gw.tool_group("Screenshot") == "desktop"
    assert gw.tool_group("Drag") == "desktop"
    assert gw.tool_group("ssh_exec") == "command"
    agent_py = (ROOT / "agent.py").read_text(encoding="utf-8")
    assert 'OS_NAME = "linux" if IS_LINUX else "macos"' in agent_py
    assert "desktop MCP is not supported on linux" in agent_py
    install_sh = (ROOT / "install.sh").read_text(encoding="utf-8")
    assert '"$OS_TYPE" = "Linux"' in install_sh
    assert "mcp-gateway-agent.service" in install_sh
    # on-demand fallback in Get-Ffmpeg remains
    assert "ffmpeg not available" in agent
    # native streamer: preferred publisher, ffmpeg fallback, hot QoS
    for frag in ("function Start-NativeStream", "streamer.exe",
                 "streamer predownloaded from gateway",
                 "falling back to ffmpeg", "Send-StreamerCmd",
                 '"cmd":"lag"', "native:$($state.Encoder)",
                 "native:$($n.Encoder)"):
        assert frag in agent, frag
    # streamer crate: scrap/hwcodec/enigo pinned, QoS + RTSP present
    cargo = (ROOT / "streamer" / "Cargo.toml").read_text()
    for frag in ("scrap", "hwcodec", "enigo",
                 "0ecb288fd10273fc3e5d789ad8cfe6af181aec13"):
        assert frag in cargo, frag
    assert (ROOT / "streamer" / "src" / "qos.rs").is_file()
    assert (ROOT / "streamer" / "src" / "rtsp.rs").is_file()
    assert (ROOT / ".github" / "workflows" /
            "build-streamer.yml").is_file()
    # macOS streamer: SCK backend with idle power-save (1.5s -> 2fps) and
    # auto rebuild on display topology changes / stream stops; decision
    # logic lives in platform-neutral macos_logic.rs so cargo test runs on
    # any OS; dual-arch mac build is a manual workflow
    macos_src = (ROOT / "streamer" / "src" / "macos.rs").read_text(
        encoding="utf-8")
    for frag in ("macos_logic::idle_throttled", "need_rebuild",
                 "plan_display_change", "restore_stream_state",
                 "display_rebuilt", "power_save"):
        assert frag in macos_src, frag
    assert (ROOT / "streamer" / "src" / "macos_logic.rs").is_file()
    assert (ROOT / ".github" / "workflows" /
            "build-streamer-mac.yml").is_file()
    # protocol documents the macOS side of the DataChannel contract
    protocol = (ROOT / "docs" / "PROTOCOL.md").read_text(encoding="utf-8")
    for frag in ('"sck"', '"display_rebuilt"', "ScreenCaptureKit"):
        assert frag in protocol, frag
    # gateway manifest distributes streamer.exe like ffmpeg
    gw_src = (ROOT / "gateway_http.py").read_text()
    for frag in ('"streamer_exe"', '"streamer_sha256"',
                 '"streamer_version"', '"streamer_signature"',
                 '"streamer_public_key"'):
        assert frag in gw_src, frag
    assert '"secure_helper_' not in gw_src
    install_src = (ROOT / "install.ps1").read_text(encoding="utf-8")
    for frag in ("-Verb RunAs", "McpGatewaySecureDesktop",
                 "streamer_sha256", "streamer_signature", "streamer.exe",
                 "ExpectedStreamerPub", "previous.json",
                 "$smokeText.Trim() -cne \"streamer $ver\"",
                 "Copy-Item -LiteralPath $dst -Destination $userStreamer"):
        assert frag in install_src, frag
    assert "update_public_key" not in install_src
    uninstall_src = (ROOT / "uninstall.ps1").read_text(encoding="utf-8")
    for frag in ("McpGatewayAgentSecure\\launcher.ps1",
                 "$left.Count -gt 0", "$secureCleanupFailed"):
        assert frag in uninstall_src, frag
    agent_src = (ROOT / "agent.ps1").read_text(encoding="ascii")
    for frag in ("Get-SecureCapability", "enable_secure_helper",
                 "secure_status", "mcp-gateway-secure-"):
        assert frag in agent_src, frag
    # coordinate mapping: corners, center, clamping
    assert gw.map_remote_coord(0, 0, 2560, 1600) == (0, 0)
    assert gw.map_remote_coord(1, 1, 2560, 1600) == (2559, 1599)
    assert gw.map_remote_coord(0.5, 0.5, 2560, 1600) == (1280, 800)
    assert gw.map_remote_coord(2, -1, 1920, 1080) == (1919, 0)
    assert gw.remote_path("abc/def") == "desktop-abc-def"
    # event cleaning: drag sequence, wheel, combo keys, text
    ev = gw.clean_remote_events([
        {"type": "down", "button": "left", "nx": 0.25, "ny": 0.5},
        {"type": "move", "nx": 0.5, "ny": 0.5},
        {"type": "up", "button": "left", "nx": 0.5, "ny": 0.5},
        {"type": "wheel", "delta_y": -120, "nx": 0.5, "ny": 0.5},
        {"type": "key_down", "key": "Control"},
        {"type": "key_down", "key": "c"},
        {"type": "key_up", "key": "c"},
        {"type": "key_up", "key": "Control"},
        {"type": "text", "text": "你好"},
    ], 2560, 1600)
    assert ev[0] == {"type": "down", "x": 640, "y": 800, "button": "left"}
    assert ev[3]["delta_y"] == -120
    assert ev[-1]["text"] == "你好"
    for bad in ([{"type": "down", "button": "x", "nx": 0, "ny": 0}],
                [{"type": "key_down", "key": "F13x"}],
                [{"type": "nope"}], [], [{"type": "text", "text": ""}]):
        try:
            gw.clean_remote_events(bad, 1920, 1080)
            raise AssertionError(f"accepted bad events {bad}")
        except ValueError:
            pass
    # adaptive tiers + GPU scale path + monitor (static; no pwsh)
    assert gw.remote_tier(0)["fps"] == 60
    assert gw.remote_tier(99)["tier"] == 4
    assert gw.remote_tier("x")["tier"] == 0
    # RustDesk-scale bitrates; bitrate drops before fps
    assert [t["bitrate_kbps"] for t in gw.REMOTE_TIERS] == \
        [2500, 1800, 1500, 1000, 800]
    assert [t["fps"] for t in gw.REMOTE_TIERS] == [60, 60, 30, 30, 15]
    assert all("width" not in t for t in gw.REMOTE_TIERS)  # fixed res
    for frag in ("scale_qsv=", "scale_cuda=", "hwmap=derive_device=qsv",
                 "Start-StreamMonitor", "speed=", "0.9",
                 "Restart-Tier", "stream_status", "stream_feedback",
                 "Invoke-StreamFeedback", "PendingAction",
                 "viewer lag, lowering bitrate",
                 "udp publish failed, tcp fallback",
                 "viewer stall, udp publish -> tcp",
                 "'-preset', 'ultrafast'", "'-preset', 'veryfast'",
                 "'-low_power', '1'", "'-preset', 'p1'",
                 "'-rtsp_transport', $Transport",
                 "Transport = $(if ($channel -eq 'direct')",
                 "RemoteInput]::Mouse", "input_size="):
        assert frag in agent, frag
    # fastest presets only: slower presets are encoder delay
    for slow in ("'medium'", "superfast", "'p4'"):
        assert slow not in agent, slow
    # MediaMTX allows UDP publish (direct) + TCP (relay/fallback)
    mtx = (ROOT / "mediamtx.yml").read_text(encoding="utf-8")
    assert "rtspTransports: [udp, tcp]" in mtx
    assert "rtspTransports: [udp, tcp]" in mtx  # UDP ports default 8000/8001
    # repo compose: MediaMTX auth callback targets the gateway
    # service name (127.0.0.1 inside its container is itself)
    compose = (ROOT / "docker-compose.yml").read_text(encoding="utf-8")
    assert ("MTX_AUTHHTTPADDRESS: "
            '"http://omni-agent-remote:8766/internal/mediamtx/auth"'
            in compose)
    # click bug regression: no PowerShell nested-struct assignment
    assert "$inp.mi.dwFlags" not in agent
    assert "$inp.ki." not in agent
    # move coalescing keeps down/up
    ev2 = gw.clean_remote_events([
        {"type": "move", "nx": 0.1, "ny": 0.1},
        {"type": "move", "nx": 0.2, "ny": 0.2},
        {"type": "down", "button": "right", "nx": 0.2, "ny": 0.2},
        {"type": "move", "nx": 0.3, "ny": 0.3},
        {"type": "up", "button": "right", "nx": 0.3, "ny": 0.3},
    ], 1000, 1000)
    assert [e["type"] for e in ev2] == ["move", "down", "move", "up"], ev2
    assert ev2[0]["x"] == 200 and ev2[1]["button"] == "right"
    # watch capability is a server-side ceiling, not a UI state
    class _Cfg:
        remote_sessions_file = str(TMP / "unit_remote_sessions.json")
        remote_session_ttl = 600
    (TMP / "unit_remote_sessions.json").unlink(missing_ok=True)
    sessions = gw.RemoteSessions(_Cfg())
    watch_rec = sessions.create("pc", "host1", mode="control",
                                capability="watch")
    assert watch_rec["mode"] == "watch"
    assert watch_rec["capability"] == "watch"
    assert watch_rec["mode_version"] == 1
    assert not gw.remote_session_allows_control(watch_rec)
    rec, err = sessions.set_mode(watch_rec["id"], "control")
    assert err == "watch_capability" and rec["mode"] == "watch"
    assert rec["mode_version"] == 1  # denied switch does not bump
    # same device, second session: explicit replace (multi-pane
    # conflict policy would otherwise refuse a second pane)
    ctrl_rec = sessions.create("pc", "host1", mode="watch",
                               capability="control", replace=True)
    assert ctrl_rec["mode"] == "watch"
    assert ctrl_rec["mode_version"] == 1
    rec, err = sessions.set_mode(ctrl_rec["id"], "control")
    assert err is None and rec["mode"] == "control"
    assert rec["mode_version"] == 2
    assert gw.remote_session_allows_control(rec)
    # re-setting the same mode is not a switch: no version bump
    rec, err = sessions.set_mode(ctrl_rec["id"], "control")
    assert err is None and rec["mode_version"] == 2
    rec, err = sessions.set_mode(ctrl_rec["id"], "watch")
    assert err is None and rec["mode_version"] == 3
    assert gw.remote_session_mode_version(rec) == 3
    assert gw.remote_session_mode_version({}) == 1
    rec, err = sessions.set_mode(ctrl_rec["id"], "bogus")
    assert err == "bad mode"
    # channel fallback decision
    assert gw.choose_remote_channel(True) == {
        "channel": "direct", "fps": 60, "bitrate_kbps": 2500}
    assert gw.choose_remote_channel(False) == {
        "channel": "relay443", "fps": 30, "bitrate_kbps": 1500}
    print("remote unit tests ok")


def req(method, path, body=None, cookie="", csrf=""):
    r = urllib.request.Request(
        f"http://127.0.0.1:{PORT}{path}", method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json",
                 "Cookie": cookie, "X-Admin-CSRF": csrf})
    try:
        with urllib.request.urlopen(r, timeout=15) as resp:
            return resp.status, resp.headers, resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read().decode()


def agent_loop(sock, stop):
    while not stop.is_set():
        try:
            msg = ws_recv(sock)
        except Exception:
            return
        if msg.get("type") != "req":
            continue
        method, params = msg["method"], msg.get("params") or {}
        RECEIVED.append((method, params))
        if method == "start_stream":
            assert params["rtsp_url"].startswith(
                "rtsp://publisher:"), params
            assert ":8554/desktop-" in params["rtsp_url"], params
            assert params["tunnel_url"].endswith("/remote-tunnel"), params
            assert params["probe_timeout_ms"] == 3000, params
            assert params["relay_fps"] == 30, params
            assert params["tier"] == 0 and len(params["tiers"]) == 5, params
            assert params["session_id"] and params["publish_key"], params
            assert params["mode"] in ("control", "watch"), params
            assert params["capability"] == "control", params
            result = {"ok": True, "encoder": "libx264",
                      "channel": "relay443", "transport": "tcp",
                      "fps": 30, "bitrate_kbps": 1500,
                      "real_w": 2560, "real_h": 1600,
                      "stream_w": 1280, "stream_h": 800, "tier": 2}
        elif method == "stream_status":
            result = {"ok": True, "streaming": True, "tier": 3,
                      "stream_w": 960, "stream_h": 600, "fps": 15,
                      "bitrate_kbps": 1200, "channel": "relay443",
                      "encoder": "h264_qsv", "speed": 0.42,
                      "reason": "电脑推流跟不上，自动降低画质保流畅"}
        elif method == "stream_feedback":
            assert params["action"] in ("downgrade", "stall"), params
            result = {"ok": True, "streaming": True, "tier": 3,
                      "transport": "tcp"}
        elif method == "stream_set":
            result = {"ok": True,
                      "mode_applied": params.get("mode") is not None,
                      "mode": params.get("mode"),
                      "capability": params.get("capability")}
        elif method in ("stop_stream", "remote_input", "ping"):
            result = {"ok": True, "pong": True}
        elif method == "tools_list":
            result = {"tools": []}
        else:
            ws_send(sock, {"type": "res", "id": msg["id"], "ok": False,
                           "error": "unknown"})
            continue
        ws_send(sock, {"type": "res", "id": msg["id"], "ok": True,
                       "result": result})


def ws_send_binary(sock, data):
    mask = os.urandom(4)
    head = bytes([0x82])
    n = len(data)
    if n < 126:
        head += bytes([0x80 | n])
    elif n < 65536:
        head += bytes([0x80 | 126]) + struct.pack(">H", n)
    else:
        head += bytes([0x80 | 127]) + struct.pack(">Q", n)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    sock.sendall(head + mask + masked)


def ws_recv_raw(sock):
    def exact(n):
        buf = b""
        while len(buf) < n:
            chunk = sock.recv(n - len(buf))
            assert chunk, "closed"
            buf += chunk
        return buf
    head = exact(2)
    length = head[1] & 0x7F
    if length == 126:
        length = struct.unpack(">H", exact(2))[0]
    elif length == 127:
        length = struct.unpack(">Q", exact(8))[0]
    return head[0] & 0x0F, exact(length)


def fake_rtsp_server():
    """Echo server standing in for MediaMTX RTSP port."""
    srv = socket.socket()
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("127.0.0.1", 0))
    srv.listen(5)
    received = []

    def loop():
        while True:
            try:
                conn, _ = srv.accept()
            except Exception:
                return
            def handle(c=conn):
                try:
                    while True:
                        data = c.recv(65536)
                        if not data:
                            break
                        received.append(data)
                        c.sendall(b"RTSP/1.0 200 OK\r\n\r\n")
                except Exception:
                    pass
                finally:
                    c.close()
            threading.Thread(target=handle, daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()
    return srv, srv.getsockname()[1], received


def test_streamer_predownload_not_starved():
    # Regression: ffmpeg-current early return skipped streamer
    # predownload, so native streamer was never fetched (dell
    # 2026-12-17). The job must not return before the streamer block.
    agent = open("agent.ps1", encoding="utf-8").read()
    # Slice only Start-FfmpegPredownload itself: later functions
    # (Send-StreamProgress etc.) sit between it and Get-Ffmpeg and
    # their guard returns are not part of the predownload job.
    job = agent.split("function Start-FfmpegPredownload")[1].split(
        "\nfunction ")[0]
    assert "ffmpegCurrent" in job
    body = job.split("$job = {")[1]
    assert "return" not in body.replace("early return", ""), body
    assert "streamer predownloaded" in job
    # On-demand download fallback in Start-NativeStream.
    native = agent.split("function Start-NativeStream")[1].split(
        "function Invoke-StartStream")[0]
    assert "streamer updated from gateway" in native
    assert "streamer.exe missing" in native


def main():
    unit_tests()
    test_streamer_predownload_not_starved()
    for f in ("hosts.json", "enroll.json", "remote_sessions.json",
              "audit.log"):
        (TMP / f).unlink(missing_ok=True)
    (TMP / "tokens.json").write_text("[]")
    rtsp_srv, rtsp_port, rtsp_received = fake_rtsp_server()
    cfg = {"listen_port": PORT,
           "remote_tunnel_target_port": rtsp_port,
           "tokens_file": str(TMP / "tokens.json"),
           "audit_log": str(TMP / "audit.log"),
           "disabled_file": str(TMP / "DISABLED")}
    (TMP / "config.json").write_text(json.dumps(cfg))
    admin_pw = subprocess.run(
        [sys.executable, str(ROOT / "gateway.py"), "admin-password",
         "--config", str(TMP / "config.json")],
        check=True, capture_output=True, text=True).stdout.strip()
    code = "remote-code-123"
    (TMP / "enroll.json").write_text(json.dumps([{
        "sha256": hashlib.sha256(code.encode()).hexdigest(),
        "name_hint": "remotepc", "expires": time.time() + 600}]))
    proc = subprocess.Popen(
        [sys.executable, str(ROOT / "gateway.py"), "serve",
         "--config", str(TMP / "config.json")],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen(
                    f"http://127.0.0.1:{PORT}/healthz", timeout=2)
                break
            except Exception:
                time.sleep(0.2)
        # unauthenticated: cannot start / input
        st, _, _ = req("POST", "/admin/api/remote/start",
                       {"host": "remotepc"})
        assert st == 401, st
        # fake agent enrolls (windows)
        sock = ws_connect()
        ws_send(sock, {"type": "enroll", "code": code,
                       "hostname": "REMOTEPC", "username": "tester",
                       "os": "windows"})
        enrolled = ws_recv(sock)
        assert enrolled["type"] == "enrolled", enrolled
        stop = threading.Event()
        threading.Thread(target=agent_loop, args=(sock, stop),
                         daemon=True).start()
        time.sleep(0.5)
        # admin login
        st, headers, body = req("POST", "/admin/api/login",
                                {"password": admin_pw})
        assert st == 200, body
        csrf = json.loads(body)["csrf"]
        cookie = headers["Set-Cookie"].split(";")[0]
        # start session
        st, _, body = req("POST", "/admin/api/remote/start",
                          {"host": "remotepc"}, cookie, csrf)
        assert st == 200, body
        sess = json.loads(body)
        assert sess["whep_url"].endswith("/whep"), sess
        assert sess["real_w"] == 2560 and sess["view_key"], sess
        assert sess["channel"] == "relay443" and sess["fps"] == 30, sess
        assert sess["tier"] == 2 and sess["stream_w"] == 1280, sess
        assert sess["mode"] == "control", sess
        assert sess["capability"] == "control", sess
        assert sess["mode_version"] == 1, sess
        assert sess["permission_enforced"] is True, sess
        # status endpoint reflects adaptive downgrade from client
        st, _, body = req("POST", "/admin/api/remote/status",
                          {"session_id": sess["session_id"]}, cookie, csrf)
        assert st == 200, body
        status = json.loads(body)
        assert status["tier"] == 3 and status["fps"] == 15, status
        assert status["session_id"] == sess["session_id"], status
        assert status["mode"] == "control", status
        assert status["capability"] == "control", status
        assert status["mode_version"] == 1, status
        assert "自动降低画质" in status["reason"], status
        # tunnel: wrong publish key denied
        sessions = json.loads(
            (TMP / "remote_sessions.json").read_text())
        rec = sessions[sess["session_id"]]
        bad = ws_connect("/remote-tunnel")
        ws_send(bad, {"type": "tunnel_hello",
                      "session_id": sess["session_id"],
                      "publish_key": "wrong", "path": sess["path"]})
        assert ws_recv(bad)["type"] == "error"
        bad.close()
        # tunnel: correct key forwards bytes both ways
        tun = ws_connect("/remote-tunnel")
        ws_send(tun, {"type": "tunnel_hello",
                      "session_id": sess["session_id"],
                      "publish_key": rec["publish_key"],
                      "path": sess["path"]})
        assert ws_recv(tun)["type"] == "tunnel_ok"
        ws_send_binary(tun, b"OPTIONS rtsp://x RTSP/1.0\r\n\r\n")
        opcode, payload = ws_recv_raw(tun)
        assert opcode == 0x2 and b"200 OK" in payload, payload
        assert any(b"OPTIONS" in d for d in rtsp_received)
        # duplicate tunnel for same session denied
        dup = ws_connect("/remote-tunnel")
        ws_send(dup, {"type": "tunnel_hello",
                      "session_id": sess["session_id"],
                      "publish_key": rec["publish_key"],
                      "path": sess["path"]})
        assert ws_recv(dup)["type"] == "error"
        dup.close()
        # MediaMTX auth: viewer ok, wrong key denied, publisher ok
        st, _, _ = req("POST", "/internal/mediamtx/auth", {
            "action": "read", "path": sess["path"], "user": "viewer",
            "password": sess["view_key"]})
        assert st == 200, st
        st, _, _ = req("POST", "/internal/mediamtx/auth", {
            "action": "read", "path": sess["path"], "user": "viewer",
            "password": "wrong"})
        assert st == 401, st
        st, _, _ = req("POST", "/internal/mediamtx/auth", {
            "action": "publish", "path": sess["path"],
            "user": "viewer", "password": sess["view_key"]})
        assert st == 401, st
        # input: drag + combo + text reach agent with real coords
        st, _, body = req("POST", "/admin/api/remote/input", {
            "session_id": sess["session_id"], "events": [
                {"type": "down", "button": "left", "nx": 0.5, "ny": 0.5},
                {"type": "move", "nx": 0.75, "ny": 0.25},
                {"type": "up", "button": "left", "nx": 0.75, "ny": 0.25},
                {"type": "key_down", "key": "Control"},
                {"type": "text", "text": "hi"},
            ]}, cookie, csrf)
        assert st == 200, body
        time.sleep(0.3)
        inputs = [p for m, p in RECEIVED if m == "remote_input"]
        assert inputs and inputs[-1]["events"][0]["x"] == 1280, inputs
        assert inputs[-1]["events"][1]["x"] == 1919, inputs
        # bad session denied
        st, _, _ = req("POST", "/admin/api/remote/input", {
            "session_id": "nope",
            "events": [{"type": "move", "nx": 0, "ny": 0}]}, cookie, csrf)
        assert st == 404, st
        # watch mode is enforced by the gateway, not just the UI:
        # switch instantly, then a tampered frontend posting input
        # directly must be refused before it reaches the agent.
        st, _, body = req("POST", "/admin/api/remote/mode", {
            "session_id": sess["session_id"], "mode": "watch"},
            cookie, csrf)
        assert st == 200, body
        mode_res = json.loads(body)
        assert mode_res["mode"] == "watch", mode_res
        assert mode_res["session_id"] == sess["session_id"], mode_res
        assert mode_res["capability"] == "control", mode_res
        assert mode_res["mode_version"] == 2, mode_res
        assert mode_res["permission_enforced"] is True, mode_res
        sets = [p for m, p in RECEIVED if m == "stream_set"]
        assert sets and sets[-1]["mode"] == "watch", sets
        inputs_before = len(
            [p for m, p in RECEIVED if m == "remote_input"])
        st, _, body = req("POST", "/admin/api/remote/input", {
            "session_id": sess["session_id"], "events": [
                {"type": "down", "button": "left",
                 "nx": 0.5, "ny": 0.5},
                {"type": "text", "text": "bypass"}]}, cookie, csrf)
        assert st == 403, (st, body)
        time.sleep(0.3)
        assert len([p for m, p in RECEIVED
                    if m == "remote_input"]) == inputs_before
        # mixed release+press batch is refused as a whole
        st, _, _ = req("POST", "/admin/api/remote/input", {
            "session_id": sess["session_id"], "events": [
                {"type": "key_up", "key": "a"},
                {"type": "key_down", "key": "b"}]}, cookie, csrf)
        assert st == 403, st
        # pure safety releases still pass so keys cannot stick
        st, _, body = req("POST", "/admin/api/remote/input", {
            "session_id": sess["session_id"], "events": [
                {"type": "key_up", "key": "a"},
                {"type": "up", "button": "left",
                 "nx": 0.5, "ny": 0.5}]}, cookie, csrf)
        assert st == 200, body
        # bad mode rejected; switch back restores input instantly
        st, _, _ = req("POST", "/admin/api/remote/mode", {
            "session_id": sess["session_id"], "mode": "bogus"},
            cookie, csrf)
        assert st == 400, st
        st, _, body = req("POST", "/admin/api/remote/mode", {
            "session_id": sess["session_id"], "mode": "control"},
            cookie, csrf)
        assert st == 200, body
        mode_res = json.loads(body)
        assert mode_res["mode"] == "control", mode_res
        assert mode_res["session_id"] == sess["session_id"], mode_res
        assert mode_res["mode_version"] == 3, mode_res
        st, _, body = req("POST", "/admin/api/remote/input", {
            "session_id": sess["session_id"], "events": [
                {"type": "move", "nx": 0.1, "ny": 0.1}]}, cookie, csrf)
        assert st == 200, body
        # lag feedback reaches agent; bad action rejected
        st, _, body = req("POST", "/admin/api/remote/feedback", {
            "session_id": sess["session_id"], "action": "downgrade",
            "lag_ms": 320}, cookie, csrf)
        assert st == 200, body
        assert json.loads(body)["transport"] == "tcp", body
        fb = [p for m, p in RECEIVED if m == "stream_feedback"]
        assert fb and fb[-1] == {"action": "downgrade", "lag_ms": 320}, fb
        st, _, _ = req("POST", "/admin/api/remote/feedback", {
            "session_id": sess["session_id"], "action": "nope"},
            cookie, csrf)
        assert st == 400, st
        st, _, _ = req("POST", "/admin/api/remote/feedback", {
            "session_id": "nope", "action": "stall"}, cookie, csrf)
        assert st == 404, st
        # stop: keys die
        st, _, body = req("POST", "/admin/api/remote/stop",
                          {"session_id": sess["session_id"]},
                          cookie, csrf)
        assert st == 200, body
        st, _, _ = req("POST", "/internal/mediamtx/auth", {
            "action": "read", "path": sess["path"], "user": "viewer",
            "password": sess["view_key"]})
        assert st == 401, st
        tun.close()
        time.sleep(0.3)
        dead = ws_connect("/remote-tunnel")
        ws_send(dead, {"type": "tunnel_hello",
                       "session_id": sess["session_id"],
                       "publish_key": rec["publish_key"],
                       "path": sess["path"]})
        assert ws_recv(dead)["type"] == "error"
        dead.close()
        audit = (TMP / "audit.log").read_text()
        assert "remote_start" in audit and "remote_stop" in audit
        assert "remote_mode" in audit, audit
        assert "remote_input_denied" in audit, audit
        assert "bypass" not in audit, audit
        assert "relay443" in audit and "remote_tunnel_open" in audit
        assert "remote_tunnel_denied" in audit
        stop.set()
        sock.close()
        print("REMOTE DESKTOP TESTS PASSED")
    finally:
        proc.terminate()
        try:
            print(proc.stdout.read()[-1500:])
        except Exception:
            pass


if __name__ == "__main__":
    main()
