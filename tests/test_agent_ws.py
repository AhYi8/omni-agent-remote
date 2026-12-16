#!/usr/bin/env python3
"""Local test: simulated WebSocket agent host + gateway routing."""
import base64
import hashlib
import json
import os
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TMP = Path("/tmp/mcp-gateway-ws-test")
TMP.mkdir(exist_ok=True)
PORT = 18796


def ws_connect(path="/agent"):
    sock = socket.create_connection(("127.0.0.1", PORT), timeout=10)
    key = base64.b64encode(os.urandom(16)).decode()
    sock.sendall((
        f"GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{PORT}\r\n"
        "Upgrade: websocket\r\nConnection: Upgrade\r\n"
        f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    ).encode())
    resp = b""
    while b"\r\n\r\n" not in resp:
        resp += sock.recv(4096)
    assert b"101" in resp.split(b"\r\n")[0], resp[:200]
    return sock


def ws_send(sock, obj):
    data = json.dumps(obj).encode()
    mask = os.urandom(4)
    head = bytes([0x81])
    n = len(data)
    if n < 126:
        head += bytes([0x80 | n])
    elif n < 65536:
        head += bytes([0x80 | 126]) + struct.pack(">H", n)
    else:
        head += bytes([0x80 | 127]) + struct.pack(">Q", n)
    masked = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
    sock.sendall(head + mask + masked)


def ws_recv(sock):
    def exact(n):
        buf = b""
        while len(buf) < n:
            chunk = sock.recv(n - len(buf))
            assert chunk, "closed"
            buf += chunk
        return buf
    head = exact(2)
    length = head[1] & 0x7F
    if length == 126:
        length = struct.unpack(">H", exact(2))[0]
    elif length == 127:
        length = struct.unpack(">Q", exact(8))[0]
    return json.loads(exact(length).decode())


def agent_loop(sock, stop):
    while not stop.is_set():
        try:
            msg = ws_recv(sock)
        except Exception:
            return
        if msg.get("type") != "req":
            continue
        method, params = msg["method"], msg.get("params") or {}
        if method == "ping":
            result = {"pong": True}
        elif method == "tools_list":
            result = {"tools": [{"name": "Snapshot", "description": "s",
                                 "inputSchema": {"type": "object"}}]}
        elif method == "mcp_call":
            result = {"content": [{"type": "text",
                                    "text": f"agent-called {params['name']}"}],
                      "isError": False}
        elif method == "exec":
            result = {"content": [{"type": "text",
                                    "text": f"exit_code: 0\nran {params['command']}"}],
                      "isError": False}
        else:
            ws_send(sock, {"type": "res", "id": msg["id"], "ok": False,
                           "error": "unknown"})
            continue
        ws_send(sock, {"type": "res", "id": msg["id"], "ok": True,
                       "result": result})


def mcp(path, obj, token="tok-full"):
    req = urllib.request.Request(
        f"http://127.0.0.1:{PORT}{path}", data=json.dumps(obj).encode(),
        headers={"Content-Type": "application/json",
                 "Authorization": f"Bearer {token}"})
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read() or b"{}")


def main():
    (TMP / "backend-auth.txt").write_text("backend-secret")
    (TMP / "tokens.json").write_text(json.dumps([
        {"name": "full1", "scope": "full",
         "sha256": hashlib.sha256(b"tok-full").hexdigest()}]))
    for f in ("hosts.json", "enroll.json"):
        (TMP / f).unlink(missing_ok=True)
    cfg = {
        "listen_port": PORT,
        "tokens_file": str(TMP / "tokens.json"),
        "audit_log": str(TMP / "audit.log"),
        "disabled_file": str(TMP / "DISABLED"),
    }
    (TMP / "config.json").write_text(json.dumps(cfg))
    # seed enrollment code directly
    code = "test-code-123"
    (TMP / "enroll.json").write_text(json.dumps([{
        "sha256": hashlib.sha256(code.encode()).hexdigest(),
        "name_hint": "testpc", "expires": time.time() + 600}]))
    proc = subprocess.Popen(
        [sys.executable, str(ROOT / "gateway.py"), "serve",
         "--config", str(TMP / "config.json")],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    try:
        for _ in range(50):
            try:
                urllib.request.urlopen(
                    f"http://127.0.0.1:{PORT}/healthz", timeout=2)
                break
            except Exception:
                time.sleep(0.2)
        sock = ws_connect()
        ws_send(sock, {"type": "enroll", "code": code,
                       "hostname": "TESTPC", "username": "tester"})
        enrolled = ws_recv(sock)
        assert enrolled["type"] == "enrolled", enrolled
        assert enrolled["host_name"] == "testpc", enrolled
        stop = threading.Event()
        threading.Thread(target=agent_loop, args=(sock, stop),
                         daemon=True).start()
        time.sleep(0.5)
        r = mcp("/mcp", {"jsonrpc": "2.0", "id": 1,
                                "method": "tools/list", "params": {}})
        names = [t["name"] for t in r["result"]["tools"]]
        assert "Snapshot" in names and "ssh_exec" in names, names
        r = mcp("/mcp", {"jsonrpc": "2.0", "id": 2,
                                "method": "tools/call",
                                "params": {"name": "Snapshot",
                                           "arguments": {}}})
        assert "agent-called Snapshot" in r["result"]["content"][0]["text"], r
        r = mcp("/mcp", {"jsonrpc": "2.0", "id": 3,
                                "method": "tools/call",
                                "params": {"name": "ssh_exec",
                                           "arguments": {"command": "whoami"}}})
        assert "ran whoami" in r["result"]["content"][0]["text"], r
        r = mcp("/mcp", {"jsonrpc": "2.0", "id": 4,
                                "method": "tools/call",
                                "params": {"name": "gateway_status",
                                           "arguments": {}}})
        assert r["result"]["isError"] is False, r
        # install script placeholders replaced
        body = urllib.request.urlopen(
            f"http://127.0.0.1:{PORT}/install.ps1?code=abc",
            timeout=5).read().decode("utf-8-sig")
        assert "__CODE__" not in body and "abc" in body, body[:200]
        stop.set()
        sock.close()
        print("AGENT WS TESTS PASSED")
    finally:
        proc.terminate()
        try:
            print(proc.stdout.read()[-2000:])
        except Exception:
            pass


if __name__ == "__main__":
    main()
