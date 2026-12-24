"""Config, audit log, bearer auth and admin sessions (split from gateway.py)."""
import hashlib
import hmac
import json
import os
import secrets
import threading
import time
from collections import defaultdict, deque
from pathlib import Path

from gateway_common import STATE_LOCK, atomic_write_json, log
from gateway_oauth import OAuthStore


class Config:
    def __init__(self, path=None):
        # Zero-config: no config file needed. Defaults come from the
        # environment; state lives in DATA_DIR (mount a volume there to
        # persist, or leave unmounted for an ephemeral instance).
        raw = {}
        if path and Path(path).exists():
            raw = json.loads(Path(path).read_text())
        data_dir = os.environ.get("DATA_DIR") or raw.get(
            "data_dir", "/state" if Path("/state").is_dir() else "./data")
        Path(data_dir).mkdir(parents=True, exist_ok=True)
        self.data_dir = data_dir
        self.listen_host = os.environ.get(
            "LISTEN_HOST", raw.get("listen_host", "0.0.0.0"))
        self.listen_port = int(os.environ.get(
            "LISTEN_PORT", raw.get("listen_port", 8766)))
        self.tokens_file = raw.get(
            "tokens_file", f"{data_dir}/tokens.json")
        self.audit_log = raw.get("audit_log", f"{data_dir}/audit.log")
        self.disabled_file = raw.get(
            "disabled_file", f"{data_dir}/DISABLED")
        self.allowed_origins = set(raw.get("allowed_origins", []))
        self.admin_file = raw.get("admin_file", f"{data_dir}/admin.json")
        self.admin_html = raw.get(
            "admin_html", str(Path(__file__).with_name("admin.html")))
        self.cert_path = raw.get("cert_path", "")
        self.public_url = raw.get("public_url", "")
        self.webhook_url = raw.get("webhook_url", "")
        # Remote desktop (MediaMTX). RTSP publish host defaults to the
        # Host header of the admin request; override when the publish
        # address differs from the admin domain.
        self.remote_rtsp_host = os.environ.get(
            "REMOTE_RTSP_HOST", raw.get("remote_rtsp_host", ""))
        self.remote_rtsp_port = int(os.environ.get(
            "REMOTE_RTSP_PORT", raw.get("remote_rtsp_port", 8554)))
        self.remote_whep_base = os.environ.get(
            "REMOTE_WHEP_BASE", raw.get("remote_whep_base", "/remote"))
        self.remote_session_ttl = int(os.environ.get(
            "REMOTE_SESSION_TTL", raw.get("remote_session_ttl", 7200)))
        # Multi-pane remote: cap on simultaneous live sessions
        # (16 = largest layout); same device still gets one pane.
        self.remote_max_sessions = max(1, min(64, int(os.environ.get(
            "REMOTE_MAX_SESSIONS",
            raw.get("remote_max_sessions", 16)))))
        # 443 relay: tunnel target is always the local MediaMTX RTSP
        # port (never client-chosen: not an arbitrary TCP proxy).
        self.remote_tunnel_target_host = os.environ.get(
            "REMOTE_TUNNEL_TARGET_HOST",
            raw.get("remote_tunnel_target_host", "127.0.0.1"))
        self.remote_tunnel_target_port = int(os.environ.get(
            "REMOTE_TUNNEL_TARGET_PORT",
            raw.get("remote_tunnel_target_port", self.remote_rtsp_port)))
        state_dir = str(Path(self.tokens_file).parent)
        self.hosts_file = raw.get("hosts_file", f"{state_dir}/hosts.json")
        self.enroll_file = raw.get("enroll_file", f"{state_dir}/enroll.json")
        self.settings_file = raw.get("settings_file",
                                     f"{state_dir}/settings.json")
        self.remote_sessions_file = raw.get(
            "remote_sessions_file", f"{state_dir}/remote_sessions.json")
        self.oauth_file = raw.get(
            "oauth_file", f"{state_dir}/oauth.json")
        self.admin_sessions_file = raw.get(
            "admin_sessions_file", f"{state_dir}/admin_sessions.json")
        base = Path(__file__).parent
        self.client_ps1 = raw.get("client_ps1", str(base / "agent.ps1"))
        self.install_ps1 = raw.get("install_ps1", str(base / "install.ps1"))
        self.uninstall_ps1 = raw.get("uninstall_ps1",
                                     str(base / "uninstall.ps1"))

    def tokens(self):
        try:
            return json.loads(Path(self.tokens_file).read_text())
        except Exception:
            return []


class Audit:
    def __init__(self, path):
        self.path = path
        self.lock = threading.Lock()

    def write(self, entry):
        if not self.path:
            return
        entry = {"ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"), **entry}
        with self.lock:
            try:
                with open(self.path, "a", encoding="utf-8") as f:
                    f.write(json.dumps(entry, ensure_ascii=False) + "\n")
            except Exception as e:
                log(f"audit write failed: {e}")


def summarize_args(tool, args):
    """Audit-safe arg summary: never log typed text / clipboard bodies."""
    if not isinstance(args, dict):
        return {}
    out = {}
    for k, v in args.items():
        if k in ("text", "content_base64", "message", "content") or (
                tool in ("Type", "Clipboard", "MultiEdit")
                and isinstance(v, str)):
            out[k] = f"<{len(str(v))} chars>"
        elif tool == "ssh_exec" and k == "command":
            out[k] = str(v)[:1000]
        elif isinstance(v, str):
            out[k] = v[:80] + ("…" if len(v) > 80 else "")
        elif isinstance(v, (int, float, bool)) or v is None:
            out[k] = v
        else:
            out[k] = f"<{type(v).__name__}>"
    return out


class AuthGuard:
    """Bearer-token auth with per-IP failure throttling."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.oauth = OAuthStore(cfg)
        self.failures = defaultdict(deque)
        self.lock = threading.Lock()
        self._touched = {}

    def _touch(self, name, now):
        # Persist last_used at most once a minute per token.
        if now - self._touched.get(name, 0) < 60:
            return
        self._touched[name] = now
        try:
            with STATE_LOCK:
                records = self.cfg.tokens()
                for rec in records:
                    if rec["name"] == name:
                        rec["last_used"] = time.strftime(
                            "%Y-%m-%dT%H:%M:%S%z", time.localtime(now))
                atomic_write_json(self.cfg.tokens_file, records)
        except Exception:
            pass

    def check(self, ip, header):
        """Return token record dict or None. Raises PermissionError if banned."""
        now = time.time()
        with self.lock:
            dq = self.failures[ip]
            while dq and dq[0] < now - 600:
                dq.popleft()
            if len(dq) >= 20:
                raise PermissionError("too many failed auth attempts")
        token = ""
        if header and header.lower().startswith("bearer "):
            token = header[7:].strip()
        if not token:
            # No credential presented: MCP clients probe this way to
            # discover OAuth metadata; don't count it as a failure.
            return None
        digest = hashlib.sha256(token.encode()).hexdigest()
        records = self.cfg.tokens()
        matched = None
        for rec in records:
            if hmac.compare_digest(digest, rec.get("sha256", "")):
                matched = rec
                break
        if matched is None:
            # OAuth access token: resolve to its bound gateway token so
            # scope/device/tool restrictions and revocation still apply.
            grant = self.oauth.lookup_access(token)
            if grant:
                for rec in records:
                    # Immutable binding: a same-named token created
                    # after revocation must not revive the grant.
                    if grant.get("token_sha256"):
                        bound = hmac.compare_digest(
                            grant["token_sha256"], rec.get("sha256", ""))
                    else:
                        bound = rec["name"] == grant.get("token_name")
                    if bound:
                        matched = dict(rec)
                        matched["via_oauth"] = grant.get("client_id", "")
                        break
        if matched is not None:
            if matched.get("expires_at") and matched["expires_at"] < now:
                matched = None
            else:
                allow = matched.get("ip_allowlist") or []
                if allow:
                    import ipaddress
                    try:
                        addr = ipaddress.ip_address(ip)
                        if not any(addr in ipaddress.ip_network(
                                c, strict=False) for c in allow):
                            matched = None
                    except ValueError:
                        matched = None
            if matched is not None:
                self._touch(matched["name"], now)
                return matched
        with self.lock:
            self.failures[ip].append(now)
        return None


def hash_password(salt, password):
    return hashlib.sha256(f"{salt}:{password}".encode()).hexdigest()


class Admin:
    """Password login + persisted sessions for the web console.

    Sessions live in state/admin_sessions.json (atomic write, 0600) so a
    gateway restart/deploy no longer logs everyone out. Lifetime is a
    sliding 12h: activity renews it (throttled to one write per hour).
    """

    SESSION_TTL = 12 * 3600
    RENEW_WHEN_REMAINING = 11 * 3600

    def __init__(self, cfg):
        self.cfg = cfg
        self.sessions = {}  # sid -> {csrf, expires}
        self.failures = defaultdict(deque)
        self.lock = threading.Lock()
        self._load()

    def _file(self):
        return getattr(self.cfg, "admin_sessions_file", "")

    def _load(self):
        path = self._file()
        if not path:
            return
        try:
            data = json.loads(Path(path).read_text())
        except Exception:
            return
        now = time.time()
        if isinstance(data, dict):
            for sid, rec in data.items():
                if (isinstance(rec, dict) and rec.get("csrf")
                        and float(rec.get("expires") or 0) > now):
                    self.sessions[str(sid)] = {
                        "csrf": str(rec["csrf"]),
                        "expires": float(rec["expires"])}

    def _save_locked(self):
        path = self._file()
        if not path:
            return
        try:
            Path(path).parent.mkdir(parents=True, exist_ok=True)
            atomic_write_json(path, {
                sid: {"csrf": r["csrf"], "expires": r["expires"]}
                for sid, r in self.sessions.items()})  # tmp+replace, 0600
        except Exception as e:
            log(f"admin sessions save failed: {e}")

    def enabled(self):
        return bool(self.cfg.admin_file and Path(self.cfg.admin_file).exists())

    def check_password(self, password):
        try:
            rec = json.loads(Path(self.cfg.admin_file).read_text())
        except Exception:
            return False
        return hmac.compare_digest(
            hash_password(rec.get("salt", ""), password), rec.get("sha256", ""))

    def set_password(self, password):
        with self.lock:
            self.sessions.clear()
            self._save_locked()
        salt = secrets.token_hex(16)
        Path(self.cfg.admin_file).write_text(json.dumps(
            {"salt": salt, "sha256": hash_password(salt, password)}))
        os.chmod(self.cfg.admin_file, 0o600)

    def login(self, ip, password):
        now = time.time()
        with self.lock:
            dq = self.failures[ip]
            while dq and dq[0] < now - 600:
                dq.popleft()
            if len(dq) >= 10:
                raise PermissionError("too many failed logins")
        if not self.check_password(password):
            with self.lock:
                self.failures[ip].append(now)
            return None
        sid = secrets.token_urlsafe(32)
        csrf = secrets.token_urlsafe(24)
        with self.lock:
            self.sessions[sid] = {"csrf": csrf,
                                  "expires": now + self.SESSION_TTL}
            self._save_locked()
        return sid, csrf

    def session(self, cookie_header):
        sid = ""
        for part in (cookie_header or "").split(";"):
            part = part.strip()
            if part.startswith("lgw_admin="):
                sid = part[len("lgw_admin="):]
        now = time.time()
        with self.lock:
            rec = self.sessions.get(sid)
            if rec and rec["expires"] > now:
                # Sliding renewal: active use extends the 12h window.
                # Throttled (only when <11h remain) so polling does not
                # rewrite the file on every request; _renewed tells the
                # HTTP layer to refresh the cookie Max-Age too.
                if rec["expires"] - now < self.RENEW_WHEN_REMAINING:
                    rec["expires"] = now + self.SESSION_TTL
                    rec["_renewed"] = True
                    self._save_locked()
                else:
                    rec.pop("_renewed", None)
                return sid, rec
            if self.sessions.pop(sid, None) is not None:
                self._save_locked()
        return None, None

    def logout(self, sid):
        with self.lock:
            if self.sessions.pop(sid, None) is not None:
                self._save_locked()
