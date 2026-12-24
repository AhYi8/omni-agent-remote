#!/usr/bin/env python3
"""Tests for asynchronous `dsh prompt` dispatch (client + gateway)."""
import http.server
import json
import re
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

import agent  # noqa: E402
import gateway_http_mcp  # noqa: E402
import gateway_tools  # noqa: E402


def _start_mock_dsh_server(delay_sec=1.0):
    received = []
    done = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format, *args):
            return

        def do_GET(self):
            body = json.dumps({"ok": True, "path": self.path}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_POST(self):
            length = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(length)
            received.append({
                "path": self.path,
                "api_key": self.headers.get("X-API-Key"),
                "body": json.loads(raw.decode("utf-8")),
            })
            time.sleep(delay_sec)
            body = json.dumps({"done": True}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            done.set()

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port, received, done


def test_agent_py_prompt_is_async_and_non_blocking():
    srv, port, received, done = _start_mock_dsh_server(delay_sec=1.0)
    old_cfg = dict(agent.CONFIG)
    try:
        agent.CONFIG["dsh_url"] = f"http://127.0.0.1:{port}"
        agent.CONFIG["dsh_api_key"] = "test-key"

        t0 = time.monotonic()
        res = agent.do_dsh({
            "action": "prompt",
            "session_id": "sess-123",
            "message": "run long task",
        })
        elapsed = time.monotonic() - t0
        assert elapsed < 0.5, f"prompt blocked main thread for {elapsed:.2f}s"
        assert res["isError"] is False
        payload = json.loads(res["content"][0]["text"])
        assert payload["ok"] is True
        assert payload["status"] == "accepted"
        assert payload["async"] is True
        assert payload["session_id"] == "sess-123"
        assert payload["job_id"]

        # While the prompt is still running on the background thread,
        # synchronous read/status calls must succeed immediately.
        status_res = agent.do_dsh({"action": "status"})
        assert status_res["isError"] is False
        status_data = json.loads(status_res["content"][0]["text"])
        assert status_data["path"] == "/api/v1/system/status"

        # Background POST must actually complete.
        assert done.wait(timeout=5.0), "background prompt POST never finished"
        assert len(received) == 1
        assert received[0]["path"] == "/api/v1/sessions/sess-123/prompt-stream"
        assert received[0]["api_key"] == "test-key"
        assert received[0]["body"] == {"prompt": "run long task"}

        # Wait briefly for finally block to record completion.
        deadline = time.monotonic() + 2.0
        while time.monotonic() < deadline:
            with agent._dsh_jobs_lock:
                st = agent._dsh_jobs.get(payload["job_id"], {}).get("status")
            if st == "done":
                break
            time.sleep(0.05)
        with agent._dsh_jobs_lock:
            assert agent._dsh_jobs[payload["job_id"]]["status"] == "done"
    finally:
        agent.CONFIG.clear()
        agent.CONFIG.update(old_cfg)
        srv.shutdown()
        srv.server_close()


def test_agent_py_prompt_validation():
    old_cfg = dict(agent.CONFIG)
    try:
        agent.CONFIG["dsh_url"] = "http://127.0.0.1:1"
        agent.CONFIG["dsh_api_key"] = "test-key"
        for bad in (
            {"action": "prompt", "message": "hi"},
            {"action": "prompt", "session_id": "s1"},
            {"action": "prompt", "session_id": "", "message": ""},
        ):
            try:
                agent.do_dsh(bad)
                raise AssertionError(f"expected RuntimeError for {bad}")
            except RuntimeError:
                pass
    finally:
        agent.CONFIG.clear()
        agent.CONFIG.update(old_cfg)


def test_agent_ps1_async_prompt_and_isolation():
    agent_ps1 = (ROOT / "agent.ps1").read_bytes()
    assert all(b < 128 for b in agent_ps1), "agent.ps1 must stay pure ASCII"
    text = agent_ps1.decode("ascii")
    # Version-agnostic: source of truth is agent-src/01-header.ps1;
    # generated agent.ps1 must carry the same version (catches a bump
    # without rebuild) and never regress below the floor this feature
    # shipped in. Normal release bumps need no test edit.
    _hdr = (ROOT / "agent-src" / "01-header.ps1").read_text(encoding="utf-8")
    _m = re.search(r"\$script:ClientVersion = '(\d+)\.(\d+)\.(\d+)'", _hdr)
    assert _m, "ClientVersion assignment not found in agent-src header"
    assert tuple(map(int, _m.groups())) >= (0, 6, 25), _m.group(0)
    assert f"$script:ClientVersion = '{'.'.join(_m.groups())}'" in text
    assert "function Cleanup-DshJobs" in text
    assert "function Start-DshPromptAsync" in text
    assert "status = 'accepted'" in text
    assert "async = $true" in text
    assert "$rs = [runspacefactory]::CreateRunspace()" in text

    # Ensure the isolated runspace scriptblock never touches $Ws or $script:*.
    m = re.search(
        r"\[void\]\$ps\.AddScript\(\{(.*?)\}\)\.AddArgument",
        text,
        re.DOTALL,
    )
    assert m, "AddScript block not found in Start-DshPromptAsync"
    script_body = m.group(1)
    assert "$Ws" not in script_body, "background runspace must not touch $Ws"
    assert "$script:" not in script_body, "background runspace must not touch $script:*"


def test_gateway_dsh_prompt_async_and_legacy_timeout():
    class FakeAgent:
        os = "windows"

        def __init__(self, mode):
            self.mode = mode
            self.calls = []

        def call(self, method, params=None, timeout=180):
            self.calls.append((method, params, timeout))
            if self.mode == "async":
                return {
                    "content": [{
                        "type": "text",
                        "text": json.dumps({
                            "ok": True,
                            "status": "accepted",
                            "async": True,
                            "job_id": "abcd1234",
                            "session_id": "sess-9",
                        }),
                    }],
                    "isError": False,
                }
            if self.mode == "legacy_timeout":
                raise RuntimeError("host lenovo timed out")
            if self.mode == "legacy_sync":
                return {
                    "content": [{"type": "text", "text": '{"reply":"old sync"}'}],
                    "isError": False,
                }
            raise AssertionError(f"unexpected mode {self.mode}")

    class DummyAudit:
        def append(self, *a, **kw):
            return None
        def log(self, *a, **kw):
            return None
        def write(self, *a, **kw):
            return None

    class DummyHandler(gateway_http_mcp.McpRoutes):
        def __init__(self, fake_agent):
            self._fake = fake_agent
            self.audit = DummyAudit()
            self.cfg = {"readonly": False}
            self.registry = None
            self.guard = None
            self.sent = []

        def _agent(self, host_name=None):
            return self._fake

        def _check_group(self, token, name):
            return True

        def _host_allowed(self, token, host_name):
            return True

        def _send_json(self, status, obj):
            self.sent.append((status, obj))

        def _rpc_error(self, req_id, code, message, status=200):
            self.sent.append((status, {"error": {"code": code, "message": message}}))

    token = {"name": "test-tok", "scope": "full"}

    def run_dsh(mode, args):
        fake = FakeAgent(mode)
        h = DummyHandler(fake)
        h._tools_call(1, {"name": "dsh", "arguments": args}, token, "127.0.0.1", "lenovo")
        assert h.sent and h.sent[0][0] == 200, h.sent
        return fake.calls, h.sent[0][1]["result"]

    calls, res = run_dsh("async", {"action": "prompt", "session_id": "sess-9", "message": "go"})
    assert calls[0][2] == 30
    assert res["isError"] is False
    assert "已派活给 DSH" in res["content"][0]["text"]
    assert "abcd1234" in res["content"][0]["text"]
    assert "sess-9" in res["content"][0]["text"]

    calls, res = run_dsh("legacy_timeout", {"action": "prompt", "session_id": "sess-9", "message": "go"})
    assert calls[0][2] == 30
    assert res["isError"] is False
    assert "0.6.17" in res["content"][0]["text"]
    assert "dsh action=read/stats/todos" in res["content"][0]["text"]

    calls, res = run_dsh("legacy_sync", {"action": "prompt", "session_id": "sess-9", "message": "go"})
    assert res["content"][0]["text"] == '{"reply":"old sync"}'

    calls, _ = run_dsh("legacy_sync", {"action": "read", "session_id": "sess-9"})
    assert calls[0][2] == 60

    dsh_tool = next(t for t in gateway_tools.LOCAL_TOOLS if t["name"] == "dsh")
    assert "asynchronously" in dsh_tool["description"]

if __name__ == "__main__":
    test_agent_py_prompt_is_async_and_non_blocking()
    test_agent_py_prompt_validation()
    test_agent_ps1_async_prompt_and_isolation()
    test_gateway_dsh_prompt_async_and_legacy_timeout()
    print("test_dsh_async: all checks passed")
