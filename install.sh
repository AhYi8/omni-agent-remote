#!/bin/bash
# Omni Agent Remote macOS / Linux installer (no sudo needed).
set -e
SERVER="__SERVER__"
CODE="__CODE__"
CLIENT_URL="__CLIENT_URL__"
BASE_URL="${CLIENT_URL%/client.py}"
OS_TYPE="$(uname -s)"
if [ "$OS_TYPE" = "Darwin" ]; then
  DIR="$HOME/Library/Application Support/McpGatewayAgent"
  if ! /usr/bin/python3 -c 'import sys' 2>/dev/null; then
    echo "需要先安装 Xcode Command Line Tools（系统 python3），装完后重跑本命令" >&2
    xcode-select --install 2>/dev/null || true
    exit 1
  fi
  PY_BIN="/usr/bin/python3"
elif [ "$OS_TYPE" = "Linux" ]; then
  DIR="$HOME/.local/share/McpGatewayAgent"
  PY_BIN="$(command -v python3 || true)"
  if [ -z "$PY_BIN" ]; then
    echo "python3 is required on Linux" >&2
    exit 1
  fi
else
  echo "Unsupported OS: $OS_TYPE" >&2
  exit 1
fi
mkdir -p "$DIR"
ARCH="$(uname -m)"; [ "$ARCH" = "arm64" ] || [ "$ARCH" = "aarch64" ] && ARCH="arm64" || ARCH="x86_64"

echo "Downloading client..."
curl -fsSL "$CLIENT_URL" -o "$DIR/agent.py"

# preserve existing registration/config on re-runs
python3 - "$DIR" "$SERVER" "$CODE" <<'PYEOF'
import json, sys
from pathlib import Path
d, server, code = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
cfg = {"server": server, "code": code, "host_id": "", "credential": "",
       "windows_mcp_url": "http://127.0.0.1:8765/mcp", "windows_mcp_auth": "",
       "dsh_url": "http://127.0.0.1:31800", "dsh_api_key": ""}
old_path = d / "config.json"
if old_path.exists():
    try:
        old = json.loads(old_path.read_text())
        for k in ("host_id", "credential", "windows_mcp_url",
                  "windows_mcp_auth", "dsh_url", "dsh_api_key"):
            if old.get(k):
                cfg[k] = old[k]
    except Exception:
        pass
if code and code != "__" + "CODE__":
    cfg["host_id"] = ""; cfg["credential"] = ""
old_path.write_text(json.dumps(cfg, indent=2))
old_path.chmod(0o600)
PYEOF

# macOS-MCP single-file binary from the gateway (macOS only; Linux has no desktop MCP)
if [ "$OS_TYPE" = "Darwin" ]; then
  if [ ! -x "$DIR/macos-mcp" ]; then
    echo "Downloading macOS-MCP ($ARCH)..."
    if curl -fsSL "$BASE_URL/downloads/macos-mcp-$ARCH" -o "$DIR/macos-mcp.download"; then
      SHA="$(curl -fsSL "$BASE_URL/downloads/manifest.json" | python3 -c "import sys,json;print(json.load(sys.stdin).get('macos_mcp_${ARCH}_sha256',''))")"
      ACTUAL="$(shasum -a 256 "$DIR/macos-mcp.download" | cut -d' ' -f1)"
      if [ -n "$SHA" ] && [ "$SHA" != "$ACTUAL" ]; then
        echo "macos-mcp hash mismatch" >&2; rm -f "$DIR/macos-mcp.download"; exit 1
      fi
      mv "$DIR/macos-mcp.download" "$DIR/macos-mcp"
      chmod +x "$DIR/macos-mcp"
      xattr -dr com.apple.quarantine "$DIR/macos-mcp" 2>/dev/null || true
    else
      echo "macos-mcp download failed; desktop tools unavailable" >&2
    fi
  fi

  if [ -x "$DIR/macos-mcp" ]; then
    KEY_FILE="$DIR/windows-mcp-auth.txt"
    if [ ! -f "$KEY_FILE" ]; then
      python3 -c "import secrets,base64;print(base64.urlsafe_b64encode(secrets.token_bytes(32)).decode().rstrip('='),end='')" > "$KEY_FILE"
      chmod 600 "$KEY_FILE"
    fi
    python3 - "$DIR" <<'PYEOF'
import json, sys
from pathlib import Path
d = Path(sys.argv[1])
cfg = json.loads((d / "config.json").read_text())
cfg["windows_mcp_auth"] = (d / "windows-mcp-auth.txt").read_text().strip()
(d / "config.json").write_text(json.dumps(cfg, indent=2))
PYEOF
    cat > "$DIR/macos-mcp-start.sh" <<EOF
#!/bin/bash
export DO_NOT_TRACK=1 POSTHOG_DISABLED=1
exec "$DIR/macos-mcp" serve --transport streamable-http --host 127.0.0.1 --port 8765 --auth-key "\$(cat "$KEY_FILE")" >> "$DIR/macos-mcp.log" 2>&1
EOF
    chmod +x "$DIR/macos-mcp-start.sh"
    echo -n "0.4.7" > "$DIR/wmcp-version.txt"
    PLIST="$HOME/Library/LaunchAgents/com.mcp-gateway.macos-mcp.plist"
    mkdir -p "$HOME/Library/LaunchAgents"
    cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.mcp-gateway.macos-mcp</string>
<key>ProgramArguments</key><array><string>/bin/bash</string><string>$DIR/macos-mcp-start.sh</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
</dict></plist>
EOF
    launchctl bootout "gui/$(id -u)/com.mcp-gateway.macos-mcp" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
  fi

  # Optional native streamer-mac pre-download (remote desktop; best-effort)
  if [ ! -x "$DIR/streamer-mac" ]; then
    echo "Checking native streamer-mac ($ARCH)..."
    SM_NAME="$(curl -fsSL "$BASE_URL/downloads/manifest.json" | python3 -c "import sys,json;print(json.load(sys.stdin).get('streamer_mac_${ARCH}',''))" 2>/dev/null || true)"
    if [ -n "$SM_NAME" ] && curl -fsSL "$BASE_URL/downloads/$SM_NAME" -o "$DIR/streamer-mac.download"; then
      SM_SHA="$(curl -fsSL "$BASE_URL/downloads/manifest.json" | python3 -c "import sys,json;print(json.load(sys.stdin).get('streamer_mac_${ARCH}_sha256',''))" 2>/dev/null || true)"
      SM_ACTUAL="$(shasum -a 256 "$DIR/streamer-mac.download" | cut -d' ' -f1)"
      if [ -n "$SM_SHA" ] && [ "$SM_SHA" != "$SM_ACTUAL" ]; then
        echo "streamer-mac hash mismatch; skipping" >&2
        rm -f "$DIR/streamer-mac.download"
      else
        mv "$DIR/streamer-mac.download" "$DIR/streamer-mac"
        chmod +x "$DIR/streamer-mac"
        xattr -dr com.apple.quarantine "$DIR/streamer-mac" 2>/dev/null || true
      fi
    else
      rm -f "$DIR/streamer-mac.download"
    fi
  fi

  PLIST="$HOME/Library/LaunchAgents/com.mcp-gateway.agent.plist"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>com.mcp-gateway.agent</string>
<key>ProgramArguments</key><array><string>/usr/bin/python3</string><string>$DIR/agent.py</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>
</dict></plist>
EOF
  launchctl bootout "gui/$(id -u)/com.mcp-gateway.agent" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$PLIST"

  echo "Installed. Grant Accessibility + Screen Recording to macos-mcp in"
  echo "System Settings > Privacy & Security, then it can control the desktop."
else
  if command -v systemctl >/dev/null 2>&1 && systemctl --user status >/dev/null 2>&1; then
    UNIT_DIR="$HOME/.config/systemd/user"
    mkdir -p "$UNIT_DIR"
    cat > "$UNIT_DIR/mcp-gateway-agent.service" <<EOF
[Unit]
Description=Omni Agent Remote Client
After=network-online.target

[Service]
ExecStart=$PY_BIN $DIR/agent.py
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
EOF
    systemctl --user daemon-reload
    systemctl --user enable --now mcp-gateway-agent.service
  else
    pkill -f "$DIR/agent.py" 2>/dev/null || true
    nohup "$PY_BIN" "$DIR/agent.py" >> "$DIR/agent.log" 2>&1 &
  fi
  echo "Installed (Linux, ssh/file tools only; desktop MCP disabled)."
fi
echo "Agent log: $DIR/agent.log"
