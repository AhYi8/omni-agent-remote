#!/usr/bin/env python3
"""Multi-pane remote: gateway session policy.

Different devices in parallel, one pane per device (conflict is an
explicit 409, never a silent replace), global live cap 16, audit
carries device/session/pane, mode/watch independent per session.
"""
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from gateway_remote import (  # noqa: E402
    RemoteSessionConflict, RemoteSessionLimit, RemoteSessions,
    remote_session_allows_control)


class Cfg:
    def __init__(self, tmp, max_sessions=16, ttl=600):
        self.remote_sessions_file = str(Path(tmp) / "sessions.json")
        self.remote_session_ttl = ttl
        self.remote_max_sessions = max_sessions
        self.remote_rtsp_host = "127.0.0.1"
        self.remote_rtsp_port = 8554
        self.remote_whep_base = "/remote"


def test_parallel_devices_and_limit():
    with tempfile.TemporaryDirectory() as tmp:
        sessions = RemoteSessions(Cfg(tmp))
        recs = [sessions.create(f"pc{i}", f"host{i}",
                                pane_id=f"pane-{i}")
                for i in range(16)]
        assert len({r["id"] for r in recs}) == 16
        assert len({r["path"] for r in recs}) == 16
        assert len(sessions.list()) == 16
        try:
            sessions.create("pc16", "host16", pane_id="pane-16")
            raise AssertionError("17th session must hit the cap")
        except RemoteSessionLimit as e:
            assert e.limit == 16 and e.active == 16
        # Reopening an existing pane at the cap still works.
        again = sessions.create("pc0", "host0", pane_id="pane-0")
        assert again["id"] != recs[0]["id"]
        assert len(sessions.list()) == 16
    print("parallel devices + cap 16 ok")


def test_same_device_one_pane():
    with tempfile.TemporaryDirectory() as tmp:
        sessions = RemoteSessions(Cfg(tmp))
        first = sessions.create("lenovo", "h1", pane_id="pane-1")
        # Another pane for the same device: explicit conflict, the
        # first session is untouched (not silently replaced).
        try:
            sessions.create("lenovo", "h1", pane_id="pane-2")
            raise AssertionError("same device second pane must conflict")
        except RemoteSessionConflict as e:
            assert e.existing["id"] == first["id"]
            assert e.existing["pane_id"] == "pane-1"
        assert sessions.get(first["id"]) is not None
        # No pane_id (legacy frontend) also conflicts, not replaces.
        try:
            sessions.create("lenovo", "h1")
            raise AssertionError("legacy second start must conflict")
        except RemoteSessionConflict:
            pass
        # Same pane reopening replaces its own session.
        reopened = sessions.create("lenovo", "h1", pane_id="pane-1")
        assert reopened["id"] != first["id"]
        assert sessions.get(first["id"]) is None
        # Explicit replace recovers an orphan session.
        replaced = sessions.create("lenovo", "h1", pane_id="pane-9",
                                   replace=True)
        assert sessions.get(reopened["id"]) is None
        assert sessions.get(replaced["id"])["pane_id"] == "pane-9"
    print("same-device one-pane conflict/replace ok")


def test_mode_independent_per_session():
    with tempfile.TemporaryDirectory() as tmp:
        sessions = RemoteSessions(Cfg(tmp))
        a = sessions.create("pc-a", "ha", mode="watch",
                            pane_id="pane-1")
        b = sessions.create("pc-b", "hb", mode="control",
                            pane_id="pane-2")
        assert not remote_session_allows_control(sessions.get(a["id"]))
        assert remote_session_allows_control(sessions.get(b["id"]))
        # Switching A does not touch B's mode or version.
        rec, err = sessions.set_mode(a["id"], "control")
        assert err is None and rec["mode_version"] == 2
        b_now = sessions.get(b["id"])
        assert b_now["mode"] == "control" and b_now["mode_version"] == 1
        rec, err = sessions.set_mode(b["id"], "watch")
        assert err is None and rec["mode_version"] == 2
        assert sessions.get(a["id"])["mode"] == "control"
        # Watch capability ceiling is per session too.
        sessions.delete(a["id"])
        watch_only = sessions.create("pc-a", "ha", capability="watch",
                                     pane_id="pane-1")
        rec, err = sessions.set_mode(watch_only["id"], "control")
        assert err == "watch_capability" and rec["mode"] == "watch"
        assert sessions.get(b["id"])["capability"] == "control"
    print("mode/watch independent per session ok")


def test_expiry_frees_device_and_slot():
    with tempfile.TemporaryDirectory() as tmp:
        sessions = RemoteSessions(Cfg(tmp, max_sessions=1, ttl=600))
        first = sessions.create("lenovo", "h1", pane_id="pane-1")
        sessions.update(first["id"], expires_at=time.time() - 1)
        # Expired session no longer conflicts nor counts to the cap.
        second = sessions.create("lenovo", "h1", pane_id="pane-2")
        assert second["id"] != first["id"]
        assert len(sessions.list()) == 1
    print("expiry frees device/slot ok")


class FakeAgent:
    def __init__(self):
        self.calls = []
        self.stream_progress = None

    def call(self, method, params=None, timeout=180):
        self.calls.append((method, params))
        if method == "start_stream":
            return {"ok": True, "encoder": "libx264",
                    "channel": "direct", "fps": 60,
                    "bitrate_kbps": 2500, "real_w": 1920,
                    "real_h": 1080, "stream_w": 1920,
                    "stream_h": 1080, "tier": 0}
        if method == "stream_set":
            return {"ok": True, "mode_applied": True}
        if method == "stream_status":
            return {"ok": True, "streaming": True, "tier": 0}
        return {"ok": True}


class FakeRegistry:
    def __init__(self, names):
        self.agents = {n: FakeAgent() for n in names}

    def agent_for_name(self, name):
        if name not in self.agents:
            return None, None
        return ({"name": name, "id": f"id-{name}", "os": "windows"},
                self.agents[name])


class FakeAudit:
    def __init__(self):
        self.entries = []

    def write(self, entry):
        self.entries.append(entry)


def make_handler(tmp, names, max_sessions=16):
    from gateway_http_admin import AdminRoutes

    handler = AdminRoutes.__new__(AdminRoutes)
    handler.cfg = Cfg(tmp, max_sessions=max_sessions)
    handler.registry = FakeRegistry(names)
    handler.remote = RemoteSessions(handler.cfg)
    handler.audit = FakeAudit()
    handler.headers = {"Host": "gw.example",
                       "X-Forwarded-Proto": "https"}
    handler.sent = []
    handler._send_json = lambda code, obj, headers=None: \
        handler.sent.append((code, obj))
    return handler


def dispatch(handler, path, body):
    handler.sent.clear()
    handler._admin_dispatch("POST", path, body, "127.0.0.1", "sid")
    assert handler.sent, path
    return handler.sent[-1]


def test_http_multi_pane():
    with tempfile.TemporaryDirectory() as tmp:
        h = make_handler(tmp, ["lenovo", "macmini"], max_sessions=2)
        code, a = dispatch(h, "/admin/api/remote/start",
                           {"host": "lenovo", "pane_id": "pane-1",
                            "mode": "watch"})
        assert code == 200 and a["device"] == "lenovo", a
        assert a["pane_id"] == "pane-1" and a["active_sessions"] == 1
        assert a["session_limit"] == 2
        code, b = dispatch(h, "/admin/api/remote/start",
                           {"host": "macmini", "pane_id": "pane-2"})
        assert code == 200 and b["active_sessions"] == 2, b
        # Same device, another pane: 409 plain-language conflict.
        code, conflict = dispatch(h, "/admin/api/remote/start",
                                  {"host": "lenovo",
                                   "pane_id": "pane-3"})
        assert code == 409 and conflict["code"] == "device_conflict"
        assert conflict["existing_session_id"] == a["session_id"]
        assert "只能开一个分屏" in conflict["error"]
        # Cap reached for a third device.
        h.registry.agents["third"] = FakeAgent()
        code, limited = dispatch(h, "/admin/api/remote/start",
                                 {"host": "third", "pane_id": "pane-3"})
        assert code == 409 and limited["code"] == "session_limit"
        assert "上限 2" in limited["error"]
        # List shows both panes, no keys leak.
        code, listing = dispatch(h, "/admin/api/remote/list", {})
        assert code == 200 and listing["count"] == 2
        assert {s["device"] for s in listing["sessions"]} == \
            {"lenovo", "macmini"}
        assert all("view_key" not in s and "publish_key" not in s
                   for s in listing["sessions"])
        # Mode switch on A leaves B alone; audit carries device.
        code, mode = dispatch(h, "/admin/api/remote/mode",
                              {"session_id": a["session_id"],
                               "mode": "control"})
        assert code == 200 and mode["device"] == "lenovo"
        code, status_b = dispatch(h, "/admin/api/remote/status",
                                  {"session_id": b["session_id"]})
        assert status_b["mode"] == "control"
        assert status_b["mode_version"] == 1
        assert status_b["device"] == "macmini"
        events = {(e["event"], e.get("device")) for e in h.audit.entries}
        assert ("remote_start", "lenovo") in events
        assert ("remote_start", "macmini") in events
        assert ("remote_start_conflict", "lenovo") in events
        assert ("remote_start_limit", "third") in events
        assert ("remote_mode", "lenovo") in events
        assert all(e.get("session_id") for e in h.audit.entries
                   if e["event"] in ("remote_start", "remote_mode"))
        # Same-pane reopen replaces instead of conflicting.
        code, reopened = dispatch(h, "/admin/api/remote/start",
                                  {"host": "lenovo",
                                   "pane_id": "pane-1"})
        assert code == 200 and reopened["session_id"] != a["session_id"]
        code, listing = dispatch(h, "/admin/api/remote/list", {})
        assert listing["count"] == 2
    print("http multi-pane start/conflict/limit/list/audit ok")


if __name__ == "__main__":
    test_parallel_devices_and_limit()
    test_same_device_one_pane()
    test_mode_independent_per_session()
    test_expiry_frees_device_and_slot()
    test_http_multi_pane()
    print("MULTI-PANE TESTS PASSED")
