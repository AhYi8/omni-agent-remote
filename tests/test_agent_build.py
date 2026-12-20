#!/usr/bin/env python3
"""agent.ps1 must be exactly the concatenation of agent-src/ fragments.

Edit fragments, run `python3 build_agent.py`, commit both. This test
fails on drift in either direction (fragment edited without rebuild,
or agent.ps1 hand-edited)."""
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

def test_agent_build():
    r = subprocess.run(
        [sys.executable, str(ROOT / "build_agent.py"), "--check"],
        capture_output=True, text=True)
    assert r.returncode == 0, r.stdout + r.stderr


if __name__ == "__main__":
    test_agent_build()
    print("test_agent_build: agent.ps1 in sync with agent-src/")
