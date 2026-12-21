"""Shared helpers for the Omni-Agent-Remote gateway (split from gateway.py)."""
import json
import os
import threading
import time
from pathlib import Path

STATE_LOCK = threading.RLock()

VERSION = "0.7.15"
SUPPORTED_PROTOCOLS = {"2025-06-18", "2025-03-26", "2024-11-05"}
STARTED_AT = time.time()


def atomic_write_json(path, data):
    path = Path(path)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False))
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def log(msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S%z')} {msg}", flush=True)
