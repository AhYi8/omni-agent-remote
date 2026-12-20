#!/usr/bin/env python3
"""Build agent.ps1 from agent-src/ fragments (step 3 modularization).

The shipped Windows client stays a single self-contained agent.ps1
(the gateway serves it as one download and clients self-update from
it), but humans and agents edit the numbered fragments in agent-src/.
Fragments concatenate in filename order, byte for byte.

Usage:
    python3 build_agent.py           # rewrite agent.ps1
    python3 build_agent.py --check   # fail if agent.ps1 is out of sync

Guards (a client that fails to parse bricks remote control):
- every fragment and the result must be pure ASCII (PS5.1 without a
  BOM parses as GBK; one non-ASCII byte can break the whole script)
- exactly one $script:ClientVersion assignment must exist
Real syntax proof remains tests/test_remote.py plus a device run;
a naive brace count false-positives on here-strings, so none here.
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent
SRC = ROOT / "agent-src"
OUT = ROOT / "agent.ps1"


def build():
    parts = sorted(SRC.glob("*.ps1"))
    if not parts:
        raise SystemExit("no fragments in agent-src/")
    chunks = []
    for part in parts:
        raw = part.read_bytes()
        bad = [i for i, b in enumerate(raw) if b >= 128]
        if bad:
            raise SystemExit(
                f"{part.name}: non-ASCII byte at offset {bad[0]} "
                "(agent.ps1 must stay pure ASCII for PS5.1)")
        if b"\r" in raw:
            raise SystemExit(f"{part.name}: CR found, fragments use LF")
        chunks.append(raw)
    data = b"".join(chunks)
    text = data.decode("ascii")
    versions = re.findall(r"\$script:ClientVersion\s*=\s*'[^']+'", text)
    if len(versions) != 1:
        raise SystemExit(
            f"expected exactly one ClientVersion, found {len(versions)}")
    return data


def main():
    data = build()
    if "--check" in sys.argv[1:]:
        if OUT.read_bytes() != data:
            raise SystemExit(
                "agent.ps1 is out of sync with agent-src/; "
                "run: python3 build_agent.py")
        print("agent.ps1 in sync with agent-src/")
        return
    OUT.write_bytes(data)
    print(f"wrote agent.ps1 ({len(data)} bytes)")


if __name__ == "__main__":
    main()
