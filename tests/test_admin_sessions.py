#!/usr/bin/env python3
"""Admin login sessions persist across gateway restarts (sliding 12h)."""
import json
import os
import stat
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
from gateway_auth import Admin, Config  # noqa: E402


def make_cfg(tmp):
    cfg_path = Path(tmp) / "config.json"
    cfg_path.write_text(json.dumps({
        "data_dir": tmp,
        "tokens_file": f"{tmp}/tokens.json",
        "admin_file": f"{tmp}/admin.json",
    }))
    return Config(str(cfg_path))


def main():
    with tempfile.TemporaryDirectory() as tmp:
        cfg = make_cfg(tmp)
        admin = Admin(cfg)
        admin.set_password("correct horse battery")
        res = admin.login("127.0.0.1", "correct horse battery")
        assert res, "login failed"
        sid, csrf = res
        cookie = f"lgw_admin={sid}"

        # Persisted atomically with 0600, no transient fields.
        path = Path(cfg.admin_sessions_file)
        assert path.exists(), "sessions file not written"
        assert stat.S_IMODE(path.stat().st_mode) == 0o600
        data = json.loads(path.read_text())
        assert data[sid]["csrf"] == csrf
        assert set(data[sid]) == {"csrf", "expires"}

        # Restart: a fresh Admin over the same state dir restores it.
        admin2 = Admin(cfg)
        sid2, rec = admin2.session(cookie)
        assert sid2 == sid and rec["csrf"] == csrf, "session lost on restart"
        assert not rec.get("_renewed"), "fresh session should not renew yet"

        # Sliding renewal: <11h remaining extends to a full 12h and
        # flags the HTTP layer to refresh the cookie.
        admin2.sessions[sid]["expires"] = time.time() + 3600
        _, rec = admin2.session(cookie)
        assert rec.get("_renewed"), "sliding renewal not flagged"
        assert rec["expires"] > time.time() + 11.9 * 3600
        data = json.loads(path.read_text())
        assert data[sid]["expires"] == rec["expires"]
        assert "_renewed" not in data[sid]

        # Expired sessions are dropped on load and on access.
        admin2.sessions[sid]["expires"] = time.time() - 1
        admin2._save_locked()
        admin3 = Admin(cfg)
        assert admin3.session(cookie) == (None, None)

        # Logout and password change clear persisted sessions.
        sid, _ = admin3.login("127.0.0.1", "correct horse battery")
        admin3.logout(sid)
        assert Admin(cfg).session(f"lgw_admin={sid}") == (None, None)
        sid, _ = admin3.login("127.0.0.1", "correct horse battery")
        admin3.set_password("new password 123")
        assert Admin(cfg).session(f"lgw_admin={sid}") == (None, None)
    print("admin sessions ok")


if __name__ == "__main__":
    main()
