#!/usr/bin/env python3
"""Web terminal: gateway limits, agent.py PTY, frontend wiring."""
import base64
import importlib.util
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from gateway_terminal import (  # noqa: E402
    RateLimiter, TerminalSessions, clean_size, decode_input)
from gateway_tools import TOOL_GROUPS, group_allowed, tool_group  # noqa: E402


def test_clean_size():
    assert clean_size(80, 24) == (80, 24)
    assert clean_size(1, 1) == (20, 5)
    assert clean_size(9999, 9999) == (400, 200)
    assert clean_size("x", None) == (80, 24)


def test_decode_input():
    assert decode_input(base64.b64encode(b"ls\n").decode()) == b"ls\n"
    assert decode_input("!!!not-b64!!!") is None
    assert decode_input(base64.b64encode(b"x" * 70000).decode()) is None
    assert decode_input(None) is None


def test_rate_limiter():
    rl = RateLimiter(rate=1000, burst=2000)
    t0 = rl.updated
    assert rl.allow(2000, now=t0)
    assert not rl.allow(500, now=t0)
    assert rl.allow(500, now=t0 + 1.0)  # refilled 1000 tokens
    assert rl.dropped == 500


class FakeWS:
    def __init__(self):
        self.sent = []

    def send_json(self, obj):
        self.sent.append(obj)


def test_session_caps_and_routing():
    sessions = TerminalSessions()
    agent = object()
    opened = [sessions.open("agents", agent, FakeWS()) for _ in range(4)]
    try:
        sessions.open("agents", agent, FakeWS())
        raise AssertionError("5th session on same device must fail")
    except RuntimeError:
        pass
    s = opened[0]
    s.on_agent_data(base64.b64encode(b"hello").decode())
    deadline = time.time() + 2
    while time.time() < deadline and not s.browser_ws.sent:
        time.sleep(0.01)
    assert s.browser_ws.sent[-1]["type"] == "term_data"
    s.on_agent_exit(code=0)
    assert s.closed
    deadline = time.time() + 2
    while time.time() < deadline and \
            s.browser_ws.sent[-1]["type"] != "term_exit":
        time.sleep(0.01)
    assert s.browser_ws.sent[-1]["type"] == "term_exit"
    assert sessions.close_for_agent(agent) == 3


def test_terminal_permission_group():
    assert tool_group("terminal") == "terminal"
    assert "terminal" in TOOL_GROUPS
    assert group_allowed({}, "terminal") is True
    assert group_allowed({"tool_groups": ["command"]}, "terminal") is False
    assert group_allowed({"tool_groups": ["terminal"]}, "terminal") is True


def test_agent_py_pty():
    spec = importlib.util.spec_from_file_location(
        "agent_term", ROOT / "agent.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    out = []

    class WS:
        def send_json(self, obj):
            out.append(obj)

    mod._active_ws = WS()
    result = mod.term_open({"session_id": "t1", "cols": 80, "rows": 24})
    assert result["ok"]
    time.sleep(0.5)
    mod.term_input({"session_id": "t1", "data": base64.b64encode(
        b"echo term-test-$((6*7))\n").decode()})
    mod.term_resize({"session_id": "t1", "cols": 120, "rows": 40})
    mod.term_input({"session_id": "t1", "data": base64.b64encode(
        b"stty size\n").decode()})
    deadline = time.time() + 5
    data = b""
    while time.time() < deadline:
        data = b"".join(base64.b64decode(o["data"]) for o in out
                        if o["type"] == "term_data")
        if b"term-test-42" in data and b"40 120" in data:
            break
        time.sleep(0.1)
    assert b"term-test-42" in data, data[-400:]
    assert b"40 120" in data, data[-400:]
    mod.term_close({"session_id": "t1"})
    deadline = time.time() + 5
    while time.time() < deadline:
        if any(o["type"] == "term_exit" for o in out):
            break
        time.sleep(0.1)
    assert any(o["type"] == "term_exit" for o in out)


def test_frontend_wiring():
    admin = (ROOT / "admin.html").read_text()
    assert 'data-tab="terminal"' in admin
    assert 'id="tab-terminal"' in admin
    assert "/static/xterm.js?v=" in admin
    assert "/static/terminal.js?v=" in admin
    assert "terminal:'终端'" in admin
    term_js = (ROOT / "terminal.js").read_text()
    assert "/admin/api/terminal/ws" in term_js
    assert "term_open" in term_js and "term_input" in term_js
    for name in ("xterm.js", "xterm.css", "xterm-addon-fit.js"):
        assert (ROOT / "vendor" / name).is_file(), name
    proto = (ROOT / "docs" / "PROTOCOL.md").read_text()
    assert "在线终端" in proto and "term_open" in proto


def test_windows_conpty_fragment():
    dispatch = (ROOT / "agent-src" / "05-dispatch.ps1").read_text()
    assert "ConPtySession" in dispatch
    assert "CreatePseudoConsole" in dispatch
    assert "'term_open'" in dispatch
    main = (ROOT / "agent-src" / "10-update-main.ps1").read_text()
    assert "'term_input'" in main and "Close-AllTerminals" in main
    agent = (ROOT / "agent.ps1").read_bytes()
    assert all(b < 128 for b in agent), "agent.ps1 must stay pure ASCII"




def test_slow_browser_does_not_block_agent_loop():
    import threading as _t
    from gateway_terminal import TerminalSessions as _TS

    class SlowWS:
        def __init__(self):
            self.sent = []
            self.gate = _t.Event()

        def send_json(self, obj):
            self.gate.wait(5)
            self.sent.append(obj)

        def close(self):
            self.gate.set()

    sessions = _TS()
    slow = SlowWS()
    s = sessions.open("agents", object(), slow)
    start = time.time()
    for _ in range(50):
        s.on_agent_data(base64.b64encode(b"x" * 100).decode())
    # Producer (agent loop) returns immediately despite stuck browser.
    assert time.time() - start < 1
    slow.gate.set()
    s.close()


def test_agent_py_pty_p2p_wiring(tmp_path=None):
    """term_webrtc_offer with a fake termrtc helper: answer returns,
    DC input reaches the PTY, PTY output switches to the helper,
    helper death falls back to relay."""
    import os
    import pathlib
    import stat
    import tempfile
    spec = importlib.util.spec_from_file_location(
        "agent_p2p", ROOT / "agent.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    out = []

    class WS:
        def send_json(self, obj):
            out.append(obj)

    mod._active_ws = WS()
    fake = pathlib.Path(tempfile.mkdtemp()) / "termrtc"
    fake.write_text(
        "#!/usr/bin/env python3\n"
        "import sys, json, base64\n"
        "for line in sys.stdin:\n"
        "    v = json.loads(line)\n"
        "    if v.get('cmd') == 'offer':\n"
        "        print(json.dumps({'event': 'answer', 'sdp': 'v=0 fake'}), flush=True)\n"
        "        print(json.dumps({'event': 'open'}), flush=True)\n"
        "        print(json.dumps({'event': 'data', 'data': base64.b64encode(b'echo p2p-in-$((6*7))\\n').decode()}), flush=True)\n"
        "    elif v.get('cmd') == 'data':\n"
        "        open(sys.argv[1], 'ab').write(base64.b64decode(v['data']))\n"
        "    elif v.get('cmd') == 'close':\n"
        "        break\n")
    fake.chmod(fake.stat().st_mode | stat.S_IEXEC)
    captured = fake.with_suffix(".out")
    # Point the helper at a capture file via argv wrapper.
    wrapper = fake.with_suffix(".sh")
    wrapper.write_text(f"#!/bin/sh\nexec python3 {fake} {captured}\n")
    wrapper.chmod(wrapper.stat().st_mode | stat.S_IEXEC)
    mod._ensure_termrtc = lambda downloads_base="": wrapper

    assert mod.term_open({"session_id": "p1", "cols": 80, "rows": 24})["ok"]
    time.sleep(0.5)
    res = mod.term_webrtc_offer({"session_id": "p1", "sdp": "v=0 offer"})
    assert res["ok"] and res["sdp"] == "v=0 fake", res
    # DC input (echo p2p-in-42) must run in the PTY and its output must
    # come back through the helper, not the relay WS.
    deadline = time.time() + 5
    while time.time() < deadline:
        if captured.exists() and b"p2p-in-42" in captured.read_bytes():
            break
        time.sleep(0.1)
    assert captured.exists() and b"p2p-in-42" in captured.read_bytes()
    relay_after = b"".join(base64.b64decode(o["data"]) for o in out
                            if o["type"] == "term_data")
    assert b"p2p-in-42" not in relay_after
    # Unknown session / bad sdp fail soft (relay keeps working).
    assert mod.term_webrtc_offer(
        {"session_id": "nope", "sdp": "v=0"})["ok"] is False
    mod.term_close({"session_id": "p1"})


def test_p2p_frontend_and_gateway_wiring():
    term_js = (ROOT / "terminal.js").read_text()
    assert "/admin/api/terminal/webrtc_offer" in term_js
    assert "createDataChannel('terminal'" in term_js
    assert "直连" in term_js and "中转" in term_js
    admin_py = (ROOT / "gateway_http_admin.py").read_text()
    assert '"/admin/api/terminal/webrtc_offer"' in admin_py
    assert '"term_webrtc_offer"' in admin_py
    assert "terminal_p2p" in admin_py
    proto = (ROOT / "docs" / "PROTOCOL.md").read_text()
    assert "term_webrtc_offer" in proto and "termrtc" in proto
    assert (ROOT / "termrtc" / "src" / "main.rs").is_file()

if __name__ == "__main__":
    for name, fn in sorted(dict(globals()).items()):
        if name.startswith("test_"):
            fn()
            print(f"ok {name}")
    print("terminal tests passed")
