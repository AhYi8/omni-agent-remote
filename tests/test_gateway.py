#!/usr/bin/env python3
"""Local test: mock Windows-MCP backend + real gateway over HTTP."""
import hashlib
import json
import subprocess
import sys
import threading
import time
import urllib.request
import urllib.error
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TMP = Path("/tmp/mcp-gateway-test")
TMP.mkdir(exist_ok=True)

BACKEND_TOOLS = [
    {"name": "Screenshot", "description": "shot", "inputSchema": {"type": "object"}},
    {"name": "Click", "description": "click", "inputSchema": {"type": "object"}},
]


class MockBackend(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.headers.get("Authorization") == "Bearer backend-secret"
        method = body.get("method")
        if body.get("id") is None:
            self.send_response(202); self.send_header("Content-Length", "0")
            self.end_headers(); return
        if method == "initialize":
            result = {"protocolVersion": "2025-03-26", "capabilities": {},
                      "serverInfo": {"name": "windows-mcp", "version": "test"}}
        elif method == "tools/list":
            result = {"tools": BACKEND_TOOLS}
        elif method == "tools/call":
            result = {"content": [{"type": "text",
                                    "text": f"called {body['params']['name']}"}],
                      "isError": False}
        else:
            result = {}
        payload = f"event: message\ndata: {json.dumps({'jsonrpc': '2.0', 'id': body['id'], 'result': result})}\n\n".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def post(port, obj, token=None):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/mcp", data=json.dumps(obj).encode(),
        headers={"Content-Type": "application/json",
                 **({"Authorization": f"Bearer {token}"} if token else {})})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}")


def main():
    backend = ThreadingHTTPServer(("127.0.0.1", 18799), MockBackend)
    threading.Thread(target=backend.serve_forever, daemon=True).start()

    (TMP / "backend-auth.txt").write_text("backend-secret")
    tokens = [
        {"name": "full1", "scope": "full",
         "sha256": hashlib.sha256(b"tok-full").hexdigest()},
        {"name": "ro1", "scope": "readonly",
         "sha256": hashlib.sha256(b"tok-ro").hexdigest()},
    ]
    (TMP / "tokens.json").write_text(json.dumps(tokens))
    cfg = {
        "listen_port": 18798,
        "tokens_file": str(TMP / "tokens.json"),
        "audit_log": str(TMP / "audit.log"),
    }
    (TMP / "config.json").write_text(json.dumps(cfg))
    gw = subprocess.Popen(
        [sys.executable, str(ROOT / "gateway.py"), "serve",
         "--config", str(TMP / "config.json")],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen("http://127.0.0.1:18798/healthz", timeout=2)
                break
            except Exception:
                time.sleep(0.2)

        code, _ = post(18798, {"jsonrpc": "2.0", "id": 1, "method": "ping"})
        assert code == 401, code

        code, r = post(18798, {"jsonrpc": "2.0", "id": 1, "method": "initialize",
                               "params": {"protocolVersion": "2025-06-18"}},
                       token="tok-full")
        assert code == 200 and r["result"]["protocolVersion"] == "2025-06-18", r

        code, r = post(18798, {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
                       token="tok-full")
        names = [t["name"] for t in r["result"]["tools"]]
        assert names == ["Drag", "ssh_exec", "gateway_status", "upload_file", "download_file", "list_devices", "list_dir", "read_file", "write_file", "search_files", "system_info", "list_processes", "list_windows", "focus_window", "open_url", "http_get", "file_ops"], names

        code, r = post(18798, {"jsonrpc": "2.0", "id": 3, "method": "tools/list"},
                       token="tok-ro")
        names = [t["name"] for t in r["result"]["tools"]]
        assert names == ["gateway_status", "list_devices", "list_dir", "read_file", "search_files", "system_info", "list_processes", "list_windows"], names

        code, r = post(18798, {"jsonrpc": "2.0", "id": 4, "method": "tools/call",
                               "params": {"name": "Click", "arguments": {}}},
                       token="tok-ro")
        assert r["result"]["isError"], r

        code, r = post(18798, {"jsonrpc": "2.0", "id": 5, "method": "tools/call",
                               "params": {"name": "Screenshot", "arguments": {}}},
                       token="tok-full")
        assert r["result"]["isError"], r  # no device registered

        code, r = post(18798, {"jsonrpc": "2.0", "id": 6, "method": "tools/call",
                               "params": {"name": "gateway_status", "arguments": {}}},
                       token="tok-full")
        assert r["result"]["isError"], r  # no device selected

        audit = (TMP / "audit.log").read_text()
        assert "tool_call" in audit and "auth_fail" in audit, audit
        print("ALL TESTS PASSED")
    finally:
        gw.terminate()



def unit_tests():
    sys.path.insert(0, str(ROOT))
    import re
    import gateway_tools as gt
    # slimming must not eat parameters named like schema metadata
    t = gt.slim_desktop_tool({
        "name": "Notification", "description": "x" * 300,
        "inputSchema": {"type": "object", "properties": {
            "title": {"type": "string", "description": "t" * 200},
            "message": {"type": "string"}},
            "required": ["title", "message"]}})
    assert list(t["inputSchema"]["properties"]) == ["title", "message"]
    assert len(t["inputSchema"]["properties"]["title"]
               ["description"]) <= 143
    # file_ops: string "false" must not become True; bare .ssh blocked
    out = gt.clean_new_tool_args("file_ops", {
        "action": "delete", "path": "/tmp/x", "recursive": "false"})
    assert out["recursive"] is False
    for p in (r"C:\Users\a\.ssh", "/home/a/.ssh"):
        try:
            gt.clean_new_tool_args("file_ops", {
                "action": "delete", "path": p, "recursive": True})
            raise AssertionError(f"sensitive path allowed: {p}")
        except ValueError:
            pass
    # admin CORE_SET stays in sync with gateway core definition
    admin = (ROOT / "admin.html").read_text()
    m = re.search(r"const CORE_SET = \[(.*?)\];", admin, re.S)
    core = set(re.findall(r"'([A-Za-z_]+)'", m.group(1)))
    assert core == gt.CORE_DESKTOP_TOOLS | gt.LOCAL_TOOL_NAMES, (
        core ^ (gt.CORE_DESKTOP_TOOLS | gt.LOCAL_TOOL_NAMES))
    print("UNIT TESTS PASSED")


if __name__ == "__main__":
    unit_tests()
    main()
