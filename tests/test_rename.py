#!/usr/bin/env python3
"""Device rename: registry-level checks (references follow the name)."""
import json
import os
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))
os.environ.setdefault("DATA_DIR", tempfile.mkdtemp())

from gateway_auth import Config  # noqa: E402
from gateway_hosts import HostRegistry  # noqa: E402


class Audit:
    def write(self, entry):
        pass


def main():
    tmp = Path(tempfile.mkdtemp())
    cfg = Config()
    cfg.hosts_file = str(tmp / "hosts.json")
    cfg.enroll_file = str(tmp / "enroll.json")
    cfg.settings_file = str(tmp / "settings.json")
    cfg.tokens_file = str(tmp / "tokens.json")
    reg = HostRegistry(cfg, Audit())

    rec_a, _ = reg.register_host("lenovo", "ADMIN", "Administrator")
    rec_b, _ = reg.register_host("gemini-agent", "cb4f", "root")
    reg.set_default_device("gemini-agent")
    Path(cfg.tokens_file).write_text(json.dumps([
        {"name": "bound", "scope": "full", "host": "gemini-agent"},
        {"name": "free", "scope": "full"},
    ]))

    # invalid / duplicate / unknown
    ok, _, err = reg.rename("gemini-agent", "！！！")
    assert not ok and "不合法" in err, err
    ok, _, err = reg.rename("gemini-agent", "lenovo")
    assert not ok and "已经有设备" in err, err
    ok, _, err = reg.rename("nope", "x1")
    assert not ok and err == "未知设备", err

    # sanitization matches register_host (lowercase, spaces -> -)
    ok, cleaned, err = reg.rename("gemini-agent", "Gemini Agent 2")
    assert ok and cleaned == "gemini-agent-2", (ok, cleaned, err)
    assert reg.host_by_name("gemini-agent-2")["id"] == rec_b["id"]
    assert reg.host_by_name("gemini-agent") is None
    assert reg.default_device() == "gemini-agent-2"
    tokens = json.loads(Path(cfg.tokens_file).read_text())
    assert tokens[0]["host"] == "gemini-agent-2", tokens
    assert "host" not in tokens[1], tokens
    # credential untouched: same record id + hash
    assert (reg.host_by_name("gemini-agent-2")["credential_sha256"]
            == rec_b["credential_sha256"])
    # file permissions stay 600 after atomic write
    assert oct(Path(cfg.hosts_file).stat().st_mode)[-3:] == "600"

    # rename back; same-name rename is a no-op success
    ok, cleaned, _ = reg.rename("gemini-agent-2", "gemini-agent")
    assert ok and cleaned == "gemini-agent"
    ok, cleaned, _ = reg.rename("gemini-agent", "gemini-agent")
    assert ok and cleaned == "gemini-agent"
    assert reg.default_device() == "gemini-agent"

    print("test_rename OK")


if __name__ == "__main__":
    main()
