#!/usr/bin/env python3
"""Task 8: gateway RPC reliability.

Covers agent.py concurrent dispatch (fast lane, bounded queue,
deadline expiry), gateway deadline_ms + tools cache behaviour,
tools/list skipping desktop fetch for linux/bound tokens, hostname
refresh on attach, and system_info on Linux.
"""
import base64
import importlib.util
import json
import queue
import re
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))


def load_agent():
    spec = importlib.util.spec_from_file_location(
        "agent_under_test", ROOT / "agent.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeWs:
    def __init__(self):
        self.sent = []
        self.lock = threading.Lock()

    def send_json(self, obj):
        with self.lock:
            self.sent.append(obj)

    def wait_for(self, req_id, timeout=10):
        deadline = time.time() + timeout
        while time.time() < deadline:
            with self.lock:
                for m in self.sent:
                    if m.get("id") == req_id:
                        return m
            time.sleep(0.02)
        raise AssertionError(f"no reply for id={req_id}: {self.sent}")


def test_agent_fast_lane_and_concurrency():
    agent = load_agent()
    # Version-agnostic: well-formed X.Y.Z, never below the floor this
    # feature shipped in (0.2.8); release bumps need no test edit.
    assert re.fullmatch(r"\d+\.\d+\.\d+", agent.CLIENT_VERSION), \
        agent.CLIENT_VERSION
    assert tuple(map(int, agent.CLIENT_VERSION.split("."))) >= (0, 2, 8), \
        agent.CLIENT_VERSION
    assert agent.RPC_WORKERS >= 2 and agent.RPC_QUEUE_MAX >= 1
    agent._rpc_start()
    ws = FakeWs()
    t0 = time.time()
    # Long exec occupies one pool worker for ~3s.
    assert agent.rpc_submit(ws, {
        "id": 1, "method": "exec",
        "params": {"command": "sleep 3; echo long-done", "timeout": 10},
        "deadline_ms": 30000})
    # gateway_status ping must not queue behind it.
    assert agent.rpc_submit(ws, {"id": 2, "method": "ping",
                                 "params": {}, "deadline_ms": 15000})
    pong = ws.wait_for(2, timeout=5)
    ping_secs = time.time() - t0
    assert pong["ok"] and pong["result"]["pong"], pong
    assert ping_secs < 1.5, f"ping took {ping_secs:.2f}s behind long exec"
    # A second short exec also runs concurrently, not serially.
    assert agent.rpc_submit(ws, {
        "id": 3, "method": "exec",
        "params": {"command": "pwd", "timeout": 10},
        "deadline_ms": 30000})
    pwd = ws.wait_for(3, timeout=5)
    assert pwd["ok"], pwd
    assert time.time() - t0 < 2.5, "short exec queued behind long exec"
    long_res = ws.wait_for(1, timeout=10)
    assert long_res["ok"] and "long-done" in json.dumps(long_res), long_res
    print(f"agent fast lane ok (ping {ping_secs:.2f}s during sleep 3)")


def test_agent_queue_full_and_expired():
    agent = load_agent()
    ws = FakeWs()
    # Bounded queue: full means immediate explicit rejection.
    saved = agent._rpc_queue
    agent._rpc_queue = queue.Queue(maxsize=1)
    agent._rpc_queue.put_nowait((ws, {"id": 90, "method": "exec"}, 0))
    try:
        assert agent.rpc_submit(ws, {"id": 91, "method": "exec",
                                     "params": {}}) is False
    finally:
        agent._rpc_queue = saved
    rejected = ws.wait_for(91, timeout=2)
    assert not rejected["ok"] and "queue full" in rejected["error"], rejected
    # Expired in queue: answered, never executed.
    marker = Path("/tmp/rpc-expired-marker")
    marker.unlink(missing_ok=True)
    agent._rpc_run(ws, {"id": 92, "method": "exec",
                        "params": {"command": f"touch {marker}"},
                        "deadline_ms": 1000},
                   queued_at=time.monotonic() - 5)
    expired = ws.wait_for(92, timeout=2)
    assert not expired["ok"] and "expired in queue" in expired["error"]
    assert not marker.exists(), "expired request must not execute"
    print("agent queue-full + deadline expiry ok")


def test_gateway_deadline_and_tools_cache():
    from gateway_hosts import AgentHost

    class CaptureWs:
        def __init__(self, host):
            self.host = host
            self.sent = []

        def send_json(self, obj):
            self.sent.append(obj)
            if obj.get("method") == "ping":
                threading.Thread(target=self.host.deliver, args=(
                    {"id": obj["id"], "ok": True,
                     "result": {"pong": True}},), daemon=True).start()

    host = AgentHost({"name": "agents", "id": "x"}, None, "linux")
    ws = CaptureWs(host)
    host.ws = ws
    assert host.call("ping", {}, timeout=15) == {"pong": True}
    assert ws.sent[0]["deadline_ms"] == 15000, ws.sent

    # tools(): short timeout, negative cache, stale cache fallback.
    class SilentWs:
        def send_json(self, obj):
            pass

    host.ws = SilentWs()
    t0 = time.time()
    try:
        host.tools(timeout=0.3)
        raise AssertionError("tools should time out")
    except RuntimeError as e:
        assert "tools_list timed out" in str(e), e
    assert time.time() - t0 < 2
    t0 = time.time()
    try:
        host.tools(timeout=0.3)
        raise AssertionError("negative cache should raise")
    except RuntimeError as e:
        assert "recently failed" in str(e), e
    assert time.time() - t0 < 0.5, "negative cache must answer at once"
    host.tools_cache = [{"name": "Click"}]
    host.tools_at = 0.0  # stale
    assert host.tools(timeout=0.3) == [{"name": "Click"}]
    print("gateway deadline_ms + tools cache ok")


def test_visible_tools_skips_desktop_fetch():
    from gateway_http_mcp import McpRoutes

    class ExplodingAgent:
        os = "linux"

        def tools(self, **kw):
            raise AssertionError("desktop tools must not be fetched")

    class FakeRegistry:
        lock = threading.Lock()
        online = {}

        def __init__(self, agent):
            self._agent = agent

        def agent_for_name(self, name):
            return {"name": name}, self._agent

        def default_device(self):
            return "lenovo"

        def status_list(self):
            return []

    routes = McpRoutes.__new__(McpRoutes)
    routes.registry = FakeRegistry(ExplodingAgent())
    # Bound to a linux device: no desktop RPC at all.
    t0 = time.time()
    tools = routes._visible_tools({"host": "agents"}, "agents")
    assert time.time() - t0 < 1
    names = {t["name"] for t in tools}
    assert "gateway_status" in names and "ssh_exec" in names, names
    assert "Click" not in names
    # Token without desktop group: skip even for a windows host.
    class WinAgent(ExplodingAgent):
        os = "windows"

    routes.registry = FakeRegistry(WinAgent())
    tools = routes._visible_tools(
        {"tool_groups": ["command", "system"]}, "lenovo")
    assert "gateway_status" in {t["name"] for t in tools}
    # allowed_tools with only local tools: skip too.
    tools = routes._visible_tools(
        {"allowed_tools": ["ssh_exec", "gateway_status"]}, "lenovo")
    assert {t["name"] for t in tools} == {"ssh_exec", "gateway_status"}
    print("tools/list desktop-skip ok")


def test_attach_refreshes_hostname():
    from gateway_hosts import HostRegistry

    reg = HostRegistry.__new__(HostRegistry)
    reg.lock = threading.Lock()
    reg.online = {}
    records = [{"id": "h1", "name": "agents", "hostname": "old-box",
                "username": "old", "os": "linux"}]
    reg.hosts = lambda: records
    reg._save = lambda path, recs: None

    class Cfg:
        hosts_file = "/dev/null"

    reg.cfg = Cfg()
    record = dict(records[0])
    reg.attach(record, object(), ["dsh"], "linux",
               hostname="new-box", username="evan")
    assert records[0]["hostname"] == "new-box", records
    assert records[0]["username"] == "evan", records
    assert records[0]["name"] == "agents", "device name must not change"
    print("hostname refresh on attach ok")


def test_system_info_linux():
    from gateway_tools import _MAC_SCRIPT

    params = base64.b64encode(json.dumps(
        {"_tool": "system_info"}).encode()).decode()
    script = _MAC_SCRIPT.replace("__PARAMS_B64__", params)
    out = subprocess.run([sys.executable, "-c", script],
                         capture_output=True, text=True, timeout=30)
    assert out.returncode == 0, out.stderr
    info = json.loads(out.stdout)
    assert info["hostname"], info
    if sys.platform.startswith("linux"):
        assert not info["os"].startswith("macOS"), info
        assert info["ram_total_gb"], info
    print(f"system_info ok: {info['os']}")


def test_powershell_dispatch():
    text = (ROOT / "agent.ps1").read_text(encoding="utf-8")
    # Version-agnostic: source of truth is agent-src/01-header.ps1;
    # generated agent.ps1 must carry the same version (catches a bump
    # without rebuild) and never regress below the floor this feature
    # shipped in. Normal release bumps need no test edit.
    _hdr = (ROOT / "agent-src" / "01-header.ps1").read_text(encoding="utf-8")
    _m = re.search(r"\$script:ClientVersion = '(\d+)\.(\d+)\.(\d+)'", _hdr)
    assert _m, "ClientVersion assignment not found in agent-src header"
    assert tuple(map(int, _m.groups())) >= (0, 6, 25), _m.group(0)
    assert f"$script:ClientVersion = '{'.'.join(_m.groups())}'" in text
    assert "function Dispatch-Request" in text
    assert "RpcMaxInFlight" in text
    assert "expired in queue" in text
    assert "queue full" in text
    assert "Dispatch-Request $ws $msg" in text
    # agent-src fragments stay pure ASCII (build_agent also checks).
    for frag in (ROOT / "agent-src").glob("*.ps1"):
        frag.read_bytes().decode("ascii")
    print("powershell dispatch static checks ok")


if __name__ == "__main__":
    test_agent_fast_lane_and_concurrency()
    test_agent_queue_full_and_expired()
    test_gateway_deadline_and_tools_cache()
    test_visible_tools_skips_desktop_fetch()
    test_attach_refreshes_hostname()
    test_system_info_linux()
    test_powershell_dispatch()
    print("RPC RELIABILITY TESTS PASSED")
