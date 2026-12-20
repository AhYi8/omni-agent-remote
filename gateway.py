#!/usr/bin/env python3
"""MCP gateway for Windows PCs.

Exposes the home Windows PC (Windows-MCP desktop tools + SSH command
execution) as a remote Streamable-HTTP MCP server, so that ephemeral
agents with no persistent workspace can control it with just a URL and
a bearer token. All long-lived secrets (SSH key to the PC, Windows-MCP
auth key) stay on this gateway host; agents never receive them.

Stdlib only. Run under systemd; see deploy/ for units and OpenResty vhost.
"""
import argparse
import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import struct
import subprocess
import sys
import threading
from urllib.parse import parse_qs, quote, unquote, urlencode, urlparse
import time
import uuid
import urllib.error
import urllib.request
from collections import defaultdict, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


from gateway_common import (  # noqa: E402,F401
    STARTED_AT, STATE_LOCK, SUPPORTED_PROTOCOLS, VERSION,
    atomic_write_json, log)
from gateway_auth import (  # noqa: E402,F401
    Admin, Audit, AuthGuard, Config, hash_password, summarize_args)
from gateway_hosts import (  # noqa: E402,F401
    AgentHost, HostRegistry, WSConnection, WS_GUID, WS_MAX_MESSAGE)
from gateway_http import make_handler  # noqa: E402,F401
from gateway_tools import (  # noqa: E402,F401
    DEVICE_ID_PROP, LOCAL_TOOLS, LOCAL_TOOL_NAMES, MAX_BODY, MAX_OUTPUT,
    NEW_TOOL_NAMES, READONLY_TOOLS, TOOL_GROUPS, check_sensitive_path,
    clean_new_tool_args, group_allowed, new_tool_command, tool_group)
from gateway_oauth import (  # noqa: E402,F401
    OAUTH_ACCESS_TTL, OAUTH_CODE_TTL, OAUTH_REFRESH_TTL, OAUTH_SCOPES,
    OAuthStore, _sha256_hex)
from gateway_remote import (  # noqa: E402,F401
    REMOTE_DIRECT_FPS, REMOTE_DIRECT_KBPS, REMOTE_KEY_ALLOW,
    REMOTE_RELAY_FPS, REMOTE_RELAY_KBPS, REMOTE_STREAM_H, REMOTE_STREAM_W,
    REMOTE_TIERS, RemoteSessions, choose_remote_channel,
    clean_remote_events, map_remote_coord, remote_path, remote_tier)


def bootstrap(cfg):
    """First-run initialization so the image starts with zero config:
    create the admin password and an initial full token if missing.
    Values come from ADMIN_PASSWORD / INITIAL_TOKEN env vars when set,
    otherwise they are generated and printed once to the log."""
    admin = Admin(cfg)
    if not admin.enabled():
        password = os.environ.get("ADMIN_PASSWORD") or secrets.token_urlsafe(12)
        admin.set_password(password)
        log("=" * 60)
        log(f"admin console password: {password}")
        log("(set ADMIN_PASSWORD to choose your own; change it in "
            "the console after first login)")
        log("=" * 60)
    if not cfg.tokens():
        token = os.environ.get("INITIAL_TOKEN") or (
            "lgw_" + secrets.token_urlsafe(32))
        atomic_write_json(cfg.tokens_file, [{
            "name": "default", "scope": "full",
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
            "token": token,
            "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        }])
        log("=" * 60)
        log(f"initial MCP token (full): {token}")
        log("=" * 60)


def cmd_serve(args):
    cfg = Config(args.config)
    bootstrap(cfg)
    audit = Audit(cfg.audit_log)
    guard = AuthGuard(cfg)
    registry = HostRegistry(cfg, audit)
    handler = make_handler(cfg, audit, guard,
                           Admin(cfg), registry)
    server = ThreadingHTTPServer((cfg.listen_host, cfg.listen_port), handler)
    log(f"omni-agent-remote {VERSION} listening on "
        f"{cfg.listen_host}:{cfg.listen_port}")
    server.serve_forever()


def cmd_token(args):
    """Create/revoke/list bearer tokens (plaintext kept for admin copy)."""
    path = Path(args.tokens_file)
    records = json.loads(path.read_text()) if path.exists() else []
    if args.action == "add":
        if any(r["name"] == args.name for r in records):
            sys.exit(f"token name already exists: {args.name}")
        token = "lgw_" + secrets.token_urlsafe(32)
        records.append({
            "name": args.name, "scope": args.scope,
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
            "token": token,
            "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        })
        path.write_text(json.dumps(records, indent=2))
        os.chmod(path, 0o600)
        print(token)
    elif args.action == "revoke":
        doomed = [r for r in records if r["name"] == args.name]
        records = [r for r in records if r["name"] != args.name]
        path.write_text(json.dumps(records, indent=2))
        os.chmod(path, 0o600)
        # Purge OAuth grants bound to the revoked token (same-named
        # recreation must not revive old clients).
        oauth_path = path.parent / "oauth.json"
        if oauth_path.exists():
            try:
                data = json.loads(oauth_path.read_text())
                shas = {r.get("sha256", "") for r in doomed}
                for key in ("codes", "access", "refresh"):
                    data[key] = [r for r in data.get(key, [])
                                 if not (r.get("token_name") == args.name
                                         or r.get("token_sha256") in shas)]
                atomic_write_json(str(oauth_path), data)
            except Exception:
                pass
        print(f"revoked {args.name}")
    elif args.action == "list":
        for r in records:
            print(f"{r['name']}\t{r['scope']}\t{r.get('created', '')}")


def cmd_admin_password(args):
    """Generate (or set via stdin) the admin console password."""
    cfg = Config(args.config)
    admin = Admin(cfg)
    if args.stdin:
        password = sys.stdin.readline().strip()
    else:
        password = secrets.token_urlsafe(18)
    admin.set_password(password)
    print(password)


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("serve")
    p.add_argument("--config", default="",
                   help="optional; zero-config defaults apply without it")
    p.set_defaults(fn=cmd_serve)
    p = sub.add_parser("token")
    p.add_argument("action", choices=["add", "revoke", "list"])
    p.add_argument("--tokens-file", required=True)
    p.add_argument("--name", default="")
    p.add_argument("--scope", choices=["full", "readonly"], default="full")
    p.set_defaults(fn=cmd_token)
    p = sub.add_parser("admin-password")
    p.add_argument("--config", required=True)
    p.add_argument("--stdin", action="store_true",
                   help="read password from stdin instead of generating")
    p.set_defaults(fn=cmd_admin_password)
    args = ap.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
