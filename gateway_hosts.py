"""WebSocket agent hosts: PCs connect out and receive tool-call RPCs.

Split from gateway.py (step 5 modularization).
"""
import hashlib
import hmac
import urllib.request
import json
import secrets
import socket
import struct
import threading
import time
import uuid
from pathlib import Path

from gateway_common import STATE_LOCK, atomic_write_json, log


# ---------------------------------------------------------------------------
# WebSocket agent hosts (v2): PCs connect out to wss://<domain>/agent and
# receive tool-call RPCs over that connection. No reverse SSH tunnel and
# no sshd on the PC; only outbound 443 is needed.
# ---------------------------------------------------------------------------

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
WS_MAX_MESSAGE = 32 * 1024 * 1024


class WSConnection:
    """Minimal RFC6455 server-side connection over a hijacked socket."""

    def __init__(self, sock):
        self.sock = sock
        self.send_lock = threading.Lock()
        self.closed = False
        self._rbuf = b""
        try:
            # Terminal echo is tiny frames; Nagle + delayed ACK adds
            # 40-200ms per hop and feels like a stuck terminal.
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        except Exception:
            pass

    def _recv_exact(self, n):
        # Buffered so a socket timeout mid-frame does not desync the
        # stream: partial bytes stay in _rbuf for the next call.
        while len(self._rbuf) < n:
            chunk = self.sock.recv(max(65536, n - len(self._rbuf)))
            if not chunk:
                raise ConnectionError("socket closed")
            self._rbuf += chunk
        out, self._rbuf = self._rbuf[:n], self._rbuf[n:]
        return out

    def recv_message(self):
        """Return (opcode, payload bytes). Handles fragmentation/ping."""
        payload = b""
        msg_opcode = None
        while True:
            head = self._recv_exact(2)
            fin = head[0] & 0x80
            opcode = head[0] & 0x0F
            masked = head[1] & 0x80
            length = head[1] & 0x7F
            if length == 126:
                length = struct.unpack(">H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack(">Q", self._recv_exact(8))[0]
            if length > WS_MAX_MESSAGE:
                raise ConnectionError("message too large")
            mask = self._recv_exact(4) if masked else None
            data = self._recv_exact(length) if length else b""
            if mask and data:
                key = (mask * (len(data) // 4 + 1))[:len(data)]
                data = (int.from_bytes(data, "big")
                        ^ int.from_bytes(key, "big")).to_bytes(
                            len(data), "big")
            if opcode == 0x9:  # ping -> pong
                self._send_frame(0xA, data)
                continue
            if opcode == 0xA:  # pong
                continue
            if opcode == 0x8:  # close
                raise ConnectionError("client closed")
            if opcode in (0x1, 0x2):
                msg_opcode = opcode
                payload = data
            elif opcode == 0x0:
                payload += data
            if len(payload) > WS_MAX_MESSAGE:
                raise ConnectionError("message too large")
            if fin:
                return msg_opcode or 0x1, payload

    def _send_frame(self, opcode, data):
        if isinstance(data, str):
            data = data.encode()
        head = bytes([0x80 | opcode])
        n = len(data)
        if n < 126:
            head += bytes([n])
        elif n < 65536:
            head += bytes([126]) + struct.pack(">H", n)
        else:
            head += bytes([127]) + struct.pack(">Q", n)
        with self.send_lock:
            self.sock.sendall(head + data)

    def send_json(self, obj):
        self._send_frame(0x1, json.dumps(obj, ensure_ascii=False))

    def send_binary(self, data):
        self._send_frame(0x2, data)

    def close(self):
        self.closed = True
        try:
            self._send_frame(0x8, b"")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


class AgentHost:
    """One connected PC agent; RPC over its WebSocket."""

    def __init__(self, record, ws, os_name=None):
        self.record = record
        self.ws = ws
        self.os = os_name or record.get("os") or "windows"
        self.pending = {}
        self.lock = threading.Lock()
        self._id = 0
        self.tools_cache = None
        self.tools_at = 0.0
        self.tools_fail_at = 0.0
        self.connected_at = time.time()
        self.last_seen = time.time()
        self.stream_progress = None
        self.term_sessions = {}  # session_id -> TerminalSession

    def call(self, method, params=None, timeout=180):
        with self.lock:
            self._id += 1
            req_id = self._id
            event = threading.Event()
            self.pending[req_id] = (event, {})
        try:
            # deadline_ms lets the agent drop a request that sat in
            # its queue past our timeout instead of executing stale
            # work after we already gave up on it.
            self.ws.send_json({"type": "req", "id": req_id,
                               "method": method, "params": params or {},
                               "deadline_ms": int(timeout * 1000)})
        except Exception as e:
            with self.lock:
                self.pending.pop(req_id, None)
            raise RuntimeError(f"host {self.record['name']} send failed: {e}")
        if not event.wait(timeout):
            with self.lock:
                self.pending.pop(req_id, None)
            raise RuntimeError(
                f"host {self.record['name']} {method} timed out "
                f"after {timeout}s")
        with self.lock:
            _, box = self.pending.pop(req_id, (None, {}))
        if not box.get("ok"):
            raise RuntimeError(box.get("error", "agent error"))
        return box.get("result")

    def fail_all(self, error="host disconnected"):
        with self.lock:
            entries = list(self.pending.values())
        for event, box in entries:
            box["ok"] = False
            box["error"] = error
            event.set()

    def deliver(self, msg):
        if msg.get("type") in ("term_data", "term_exit"):
            self.last_seen = time.time()
            session = self.term_sessions.get(msg.get("session_id"))
            if session is not None:
                if msg["type"] == "term_data":
                    session.on_agent_data(msg.get("data"))
                else:
                    self.term_sessions.pop(session.id, None)
                    session.on_agent_exit(msg.get("code"),
                                          msg.get("error", ""))
            return
        req_id = msg.get("id")
        with self.lock:
            entry = self.pending.get(req_id)
        if entry:
            event, box = entry
            box.update(msg)
            event.set()
        self.last_seen = time.time()

    def tools(self, max_age=60, timeout=10):
        """Desktop tool list, cached; failures are cached briefly too.

        tools/list must answer in seconds: a slow or busy desktop
        agent gets a short timeout, a stale cache if we have one, and
        a 30s negative cache so every new MCP session does not pay
        the same timeout again.
        """
        now = time.time()
        if self.tools_cache is not None and now - self.tools_at < max_age:
            return self.tools_cache
        if now - self.tools_fail_at < 30:
            if self.tools_cache is not None:
                return self.tools_cache
            raise RuntimeError(
                f"host {self.record['name']} tools_list recently failed")
        try:
            result = self.call("tools_list", {}, timeout=timeout)
        except Exception:
            self.tools_fail_at = time.time()
            if self.tools_cache is not None:
                return self.tools_cache
            raise
        tools = result["tools"] if isinstance(result, dict) else result
        self.tools_cache = tools
        self.tools_at = time.time()
        self.tools_fail_at = 0.0
        return tools


class HostRegistry:
    """Persisted host records + enrollment codes + live connections."""

    def __init__(self, cfg, audit):
        self.cfg = cfg
        self.audit = audit
        self.lock = threading.Lock()
        self.online = {}  # host_id -> AgentHost

    # -- persistence ---------------------------------------------------
    def _load(self, path):
        try:
            return json.loads(Path(path).read_text())
        except Exception:
            return []

    def _save(self, path, records):
        with STATE_LOCK:
            atomic_write_json(path, records)

    def hosts(self):
        return self._load(self.cfg.hosts_file)

    def host_by_name(self, name):
        for h in self.hosts():
            if h["name"] == name:
                return h
        return None

    # -- enrollment ------------------------------------------------------
    def create_enroll_code(self, name_hint="", ttl=600):
        code = secrets.token_urlsafe(24)
        with self.lock:
            records = [r for r in self._load(self.cfg.enroll_file)
                       if r.get("expires", 0) > time.time()]
            records.append({
                "sha256": hashlib.sha256(code.encode()).hexdigest(),
                "name_hint": name_hint,
                "expires": time.time() + ttl,
                "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            })
            self._save(self.cfg.enroll_file, records)
        return code

    def redeem_enroll_code(self, code):
        digest = hashlib.sha256((code or "").encode()).hexdigest()
        with self.lock:
            records = self._load(self.cfg.enroll_file)
            kept, found = [], None
            for r in records:
                if (found is None and r.get("expires", 0) > time.time()
                        and hmac.compare_digest(digest, r.get("sha256", ""))):
                    found = r
                elif r.get("expires", 0) > time.time():
                    kept.append(r)
            self._save(self.cfg.enroll_file, kept)
            return found

    @staticmethod
    def clean_name(name):
        """Same sanitization register_host applies to device names."""
        base = "".join(c if c.isalnum() or c in "-_" else "-"
                       for c in (name or "").strip().lower())
        return base.strip("-")

    def register_host(self, name, hostname, username):
        base = self.clean_name(name or hostname) or "pc"
        with self.lock:
            records = self.hosts()
            taken = {h["name"] for h in records}
            name, i = base, 2
            while name in taken:
                name = f"{base}-{i}"
                i += 1
            credential = "lgh_" + secrets.token_urlsafe(32)
            record = {
                "id": uuid.uuid4().hex[:12],
                "name": name,
                "hostname": hostname or "",
                "username": username or "",
                "credential_sha256": hashlib.sha256(
                    credential.encode()).hexdigest(),
                "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                "last_seen": "",
            }
            records.append(record)
            self._save(self.cfg.hosts_file, records)
            return record, credential

    def authenticate(self, host_id, credential):
        digest = hashlib.sha256((credential or "").encode()).hexdigest()
        for h in self.hosts():
            if h["id"] == host_id and hmac.compare_digest(
                    digest, h.get("credential_sha256", "")):
                return h
        return None

    def revoke(self, name):
        with self.lock:
            records = self.hosts()
            target = [h for h in records if h["name"] == name]
            self._save(self.cfg.hosts_file,
                       [h for h in records if h["name"] != name])
            for h in target:
                agent = self.online.pop(h["id"], None)
                if agent:
                    agent.ws.close()
            return bool(target)

    # -- live connections --------------------------------------------------
    def update_services(self, name, services):
        with self.lock:
            records = self.hosts()
            for h in records:
                if h.get("name") == name:
                    h["services"] = services if isinstance(services, list) else []
            self._save(self.cfg.hosts_file, records)

    def attach(self, record, ws, services=None, os_name=None,
               hostname=None, username=None):
        os_name = os_name if os_name in ("macos", "windows", "linux") else \
            (record.get("os") or "windows")
        agent = AgentHost(record, ws, os_name)
        with self.lock:
            old = self.online.get(record["id"])
            self.online[record["id"]] = agent
            records = self.hosts()
            for h in records:
                if h["id"] == record["id"]:
                    h["last_seen"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
                    h["services"] = services if isinstance(services, list) else ([services] if services else [])
                    h["os"] = os_name
                    if hostname:
                        h["hostname"] = str(hostname)[:128]
                        record["hostname"] = h["hostname"]
                    if username:
                        h["username"] = str(username)[:128]
                        record["username"] = h["username"]
            self._save(self.cfg.hosts_file, records)
        if old:
            old.ws.close()
        return agent

    def detach(self, agent):
        agent.fail_all()
        with self.lock:
            if self.online.get(agent.record["id"]) is agent:
                self.online.pop(agent.record["id"], None)
        # persist last_seen
        try:
            with self.lock:
                records = self.hosts()
                for h in records:
                    if h["id"] == agent.record["id"]:
                        h["last_seen"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
                self._save(self.cfg.hosts_file, records)
        except Exception:
            pass

    def agent_for_name(self, name):
        record = self.host_by_name(name)
        if not record:
            return None, None
        with self.lock:
            return record, self.online.get(record["id"])

    # -- default device ----------------------------------------------------
    def default_device(self):
        try:
            rec = json.loads(Path(self.cfg.settings_file).read_text())
            return rec.get("default_device") or ""
        except Exception:
            return ""

    def settings(self):
        try:
            return json.loads(Path(self.cfg.settings_file).read_text())
        except Exception:
            return {}

    def save_settings(self, **kw):
        with STATE_LOCK:
            rec = self.settings()
            rec.update(kw)
            atomic_write_json(self.cfg.settings_file, rec)

    def set_default_device(self, name):
        self.save_settings(default_device=name)

    def webhook_url(self):
        return self.settings().get("webhook_url") or self.cfg.webhook_url

    def notify(self, event, **kw):
        url = self.webhook_url()
        if not url:
            return
        payload = {"event": event, "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                   **kw}

        def send():
            try:
                req = urllib.request.Request(
                    url, data=json.dumps(payload).encode(),
                    headers={"Content-Type": "application/json"})
                urllib.request.urlopen(req, timeout=10).read()
            except Exception as e:
                log(f"webhook failed: {e}")
        threading.Thread(target=send, daemon=True).start()

    def rename(self, old_name, new_name):
        """Rename a device, updating every name-based reference.

        Returns (ok, cleaned_new_name, error). References updated:
        hosts record, default_device setting, token "host" bindings.
        The live connection (keyed by host_id) is untouched; its
        in-memory record name is refreshed so logs/errors use the
        new name immediately.
        """
        cleaned = self.clean_name(new_name)
        if not cleaned:
            return False, "", "新名字不合法：只能用字母、数字、- 和 _"
        with self.lock:
            records = self.hosts()
            target = next((h for h in records
                           if h["name"] == old_name), None)
            if target is None:
                return False, "", "未知设备"
            if cleaned == old_name:
                return True, cleaned, ""
            if any(h["name"] == cleaned for h in records):
                return False, "", f"已经有设备叫「{cleaned}」了"
            target["name"] = cleaned
            self._save(self.cfg.hosts_file, records)
            agent = self.online.get(target["id"])
            if agent is not None:
                agent.record["name"] = cleaned
        if self.default_device() == old_name:
            self.set_default_device(cleaned)
        with STATE_LOCK:
            tokens = self.cfg.tokens()
            changed = False
            for t in tokens:
                if t.get("host") == old_name:
                    t["host"] = cleaned
                    changed = True
            if changed:
                atomic_write_json(self.cfg.tokens_file, tokens)
        return True, cleaned, ""

    def set_disabled(self, name, disabled):
        with self.lock:
            records = self.hosts()
            found = False
            for h in records:
                if h["name"] == name:
                    h["disabled"] = bool(disabled)
                    found = True
                    if disabled:
                        agent = self.online.pop(h["id"], None)
                        if agent:
                            agent.ws.close()
            if found:
                self._save(self.cfg.hosts_file, records)
            return found

    def status_list(self):
        out = []
        with self.lock:
            online = dict(self.online)
        for h in self.hosts():
            agent = online.get(h["id"])
            out.append({
                "id": h["id"], "name": h["name"],
                "hostname": h.get("hostname", ""),
                "username": h.get("username", ""),
                "created": h.get("created", ""),
                "last_seen": h.get("last_seen", ""),
                "online": agent is not None,
                "disabled": bool(h.get("disabled")),
                "services": h.get("services", []),
                "os": h.get("os") or "windows",
                "connected_sec": (round(time.time() - agent.connected_at)
                                  if agent else None),
            })
        return out
