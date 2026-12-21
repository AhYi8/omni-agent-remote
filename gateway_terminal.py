"""Web terminal sessions: browser <-> gateway <-> agent PTY.

The terminal rides the existing agent WebSocket as term_* JSON frames
(see docs/PROTOCOL.md section 6) so no new port or inbound path is
needed on devices. This module owns the gateway-side session table
and the safety limits; transport lives in gateway_http_admin.
"""
import base64
import queue
import secrets
import threading
import time

MAX_SESSIONS_PER_DEVICE = 4
MAX_SESSIONS_TOTAL = 16
MAX_INPUT_BYTES = 64 * 1024          # one browser input frame
MAX_OUTPUT_CHUNK = 64 * 1024         # one agent output chunk (raw)
OUTPUT_RATE_BYTES = 8 * 1024 * 1024  # per session, sustained
OUTPUT_BURST_BYTES = 8 * 1024 * 1024
SEND_QUEUE_MAX = 256                 # browser-bound frames buffered
IDLE_TIMEOUT = 30 * 60               # seconds without browser input


def clean_size(cols, rows):
    try:
        cols = int(cols)
    except (TypeError, ValueError):
        cols = 80
    try:
        rows = int(rows)
    except (TypeError, ValueError):
        rows = 24
    return max(20, min(cols, 400)), max(5, min(rows, 200))


def decode_input(data_b64):
    """Browser input frame -> raw bytes, or None if invalid/oversized."""
    if not isinstance(data_b64, str) or len(data_b64) > MAX_INPUT_BYTES * 2:
        return None
    try:
        data = base64.b64decode(data_b64, validate=True)
    except Exception:
        return None
    if len(data) > MAX_INPUT_BYTES:
        return None
    return data


class RateLimiter:
    """Token bucket so a noisy terminal cannot starve heartbeats/RPCs
    sharing the agent WebSocket. Excess output is dropped and counted;
    the caller tells the browser once per drop episode."""

    def __init__(self, rate=OUTPUT_RATE_BYTES, burst=OUTPUT_BURST_BYTES):
        self.rate = rate
        self.burst = burst
        self.tokens = float(burst)
        self.updated = time.monotonic()
        self.dropped = 0

    def allow(self, nbytes, now=None):
        now = time.monotonic() if now is None else now
        self.tokens = min(self.burst,
                          self.tokens + (now - self.updated) * self.rate)
        self.updated = now
        if nbytes <= self.tokens:
            self.tokens -= nbytes
            return True
        self.dropped += nbytes
        return False


class TerminalSession:
    def __init__(self, session_id, device_name, agent, browser_ws):
        self.id = session_id
        self.device = device_name
        self.agent = agent
        self.browser_ws = browser_ws
        self.limiter = RateLimiter()
        self.created = time.time()
        self.last_input = time.time()
        self.closed = False
        self.channel = "relay"  # relay | p2p-signaled
        self._drop_notified = False
        # Agent-loop thread must never block on a slow browser: it also
        # carries RPC responses and heartbeats for the whole device.
        # A dedicated sender thread owns the browser socket; producers
        # only enqueue (bounded, drop-on-full with a notice).
        self._queue = queue.Queue(maxsize=SEND_QUEUE_MAX)
        self._sender = threading.Thread(target=self._send_loop,
                                        daemon=True)
        self._sender.start()

    def _send_loop(self):
        while not self.closed:
            try:
                obj = self._queue.get(timeout=1)
            except queue.Empty:
                continue
            if obj is None:
                return
            try:
                self.browser_ws.send_json(obj)
            except Exception:
                self.close()
                try:
                    self.browser_ws.close()
                except Exception:
                    pass
                return

    def send_browser(self, obj):
        try:
            self._queue.put_nowait(obj)
            return True
        except queue.Full:
            return False

    def on_agent_data(self, data_b64):
        if self.closed or not isinstance(data_b64, str):
            return
        approx = len(data_b64) * 3 // 4
        if approx > MAX_OUTPUT_CHUNK * 2:
            return
        if not self.limiter.allow(approx) or not self.send_browser(
                {"type": "term_data", "data": data_b64}):
            if not self._drop_notified:
                self._drop_notified = True
                self.send_browser({
                    "type": "term_notice",
                    "message": "输出太快，已丢弃一部分以免卡住连接"})
            return
        self._drop_notified = False

    def on_agent_exit(self, code=None, error=""):
        if self.closed:
            return
        try:
            self.send_browser({"type": "term_exit", "code": code,
                               "error": str(error or "")[:200]})
        except Exception:
            pass
        self.close()

    def close(self):
        if self.closed:
            return
        self.closed = True
        try:
            self._queue.put_nowait(None)
        except queue.Full:
            pass


class TerminalSessions:
    """Gateway-wide table; one browser WS owns one session."""

    def __init__(self):
        self.lock = threading.Lock()
        self.by_id = {}

    def open(self, device_name, agent, browser_ws):
        with self.lock:
            live = [s for s in self.by_id.values() if not s.closed]
            if len(live) >= MAX_SESSIONS_TOTAL:
                raise RuntimeError("终端会话太多了，先关掉几个再开")
            same = [s for s in live if s.device == device_name]
            if len(same) >= MAX_SESSIONS_PER_DEVICE:
                raise RuntimeError(
                    f"这台设备已经开了 {MAX_SESSIONS_PER_DEVICE} 个终端，先关掉一个")
            session_id = secrets.token_urlsafe(12)
            session = TerminalSession(session_id, device_name, agent,
                                      browser_ws)
            self.by_id[session_id] = session
            return session

    def get(self, session_id):
        with self.lock:
            return self.by_id.get(session_id)

    def remove(self, session_id):
        with self.lock:
            session = self.by_id.pop(session_id, None)
        if session:
            session.close()
        return session

    def close_for_agent(self, agent):
        with self.lock:
            doomed = [s for s in self.by_id.values()
                      if s.agent is agent and not s.closed]
            for s in doomed:
                self.by_id.pop(s.id, None)
        for s in doomed:
            s.on_agent_exit(error="设备已断开，终端会话结束")
        return len(doomed)
