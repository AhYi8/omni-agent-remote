#!/usr/bin/env python3
"""Admin console API test with mock backend."""
import hashlib
import json
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from test_gateway import MockBackend  # noqa: E402
from http.server import ThreadingHTTPServer  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
TMP = Path("/tmp/mcp-gateway-admin-test")
TMP.mkdir(exist_ok=True)


def req(method, path, body=None, cookie="", csrf=""):
    r = urllib.request.Request(
        f"http://127.0.0.1:18796{path}", method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json",
                 "Cookie": cookie, "X-Admin-CSRF": csrf})
    try:
        with urllib.request.urlopen(r, timeout=15) as resp:
            return resp.status, resp.headers, resp.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read().decode()


def main():
    backend = ThreadingHTTPServer(("127.0.0.1", 18797), MockBackend)
    threading.Thread(target=backend.serve_forever, daemon=True).start()
    (TMP / "backend-auth.txt").write_text("backend-secret")
    (TMP / "tokens.json").write_text(json.dumps([{
        "name": "full1", "scope": "full",
        "sha256": hashlib.sha256(b"tok-full").hexdigest(),
        "created": "2026-01-01"}]))
    cfg = {
        "listen_port": 18796,
        "tokens_file": str(TMP / "tokens.json"),
        "audit_log": str(TMP / "audit.log"),
        "disabled_file": str(TMP / "DISABLED"),
        "admin_file": str(TMP / "admin.json"),
        "admin_html": str(ROOT / "admin.html"),
        "public_url": "https://example.test:8443/mcp",
    }
    (TMP / "config.json").write_text(json.dumps(cfg))
    pw = subprocess.run(
        [sys.executable, str(ROOT / "gateway.py"), "admin-password",
         "--config", str(TMP / "config.json")],
        capture_output=True, text=True, check=True).stdout.strip()
    assert len(pw) >= 16
    gw = subprocess.Popen(
        [sys.executable, str(ROOT / "gateway.py"), "serve",
         "--config", str(TMP / "config.json")],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen("http://127.0.0.1:18796/healthz", timeout=2)
                break
            except Exception:
                time.sleep(0.2)

        code, _, body = req("GET", "/admin")
        assert code == 200 and "控制台" in body, code
        code, _, _ = req("GET", "/admin/api/status")
        assert code == 401, code
        code, _, _ = req("POST", "/admin/api/login", {"password": "wrong"})
        assert code == 401, code
        code, headers, body = req("POST", "/admin/api/login", {"password": pw})
        assert code == 200, body
        csrf = json.loads(body)["csrf"]
        cookie = headers["Set-Cookie"].split(";")[0]
        assert "HttpOnly" in headers["Set-Cookie"]

        code, _, body = req("GET", "/admin/api/status", cookie=cookie)
        st = json.loads(body)
        assert code == 200 and st["tools_count"] == 23, st
        assert st["tokens"][0]["name"] == "full1"

        # CSRF required for mutations
        code, _, _ = req("POST", "/admin/api/tokens",
                         {"name": "x", "scope": "full"}, cookie=cookie)
        assert code == 403, code
        code, _, body = req("POST", "/admin/api/tokens",
                            {"name": "agent2", "scope": "readonly"},
                            cookie=cookie, csrf=csrf)
        assert code == 200 and json.loads(body)["token"].startswith("lgw_"), body
        code, _, _ = req("POST", "/admin/api/tokens/revoke",
                         {"name": "agent2"}, cookie=cookie, csrf=csrf)
        assert code == 200

        code, _, body = req("POST", "/admin/api/tool",
                            {"name": "Screenshot", "arguments": {}},
                            cookie=cookie, csrf=csrf)
        assert "no device selected" in body, body

        code, _, _ = req("POST", "/admin/api/toggle",
                         {"disabled": True}, cookie=cookie, csrf=csrf)
        assert code == 200 and (TMP / "DISABLED").exists()
        code, _, _ = req("POST", "/admin/api/toggle",
                         {"disabled": False}, cookie=cookie, csrf=csrf)
        assert code == 200 and not (TMP / "DISABLED").exists()

        code, _, body = req("GET", "/admin/api/audit", cookie=cookie)
        events = [e["event"] for e in json.loads(body)["entries"]]
        assert "admin_login" in events and "admin_login" in events, events
        print("ADMIN TESTS PASSED")
    finally:
        gw.terminate()


if __name__ == "__main__":
    main()
