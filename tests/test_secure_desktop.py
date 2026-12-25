"""Lock-screen streamer-mode wiring: static contracts without a locked desktop."""
import base64
import importlib.util
import os
import re
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]


def _load_signing_tool():
    path = ROOT / "packaging" / "sign_streamer.py"
    spec = importlib.util.spec_from_file_location("sign_streamer", path)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def _dockerfile_streamer_arg(dockerfile, name):
    match = re.search(rf'^ARG {name}="([^"]*)"$', dockerfile, re.M)
    assert match, name
    return match.group(1)


def test_secure_mode_is_part_of_single_streamer_binary():
    secure_dir = ROOT / "streamer" / "src" / "secure"
    helper = (secure_dir / "protocol.rs").read_text(encoding="utf-8")
    for frag in ("PROTOCOL_VERSION", "FRAME_MAGIC", "FRAME_SLOTS", "InputEvent"):
        assert frag in helper
    worker = (secure_dir / "worker.rs").read_text(encoding="utf-8")
    for frag in ("OpenInputDesktop", "secure desktop not active", "input_thread",
                 "mcp-gateway-secure-"):
        assert frag in worker or frag in helper or frag in (
            secure_dir / "capture.rs").read_text(encoding="utf-8")
    capture = (secure_dir / "capture.rs").read_text(encoding="utf-8")
    for frag in ("struct BoundInputDesktop", "impl Drop for BoundInputDesktop",
                 "CloseDesktop(self.handle)"):
        assert frag in capture, frag
    mode = (secure_dir / "mod.rs").read_text(encoding="utf-8")
    for frag in ("--broker", "--worker", "--dump-state", "pub fn run_mode"):
        assert frag in mode, frag
    broker = (secure_dir / "broker.rs").read_text(encoding="utf-8")
    for frag in ('"streamer_sha256"', '"streamer_version"', '"streamer_signature"',
                 "/downloads/streamer.exe", r"versions\\{sha}\\streamer.exe",
                 "BUILTIN_UPDATE_PUBLIC_KEY"):
        assert frag in broker, frag
    assert "secure_helper" not in broker
    main = (ROOT / "streamer" / "src" / "main.rs").read_text(encoding="utf-8")
    assert "mod secure;" in main and "secure::run_mode()" in main
    assert not (ROOT / "secure-helper" / "Cargo.toml").exists()
    streamer = (ROOT / "streamer" / "src" / "secure_desktop.rs").read_text(encoding="utf-8")
    for frag in ("FRAME_MAGIC", "send_input", "latest_frame", "protocol"):
        assert frag in streamer
    assert '\\\\streamer.exe' in streamer


def test_gateway_admin_has_explicit_uac_bootstrap():
    admin = (ROOT / "gateway_http_admin.py").read_text(encoding="utf-8")
    for frag in ("/admin/api/secure/status", "/admin/api/secure/enable",
                 "enable_secure_helper"):
        assert frag in admin
    page = (ROOT / "remote.js").read_text(encoding="utf-8")
    assert "secure_desktop_unavailable" in page
    assert "cur.noticeCode !== 'secure_desktop_unavailable'" in page
    session = (ROOT / "streamer" / "src" / "session.rs").read_text(encoding="utf-8")
    assert "last_secure_unavailable_at" in session
    assert "stop: std::sync::Arc<std::sync::atomic::AtomicBool>" in session
    admin_page = (ROOT / "admin.html").read_text(encoding="utf-8")
    for frag in ("启用锁屏控制", "secureStatusMap", "loadSecureStatus",
                 "legacy:'需升级锁屏组件'"):
        assert frag in admin_page
    agent = (ROOT / "agent.ps1").read_text(encoding="ascii")
    assert "$state = 'legacy'" in agent


def test_agent_version_and_ascii_artifact():
    header = (ROOT / "agent-src" / "01-header.ps1").read_text(encoding="utf-8")
    agent = (ROOT / "agent.ps1").read_text(encoding="ascii")
    import re
    m = re.search(r"\$script:ClientVersion = '([^']+)'", header)
    assert m and f"$script:ClientVersion = '{m.group(1)}'" in agent


def test_streamer_signing_metadata_roundtrip():
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    tool = _load_signing_tool()
    key = Ed25519PrivateKey.generate()
    sha = "a" * 64
    meta = tool.sign_metadata(key, "0.2.2", sha, 1)
    tool.verify_metadata(
        str(meta["public_key"]),
        str(meta["signature"]),
        "0.2.2",
        sha,
        1,
    )
    assert len(base64.b64decode(meta["public_key"])) == 32
    assert len(base64.b64decode(meta["signature"])) == 64
    with pytest.raises(ValueError):
        tool.verify_metadata(
            str(meta["public_key"]),
            str(meta["signature"]),
            "0.2.3",
            sha,
            1,
        )
    with pytest.raises(ValueError):
        tool.sign_metadata(key, "0.2.2", "A" * 64, 1)


def test_streamer_signing_dpapi_key_store(tmp_path):
    pytest.importorskip("win32crypt")
    tool = _load_signing_tool()
    store = tmp_path / "streamer-ed25519.dpapi"
    public_key = tool.generate_private_key(store, use_dpapi=True)
    loaded = tool.load_private_key(store)
    assert tool.public_key_b64(loaded) == public_key
    assert store.read_bytes().startswith(tool.DPAPI_MAGIC)


def test_streamer_signing_cli_verify_and_keygen_modes(tmp_path, capsys):
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    tool = _load_signing_tool()
    key = Ed25519PrivateKey.generate()
    sha = "b" * 64
    meta = tool.sign_metadata(key, "9.8.7", sha, 1)
    assert tool.main([
        "verify",
        "--public-key", str(meta["public_key"]),
        "--signature", str(meta["signature"]),
        "--version", "9.8.7",
        "--sha256", sha,
        "--protocol", "1",
    ]) == 0
    assert "signature ok" in capsys.readouterr().out
    with pytest.raises(ValueError):
        tool.main([
            "verify",
            "--public-key", str(meta["public_key"]),
            "--signature", str(meta["signature"]),
            "--version", "9.8.8",
            "--sha256", sha,
        ])

    plain = tmp_path / "plain.pem"
    assert tool.main([
        "keygen", "--private-key", str(plain), "--plain-pem",
    ]) == 0
    assert plain.read_bytes().startswith(b"-----BEGIN PRIVATE KEY-----")
    with pytest.raises(SystemExit) as exc:
        tool.main([
            "keygen", "--private-key", str(tmp_path / "both.pem"),
            "--dpapi", "--plain-pem",
        ])
    assert exc.value.code == 2

    default_store = tmp_path / "default-key"
    if os.name == "nt":
        pytest.importorskip("win32crypt")
        public_key = tool.generate_private_key(default_store)
        assert default_store.read_bytes().startswith(tool.DPAPI_MAGIC)
    else:
        public_key = tool.generate_private_key(default_store)
        assert default_store.read_bytes().startswith(b"-----BEGIN PRIVATE KEY-----")
    assert tool.public_key_b64(tool.load_private_key(default_store)) == public_key


def test_streamer_verify_cli_failure_is_nonzero():
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

    tool = _load_signing_tool()
    meta = tool.sign_metadata(Ed25519PrivateKey.generate(), "9.8.7", "c" * 64, 1)
    result = subprocess.run([
        sys.executable, "-B", str(ROOT / "packaging" / "sign_streamer.py"),
        "verify",
        "--public-key", str(meta["public_key"]),
        "--signature", str(meta["signature"]),
        "--version", "9.8.8",
        "--sha256", "c" * 64,
        "--protocol", "1",
    ], capture_output=True, text=True)
    assert result.returncode == 1
    assert "error:" in result.stderr


def test_install_pins_public_key_and_does_not_override_broker():
    installer = (ROOT / "install.ps1").read_text(encoding="utf-8")
    dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
    public_key = _dockerfile_streamer_arg(dockerfile, "STREAMER_EXE_PUBLIC_KEY")
    assert f"$ExpectedStreamerPub = '{public_key}'" in installer
    assert "update_public_key" not in installer
    for frag in (
        "streamer_public_key", "streamer_signature",
        "if ($streamerPub -cne $ExpectedStreamerPub)",
        "FromBase64String($streamerPub).Length -ne 32",
        "FromBase64String($streamerSig).Length -ne 64",
        "downloads/streamer.exe",
    ):
        assert frag in installer, frag
    assert "secure_helper" not in installer


def test_install_validates_metadata_before_paths_and_smoke():
    installer = (ROOT / "install.ps1").read_text(encoding="utf-8")
    checks = [
        "$sha -cnotmatch '^[0-9a-f]{64}$'",
        "$ver -cnotmatch '^[0-9A-Za-z._-]+$'",
        "if ($streamerPub -cne $ExpectedStreamerPub)",
    ]
    dir_pos = installer.index(
        'New-Item -ItemType Directory -Path (Join-Path $SecureDir "versions\\$sha")'
    )
    for frag in checks:
        assert installer.index(frag) < dir_pos, frag
    download_pos = installer.index(
        'Invoke-WebRequest "$baseUrl/downloads/streamer.exe"'
    )
    hash_pos = installer.index(
        "if ((Get-FileHash $tmpH -Algorithm SHA256).Hash.ToLower() -ne $sha)",
        download_pos,
    )
    smoke_pos = installer.index(
        "$smokeOut = & $tmpH '--version' 2>&1", hash_pos
    )
    move_pos = installer.index(
        "Move-Item -LiteralPath $tmpH -Destination $dst -Force", smoke_pos
    )
    assert download_pos < hash_pos < smoke_pos < move_pos
    assert 'if ($smokeCode -ne 0 -or $smokeText.Trim() -cne "streamer $ver")' in installer
    assert "if (Test-Path -LiteralPath $tmpH)" in installer
    assert "Remove-Item -LiteralPath $tmpH -Force -ErrorAction SilentlyContinue" in installer


def test_install_switches_atomically_and_keeps_previous_rollback():
    installer = (ROOT / "install.ps1").read_text(encoding="utf-8")
    assert '"${Path}.tmp"' in installer
    assert "Set-Content -LiteralPath $tmp -Value $Text -Encoding ascii -ErrorAction Stop" in installer
    assert "Move-Item -LiteralPath $tmp -Destination $Path -Force -ErrorAction Stop" in installer
    for frag in (
        "Write-SecureAsciiFile -Path (Join-Path $SecureDir 'config.json')",
        "Write-SecureAsciiFile -Path $launcher -Text $launcherText",
        "Write-SecureAsciiFile -Path $curPath",
    ):
        assert frag in installer, frag
    upd_start = installer.index("$upd = [ordered]@{")
    upd_end = installer.index(
        "Write-SecureAsciiFile -Path (Join-Path $SecureDir 'config.json')", upd_start
    )
    upd = installer[upd_start:upd_end]
    assert "base_url = $baseUrl" in upd and "update_enabled = $true" in upd
    assert "update_public_key" not in upd
    prev_pos = installer.index(
        "Copy-Item -LiteralPath $curPath -Destination $prevPath -Force -ErrorAction Stop"
    )
    cur_pos = installer.index("Write-SecureAsciiFile -Path $curPath")
    assert prev_pos < cur_pos
    assert "$savedOldCurrent = $true" in installer
    assert "Copy-Item -LiteralPath $prevPath -Destination $curPath -Force -ErrorAction Stop" in installer
    assert "Start-ScheduledTask -TaskName $secTask" in installer


def test_install_syncs_user_copy_and_reports_failure():
    installer = (ROOT / "install.ps1").read_text(encoding="utf-8")
    assert "$userStreamer = Join-Path $BaseDir 'streamer.exe'" in installer
    assert "Copy-Item -LiteralPath $dst -Destination $userStreamer -Force -ErrorAction Stop" in installer
    assert "warning: could not update user-mode streamer" in installer
    assert "$securePrefix = $SecureDir.TrimEnd(" in installer
    assert '($_.ExecutablePath -like "$securePrefix*" -or $_.CommandLine -like "*$securePrefix*")' in installer
    assert "if ($ok -and -not $secureFailed)" in installer
    assert "McpGatewayAgent connected, but lock-screen streamer mode setup failed" in installer
    assert "lock-screen streamer mode rolled back to previous current.json" in installer
    assert "if ($sm.streamer_sha256)" in installer


def test_uninstall_stops_launcher_and_checks_residuals():
    uninstaller = (ROOT / "uninstall.ps1").read_text(encoding="utf-8")
    assert "*McpGatewayAgentSecure\\launcher.ps1*" in uninstaller
    assert "$left.Count -gt 0" in uninstaller
    assert "warning: lock-screen processes still running" in uninstaller
    assert "warning: lock-screen directory still exists" in uninstaller
    assert "$securePrefix = $secureDir.TrimEnd(" in uninstaller
    assert "Remove-Item -LiteralPath $secureDir -Recurse -Force" in uninstaller
    assert "if ($secureCleanupFailed)" in uninstaller
    assert uninstaller.rindex("exit 1") > uninstaller.index("if ($secureCleanupFailed)")
    unreg_pos = uninstaller.index(
        "Unregister-ScheduledTask -TaskName 'McpGatewaySecureDesktop'"
    )
    launcher_pos = uninstaller.index("'*McpGatewayAgentSecure\\launcher.ps1*'")
    streamer_pos = uninstaller.index(
        "$_.Name -in @('streamer.exe', 'secure-helper.exe')"
    )
    assert unreg_pos < launcher_pos < streamer_pos
    assert "Start-Sleep -Milliseconds 300" in uninstaller


def test_dockerfile_streamer_signing_pins_are_consistent():
    dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
    version = _dockerfile_streamer_arg(dockerfile, "STREAMER_VERSION")
    sha = _dockerfile_streamer_arg(dockerfile, "STREAMER_EXE_SHA256")
    signature = _dockerfile_streamer_arg(dockerfile, "STREAMER_EXE_SIGNATURE")
    public_key = _dockerfile_streamer_arg(dockerfile, "STREAMER_EXE_PUBLIC_KEY")
    broker = (ROOT / "streamer" / "src" / "secure" / "broker.rs").read_text(encoding="utf-8")
    assert f'BUILTIN_UPDATE_PUBLIC_KEY: &str = "{public_key}"' in broker
    _load_signing_tool().verify_metadata(
        public_key, signature, version, sha, 1
    )


def test_dockerfile_streamer_build_requires_signed_metadata():
    dockerfile = (ROOT / "Dockerfile").read_text(encoding="utf-8")
    start = dockerfile.index('url = os.environ.get("STREAMER_EXE_URL", "")')
    end = dockerfile.index("PYEOF", start)
    block = dockerfile[start:end]
    assert (
        'assert ver and sha and sig and pub, '
        '"streamer version/sha/signature/public_key must all be pinned"'
    ) in block
    assert "if sig:" not in block
    assert 'pathlib.Path("/app/vendor/streamer.sig").write_text(sig)' in block
    assert 'pathlib.Path("/app/vendor/streamer.pub").write_text(pub)' in block
