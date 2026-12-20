"""OAuth 2.1 authorization-server state (split from gateway.py)."""
import base64
import hashlib
import hmac
import json
import re
import secrets
import threading
import time
from collections import defaultdict, deque
from pathlib import Path
from urllib.parse import urlparse

from gateway_common import STATE_LOCK, atomic_write_json


OAUTH_ACCESS_TTL = 24 * 3600
OAUTH_REFRESH_TTL = 180 * 86400
OAUTH_CODE_TTL = 300
OAUTH_SCOPES = ("mcp", "offline_access")


def _sha256_hex(text):
    return hashlib.sha256(text.encode()).hexdigest()


class OAuthStore:
    """OAuth 2.1 authorization server state for MCP clients that cannot
    send a static bearer token (Gemini custom connectors, ChatGPT, ...).

    Supports dynamic client registration (RFC 7591), authorization code
    + PKCE (S256 only), refresh-token rotation and revocation. Every
    issued access token is bound to a regular gateway token record, so
    scope / device binding / tool groups / revocation in the admin
    console keep applying. Secrets, codes and tokens are stored hashed.
    """

    def __init__(self, cfg):
        self.cfg = cfg
        self.failures = defaultdict(deque)   # authorize/token attempts
        self.registrations = defaultdict(deque)
        self.token_failures = defaultdict(deque)
        self.authorize_gets = defaultdict(deque)
        self.lock = threading.Lock()

    # -- persistence ---------------------------------------------------
    def _load(self):
        try:
            data = json.loads(Path(self.cfg.oauth_file).read_text())
        except Exception:
            data = {}
        for key in ("clients", "codes", "access", "refresh", "nonces"):
            if not isinstance(data.get(key), list):
                data[key] = []
        now = time.time()
        for key in ("codes", "access", "refresh", "nonces"):
            data[key] = [r for r in data[key]
                         if r.get("expires_at", 0) > now]
        return data

    def _save(self, data):
        atomic_write_json(self.cfg.oauth_file, data)

    # -- throttling ------------------------------------------------------
    def throttled(self, ip, bucket="failures", limit=20, window=600):
        now = time.time()
        with self.lock:
            dq = getattr(self, bucket)[ip]
            while dq and dq[0] < now - window:
                dq.popleft()
            return len(dq) >= limit

    def note_failure(self, ip, bucket="failures"):
        with self.lock:
            getattr(self, bucket)[ip].append(time.time())

    # -- clients ---------------------------------------------------------
    def register_client(self, meta):
        """Validate RFC 7591 metadata; return (client, secret_or_None)
        or raise ValueError with an OAuth error code."""
        uris = meta.get("redirect_uris")
        if not isinstance(uris, list) or not uris or len(uris) > 10:
            raise ValueError("invalid_redirect_uri")
        for uri in uris:
            if not isinstance(uri, str) or len(uri) > 2048:
                raise ValueError("invalid_redirect_uri")
            # urlparse silently strips CR/LF/tab: reject control chars,
            # whitespace, backslash and fragment outright (CRLF header
            # injection via _redirect, review 2026-12-20).
            if any(ord(c) <= 32 or ord(c) == 127 or c == "\\"
                   for c in uri) or "#" in uri:
                raise ValueError("invalid_redirect_uri")
            p = urlparse(uri)
            local = p.hostname in ("localhost", "127.0.0.1", "::1")
            if p.fragment or p.username or p.password or not p.hostname:
                raise ValueError("invalid_redirect_uri")
            if p.scheme != "https" and not (p.scheme == "http" and local):
                raise ValueError("invalid_redirect_uri")
        grants = meta.get("grant_types") or ["authorization_code"]
        if not isinstance(grants, list) or not all(
                isinstance(g, str) for g in grants) or not set(grants) <= {
                "authorization_code", "refresh_token"}:
            raise ValueError("invalid_client_metadata")
        if "authorization_code" not in grants:
            grants = ["authorization_code"] + list(grants)
        responses = meta.get("response_types") or ["code"]
        if not isinstance(responses, list) or not all(
                isinstance(r, str) for r in responses) or \
                not set(responses) <= {"code"}:
            raise ValueError("invalid_client_metadata")
        auth_method = meta.get("token_endpoint_auth_method") or \
            "client_secret_basic"
        if auth_method not in ("client_secret_basic", "client_secret_post",
                               "none"):
            raise ValueError("invalid_client_metadata")
        name = str(meta.get("client_name") or "MCP client").strip()[:80] \
            or "MCP client"
        client_id = "oac_" + secrets.token_urlsafe(18)
        secret = None
        rec = {
            "client_id": client_id,
            "client_name": name,
            "redirect_uris": uris,
            "grant_types": grants,
            "response_types": responses,
            "token_endpoint_auth_method": auth_method,
            "created_at": int(time.time()),
            "last_used": 0,
        }
        if auth_method != "none":
            secret = secrets.token_urlsafe(32)
            rec["secret_sha256"] = _sha256_hex(secret)
        with STATE_LOCK:
            data = self._load()
            # Cap open registration: drop oldest never-used clients.
            while len(data["clients"]) >= 200:
                stale = [c for c in data["clients"] if not c.get("last_used")]
                if not stale:
                    break
                data["clients"].remove(
                    min(stale, key=lambda c: c.get("created_at", 0)))
            data["clients"].append(rec)
            self._save(data)
        return rec, secret

    def get_client(self, client_id):
        if not client_id:
            return None
        for rec in self._load()["clients"]:
            if hmac.compare_digest(rec["client_id"], str(client_id)):
                return rec
        return None

    def verify_client(self, client_id, secret):
        """Return client record if credentials check out, else None.
        Public clients (auth method none) need no secret; PKCE still
        protects the code exchange."""
        rec = self.get_client(client_id)
        if rec is None:
            return None
        if rec.get("token_endpoint_auth_method") == "none":
            return rec
        if secret and hmac.compare_digest(
                _sha256_hex(secret), rec.get("secret_sha256", "")):
            return rec
        return None

    # -- consent-form nonces ---------------------------------------------
    def new_nonce(self, client_id, redirect_uri, challenge):
        nonce = secrets.token_urlsafe(24)
        with STATE_LOCK:
            data = self._load()
            data["nonces"] = data["nonces"][-499:]
            data["nonces"].append({
                "sha256": _sha256_hex(nonce), "client_id": client_id,
                "redirect_uri": redirect_uri, "challenge": challenge,
                "expires_at": time.time() + 600})
            self._save(data)
        return nonce

    def consume_nonce(self, nonce, client_id, redirect_uri, challenge):
        if not nonce:
            return False
        digest = _sha256_hex(nonce)
        with STATE_LOCK:
            data = self._load()
            for rec in list(data["nonces"]):
                if hmac.compare_digest(digest, rec.get("sha256", "")):
                    data["nonces"].remove(rec)
                    self._save(data)
                    return (rec.get("client_id") == client_id
                            and rec.get("redirect_uri") == redirect_uri
                            and rec.get("challenge") == challenge)
        return False

    # -- authorization codes ----------------------------------------------
    def create_code(self, client_id, redirect_uri, challenge,
                    token_name, scope, token_sha256=""):
        code = secrets.token_urlsafe(32)
        with STATE_LOCK:
            data = self._load()
            data["codes"].append({
                "sha256": _sha256_hex(code), "client_id": client_id,
                "redirect_uri": redirect_uri, "challenge": challenge,
                "token_name": token_name, "scope": scope,
                "token_sha256": token_sha256,
                "expires_at": time.time() + OAUTH_CODE_TTL})
            self._save(data)
        return code

    def redeem_code(self, code, client_id, redirect_uri, verifier):
        """Single-use code + PKCE check. Returns code record or None."""
        if not code or not verifier:
            return None
        digest = _sha256_hex(code)
        with STATE_LOCK:
            data = self._load()
            rec = None
            for cand in list(data["codes"]):
                if hmac.compare_digest(digest, cand.get("sha256", "")):
                    rec = cand
                    data["codes"].remove(cand)
                    break
            self._save(data)
        if rec is None or rec.get("client_id") != client_id:
            return None
        if not redirect_uri or rec.get("redirect_uri") != redirect_uri:
            return None
        if not re.fullmatch(r"[A-Za-z0-9\-._~]{43,128}", verifier):
            return None
        calc = base64.urlsafe_b64encode(
            hashlib.sha256(verifier.encode()).digest()
        ).rstrip(b"=").decode()
        if not hmac.compare_digest(calc, rec.get("challenge", "")):
            return None
        return rec

    # -- access / refresh tokens -------------------------------------------
    def issue_tokens(self, client_id, token_name, scope, family=None,
                     token_sha256="", with_refresh=True):
        access = "oat_" + secrets.token_urlsafe(32)
        refresh = "ort_" + secrets.token_urlsafe(32)
        now = time.time()
        family = family or secrets.token_urlsafe(12)
        with STATE_LOCK:
            data = self._load()
            data["access"].append({
                "sha256": _sha256_hex(access), "client_id": client_id,
                "token_name": token_name, "scope": scope,
                "token_sha256": token_sha256,
                "family": family, "expires_at": now + OAUTH_ACCESS_TTL})
            if with_refresh:
                data["refresh"].append({
                    "sha256": _sha256_hex(refresh), "client_id": client_id,
                    "token_name": token_name, "scope": scope,
                    "token_sha256": token_sha256,
                    "family": family,
                    "expires_at": now + OAUTH_REFRESH_TTL})
            else:
                refresh = ""
            for client in data["clients"]:
                if client["client_id"] == client_id:
                    client["last_used"] = int(now)
            self._save(data)
        return access, refresh

    def rotate_refresh(self, refresh, client_id):
        """Rotate a refresh token. Reusing an already-rotated token
        revokes the whole family (theft signal)."""
        if not refresh:
            return None
        digest = _sha256_hex(refresh)
        with STATE_LOCK:
            data = self._load()
            rec = None
            for cand in data["refresh"]:
                if hmac.compare_digest(digest, cand.get("sha256", "")):
                    rec = cand
                    break
            if rec is None or rec.get("client_id") != client_id:
                return None
            if rec.get("rotated"):
                fam = rec.get("family")
                data["refresh"] = [r for r in data["refresh"]
                                   if r.get("family") != fam]
                data["access"] = [r for r in data["access"]
                                  if r.get("family") != fam]
                self._save(data)
                return None
            rec["rotated"] = True
            # Keep the rotated record briefly for reuse detection.
            rec["expires_at"] = min(rec["expires_at"],
                                    time.time() + 7 * 86400)
            self._save(data)
        return rec

    def lookup_access(self, token):
        if not token:
            return None
        digest = _sha256_hex(token)
        for rec in self._load()["access"]:
            if hmac.compare_digest(digest, rec.get("sha256", "")):
                return rec
        return None

    def revoke(self, token, client_id=""):
        """RFC 7009: only the owning client may revoke; revoking a
        refresh token cascades to its whole family."""
        if not token:
            return
        digest = _sha256_hex(token)
        with STATE_LOCK:
            data = self._load()
            fam = None
            for r in data["refresh"]:
                if hmac.compare_digest(digest, r.get("sha256", "")) and \
                        (not client_id or r.get("client_id") == client_id):
                    fam = r.get("family")
            def keep(r):
                if client_id and r.get("client_id") != client_id:
                    return True
                if hmac.compare_digest(digest, r.get("sha256", "")):
                    return False
                return not (fam and r.get("family") == fam)
            data["access"] = [r for r in data["access"] if keep(r)]
            data["refresh"] = [r for r in data["refresh"] if keep(r)]
            self._save(data)

    def purge_token(self, token_name, token_sha256=""):
        """Drop every grant bound to a revoked gateway token, so a
        same-named token created later cannot revive old clients."""
        with STATE_LOCK:
            data = self._load()
            for key in ("codes", "access", "refresh"):
                data[key] = [r for r in data[key]
                             if not (r.get("token_name") == token_name
                                     or (token_sha256 and r.get(
                                         "token_sha256") == token_sha256))]
            self._save(data)
