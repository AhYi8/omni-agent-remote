"""OAuth 2.1 endpoints (discovery, DCR, authorize, token, revoke).

Handler mixin split from gateway_http.py (step 5); methods use
self.cfg/self.guard/etc. class attributes set by make_handler.
"""
import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import subprocess
import threading
import time
import urllib.error
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler
from io import BytesIO
from pathlib import Path
from urllib.parse import parse_qs, quote, unquote, urlencode, urlparse

from gateway_auth import summarize_args
from gateway_common import (
    STARTED_AT, STATE_LOCK, SUPPORTED_PROTOCOLS, VERSION,
    atomic_write_json, log)
from gateway_hosts import WSConnection, WS_GUID
from gateway_oauth import OAUTH_ACCESS_TTL, OAUTH_SCOPES, _sha256_hex
from gateway_remote import (
    REMOTE_DIRECT_FPS, REMOTE_DIRECT_KBPS, REMOTE_RELAY_FPS,
    REMOTE_RELAY_KBPS, REMOTE_STREAM_H, REMOTE_STREAM_W, REMOTE_TIERS,
    RemoteSessions, choose_remote_channel, clean_remote_events,
    remote_tier)
from gateway_tools import (
    DEVICE_ID_PROP, LOCAL_TOOLS, MAX_BODY, MAX_OUTPUT, NEW_TOOL_NAMES,
    READONLY_TOOLS, TOOL_GROUPS, check_sensitive_path,
    clean_new_tool_args, group_allowed, new_tool_command, tool_group)


def _oauth_page(title, body_html):
    """Minimal consent/error page, plain language, no external assets."""
    import html as html_mod
    return f"""<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html_mod.escape(title)} · Omni-Agent-Remote</title>
<style>
body{{font-family:system-ui,-apple-system,"PingFang SC","Microsoft YaHei",
sans-serif;background:#101418;color:#e8edf2;margin:0;padding:24px;
display:flex;justify-content:center}}
main{{max-width:460px;width:100%;background:#171d24;border:1px solid #2a333f;
border-radius:14px;padding:24px}}
h1{{font-size:20px;margin:0 0 14px}} p{{line-height:1.6;color:#c4cdd7}}
label{{display:block;margin:14px 0 6px;font-size:14px;color:#9fb0c1}}
select,input{{width:100%;box-sizing:border-box;padding:10px;border-radius:8px;
border:1px solid #2a333f;background:#101418;color:#e8edf2;font-size:15px}}
.hint{{font-size:13px;color:#8b9bab}} .err{{color:#ff9c9c}}
.row{{display:flex;gap:10px;margin-top:20px}}
button{{flex:1;padding:11px;border-radius:8px;border:1px solid #2a333f;
background:#1f2731;color:#e8edf2;font-size:15px;cursor:pointer}}
button.primary{{background:#2563eb;border-color:#2563eb;color:#fff}}
</style></head><body><main>
<h1>{html_mod.escape(title)}</h1>
{body_html}
</main></body></html>"""


def _ensure_oauth_token(cfg, client, scope, host):
    """Create (or reuse) the dedicated gateway token an OAuth client is
    bound to, named after the client (e.g. "gemini"). Reconnecting the
    same client reuses its token and applies the newly chosen
    scope/device, instead of piling up tokens."""
    base = re.sub(r"[^a-z0-9]+", "-",
                  client["client_name"].lower()).strip("-") or "oauth"
    base = base[:32]
    with STATE_LOCK:
        records = cfg.tokens()
        for rec in records:
            if rec.get("oauth_client") == client["client_id"]:
                rec["scope"] = scope
                rec.pop("expires_at", None)
                if host:
                    rec["host"] = host
                else:
                    rec.pop("host", None)
                atomic_write_json(cfg.tokens_file, records)
                return rec["name"], rec.get("sha256", "")
        name, n = base, 2
        while any(r["name"] == name for r in records):
            name = f"{base}-{n}"
            n += 1
        token = "lgw_" + secrets.token_urlsafe(32)
        rec = {"name": name, "scope": scope,
               "sha256": _sha256_hex(token), "token": token,
               "oauth_client": client["client_id"],
               "created": time.strftime("%Y-%m-%dT%H:%M:%S%z")}
        if host:
            rec["host"] = host
        records.append(rec)
        atomic_write_json(cfg.tokens_file, records)
        return name, rec["sha256"]


class OAuthRoutes:
    def _oauth_error(self, code, error, description=""):
        self._send_json(code, {"error": error,
                               "error_description": description},
                        {"Cache-Control": "no-store",
                         "Pragma": "no-cache"})

    def _oauth_metadata(self):
        base = self._base_url()
        self._send_json(200, {
            "issuer": base,
            "authorization_endpoint": f"{base}/oauth/authorize",
            "token_endpoint": f"{base}/oauth/token",
            "registration_endpoint": f"{base}/oauth/register",
            "revocation_endpoint": f"{base}/oauth/revoke",
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code",
                                      "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": [
                "client_secret_basic", "client_secret_post", "none"],
            "revocation_endpoint_auth_methods_supported": [
                "client_secret_basic", "client_secret_post", "none"],
            "scopes_supported": list(OAUTH_SCOPES),
        }, {"Access-Control-Allow-Origin": "*"})

    def _oauth_protected_resource(self):
        base = self._base_url()
        self._send_json(200, {
            "resource": f"{base}/mcp",
            "authorization_servers": [base],
            "bearer_methods_supported": ["header"],
            "scopes_supported": list(OAUTH_SCOPES),
        }, {"Access-Control-Allow-Origin": "*"})

    def _read_form_body(self):
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            return {}
        if length <= 0 or length > MAX_BODY:
            return {}
        raw = self.rfile.read(length)
        ctype = (self.headers.get("Content-Type") or "").lower()
        if "application/json" in ctype:
            try:
                body = json.loads(raw)
                return body if isinstance(body, dict) else {}
            except Exception:
                return {}
        return {k: v[0] for k, v in
                parse_qs(raw.decode("utf-8", "replace")).items()}

    def _client_credentials(self, form):
        """Client id/secret from Basic auth or form body."""
        auth = self.headers.get("Authorization") or ""
        if auth.lower().startswith("basic "):
            try:
                decoded = base64.b64decode(
                    auth[6:].strip()).decode()
                cid, _, secret = decoded.partition(":")
                return unquote(cid), unquote(secret)
            except Exception:
                return "", ""
        return (str(form.get("client_id") or ""),
                str(form.get("client_secret") or ""))

    def _oauth_register(self):
        ip = self._client_ip()
        if self.guard.oauth.throttled(ip, "registrations", 30, 3600):
            self._oauth_error(429, "too_many_requests",
                              "registration rate limit")
            return
        self.guard.oauth.note_failure(ip, "registrations")
        meta = self._read_json_body()
        try:
            rec, secret = self.guard.oauth.register_client(meta)
        except ValueError as e:
            self._oauth_error(400, str(e), "invalid client metadata")
            return
        self.audit.write({"event": "oauth_client_registered", "ip": ip,
                     "client": rec["client_name"]})
        out = {
            "client_id": rec["client_id"],
            "client_id_issued_at": rec["created_at"],
            "client_name": rec["client_name"],
            "redirect_uris": rec["redirect_uris"],
            "grant_types": rec["grant_types"],
            "response_types": rec["response_types"],
            "token_endpoint_auth_method":
                rec["token_endpoint_auth_method"],
        }
        if secret:
            out["client_secret"] = secret
            out["client_secret_expires_at"] = 0
        self._send_json(201, out, {"Cache-Control": "no-store"})

    def _authorize_params(self, src):
        return {k: str(src.get(k) or "") for k in (
            "response_type", "client_id", "redirect_uri", "scope",
            "state", "code_challenge", "code_challenge_method",
            "resource")}

    def _authorize_redirect_error(self, params, error, description):
        qs = {"error": error, "error_description": description}
        if params.get("state"):
            qs["state"] = params["state"]
        sep = "&" if "?" in params["redirect_uri"] else "?"
        self._redirect(params["redirect_uri"] + sep + urlencode(qs))

    def _validate_authorize(self, params):
        """Return (client, error_page_or_None). Redirectable errors
        are sent by the caller when client+redirect are valid."""
        client = self.guard.oauth.get_client(params["client_id"])
        if client is None:
            return None, "unknown_client"
        if params["redirect_uri"] not in client["redirect_uris"]:
            return None, "bad_redirect"
        return client, None

    def _oauth_authorize_get(self):
        ip = self._client_ip()
        if self.guard.oauth.throttled(ip, "authorize_gets", 60, 600):
            self._send_html(429, _oauth_page(
                "请求太频繁", "<p>请过几分钟再试。</p>"))
            return
        self.guard.oauth.note_failure(ip, "authorize_gets")
        qs = parse_qs(urlparse(self.path).query)
        params = self._authorize_params(
            {k: v[0] for k, v in qs.items()})
        client, problem = self._validate_authorize(params)
        if problem:
            self._send_html(400, _oauth_page(
                "连接请求无效",
                "<p>这个授权链接有问题（客户端未登记或回跳地址"
                "不匹配）。请回到应用里重新发起连接。</p>"))
            return
        if params["response_type"] != "code":
            self._authorize_redirect_error(
                params, "unsupported_response_type",
                "only code is supported")
            return
        if (not re.fullmatch(r"[A-Za-z0-9\-_]{43}",
                             params["code_challenge"])
                or params["code_challenge_method"] != "S256"):
            self._authorize_redirect_error(
                params, "invalid_request", "PKCE S256 is required")
            return
        scopes = params["scope"].split() or ["mcp"]
        if not set(scopes) <= set(OAUTH_SCOPES):
            self._authorize_redirect_error(
                params, "invalid_scope", "unknown scope")
            return
        self._render_consent(params, client)

    def _render_consent(self, params, client, error=""):
        import html as html_mod
        nonce = self.guard.oauth.new_nonce(
            params["client_id"], params["redirect_uri"],
            params["code_challenge"])
        hidden = "".join(
            f'<input type="hidden" name="{k}" '
            f'value="{html_mod.escape(v, quote=True)}">'
            for k, v in params.items())
        devices = []
        if self.registry:
            try:
                devices = [h["name"] for h in self.registry.status_list()]
            except Exception:
                devices = []
        options = ['<option value="">全部设备（连接后自己选）</option>']
        for name in devices:
            esc = html_mod.escape(name, quote=True)
            options.append(f'<option value="{esc}">{esc}</option>')
        err = (f'<p class="err">{html_mod.escape(error)}</p>'
               if error else "")
        client_name = html_mod.escape(client["client_name"])
        redirect_host = html_mod.escape(
            urlparse(params["redirect_uri"]).hostname or "")
        self._send_html(200, _oauth_page(
            "允许连接你的电脑？",
            f"""{err}
    <p><b>{client_name}</b> 想通过 Omni-Agent-Remote 控制你的电脑
    （授权后回跳到 {redirect_host}）。</p>
    <form method="post" action="/oauth/authorize">
    {hidden}
    <input type="hidden" name="nonce" value="{nonce}">
    <label>权限（用管理员密码时生效）
    <select name="scope_choice">
    <option value="full">完整控制（看屏幕、点鼠标、打字、执行命令）</option>
    <option value="readonly">只读（只能看屏幕和状态）</option>
    </select></label>
    <label>绑定设备（用管理员密码时生效）
    <select name="host_choice">{''.join(options)}</select></label>
    <label>管理员密码，或已有的 token
    <input type="password" name="credential" autocomplete="current-password"
     required autofocus></label>
    <p class="hint">用管理员密码会新建一把专用钥匙（后台 Token 管理里可撤销、
    改权限）；粘贴已有 token 则沿用它的权限。注意：设了 IP 白名单的 token
    会因为应用服务器 IP 不在名单内而连不上。</p>
    <div class="row">
    <button type="submit" name="action" value="approve" class="primary">
    同意连接</button>
    <button type="submit" name="action" value="deny">拒绝</button>
    </div>
    </form>"""))

    def _oauth_authorize_post(self):
        ip = self._client_ip()
        form = self._read_form_body()
        params = self._authorize_params(form)
        client, problem = self._validate_authorize(params)
        if problem:
            self._send_html(400, _oauth_page(
                "连接请求无效",
                "<p>这个授权请求有问题，请回到应用里重新发起连接。</p>"))
            return
        if params["response_type"] != "code" or\
                not re.fullmatch(r"[A-Za-z0-9\-_]{43}",
                                 params["code_challenge"]) or\
                params["code_challenge_method"] != "S256":
            self._send_html(400, _oauth_page(
                "连接请求无效",
                "<p>这个授权请求有问题，请回到应用里重新发起连接。</p>"))
            return
        if form.get("action") == "deny":
            self.guard.oauth.consume_nonce(
                str(form.get("nonce") or ""), params["client_id"],
                params["redirect_uri"], params["code_challenge"])
            self._authorize_redirect_error(
                params, "access_denied", "user denied")
            return
        if self.guard.oauth.throttled(ip, "failures", 10, 600):
            self._send_html(429, _oauth_page(
                "尝试太多次",
                "<p>密码错误次数太多，请过几分钟再试。</p>"))
            return
        if not self.guard.oauth.consume_nonce(
                str(form.get("nonce") or ""), params["client_id"],
                params["redirect_uri"], params["code_challenge"]):
            self._render_consent(params, client,
                                 "页面已过期，请重新确认。")
            return
        credential = str(form.get("credential") or "")
        token_name, token_sha = "", ""
        if credential and self.admin.enabled() and\
                self.admin.check_password(credential):
            scope_choice = form.get("scope_choice")
            if scope_choice not in ("full", "readonly"):
                scope_choice = "full"
            host_choice = str(form.get("host_choice") or "").strip()
            token_name, token_sha = _ensure_oauth_token(
                self.cfg, client, scope_choice, host_choice)
            self.audit.write({"event": "oauth_authorized", "ip": ip,
                         "client": client["client_name"],
                         "token": token_name, "via": "admin"})
        else:
            digest = _sha256_hex(credential) if credential else ""
            for rec in self.cfg.tokens():
                if credential and hmac.compare_digest(
                        digest, rec.get("sha256", "")):
                    if not (rec.get("expires_at")
                            and rec["expires_at"] < time.time()):
                        token_name = rec["name"]
                        token_sha = rec.get("sha256", "")
                    break
            if token_name:
                self.audit.write({"event": "oauth_authorized", "ip": ip,
                             "client": client["client_name"],
                             "token": token_name, "via": "token"})
        if not token_name:
            self.guard.oauth.note_failure(ip, "failures")
            self.audit.write({"event": "oauth_authorize_fail", "ip": ip,
                         "client": client["client_name"]})
            self._render_consent(
                params, client, "密码或 token 不对，请再试一次。")
            return
        scopes = [s for s in params["scope"].split()
                  if s in OAUTH_SCOPES] or ["mcp"]
        code = self.guard.oauth.create_code(
            params["client_id"], params["redirect_uri"],
            params["code_challenge"], token_name, " ".join(scopes),
            token_sha)
        qs = {"code": code}
        if params["state"]:
            qs["state"] = params["state"]
        sep = "&" if "?" in params["redirect_uri"] else "?"
        self._redirect(params["redirect_uri"] + sep + urlencode(qs))

    def _oauth_token(self):
        ip = self._client_ip()
        if self.guard.oauth.throttled(ip, "token_failures", 20, 600):
            self._oauth_error(429, "too_many_requests",
                              "too many failed attempts")
            return
        form = self._read_form_body()
        client_id, secret = self._client_credentials(form)
        client = self.guard.oauth.verify_client(client_id, secret)
        if client is None:
            self.guard.oauth.note_failure(ip, "token_failures")
            self._send_json(401, {"error": "invalid_client",
                                  "error_description":
                                  "client authentication failed"},
                            {"WWW-Authenticate": 'Basic realm="oauth"',
                             "Cache-Control": "no-store"})
            return
        grant_type = str(form.get("grant_type") or "")
        if grant_type == "authorization_code":
            rec = self.guard.oauth.redeem_code(
                str(form.get("code") or ""), client_id,
                str(form.get("redirect_uri") or ""),
                str(form.get("code_verifier") or ""))
            if rec is None:
                self.guard.oauth.note_failure(ip, "token_failures")
                self._oauth_error(400, "invalid_grant",
                                  "code invalid, expired or PKCE "
                                  "check failed")
                return
            token_name, scope, family = (rec["token_name"],
                                         rec["scope"], None)
            token_sha = rec.get("token_sha256", "")
        elif grant_type == "refresh_token" and\
                "refresh_token" in client.get("grant_types", []):
            rec = self.guard.oauth.rotate_refresh(
                str(form.get("refresh_token") or ""), client_id)
            if rec is None:
                self.guard.oauth.note_failure(ip, "token_failures")
                self._oauth_error(400, "invalid_grant",
                                  "refresh token invalid or revoked")
                return
            token_name, scope, family = (rec["token_name"],
                                         rec["scope"],
                                         rec.get("family"))
            token_sha = rec.get("token_sha256", "")
        else:
            self._oauth_error(400, "unsupported_grant_type",
                              "use authorization_code or refresh_token")
            return
        # Bound gateway token must still exist, be unexpired and
        # be the same token the grant was issued against.
        bound = None
        for r in self.cfg.tokens():
            if token_sha:
                if hmac.compare_digest(token_sha, r.get("sha256", "")):
                    bound = r
                    break
            elif r["name"] == token_name:
                bound = r
                break
        if bound is None or (bound.get("expires_at")
                             and bound["expires_at"] < time.time()):
            self._oauth_error(400, "invalid_grant",
                              "bound token was revoked or expired")
            return
        with_refresh = "refresh_token" in client.get(
            "grant_types", [])
        access, refresh = self.guard.oauth.issue_tokens(
            client_id, token_name, scope, family, token_sha,
            with_refresh)
        self.audit.write({"event": "oauth_token_issued", "ip": ip,
                     "client": client["client_name"],
                     "token": token_name, "grant": grant_type})
        payload = {
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": OAUTH_ACCESS_TTL,
            "scope": scope,
        }
        if refresh:
            payload["refresh_token"] = refresh
        self._send_json(200, payload,
                        {"Cache-Control": "no-store",
                         "Pragma": "no-cache"})

    def _oauth_revoke(self):
        ip = self._client_ip()
        if self.guard.oauth.throttled(ip, "token_failures", 20, 600):
            self._oauth_error(429, "too_many_requests",
                              "too many failed attempts")
            return
        form = self._read_form_body()
        client_id, secret = self._client_credentials(form)
        if self.guard.oauth.verify_client(client_id, secret) is None:
            self.guard.oauth.note_failure(ip, "token_failures")
            self._oauth_error(401, "invalid_client",
                              "client authentication failed")
            return
        self.guard.oauth.revoke(str(form.get("token") or ""), client_id)
        self._send_json(200, {}, {"Cache-Control": "no-store"})
