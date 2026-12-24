"""Remote-desktop session state and input-event cleaning.

Split from gateway.py (step 2 modularization); gateway.py re-exports
these names so existing imports keep working.
"""
import hmac
import json
import re
import secrets
import threading
import time
from pathlib import Path

from gateway_common import atomic_write_json, log


REMOTE_STREAM_W = 1920
REMOTE_STREAM_H = 1200
REMOTE_DIRECT_FPS, REMOTE_DIRECT_KBPS = 60, 2500
REMOTE_RELAY_FPS, REMOTE_RELAY_KBPS = 30, 1500
# Adaptive tiers (mirror agent.ps1 $script:StreamTiers): RustDesk-
# scale bitrates (desktop frames mostly repeat; 3-9Mbps only bought
# queueing delay). Adaptation drops bitrate first, then fps, driven
# by ffmpeg speed on the client and browser lag feedback via
# /admin/api/remote/feedback. Resolution is fixed per session.
REMOTE_TIERS = [
    {"tier": 0, "fps": 60, "bitrate_kbps": 2500},
    {"tier": 1, "fps": 60, "bitrate_kbps": 1800},
    {"tier": 2, "fps": 30, "bitrate_kbps": 1500},
    {"tier": 3, "fps": 30, "bitrate_kbps": 1000},
    {"tier": 4, "fps": 15, "bitrate_kbps": 800},
]


def remote_tier(tier):
    try:
        tier = int(tier)
    except (TypeError, ValueError):
        tier = 0
    return REMOTE_TIERS[max(0, min(tier, len(REMOTE_TIERS) - 1))]


def choose_remote_channel(direct_ok):
    """Direct RTSP when reachable; else 443 relay at reduced quality."""
    if direct_ok:
        return {"channel": "direct", "fps": REMOTE_DIRECT_FPS,
                "bitrate_kbps": REMOTE_DIRECT_KBPS}
    return {"channel": "relay443", "fps": REMOTE_RELAY_FPS,
            "bitrate_kbps": REMOTE_RELAY_KBPS}


REMOTE_MODES = ("control", "watch")


def normalize_remote_mode(value, default="control"):
    """Return 'control'/'watch'; unknown values fall back to default.

    Capability and current mode share this vocabulary: capability is
    the ceiling granted when the session was issued, mode is what the
    session may do right now. A watch-capability session can never
    raise its mode to control.
    """
    mode = str(value or "").strip().lower()
    if mode in REMOTE_MODES:
        return mode
    return default


def remote_session_mode(rec):
    """Effective mode of a session record (old records default control)."""
    if not isinstance(rec, dict):
        return "control"
    if normalize_remote_mode(rec.get("capability")) == "watch":
        return "watch"
    return normalize_remote_mode(rec.get("mode"))


def remote_session_allows_control(rec):
    return remote_session_mode(rec) == "control"


def remote_session_mode_version(rec):
    """Monotonic mode version within one session (starts at 1).

    Every actual mode switch increments it, so a reconnecting
    frontend can tell a stale response (older version, same
    session_id) from the current server state and ignore it.
    A new session restarts at 1; versions are only comparable
    together with their session_id.
    """
    if not isinstance(rec, dict):
        return 1
    try:
        return max(1, int(rec.get("mode_version") or 1))
    except (TypeError, ValueError):
        return 1


def remote_path(host_id):
    return "desktop-" + re.sub(r"[^A-Za-z0-9_-]", "-", str(host_id))


def map_remote_coord(nx, ny, real_w, real_h):
    """Normalized (0..1) video coords -> real screen pixels, clamped."""
    x = int(round(min(max(float(nx), 0.0), 1.0) * (real_w - 1)))
    y = int(round(min(max(float(ny), 0.0), 1.0) * (real_h - 1)))
    return x, y


REMOTE_KEY_ALLOW = {
    "Escape", "Tab", "Enter", "Backspace", "Delete", "Insert", "Home",
    "End", "PageUp", "PageDown", "ArrowUp", "ArrowDown", "ArrowLeft",
    "ArrowRight", "Shift", "Control", "Alt", "Meta", "CapsLock",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11",
    "F12", " ", "Space",
}


def clean_remote_events(events, real_w, real_h):
    """Validate browser input events; map coords to real pixels.

    Returns list of client events. Raises ValueError on bad input.
    Text is capped; keys are allowlisted (single chars pass as text).
    """
    if not isinstance(events, list) or not events or len(events) > 200:
        raise ValueError("events must be a list of 1..200")
    out = []
    for ev in events:
        if not isinstance(ev, dict):
            raise ValueError("bad event")
        kind = ev.get("type")
        if kind in ("move", "down", "up", "wheel"):
            try:
                x, y = map_remote_coord(ev["nx"], ev["ny"],
                                        real_w, real_h)
            except (KeyError, TypeError, ValueError):
                raise ValueError("bad coordinates")
            item = {"type": kind, "x": x, "y": y}
            if kind in ("down", "up"):
                button = ev.get("button", "left")
                if button not in ("left", "right", "middle"):
                    raise ValueError("bad button")
                item["button"] = button
            if kind == "wheel":
                item["delta_y"] = max(-2400, min(2400,
                                                 int(ev.get("delta_y", 0))))
                item["delta_x"] = max(-2400, min(2400,
                                                 int(ev.get("delta_x", 0))))
            if kind == "move" and out and out[-1]["type"] == "move":
                out[-1] = item  # coalesce moves only; down/up kept
            else:
                out.append(item)
        elif kind in ("key_down", "key_up"):
            key = str(ev.get("key", ""))
            if key not in REMOTE_KEY_ALLOW and len(key) != 1:
                raise ValueError(f"key not allowed: {key[:20]}")
            out.append({"type": kind, "key": key})
        elif kind == "text":
            text = str(ev.get("text", ""))
            if not text or len(text) > 2000:
                raise ValueError("bad text")
            out.append({"type": "text", "text": text})
        else:
            raise ValueError(f"unknown event type: {kind}")
    return out


REMOTE_MAX_SESSIONS_DEFAULT = 16


class RemoteSessionConflict(Exception):
    """Same device already has a live session in another pane."""

    def __init__(self, host_name, existing):
        super().__init__(
            f"device {host_name} already has a live remote session")
        self.host_name = host_name
        self.existing = dict(existing)


class RemoteSessionLimit(Exception):
    """Global live-session cap reached (multi-pane abuse guard)."""

    def __init__(self, limit, active):
        super().__init__(
            f"remote session limit reached ({active}/{limit})")
        self.limit = limit
        self.active = active


class RemoteSessions:
    """Remote-desktop sessions: random publish/view keys, expiry, audit
    hooks live in the handler. Persisted to state (keys at rest, like
    tokens, per owner choice); never in git."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.lock = threading.Lock()
        self.sessions = {}
        try:
            data = json.loads(Path(cfg.remote_sessions_file).read_text())
            if isinstance(data, dict):
                self.sessions = data
                for rec in self.sessions.values():
                    if isinstance(rec, dict):
                        rec["capability"] = normalize_remote_mode(
                            rec.get("capability"))
                        rec["mode"] = remote_session_mode(rec)
                        rec["mode_version"] = \
                            remote_session_mode_version(rec)
        except Exception:
            pass
        self._prune()

    def _save(self):
        try:
            atomic_write_json(self.cfg.remote_sessions_file, self.sessions)
        except Exception as e:
            log(f"remote sessions save failed: {e}")

    def _prune(self):
        now = time.time()
        dead = [k for k, v in self.sessions.items()
                if v.get("expires_at", 0) <= now]
        for k in dead:
            del self.sessions[k]
        if dead:
            self._save()

    @property
    def max_sessions(self):
        try:
            return max(1, min(64, int(getattr(
                self.cfg, "remote_max_sessions",
                REMOTE_MAX_SESSIONS_DEFAULT))))
        except (TypeError, ValueError):
            return REMOTE_MAX_SESSIONS_DEFAULT

    def create(self, host_name, host_id, mode="control",
               capability="control", pane_id="", replace=False):
        """Create a live session for one device/pane.

        Multi-pane rules: different devices run in parallel; the
        same device gets exactly one pane. A second pane for the
        same device raises RemoteSessionConflict instead of silently
        replacing (and breaking) the first pane. Reopening the same
        pane (same pane_id) or an explicit replace=True replaces
        that device's old session, which keeps single-pane reopen
        and orphan-session recovery working. The global live cap
        (default 16, the largest layout) raises RemoteSessionLimit.
        """
        pane_id = str(pane_id or "")[:64]
        with self.lock:
            self._prune()
            existing = [v for v in self.sessions.values()
                        if v.get("host") == host_name]
            if existing:
                replaceable = [
                    v for v in existing
                    if replace or (pane_id
                                   and v.get("pane_id") == pane_id)]
                if len(replaceable) != len(existing):
                    raise RemoteSessionConflict(host_name, existing[0])
                for v in replaceable:
                    self.sessions.pop(v["id"], None)
            if len(self.sessions) >= self.max_sessions:
                raise RemoteSessionLimit(
                    self.max_sessions, len(self.sessions))
            sid = secrets.token_urlsafe(24)
            capability = normalize_remote_mode(capability)
            mode = ("watch" if capability == "watch"
                    else normalize_remote_mode(mode))
            rec = {
                "id": sid, "host": host_name, "host_id": host_id,
                "pane_id": pane_id,
                "capability": capability, "mode": mode,
                "mode_version": 1,
                "path": remote_path(host_id),
                "publish_key": secrets.token_urlsafe(32),
                "view_key": secrets.token_urlsafe(32),
                "created_at": time.time(),
                "expires_at": time.time() + self.cfg.remote_session_ttl,
                "real_w": 0, "real_h": 0, "encoder": "",
                "channel": "", "fps": 0, "bitrate_kbps": 0,
            }
            self.sessions[sid] = rec
            self._save()
            return dict(rec)

    def list(self):
        """Live sessions, oldest first (copies; keys included --
        callers must not forward publish/view keys to browsers)."""
        with self.lock:
            self._prune()
            return [dict(v) for v in sorted(
                self.sessions.values(),
                key=lambda v: v.get("created_at", 0))]

    def get(self, sid):
        with self.lock:
            self._prune()
            rec = self.sessions.get(str(sid or ""))
            return dict(rec) if rec else None

    def update(self, sid, **kw):
        with self.lock:
            if sid in self.sessions:
                self.sessions[sid].update(kw)
                self._save()

    def set_mode(self, sid, mode):
        """Switch current mode within the granted capability.

        Returns (record, error). A watch-capability session asking for
        control is refused and left in watch; this is the server-side
        ceiling a tampered frontend cannot raise.
        """
        mode = normalize_remote_mode(mode, default="")
        if mode not in REMOTE_MODES:
            return None, "bad mode"
        with self.lock:
            self._prune()
            rec = self.sessions.get(str(sid or ""))
            if not rec:
                return None, "not_found"
            if (normalize_remote_mode(rec.get("capability")) == "watch"
                    and mode == "control"):
                return dict(rec), "watch_capability"
            if rec.get("mode") != mode:
                rec["mode"] = mode
                rec["mode_version"] = \
                    remote_session_mode_version(rec) + 1
            else:
                rec["mode_version"] = \
                    remote_session_mode_version(rec)
            self._save()
            return dict(rec), None

    def delete(self, sid):
        with self.lock:
            rec = self.sessions.pop(str(sid or ""), None)
            if rec:
                self._save()
            return rec

    def authorize(self, action, path, user, password):
        """MediaMTX HTTP auth callback check."""
        with self.lock:
            self._prune()
            for rec in self.sessions.values():
                if rec["path"] != path:
                    continue
                if action == "publish" and user == "publisher" and \
                        hmac.compare_digest(password, rec["publish_key"]):
                    return True
                if action in ("read", "playback") and user == "viewer" \
                        and hmac.compare_digest(password,
                                                rec["view_key"]):
                    return True
            return False


    def authorize_tunnel(self, session_id, publish_key, path):
        """443-relay tunnel hello check: session + publish key + path
        must all match one live session."""
        with self.lock:
            self._prune()
            rec = self.sessions.get(str(session_id or ""))
            if not rec or rec["path"] != path:
                return None
            if not hmac.compare_digest(str(publish_key or ""),
                                       rec["publish_key"]):
                return None
            return dict(rec)
