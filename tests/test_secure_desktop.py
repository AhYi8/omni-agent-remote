"""Lock-screen helper wiring: static contracts that do not need a locked desktop."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def test_secure_helper_contracts_are_present():
    helper = (ROOT / "secure-helper" / "src" / "protocol.rs").read_text(encoding="utf-8")
    for frag in ("PROTOCOL_VERSION", "FRAME_MAGIC", "FRAME_SLOTS", "InputEvent"):
        assert frag in helper
    worker = (ROOT / "secure-helper" / "src" / "worker.rs").read_text(encoding="utf-8")
    for frag in ("OpenInputDesktop", "secure desktop not active", "input_thread",
                 "mcp-gateway-secure-"):
        assert frag in worker or frag in helper or frag in (
            ROOT / "secure-helper" / "src" / "capture.rs").read_text(encoding="utf-8")
    streamer = (ROOT / "streamer" / "src" / "secure_desktop.rs").read_text(encoding="utf-8")
    for frag in ("FRAME_MAGIC", "send_input", "latest_frame", "protocol"):
        assert frag in streamer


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
    for frag in ("启用锁屏控制", "secureStatusMap", "loadSecureStatus"):
        assert frag in admin_page


def test_agent_version_and_ascii_artifact():
    header = (ROOT / "agent-src" / "01-header.ps1").read_text(encoding="utf-8")
    agent = (ROOT / "agent.ps1").read_text(encoding="ascii")
    import re
    m = re.search(r"\$script:ClientVersion = '([^']+)'", header)
    assert m and f"$script:ClientVersion = '{m.group(1)}'" in agent
