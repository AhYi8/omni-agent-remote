FROM python:3.12-slim
RUN pip install --no-cache-dir pillow \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY gateway.py admin.html agent.ps1 install.ps1 uninstall.ps1 agent.py install.sh uninstall.sh /app/
COPY vendor /app/vendor
ARG WMCP_EXE_URL=https://github.com/AhYi8/win-agent-remote/releases/download/wmcp-exe-0.9.1/windows-mcp.exe
ARG WMCP_EXE_SHA256=2b9bd531eec92f04cd63b76350636b188cd959d40b5d3804fa33e1b5a7a3129b
RUN python3 -c "import urllib.request; urllib.request.urlretrieve('$WMCP_EXE_URL', '/app/vendor/windows-mcp.exe')" \
    && echo "$WMCP_EXE_SHA256  /app/vendor/windows-mcp.exe" | sha256sum -c - \
    && echo -n "0.9.1" > /app/vendor/windows-mcp-version.txt
RUN python3 - <<'PYEOF'
import hashlib, urllib.request, pathlib
base = "https://github.com/AhYi8/win-agent-remote/releases/download/macos-mcp-0.4.7"
pins = {"arm64": "d1bb4f2d399375f740d9e3efae1569c0ccd338be8214aadb097a27dee459a607",
        "x86_64": "1f1fbfc68347c994298aaee27283dea6a217c89069f1e52632ad2e2658b33e45"}
for arch, pin in pins.items():
    data = urllib.request.urlopen(f"{base}/macos-mcp-{arch}", timeout=300).read()
    assert hashlib.sha256(data).hexdigest() == pin, f"sha mismatch {arch}"
    pathlib.Path(f"/app/vendor/macos-mcp-{arch}").write_bytes(data)
pathlib.Path("/app/vendor/macos-mcp-version.txt").write_text("0.4.7")
PYEOF
RUN chmod 644 /app/gateway.py /app/admin.html /app/agent.ps1 /app/install.ps1 /app/uninstall.ps1 /app/agent.py /app/install.sh /app/uninstall.sh /app/vendor/*
RUN useradd -r -u 10001 mcpgw && mkdir -p /state \
    && chown -R mcpgw:mcpgw /state
USER mcpgw
ENV DATA_DIR=/state LISTEN_HOST=0.0.0.0 LISTEN_PORT=8766
# Optional: mount a volume at /state to persist tokens/hosts/settings.
# Without a mount the instance is ephemeral but fully functional.
VOLUME ["/state"]
EXPOSE 8766
HEALTHCHECK --interval=30s --timeout=5s --retries=3 \
  CMD python3 -c "import urllib.request;urllib.request.urlopen('http://127.0.0.1:8766/healthz',timeout=3)"
CMD ["python3", "/app/gateway.py", "serve"]
