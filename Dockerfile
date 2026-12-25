FROM python:3.12-slim
RUN pip install --no-cache-dir pillow \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY gateway.py gateway_auth.py gateway_common.py gateway_hosts.py gateway_http.py gateway_http_admin.py gateway_http_mcp.py gateway_http_oauth.py gateway_oauth.py gateway_remote.py gateway_terminal.py gateway_tools.py admin.html remote.js remote.css terminal.js agent.ps1 install.ps1 uninstall.ps1 agent.py install.sh uninstall.sh mediamtx.yml /app/
COPY vendor /app/vendor
ARG WMCP_EXE_URL=https://github.com/AhYi8/omni-agent-remote/releases/download/wmcp-exe-0.9.1/windows-mcp.exe
ARG WMCP_EXE_SHA256=2b9bd531eec92f04cd63b76350636b188cd959d40b5d3804fa33e1b5a7a3129b
RUN python3 -c "import urllib.request; urllib.request.urlretrieve('$WMCP_EXE_URL', '/app/vendor/windows-mcp.exe')" \
    && echo "$WMCP_EXE_SHA256  /app/vendor/windows-mcp.exe" | sha256sum -c - \
    && echo -n "0.9.1" > /app/vendor/windows-mcp-version.txt
RUN python3 - <<'PYEOF'
import hashlib, urllib.request, pathlib
base = "https://github.com/AhYi8/omni-agent-remote/releases/download/macos-mcp-0.4.7"
pins = {"arm64": "d1bb4f2d399375f740d9e3efae1569c0ccd338be8214aadb097a27dee459a607",
        "x86_64": "1f1fbfc68347c994298aaee27283dea6a217c89069f1e52632ad2e2658b33e45"}
for arch, pin in pins.items():
    data = urllib.request.urlopen(f"{base}/macos-mcp-{arch}", timeout=300).read()
    assert hashlib.sha256(data).hexdigest() == pin, f"sha mismatch {arch}"
    pathlib.Path(f"/app/vendor/macos-mcp-{arch}").write_bytes(data)
pathlib.Path("/app/vendor/macos-mcp-version.txt").write_text("0.4.7")
PYEOF
# Optional ffmpeg for remote-desktop streaming (Windows client downloads
# it from /downloads/ffmpeg.exe with SHA check). ffmpeg builds are large
# (~80MB essentials zip); supply a pinned build at image build:
#   --build-arg FFMPEG_ZIP_URL=... --build-arg FFMPEG_ZIP_SHA256=...
#   --build-arg FFMPEG_VERSION=7.1
# Without it, PCs use an ffmpeg already on PATH, or streaming reports a
# clear error. Use an LGPL build and keep it a separate process.
ARG FFMPEG_ZIP_URL="https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.1-essentials_build.zip"
ARG FFMPEG_ZIP_SHA256="b9bbbb3acece000cbeec994f856649354e52c773807841e78908374b24d658fd"
ARG FFMPEG_VERSION="9.1"
ENV FFMPEG_ZIP_URL=$FFMPEG_ZIP_URL FFMPEG_ZIP_SHA256=$FFMPEG_ZIP_SHA256 FFMPEG_VERSION=$FFMPEG_VERSION
RUN python3 - <<'PYEOF'
import hashlib, io, os, pathlib, urllib.request, zipfile
url = os.environ.get("FFMPEG_ZIP_URL", "")
sha = os.environ.get("FFMPEG_ZIP_SHA256", "")
ver = os.environ.get("FFMPEG_VERSION", "")
if url:
    data = urllib.request.urlopen(url, timeout=600).read()
    assert sha and hashlib.sha256(data).hexdigest() == sha, "ffmpeg sha mismatch"
    z = zipfile.ZipFile(io.BytesIO(data))
    name = next(n for n in z.namelist() if n.endswith("bin/ffmpeg.exe"))
    pathlib.Path("/app/vendor/ffmpeg.exe").write_bytes(z.read(name))
    pathlib.Path("/app/vendor/ffmpeg-version.txt").write_text(ver or "pinned")
PYEOF
# Optional native streamer.exe (built by build-streamer.yml from
# streamer/; scrap/hwcodec reused from RustDesk). Supply a pinned
# release asset at image build; without it clients use ffmpeg.
ARG STREAMER_EXE_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-v0.2.0/streamer-0.2.0.exe"
ARG STREAMER_EXE_SHA256="5600d0bb2f314301f189559c6ac43f43437b9639ee00393e3714b9b7f6115d54"
ARG STREAMER_VERSION="0.2.0"
ENV STREAMER_EXE_URL=$STREAMER_EXE_URL STREAMER_EXE_SHA256=$STREAMER_EXE_SHA256 STREAMER_VERSION=$STREAMER_VERSION
RUN python3 - <<'PYEOF'
import hashlib, os, pathlib, urllib.request
url = os.environ.get("STREAMER_EXE_URL", "")
sha = os.environ.get("STREAMER_EXE_SHA256", "")
ver = os.environ.get("STREAMER_VERSION", "")
if url:
    data = urllib.request.urlopen(url, timeout=600).read()
    assert sha and hashlib.sha256(data).hexdigest() == sha, "streamer sha mismatch"
    pathlib.Path("/app/vendor/streamer.exe").write_bytes(data)
    pathlib.Path("/app/vendor/streamer-version.txt").write_text(ver or "pinned")
PYEOF
# Privileged Windows lock-screen helper. Pinned by SHA and optional Ed25519
# metadata signature; empty URL keeps existing deployments buildable.
ARG SECURE_HELPER_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-v0.2.0/secure-helper-0.1.0.exe"
ARG SECURE_HELPER_SHA256="24c0d25e0e6b007802c3366f46c587eb206b3bc56cf13c80aa1712c4fd18f318"
ARG SECURE_HELPER_VERSION="0.1.0"
ARG SECURE_HELPER_SIGNATURE=""
ARG SECURE_HELPER_PUBLIC_KEY=""
ENV SECURE_HELPER_URL=$SECURE_HELPER_URL SECURE_HELPER_SHA256=$SECURE_HELPER_SHA256 \
    SECURE_HELPER_VERSION=$SECURE_HELPER_VERSION SECURE_HELPER_SIGNATURE=$SECURE_HELPER_SIGNATURE \
    SECURE_HELPER_PUBLIC_KEY=$SECURE_HELPER_PUBLIC_KEY
RUN python3 - <<'PYEOF'
import hashlib, os, pathlib, urllib.request
url = os.environ.get("SECURE_HELPER_URL", "")
sha = os.environ.get("SECURE_HELPER_SHA256", "")
ver = os.environ.get("SECURE_HELPER_VERSION", "0.1.0")
if url:
    data = urllib.request.urlopen(url, timeout=600).read()
    assert sha and hashlib.sha256(data).hexdigest() == sha, "secure helper sha mismatch"
    pathlib.Path("/app/vendor/secure-helper.exe").write_bytes(data)
    pathlib.Path("/app/vendor/secure-helper-version.txt").write_text(ver)
    sig = os.environ.get("SECURE_HELPER_SIGNATURE", "").strip()
    pub = os.environ.get("SECURE_HELPER_PUBLIC_KEY", "").strip()
    if sig:
        pathlib.Path("/app/vendor/secure-helper.sig").write_text(sig)
    if pub:
        pathlib.Path("/app/vendor/secure-helper.pub").write_text(pub)
PYEOF
# Optional native macOS streamer binaries (built via manual build-streamer-mac.yml).
# Leave URLs empty when not yet published so image builds stay unblocked.
ARG STREAMER_MAC_VERSION="0.1.43"
ARG STREAMER_MAC_ARM64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-mac-v0.1.43/streamer-mac-arm64"
ARG STREAMER_MAC_ARM64_SHA256="5d9a2509818d56c259f18496b8f9bb624d268b2c1c1f931fa6db55be3d7886d8"
ARG STREAMER_MAC_X86_64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/streamer-mac-v0.1.43/streamer-mac-x86_64"
ARG STREAMER_MAC_X86_64_SHA256="886ff558f457a986ee882363c4efb7c01002fbb5d62e23339d1d286e079a3da7"
ENV STREAMER_MAC_VERSION=$STREAMER_MAC_VERSION \
    STREAMER_MAC_ARM64_URL=$STREAMER_MAC_ARM64_URL \
    STREAMER_MAC_ARM64_SHA256=$STREAMER_MAC_ARM64_SHA256 \
    STREAMER_MAC_X86_64_URL=$STREAMER_MAC_X86_64_URL \
    STREAMER_MAC_X86_64_SHA256=$STREAMER_MAC_X86_64_SHA256
RUN python3 - <<'PYEOF'
import hashlib, os, pathlib, urllib.request
ver = os.environ.get("STREAMER_MAC_VERSION", "")
items = [
    ("arm64", os.environ.get("STREAMER_MAC_ARM64_URL", ""), os.environ.get("STREAMER_MAC_ARM64_SHA256", "")),
    ("x86_64", os.environ.get("STREAMER_MAC_X86_64_URL", ""), os.environ.get("STREAMER_MAC_X86_64_SHA256", "")),
]
any_dl = False
for arch, url, sha in items:
    if url:
        data = urllib.request.urlopen(url, timeout=600).read()
        assert sha and hashlib.sha256(data).hexdigest() == sha, f"streamer-mac-{arch} sha mismatch"
        pathlib.Path(f"/app/vendor/streamer-mac-{arch}").write_bytes(data)
        any_dl = True
if any_dl:
    pathlib.Path("/app/vendor/streamer-mac-version.txt").write_text(ver or "pinned")
PYEOF
# Optional terminal P2P helper (termrtc/, str0m DataChannel bridge).
# Per-platform release assets; empty URL = that platform stays relay.
ARG TERM_RTC_VERSION="0.1.2"
ARG TERM_RTC_LINUX_AMD64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/termrtc-v0.1.2/termrtc-linux-amd64"
ARG TERM_RTC_LINUX_AMD64_SHA256="f0f6885273a47db0986171c6648cb983a556020b61248293f1aeed43ae03ddb0"
ARG TERM_RTC_LINUX_ARM64_URL=""
ARG TERM_RTC_LINUX_ARM64_SHA256=""
ARG TERM_RTC_MACOS_ARM64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/termrtc-v0.1.2/termrtc-macos-arm64"
ARG TERM_RTC_MACOS_ARM64_SHA256="7843239c5d3c16787ab6e3ceee47329b3883406f0d8a359699454ca5d5d62bf8"
ARG TERM_RTC_MACOS_X86_64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/termrtc-v0.1.2/termrtc-macos-x86_64"
ARG TERM_RTC_MACOS_X86_64_SHA256="4d299c081d04406a0cbc6222f208e6ae6c9b3880eace1281c5250cf0ceb24976"
ARG TERM_RTC_WINDOWS_AMD64_URL="https://github.com/AhYi8/omni-agent-remote/releases/download/termrtc-v0.1.2/termrtc-windows-amd64.exe"
ARG TERM_RTC_WINDOWS_AMD64_SHA256="e5d9bc233906b0a1008138b7f9d54dbc2de9b12d3580c767346f52af78dc7d0f"
ENV TERM_RTC_VERSION=$TERM_RTC_VERSION \
    TERM_RTC_LINUX_AMD64_URL=$TERM_RTC_LINUX_AMD64_URL \
    TERM_RTC_LINUX_AMD64_SHA256=$TERM_RTC_LINUX_AMD64_SHA256 \
    TERM_RTC_LINUX_ARM64_URL=$TERM_RTC_LINUX_ARM64_URL \
    TERM_RTC_LINUX_ARM64_SHA256=$TERM_RTC_LINUX_ARM64_SHA256 \
    TERM_RTC_MACOS_ARM64_URL=$TERM_RTC_MACOS_ARM64_URL \
    TERM_RTC_MACOS_ARM64_SHA256=$TERM_RTC_MACOS_ARM64_SHA256 \
    TERM_RTC_MACOS_X86_64_URL=$TERM_RTC_MACOS_X86_64_URL \
    TERM_RTC_MACOS_X86_64_SHA256=$TERM_RTC_MACOS_X86_64_SHA256 \
    TERM_RTC_WINDOWS_AMD64_URL=$TERM_RTC_WINDOWS_AMD64_URL \
    TERM_RTC_WINDOWS_AMD64_SHA256=$TERM_RTC_WINDOWS_AMD64_SHA256
RUN python3 - <<'PYEOF'
import hashlib, os, pathlib, urllib.request
ver = os.environ.get("TERM_RTC_VERSION", "")
items = [
    ("termrtc-linux-amd64", "TERM_RTC_LINUX_AMD64"),
    ("termrtc-linux-arm64", "TERM_RTC_LINUX_ARM64"),
    ("termrtc-macos-arm64", "TERM_RTC_MACOS_ARM64"),
    ("termrtc-macos-x86_64", "TERM_RTC_MACOS_X86_64"),
    ("termrtc-windows-amd64.exe", "TERM_RTC_WINDOWS_AMD64"),
]
any_dl = False
for name, prefix in items:
    url = os.environ.get(prefix + "_URL", "")
    sha = os.environ.get(prefix + "_SHA256", "")
    if url:
        data = urllib.request.urlopen(url, timeout=600).read()
        assert sha and hashlib.sha256(data).hexdigest() == sha, f"{name} sha mismatch"
        pathlib.Path(f"/app/vendor/{name}").write_bytes(data)
        any_dl = True
if any_dl:
    pathlib.Path("/app/vendor/termrtc-version.txt").write_text(ver or "pinned")
PYEOF
RUN chmod 644 /app/gateway.py /app/gateway_*.py /app/admin.html /app/remote.js /app/remote.css /app/agent.ps1 /app/install.ps1 /app/uninstall.ps1 /app/agent.py /app/install.sh /app/uninstall.sh /app/vendor/* \
    && python3 -c "import gateway"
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
