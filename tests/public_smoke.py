#!/usr/bin/env python3
"""Smoke-test a deployed gateway endpoint. Usage: public_smoke.py URL TOKEN_FILE"""
import json
import sys
import time
import urllib.error
import urllib.request

url = sys.argv[1]
token = open(sys.argv[2]).read().strip()


def call(method, params=None, id=1, tok=token):
    t = time.time()
    req = urllib.request.Request(
        url,
        data=json.dumps({"jsonrpc": "2.0", "id": id, "method": method,
                         "params": params or {}}).encode(),
        headers={"Content-Type": "application/json",
                 "Authorization": f"Bearer {tok}"})
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            return r.status, json.loads(r.read()), round(time.time() - t, 2)
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read() or b"{}"), round(time.time() - t, 2)


print("wrong-token status:", call("ping", {}, 1, tok="wrong")[0])
c, r, dt = call("initialize", {"protocolVersion": "2025-06-18"}, 2)
print("initialize:", c, dt, r["result"]["serverInfo"])
c, r, dt = call("tools/list", {}, 3)
print("tools:", c, dt, len(r["result"]["tools"]))
c, r, dt = call("tools/call", {"name": "gateway_status", "arguments": {}}, 4)
print("gateway_status:", c, dt, r["result"]["content"][0]["text"])
c, r, dt = call("tools/call",
                {"name": "ssh_exec",
                 "arguments": {"command": "whoami; hostname"}}, 5)
print("ssh_exec:", c, dt, repr(r["result"]["content"][0]["text"][:120]))
c, r, dt = call("tools/call", {"name": "Snapshot", "arguments": {}}, 6)
print("Snapshot:", c, dt, "isError", r["result"].get("isError"),
      "chars", len(str(r["result"]["content"])))
