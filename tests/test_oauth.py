#!/usr/bin/env python3
"""OAuth 2.1 flow test: discovery, DCR, authorize+PKCE, token, refresh
rotation/reuse, revocation, and MCP access with the issued token."""
import base64
import hashlib
import json
import re
import secrets
import shutil
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TMP = Path("/tmp/omni-oauth-test")
PORT = 18797
BASE = f"http://127.0.0.1:{PORT}"
REDIRECT = "https://oauth-redirect.googleusercontent.com/r/test"


def req(method, path, body=None, headers=None, form=False):
    data = None
    hdrs = dict(headers or {})
    if body is not None:
        if form:
            data = urllib.parse.urlencode(body).encode()
            hdrs["Content-Type"] = "application/x-www-form-urlencoded"
        else:
            data = json.dumps(body).encode()
            hdrs["Content-Type"] = "application/json"
    r = urllib.request.Request(BASE + path, data=data, headers=hdrs,
                               method=method)

    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *a, **k):
            return None

    opener = urllib.request.build_opener(NoRedirect)
    try:
        with opener.open(r, timeout=10) as resp:
            return resp.status, resp.headers, resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read().decode()


def pkce():
    verifier = secrets.token_urlsafe(48)
    challenge = base64.urlsafe_b64encode(
        hashlib.sha256(verifier.encode()).digest()).rstrip(b"=").decode()
    return verifier, challenge


def authorize(client_id, credential, scope_choice="readonly"):
    verifier, challenge = pkce()
    qs = urllib.parse.urlencode({
        "response_type": "code", "client_id": client_id,
        "redirect_uri": REDIRECT, "scope": "mcp offline_access",
        "state": "xyz", "code_challenge": challenge,
        "code_challenge_method": "S256",
        "resource": f"{BASE}/mcp"})
    code, _, page = req("GET", f"/oauth/authorize?{qs}")
    assert code == 200 and "同意连接" in page, (code, page[:200])
    nonce = re.search(r'name="nonce" value="([^"]+)"', page).group(1)
    form = {"response_type": "code", "client_id": client_id,
            "redirect_uri": REDIRECT, "scope": "mcp offline_access",
            "state": "xyz", "code_challenge": challenge,
            "code_challenge_method": "S256", "nonce": nonce,
            "credential": credential, "scope_choice": scope_choice,
            "host_choice": "", "action": "approve"}
    code, headers, page = req("POST", "/oauth/authorize", form, form=True)
    return code, headers, page, verifier


def exchange(client_id, secret, auth_code, verifier):
    basic = base64.b64encode(f"{client_id}:{secret}".encode()).decode()
    return req("POST", "/oauth/token", {
        "grant_type": "authorization_code", "code": auth_code,
        "redirect_uri": REDIRECT, "code_verifier": verifier},
        {"Authorization": f"Basic {basic}"}, form=True)


def mcp_tools(token):
    code, _, body = req("POST", "/mcp",
                        {"jsonrpc": "2.0", "id": 1, "method": "tools/list"},
                        {"Authorization": f"Bearer {token}"})
    assert code == 200, (code, body)
    return [t["name"] for t in json.loads(body)["result"]["tools"]]


def main():
    shutil.rmtree(TMP, ignore_errors=True)
    TMP.mkdir(parents=True)
    salt = "testsalt"
    (TMP / "admin.json").write_text(json.dumps({
        "salt": salt,
        "sha256": hashlib.sha256(f"{salt}:adminpw".encode()).hexdigest()}))
    (TMP / "tokens.json").write_text(json.dumps([{
        "name": "existing", "scope": "full",
        "sha256": hashlib.sha256(b"tok-existing").hexdigest(),
        "token": "tok-existing"}]))
    cfg = {"listen_port": PORT, "tokens_file": str(TMP / "tokens.json"),
           "audit_log": str(TMP / "audit.log"),
           "admin_file": str(TMP / "admin.json")}
    (TMP / "config.json").write_text(json.dumps(cfg))
    gw = subprocess.Popen(
        [sys.executable, str(ROOT / "gateway.py"), "serve",
         "--config", str(TMP / "config.json")],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen(BASE + "/healthz", timeout=2)
                break
            except Exception:
                time.sleep(0.2)

        # Discovery + unauthenticated probe
        code, _, body = req("GET", "/.well-known/oauth-authorization-server")
        meta = json.loads(body)
        assert code == 200 and meta["registration_endpoint"].endswith(
            "/oauth/register"), meta
        assert meta["code_challenge_methods_supported"] == ["S256"]
        code, _, body = req(
            "GET", "/.well-known/oauth-protected-resource/mcp")
        assert json.loads(body)["resource"].endswith("/mcp"), body
        code, headers, _ = req("POST", "/mcp",
                               {"jsonrpc": "2.0", "id": 1, "method": "ping"})
        assert code == 401 and "resource_metadata=" in \
            headers.get("WWW-Authenticate", ""), headers

        # Dynamic client registration
        code, _, body = req("POST", "/oauth/register", {
            "client_name": "Gemini", "redirect_uris": [REDIRECT],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "client_secret_basic"})
        assert code == 201, (code, body)
        client = json.loads(body)
        cid, secret = client["client_id"], client["client_secret"]
        code, _, _ = req("POST", "/oauth/register", {
            "client_name": "bad",
            "redirect_uris": ["http://evil.example.com/cb"]})
        assert code == 400, code

        # Authorize: bad client / bad redirect / wrong password
        code, _, _ = req("GET", "/oauth/authorize?response_type=code"
                         "&client_id=nope&redirect_uri=" + REDIRECT)
        assert code == 400, code
        code, _, page, _ = authorize(cid, "wrong-password")
        assert code == 200 and "不对" in page, (code, page[:200])

        # Authorize with admin password -> dedicated readonly token
        code, headers, _, verifier = authorize(cid, "adminpw")
        assert code == 302, code
        loc = headers["Location"]
        assert loc.startswith(REDIRECT + "?") and "state=xyz" in loc, loc
        auth_code = urllib.parse.parse_qs(
            urllib.parse.urlparse(loc).query)["code"][0]
        tokens = json.loads((TMP / "tokens.json").read_text())
        gemini = [t for t in tokens if t["name"] == "gemini"]
        assert gemini and gemini[0]["scope"] == "readonly", tokens

        # PKCE failure consumes the code
        code, _, body = exchange(cid, secret, auth_code, "wrong-verifier")
        assert code == 400 and "invalid_grant" in body, (code, body)
        code, _, body = exchange(cid, secret, auth_code, verifier)
        assert code == 400, (code, body)

        # Fresh code -> tokens -> MCP works with readonly scope
        code, headers, _, verifier = authorize(cid, "adminpw")
        auth_code = urllib.parse.parse_qs(urllib.parse.urlparse(
            headers["Location"]).query)["code"][0]
        code, _, body = exchange(cid, secret, auth_code, verifier)
        assert code == 200, (code, body)
        issued = json.loads(body)
        assert issued["token_type"] == "Bearer" and issued["refresh_token"]
        names = mcp_tools(issued["access_token"])
        assert "list_devices" in names and "ssh_exec" not in names, names

        # Refresh rotation; reusing the old refresh revokes the family
        basic = base64.b64encode(f"{cid}:{secret}".encode()).decode()
        code, _, body = req("POST", "/oauth/token", {
            "grant_type": "refresh_token",
            "refresh_token": issued["refresh_token"]},
            {"Authorization": f"Basic {basic}"}, form=True)
        assert code == 200, (code, body)
        rotated = json.loads(body)
        assert rotated["refresh_token"] != issued["refresh_token"]
        code, _, _ = req("POST", "/oauth/token", {
            "grant_type": "refresh_token",
            "refresh_token": issued["refresh_token"]},
            {"Authorization": f"Basic {basic}"}, form=True)
        assert code == 400, code
        code, _, _ = req("POST", "/mcp",
                         {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                         {"Authorization":
                          f"Bearer {rotated['access_token']}"})
        assert code == 401, code

        # Authorize by pasting an existing token; then revoke access
        code, headers, _, verifier = authorize(cid, "tok-existing",
                                               scope_choice="full")
        assert code == 302, code
        auth_code = urllib.parse.parse_qs(urllib.parse.urlparse(
            headers["Location"]).query)["code"][0]
        code, _, body = exchange(cid, secret, auth_code, verifier)
        issued2 = json.loads(body)
        assert "ssh_exec" in mcp_tools(issued2["access_token"])
        code, _, _ = req("POST", "/oauth/revoke",
                         {"token": issued2["access_token"]},
                         {"Authorization": f"Basic {basic}"}, form=True)
        assert code == 200, code
        code, _, _ = req("POST", "/mcp",
                         {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                         {"Authorization":
                          f"Bearer {issued2['access_token']}"})
        assert code == 401, code

        # Revoking the bound gateway token kills OAuth access too
        code, headers, _, verifier = authorize(cid, "tok-existing")
        auth_code = urllib.parse.parse_qs(urllib.parse.urlparse(
            headers["Location"]).query)["code"][0]
        _, _, body = exchange(cid, secret, auth_code, verifier)
        issued3 = json.loads(body)
        tokens = [t for t in json.loads((TMP / "tokens.json").read_text())
                  if t["name"] != "existing"]
        (TMP / "tokens.json").write_text(json.dumps(tokens))
        code, _, _ = req("POST", "/mcp",
                         {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                         {"Authorization":
                          f"Bearer {issued3['access_token']}"})
        assert code == 401, code

        print("test_oauth: all assertions passed")
    finally:
        gw.terminate()
        try:
            out, _ = gw.communicate(timeout=5)
        except Exception:
            gw.kill()
            out = ""
        if gw.returncode not in (0, -15):
            print(out[-3000:])


if __name__ == "__main__":
    main()
