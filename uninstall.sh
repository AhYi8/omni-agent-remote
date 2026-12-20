#!/bin/bash
# Omni Agent Remote macOS / Linux uninstaller.
set -e
SERVER="__SERVER_HTTPS__"
if [ "$(uname -s)" = "Darwin" ]; then
  DIR="$HOME/Library/Application Support/McpGatewayAgent"
else
  DIR="$HOME/.local/share/McpGatewayAgent"
fi
if [ -f "$DIR/config.json" ]; then
  python3 - "$DIR" "$SERVER" <<'PYEOF'
import json, sys, urllib.request
from pathlib import Path
d, server = Path(sys.argv[1]), sys.argv[2]
try:
    cfg = json.loads((d / "config.json").read_text())
    if cfg.get("host_id") and cfg.get("credential"):
        req = urllib.request.Request(
            server + "/api/host/unregister",
            data=json.dumps({"host_id": cfg["host_id"],
                             "credential": cfg["credential"]}).encode(),
            headers={"Content-Type": "application/json"}, method="POST")
        urllib.request.urlopen(req, timeout=10)
        print("unregistered")
except Exception as e:
    print(f"unregister skipped: {e}")
PYEOF
fi
if [ "$(uname -s)" = "Darwin" ]; then
  launchctl bootout "gui/$(id -u)/com.mcp-gateway.agent" 2>/dev/null || true
  launchctl bootout "gui/$(id -u)/com.mcp-gateway.macos-mcp" 2>/dev/null || true
  rm -f "$HOME/Library/LaunchAgents/com.mcp-gateway.agent.plist" \
        "$HOME/Library/LaunchAgents/com.mcp-gateway.macos-mcp.plist"
  pkill -f "$DIR/macos-mcp" 2>/dev/null || true
else
  systemctl --user disable --now mcp-gateway-agent.service 2>/dev/null || true
  rm -f "$HOME/.config/systemd/user/mcp-gateway-agent.service"
  systemctl --user daemon-reload 2>/dev/null || true
fi
pkill -f "$DIR/agent.py" 2>/dev/null || true
rm -rf "$DIR"
echo "uninstalled"
