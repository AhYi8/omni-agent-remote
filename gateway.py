#!/usr/bin/env python3
"""MCP gateway for Windows PCs.

Exposes the home Windows PC (Windows-MCP desktop tools + SSH command
execution) as a remote Streamable-HTTP MCP server, so that ephemeral
agents with no persistent workspace can control it with just a URL and
a bearer token. All long-lived secrets (SSH key to the PC, Windows-MCP
auth key) stay on this gateway host; agents never receive them.

Stdlib only. Run under systemd; see deploy/ for units and OpenResty vhost.
"""
import argparse
import base64
import hashlib
import hmac
import json
import os
import re
import secrets
import socket
import struct
import subprocess
import sys
import threading
from urllib.parse import parse_qs, quote, unquote, urlencode, urlparse
import time
import uuid
import urllib.error
import urllib.request
from collections import defaultdict, deque
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

VERSION = "0.7.0"
SUPPORTED_PROTOCOLS = {"2025-06-18", "2025-03-26", "2024-11-05"}
READONLY_TOOLS = {
    "ControlStatus", "DisplayInventory", "Snapshot", "Screenshot",
    "Scrape", "Wait", "WaitFor", "gateway_status", "list_devices",
    "list_dir", "read_file", "search_files", "system_info",
    "list_processes", "list_windows",
}
DEVICE_ID_PROP = {
    "type": "string",
    "description": (
        "Which PC to control, by device name from list_devices "
        "(see list_devices). Omit to use the owner's default device."),
}
TOOL_GROUPS = {
    "desktop": {"list_windows", "focus_window", "open_url"},
    "command": {"ssh_exec", "system_info", "list_processes", "http_get"},
    "files": {"upload_file", "download_file", "list_dir", "read_file",
              "write_file", "search_files"},
    "dsh": {"dsh"},
    "system": {"gateway_status", "list_devices"},
}
LOCAL_TOOL_NAMES = {"Drag", "ssh_exec", "gateway_status", "upload_file",
                    "download_file", "list_devices", "dsh",
                    "list_dir", "read_file", "write_file", "search_files",
                    "system_info", "list_processes", "list_windows",
                    "focus_window", "open_url", "http_get"}
NEW_TOOL_NAMES = {"list_dir", "read_file", "write_file", "search_files",
                  "system_info", "list_processes", "list_windows",
                  "focus_window", "open_url", "http_get"}


def tool_group(name):
    for group, names in TOOL_GROUPS.items():
        if names and name in names:
            return group
    return "desktop"


def group_allowed(token, name):
    groups = token.get("tool_groups")
    if groups is None:
        return True
    return tool_group(name) in groups


LOCAL_TOOLS = [
    {
        "name": "Drag",
        "description": (
            "Drag from one point to another (mouse down, smooth move, "
            "release). Use for sliders, drag-and-drop, and swipe gestures; "
            "mode=window moves the foreground window instead of dragging "
            "its title bar (avoids dragging browser tabs). "
            "Coordinates are screen pixels/points from Snapshot."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "from": {"type": "array", "items": {"type": "integer"},
                         "description": "Start [x, y]"},
                "to": {"type": "array", "items": {"type": "integer"},
                       "description": "End [x, y]"},
                "mode": {"type": "string", "enum": ["mouse", "window"],
                         "default": "mouse",
                         "description": "window: move the foreground window by (to-from) offset via Win32, no mouse drag (avoids dragging browser tabs). mouse: real mouse drag for sliders/files."},
                "steps": {"type": "integer", "minimum": 1, "maximum": 50,
                          "default": 10,
                          "description": "Intermediate points (more = slower/smoother)"},
                "device_id": DEVICE_ID_PROP,
            },
            "required": ["from", "to"],
        },
    },
    {
        "name": "ssh_exec",
        "description": (
            "Run a command on the Windows PC over SSH and return stdout, "
            "stderr and exit code. Default shell is PowerShell. Use this "
            "for file operations, running programs, and anything the "
            "desktop tools cannot do."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Command to run"},
                "shell": {"type": "string", "enum": ["powershell", "cmd", "zsh", "bash"],
                          "default": "powershell"},
                "timeout_sec": {"type": "integer", "minimum": 1,
                                "maximum": 300, "default": 60},
                "device_id": DEVICE_ID_PROP,
            },
            "required": ["command"],
        },
    },
    {
        "name": "gateway_status",
        "description": (
            "Report gateway health for a device: whether it is reachable. "
            "Omit device_id for the default device."
        ),
        "inputSchema": {"type": "object",
                        "properties": {"device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "upload_file",
        "description": (
            "Write a file on the PC from base64 content (max 10MB). "
            "Parent directories are created."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {"type": "string",
                         "description": "Absolute Windows path, e.g. C:\\\\Users\\\\me\\\\file.txt"},
                "content_base64": {"type": "string"},
                "device_id": DEVICE_ID_PROP,
            },
            "required": ["path", "content_base64"],
        },
    },
    {
        "name": "download_file",
        "description": (
            "Read a file from the PC (max 10MB) and return it as base64 "
            "plus a short-lived download link."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "path": {"type": "string",
                         "description": "Absolute Windows path"},
                "device_id": DEVICE_ID_PROP,
            },
            "required": ["path"],
        },
    },
    {
        "name": "dsh",
        "description": (
            "Talk to the DSH agent running on the PC (dsh-webapi). "
            "action=status: DSH status. workspaces: list workspaces. "
            "create_workspace: add workspace (path, title). "
            "sessions: list sessions (workspace_id, search, limit). "
            "create_session: new session (workspace_id, title). "
            "delete_session: delete session (session_id). "
            "read: read a session's history (session_id, limit). "
            "questions/todos/stats: session questions, todos, stats. "
            "prompt: send a message to a session and wait for its reply "
            "(session_id, message). Only available on PCs with DSH."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": {"type": "string",
                           "enum": ["status", "workspaces",
                                    "create_workspace", "sessions",
                                    "create_session", "delete_session",
                                    "read", "questions", "todos", "stats",
                                    "prompt"]},
                "session_id": {"type": "string"},
                "workspace_id": {"type": "string"},
                "message": {"type": "string"},
                "search": {"type": "string",
                           "description": "Filter sessions by title"},
                "title": {"type": "string"},
                "path": {"type": "string",
                         "description": "Local directory for create_workspace"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                          "default": 50},
                "device_id": DEVICE_ID_PROP,
            },
            "required": ["action"],
        },
    },
    {
        "name": "list_devices",
        "description": (
            "List all PCs this gateway can control, with online status and "
            "which one is the default. Pass a device's name as device_id "
            "to any other tool to control that PC."
        ),
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "list_dir",
        "description": "List a directory on the PC: name, type (file/dir), "
                       "size and modified time for each entry. Prefer this "
                       "over writing a shell script to explore files.",
        "inputSchema": {"type": "object", "properties": {
            "path": {"type": "string",
                     "description": "Directory path; omit for home dir"},
            "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                      "default": 200},
            "device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "read_file",
        "description": "Read a text file on the PC (first max_bytes, "
                       "default 200KB, max 1MB). For binary files use "
                       "download_file instead.",
        "inputSchema": {"type": "object", "properties": {
            "path": {"type": "string"},
            "max_bytes": {"type": "integer", "minimum": 1,
                          "maximum": 1048576, "default": 204800},
            "device_id": DEVICE_ID_PROP}, "required": ["path"]},
    },
    {
        "name": "write_file",
        "description": "Write text to a file on the PC (UTF-8, parent dirs "
                       "created). Set append=true to append instead of "
                       "overwriting.",
        "inputSchema": {"type": "object", "properties": {
            "path": {"type": "string"},
            "content": {"type": "string"},
            "append": {"type": "boolean", "default": False},
            "device_id": DEVICE_ID_PROP},
            "required": ["path", "content"]},
    },
    {
        "name": "search_files",
        "description": "Search files under a directory by filename wildcard "
                       "(e.g. *.log) and optionally a keyword contained "
                       "in the file. Returns matching paths.",
        "inputSchema": {"type": "object", "properties": {
            "path": {"type": "string",
                     "description": "Root directory; omit for home dir"},
            "pattern": {"type": "string", "default": "*",
                        "description": "Filename wildcard, e.g. *.txt"},
            "keyword": {"type": "string",
                        "description": "Only files containing this text"},
            "max_depth": {"type": "integer", "minimum": 0, "maximum": 10,
                          "default": 5},
            "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                      "default": 200},
            "device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "system_info",
        "description": "System summary of the PC in one call: OS, CPU, "
                       "memory, disks, uptime, hostname, user.",
        "inputSchema": {"type": "object",
                        "properties": {"device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "list_processes",
        "description": "List running processes on the PC sorted by CPU "
                       "time: pid, name, cpu seconds, memory MB.",
        "inputSchema": {"type": "object", "properties": {
            "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                      "default": 50},
            "device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "list_windows",
        "description": "List visible windows on the PC: title, pid and "
                       "position/size (Windows; on macOS titles per app).",
        "inputSchema": {"type": "object", "properties": {
            "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                      "default": 200},
            "device_id": DEVICE_ID_PROP}},
    },
    {
        "name": "focus_window",
        "description": "Bring the window whose title contains the given "
                       "text to the foreground.",
        "inputSchema": {"type": "object", "properties": {
            "title": {"type": "string",
                      "description": "Substring of the window title"},
            "device_id": DEVICE_ID_PROP}, "required": ["title"]},
    },
    {
        "name": "open_url",
        "description": "Open an http(s) URL in the PC's default browser.",
        "inputSchema": {"type": "object", "properties": {
            "url": {"type": "string"},
            "device_id": DEVICE_ID_PROP}, "required": ["url"]},
    },
    {
        "name": "http_get",
        "description": "HTTP GET from the PC itself (reaches intranet "
                       "services): returns status code, response headers "
                       "and body (truncated).",
        "inputSchema": {"type": "object", "properties": {
            "url": {"type": "string"},
            "timeout_sec": {"type": "integer", "minimum": 1,
                            "maximum": 120, "default": 30},
            "max_bytes": {"type": "integer", "minimum": 1,
                          "maximum": 1048576, "default": 204800},
            "device_id": DEVICE_ID_PROP}, "required": ["url"]},
    },
]
MAX_BODY = 14 * 1024 * 1024
MAX_OUTPUT = 200 * 1024
# --- built-in convenience tools (list_dir etc.) ---------------------------
# Implemented as generated scripts sent over the existing exec RPC, so no
# client update is needed. User parameters travel as base64 JSON inside
# the script: the only interpolated value is base64 (safe charset), so
# paths/URLs/titles cannot inject shell code.

_PS_HEADER = ("$ErrorActionPreference='Stop'; "
              "$p=[Text.Encoding]::UTF8.GetString("
              "[Convert]::FromBase64String('__PARAMS_B64__'))"
              " | ConvertFrom-Json; ")

_PS_BODIES = {
    "list_dir": r"""
$path = if ($p.path) { $p.path } else { $env:USERPROFILE }
$items = @(Get-ChildItem -LiteralPath $path -Force | Sort-Object Name |
  Select-Object -First $p.limit | ForEach-Object {
    [ordered]@{name=$_.Name
      type=$(if ($_.PSIsContainer) {'dir'} else {'file'})
      size=$(if ($_.PSIsContainer) {$null} else {$_.Length})
      modified=$_.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss')} })
[ordered]@{path=$path; count=$items.Count; entries=$items} |
  ConvertTo-Json -Depth 4
""",
    "read_file": r"""
$fs = [IO.File]::OpenRead($p.path)
try {
  $buf = New-Object byte[] $p.max_bytes
  $n = $fs.Read($buf, 0, $p.max_bytes); $total = $fs.Length
} finally { $fs.Dispose() }
$text = [Text.Encoding]::UTF8.GetString($buf, 0, $n)
"[file: $($p.path) size=$total bytes, showing first $n]`n$text"
""",
    "write_file": r"""
$dir = Split-Path -Parent $p.path
if ($dir -and -not (Test-Path -LiteralPath $dir)) {
  New-Item -ItemType Directory -Path $dir -Force | Out-Null }
$enc = New-Object Text.UTF8Encoding($false)
if ($p.append) { [IO.File]::AppendAllText($p.path, $p.content, $enc) }
else { [IO.File]::WriteAllText($p.path, $p.content, $enc) }
"written: $($p.path) ($([Text.Encoding]::UTF8.GetByteCount($p.content)) bytes$(if ($p.append) {', appended'}))"
""",
    "search_files": r"""
$root = if ($p.path) { $p.path } else { $env:USERPROFILE }
$found = @()
$deadline = (Get-Date).AddSeconds(60)
Get-ChildItem -LiteralPath $root -Recurse -Depth $p.max_depth -File -Force `
    -ErrorAction SilentlyContinue |
  Where-Object { $_.Name -like $p.pattern } | ForEach-Object {
    if ($found.Count -ge $p.limit) { return }
    if ((Get-Date) -gt $deadline) { return }
    if ($p.keyword) {
      if ($_.Length -gt 5MB) { return }
      $m = Select-String -LiteralPath $_.FullName -SimpleMatch `
             -Pattern $p.keyword -List -ErrorAction SilentlyContinue
      if (-not $m) { return } }
    $found += [ordered]@{path=$_.FullName; size=$_.Length
      modified=$_.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss')} }
[ordered]@{root=$root; count=$found.Count; files=$found} |
  ConvertTo-Json -Depth 4
""",
    "system_info": r"""
$os = Get-CimInstance Win32_OperatingSystem
$cs = Get-CimInstance Win32_ComputerSystem
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$disks = @(Get-CimInstance Win32_LogicalDisk -Filter 'DriveType=3' |
  ForEach-Object { [ordered]@{drive=$_.DeviceID
    size_gb=[math]::Round($_.Size/1GB,1)
    free_gb=[math]::Round($_.FreeSpace/1GB,1)} })
[ordered]@{hostname=$env:COMPUTERNAME; user=$env:USERNAME
  os=$os.Caption; os_version=$os.Version; cpu=$cpu.Name.Trim()
  cpu_cores=$cpu.NumberOfCores
  ram_total_gb=[math]::Round($cs.TotalPhysicalMemory/1GB,1)
  ram_free_gb=[math]::Round($os.FreePhysicalMemory/1MB,1)
  uptime_hours=[math]::Round(((Get-Date)-$os.LastBootUpTime).TotalHours,1)
  disks=$disks} | ConvertTo-Json -Depth 4
""",
    "list_processes": r"""
$procs = @(Get-Process | Sort-Object CPU -Descending |
  Select-Object -First $p.limit | ForEach-Object {
    [ordered]@{pid=$_.Id; name=$_.ProcessName
      cpu_sec=$(if ($null -eq $_.CPU) {0} else {[math]::Round($_.CPU,1)})
      mem_mb=[math]::Round($_.WorkingSet64/1MB,1)} })
[ordered]@{count=$procs.Count; processes=$procs} | ConvertTo-Json -Depth 3
""",
    "list_windows": r"""
Add-Type -Namespace W -Name U2 -MemberDefinition '[DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr l); public delegate bool EnumWindowsProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h); [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n); [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r); [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid); [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow(); public struct RECT{public int L,T,R,B;}'
$global:gwWins = @(); $global:gwFg = [W.U2]::GetForegroundWindow()
$cb = [W.U2+EnumWindowsProc]{ param($h, $l)
  if ([W.U2]::IsWindowVisible($h)) {
    $sb = New-Object Text.StringBuilder 512
    [void][W.U2]::GetWindowText($h, $sb, 512)
    $title = $sb.ToString()
    if ($title) {
      $r = New-Object W.U2+RECT
      [void][W.U2]::GetWindowRect($h, [ref]$r)
      $wpid = 0; [void][W.U2]::GetWindowThreadProcessId($h, [ref]$wpid)
      $global:gwWins += [ordered]@{title=$title; pid=[int]$wpid
        x=$r.L; y=$r.T; w=$r.R-$r.L; h=$r.B-$r.T
        foreground=($h -eq $global:gwFg)} } }
  return $true }
[void][W.U2]::EnumWindows($cb, [IntPtr]::Zero)
$wins = @($global:gwWins | Select-Object -First $p.limit)
[ordered]@{count=$wins.Count; windows=$wins} | ConvertTo-Json -Depth 3
Remove-Variable -Name gwWins, gwFg -Scope Global -ErrorAction SilentlyContinue
""",
    "focus_window": r"""
Add-Type -Namespace W -Name U3 -MemberDefinition '[DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc cb, IntPtr l); public delegate bool EnumWindowsProc(IntPtr h, IntPtr l); [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h); [DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, System.Text.StringBuilder s, int n); [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h); [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd); [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);'
$global:gwHit = $null; $global:gwTitle = ''
$cb = [W.U3+EnumWindowsProc]{ param($h, $l)
  if (-not $global:gwHit -and [W.U3]::IsWindowVisible($h)) {
    $sb = New-Object Text.StringBuilder 512
    [void][W.U3]::GetWindowText($h, $sb, 512)
    $title = $sb.ToString()
    if ($title -and $title.IndexOf($p.title,
        [StringComparison]::OrdinalIgnoreCase) -ge 0) {
      $global:gwHit = $h; $global:gwTitle = $title } }
  return $true }
[void][W.U3]::EnumWindows($cb, [IntPtr]::Zero)
if (-not $global:gwHit) { throw "no window title contains: $($p.title)" }
if ([W.U3]::IsIconic($global:gwHit)) {
  [void][W.U3]::ShowWindow($global:gwHit, 9) }
[void][W.U3]::SetForegroundWindow($global:gwHit)
"focused: $global:gwTitle"
Remove-Variable -Name gwHit, gwTitle -Scope Global -ErrorAction SilentlyContinue
""",
    "open_url": r"""
Start-Process $p.url
"opened: $($p.url)"
""",
    "http_get": r"""
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
$req = [Net.HttpWebRequest]::Create($p.url)
$req.Timeout = $p.timeout_sec * 1000
$req.AllowAutoRedirect = $true
try { $resp = $req.GetResponse() }
catch [Net.WebException] {
  if ($_.Exception.Response) { $resp = $_.Exception.Response }
  else { throw } }
$status = [int]$resp.StatusCode
$htext = ($resp.Headers.AllKeys | ForEach-Object {
  "$($_): $($resp.Headers[$_])" }) -join "`n"
$stream = $resp.GetResponseStream()
$buf = New-Object byte[] ($p.max_bytes + 1)
$read = 0
while ($read -lt $buf.Length) {
  $n = $stream.Read($buf, $read, $buf.Length - $read)
  if ($n -le 0) { break }
  $read += $n }
$resp.Close()
$body = [Text.Encoding]::UTF8.GetString($buf, 0,
  [Math]::Min($read, $p.max_bytes))
if ($read -gt $p.max_bytes) { $body += "`n...[truncated]" }
"status: $status`n--- headers ---`n$htext`n--- body ---`n$body"
""",
}

_MAC_SCRIPT = r'''
import base64, fnmatch, json, os, platform, shutil, subprocess, sys
import urllib.error, urllib.request
from pathlib import Path
p = json.loads(base64.b64decode("__PARAMS_B64__").decode())
tool = p.pop("_tool")
home = str(Path.home())

def out(obj):
    print(json.dumps(obj, ensure_ascii=False, indent=1))

if tool == "list_dir":
    path = p.get("path") or home
    entries = []
    for e in sorted(os.scandir(path), key=lambda x: x.name.lower()):
        try:
            st = e.stat()
            entries.append({"name": e.name,
                            "type": "dir" if e.is_dir() else "file",
                            "size": None if e.is_dir() else st.st_size,
                            "modified": __import__("time").strftime(
                                "%Y-%m-%d %H:%M:%S",
                                __import__("time").localtime(st.st_mtime))})
        except OSError:
            continue
        if len(entries) >= p["limit"]:
            break
    out({"path": path, "count": len(entries), "entries": entries})
elif tool == "read_file":
    fp = Path(p["path"])
    total = fp.stat().st_size
    with fp.open("rb") as f:
        shown = f.read(p["max_bytes"])
    print(f"[file: {p['path']} size={total} bytes, "
          f"showing first {len(shown)}]")
    sys.stdout.write(shown.decode("utf-8", "replace"))
elif tool == "write_file":
    fp = Path(p["path"])
    fp.parent.mkdir(parents=True, exist_ok=True)
    mode = "a" if p.get("append") else "w"
    with fp.open(mode, encoding="utf-8") as f:
        f.write(p["content"])
    print(f"written: {p['path']} "
          f"({len(p['content'].encode())} bytes"
          f"{', appended' if p.get('append') else ''})")
elif tool == "search_files":
    root = p.get("path") or home
    found = []
    import time as _time
    _deadline = _time.time() + 20
    for dirpath, dirnames, filenames in os.walk(root):
        if _time.time() > _deadline:
            break
        dirnames[:] = [d for d in dirnames if not d.startswith(".")
                       and d not in ("Library", "node_modules", ".git")]
        depth = dirpath[len(root.rstrip("/")):].count(os.sep)
        if depth >= p["max_depth"]:
            dirnames[:] = []
        for fn in filenames:
            if _time.time() > _deadline:
                break
            if len(found) >= p["limit"]:
                break
            if not fnmatch.fnmatch(fn, p["pattern"]):
                continue
            fp = Path(dirpath) / fn
            if p.get("keyword"):
                try:
                    if fp.stat().st_size > 5 * 1024 * 1024:
                        continue
                    if p["keyword"] not in fp.read_text(
                            encoding="utf-8", errors="ignore"):
                        continue
                except OSError:
                    continue
            try:
                st = fp.stat()
            except OSError:
                continue
            found.append({"path": str(fp), "size": st.st_size})
        if len(found) >= p["limit"]:
            break
    out({"root": root, "count": len(found), "files": found})
elif tool == "system_info":
    def sh(*cmd):
        try:
            return subprocess.run(cmd, capture_output=True, text=True,
                                  timeout=10).stdout.strip()
        except Exception:
            return ""
    mem = sh("sysctl", "-n", "hw.memsize")
    disk = shutil.disk_usage("/")
    out({"hostname": platform.node(), "user": os.environ.get("USER", ""),
         "os": "macOS " + platform.mac_ver()[0],
         "cpu": sh("sysctl", "-n", "machdep.cpu.brand_string"),
         "cpu_cores": os.cpu_count(),
         "ram_total_gb": round(int(mem) / 1e9, 1) if mem.isdigit() else None,
         "disk_root_size_gb": round(disk.total / 1e9, 1),
         "disk_root_free_gb": round(disk.free / 1e9, 1),
         "uptime": sh("uptime")})
elif tool == "list_processes":
    raw = subprocess.run(["ps", "-Ao", "pid=,pcpu=,rss=,comm="],
                         capture_output=True, text=True, timeout=15).stdout
    procs = []
    for line in raw.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 4:
            continue
        try:
            procs.append({"pid": int(parts[0]),
                          "cpu_percent": float(parts[1]),
                          "mem_mb": round(int(parts[2]) / 1024, 1),
                          "name": parts[3]})
        except ValueError:
            continue
    procs.sort(key=lambda x: -x["cpu_percent"])
    out(procs[:p["limit"]])
elif tool in ("list_windows", "focus_window"):
    if tool == "list_windows":
        script = ('tell application "System Events"\n set out to ""\n'
                  ' repeat with proc in (every process whose '
                  'background only is false)\n'
                  '  repeat with w in (windows of proc)\n'
                  '   set out to out & (name of proc) & "|" & '
                  '(name of w) & linefeed\n  end repeat\n end repeat\n'
                  ' return out\nend tell')
        try:
            r = subprocess.run(["osascript", "-e", script],
                               capture_output=True, text=True, timeout=8)
        except subprocess.TimeoutExpired:
            raise SystemExit("list_windows timed out (Accessibility "
                             "permission prompt on the Mac?)")
        if r.returncode != 0:
            raise SystemExit("list_windows failed (Accessibility "
                             "permission?): " + r.stderr.strip())
        wins = [{"app": a, "title": t} for a, _, t in
                (ln.partition("|") for ln in r.stdout.splitlines() if ln)]
        out(wins[:p["limit"]])
    else:
        script = ('tell application "System Events"\n'
                  ' repeat with proc in (every process whose '
                  'background only is false)\n'
                  '  repeat with w in (windows of proc)\n'
                  '   if (name of w) contains ' + json.dumps(p["title"], ensure_ascii=False) +
                  ' then\n    set frontmost of proc to true\n'
                  '    return (name of proc) & "|" & (name of w)\n'
                  '   end if\n  end repeat\n end repeat\n'
                  ' return ""\nend tell')
        try:
            r = subprocess.run(["osascript", "-e", script],
                               capture_output=True, text=True, timeout=8)
        except subprocess.TimeoutExpired:
            raise SystemExit("focus_window timed out (Accessibility "
                             "permission prompt on the Mac?)")
        hit = r.stdout.strip()
        if r.returncode != 0 or not hit:
            raise SystemExit("no window title contains: " + p["title"] +
                             (" (" + r.stderr.strip() + ")"
                              if r.stderr.strip() else ""))
        print("focused: " + hit)
elif tool == "open_url":
    subprocess.run(["open", p["url"]], check=True, timeout=15)
    print("opened: " + p["url"])
elif tool == "http_get":
    req = urllib.request.Request(
        p["url"], headers={"User-Agent": "omni-agent-remote http_get"})
    try:
        resp = urllib.request.urlopen(req, timeout=p["timeout_sec"])
        status, headers = resp.status, resp.headers
        body = resp.read(p["max_bytes"] + 1)
    except urllib.error.HTTPError as e:
        status, headers = e.code, e.headers
        body = e.read(p["max_bytes"] + 1)
    text = body[:p["max_bytes"]].decode("utf-8", "replace")
    if len(body) > p["max_bytes"]:
        text += "\n...[truncated]"
    htext = "\n".join(f"{k}: {v}" for k, v in headers.items())
    print(f"status: {status}\n--- headers ---\n{htext}\n"
          f"--- body ---\n{text}")
else:
    raise SystemExit("unknown tool " + tool)
'''


def _clamp_int(v, default, lo, hi):
    try:
        v = int(v)
    except (TypeError, ValueError):
        v = default
    return max(lo, min(hi, v))


_SENSITIVE_PATH_PARTS = (
    "mcpgatewayagent", "launchagents", "launchdaemons",
    "\\start menu\\programs\\startup", "/.ssh/", "\\.ssh\\",
    "administrators_authorized_keys", "authorized_keys",
)

def check_sensitive_path(path):
    low = (path or "").replace("/", "\\").lower()
    if any(part.replace("/", "\\") in low
           for part in _SENSITIVE_PATH_PARTS):
        raise ValueError("path is in a protected location "
                         "(client config / autostart / ssh keys)")

def clean_new_tool_args(name, args):
    """Validate/clamp params for the built-in convenience tools."""
    out = {}
    def req_str(key):
        v = args.get(key)
        if not isinstance(v, str) or not v.strip():
            raise ValueError(f"{key} is required")
        return v
    def opt_str(key, default=""):
        v = args.get(key)
        return v if isinstance(v, str) and v else default
    if name == "list_dir":
        out = {"path": opt_str("path"),
               "limit": _clamp_int(args.get("limit"), 200, 1, 200)}
    elif name == "read_file":
        out = {"path": req_str("path"),
               "max_bytes": _clamp_int(args.get("max_bytes"), 204800,
                                       1, 1048576)}
    elif name == "write_file":
        content = args.get("content")
        if not isinstance(content, str):
            raise ValueError("content is required")
        if len(content.encode()) > 1048576:
            raise ValueError("content too large (max 1MB; "
                             "use upload_file for bigger)")
        out = {"path": req_str("path"), "content": content,
               "append": bool(args.get("append"))}
    elif name == "search_files":
        out = {"path": opt_str("path"),
               "pattern": opt_str("pattern", "*"),
               "keyword": opt_str("keyword"),
               "max_depth": _clamp_int(args.get("max_depth"), 5, 0, 10),
               "limit": _clamp_int(args.get("limit"), 200, 1, 200)}
    elif name == "system_info":
        out = {}
    elif name == "list_processes":
        out = {"limit": _clamp_int(args.get("limit"), 50, 1, 200)}
    elif name == "list_windows":
        out = {"limit": _clamp_int(args.get("limit"), 200, 1, 200)}
    elif name == "focus_window":
        out = {"title": req_str("title")}
    elif name in ("open_url", "http_get"):
        url = req_str("url")
        if not url.lower().startswith(("http://", "https://")):
            raise ValueError("url must start with http:// or https://")
        if any(ord(c) <= 32 for c in url):
            raise ValueError("url contains whitespace/control characters")
        out = {"url": url}
        if name == "http_get":
            out["timeout_sec"] = _clamp_int(args.get("timeout_sec"), 30,
                                            1, 120)
            out["max_bytes"] = _clamp_int(args.get("max_bytes"), 204800,
                                          1, 1048576)
    if out.get("path"):
        check_sensitive_path(out["path"])
    return out


def new_tool_command(name, params, os_name):
    """Build the exec command for a convenience tool on the target OS."""
    payload = dict(params)
    if os_name in ("macos", "linux"):
        payload["_tool"] = name
        b64 = base64.b64encode(
            json.dumps(payload, ensure_ascii=False).encode()).decode()
        script = _MAC_SCRIPT.replace("__PARAMS_B64__", b64)
        return "python3 - <<'PYEOF'\n" + script + "\nPYEOF", (
            "bash" if os_name == "linux" else "zsh")
    b64 = base64.b64encode(
        json.dumps(payload, ensure_ascii=False).encode()).decode()
    return _PS_HEADER.replace("__PARAMS_B64__", b64) + _PS_BODIES[name], \
        "powershell"



STATE_LOCK = threading.RLock()


def atomic_write_json(path, data):
    path = Path(path)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(json.dumps(data, indent=2, ensure_ascii=False))
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def log(msg):
    print(f"{time.strftime('%Y-%m-%dT%H:%M:%S%z')} {msg}", flush=True)


class Config:
    def __init__(self, path=None):
        # Zero-config: no config file needed. Defaults come from the
        # environment; state lives in DATA_DIR (mount a volume there to
        # persist, or leave unmounted for an ephemeral instance).
        raw = {}
        if path and Path(path).exists():
            raw = json.loads(Path(path).read_text())
        data_dir = os.environ.get("DATA_DIR") or raw.get(
            "data_dir", "/state" if Path("/state").is_dir() else "./data")
        Path(data_dir).mkdir(parents=True, exist_ok=True)
        self.data_dir = data_dir
        self.listen_host = os.environ.get(
            "LISTEN_HOST", raw.get("listen_host", "0.0.0.0"))
        self.listen_port = int(os.environ.get(
            "LISTEN_PORT", raw.get("listen_port", 8766)))
        self.tokens_file = raw.get(
            "tokens_file", f"{data_dir}/tokens.json")
        self.audit_log = raw.get("audit_log", f"{data_dir}/audit.log")
        self.disabled_file = raw.get(
            "disabled_file", f"{data_dir}/DISABLED")
        self.allowed_origins = set(raw.get("allowed_origins", []))
        self.admin_file = raw.get("admin_file", f"{data_dir}/admin.json")
        self.admin_html = raw.get(
            "admin_html", str(Path(__file__).with_name("admin.html")))
        self.cert_path = raw.get("cert_path", "")
        self.public_url = raw.get("public_url", "")
        self.webhook_url = raw.get("webhook_url", "")
        # Remote desktop (MediaMTX). RTSP publish host defaults to the
        # Host header of the admin request; override when the publish
        # address differs from the admin domain.
        self.remote_rtsp_host = os.environ.get(
            "REMOTE_RTSP_HOST", raw.get("remote_rtsp_host", ""))
        self.remote_rtsp_port = int(os.environ.get(
            "REMOTE_RTSP_PORT", raw.get("remote_rtsp_port", 8554)))
        self.remote_whep_base = os.environ.get(
            "REMOTE_WHEP_BASE", raw.get("remote_whep_base", "/remote"))
        self.remote_session_ttl = int(os.environ.get(
            "REMOTE_SESSION_TTL", raw.get("remote_session_ttl", 7200)))
        # 443 relay: tunnel target is always the local MediaMTX RTSP
        # port (never client-chosen: not an arbitrary TCP proxy).
        self.remote_tunnel_target_host = os.environ.get(
            "REMOTE_TUNNEL_TARGET_HOST",
            raw.get("remote_tunnel_target_host", "127.0.0.1"))
        self.remote_tunnel_target_port = int(os.environ.get(
            "REMOTE_TUNNEL_TARGET_PORT",
            raw.get("remote_tunnel_target_port", self.remote_rtsp_port)))
        state_dir = str(Path(self.tokens_file).parent)
        self.hosts_file = raw.get("hosts_file", f"{state_dir}/hosts.json")
        self.enroll_file = raw.get("enroll_file", f"{state_dir}/enroll.json")
        self.settings_file = raw.get("settings_file",
                                     f"{state_dir}/settings.json")
        self.remote_sessions_file = raw.get(
            "remote_sessions_file", f"{state_dir}/remote_sessions.json")
        self.oauth_file = raw.get(
            "oauth_file", f"{state_dir}/oauth.json")
        base = Path(__file__).parent
        self.client_ps1 = raw.get("client_ps1", str(base / "agent.ps1"))
        self.install_ps1 = raw.get("install_ps1", str(base / "install.ps1"))
        self.uninstall_ps1 = raw.get("uninstall_ps1",
                                     str(base / "uninstall.ps1"))

    def tokens(self):
        try:
            return json.loads(Path(self.tokens_file).read_text())
        except Exception:
            return []


class Audit:
    def __init__(self, path):
        self.path = path
        self.lock = threading.Lock()

    def write(self, entry):
        if not self.path:
            return
        entry = {"ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"), **entry}
        with self.lock:
            try:
                with open(self.path, "a", encoding="utf-8") as f:
                    f.write(json.dumps(entry, ensure_ascii=False) + "\n")
            except Exception as e:
                log(f"audit write failed: {e}")


def summarize_args(tool, args):
    """Audit-safe arg summary: never log typed text / clipboard bodies."""
    if not isinstance(args, dict):
        return {}
    out = {}
    for k, v in args.items():
        if k in ("text", "content_base64", "message", "content") or (
                tool in ("Type", "Clipboard", "MultiEdit")
                and isinstance(v, str)):
            out[k] = f"<{len(str(v))} chars>"
        elif tool == "ssh_exec" and k == "command":
            out[k] = str(v)[:1000]
        elif isinstance(v, str):
            out[k] = v[:80] + ("…" if len(v) > 80 else "")
        elif isinstance(v, (int, float, bool)) or v is None:
            out[k] = v
        else:
            out[k] = f"<{type(v).__name__}>"
    return out


OAUTH_ACCESS_TTL = 24 * 3600
OAUTH_REFRESH_TTL = 180 * 86400
OAUTH_CODE_TTL = 300
OAUTH_SCOPES = ("mcp", "offline_access")


def _sha256_hex(text):
    return hashlib.sha256(text.encode()).hexdigest()


class OAuthStore:
    """OAuth 2.1 authorization server state for MCP clients that cannot
    send a static bearer token (Gemini custom connectors, ChatGPT, ...).

    Supports dynamic client registration (RFC 7591), authorization code
    + PKCE (S256 only), refresh-token rotation and revocation. Every
    issued access token is bound to a regular gateway token record, so
    scope / device binding / tool groups / revocation in the admin
    console keep applying. Secrets, codes and tokens are stored hashed.
    """

    def __init__(self, cfg):
        self.cfg = cfg
        self.failures = defaultdict(deque)   # authorize/token attempts
        self.registrations = defaultdict(deque)
        self.token_failures = defaultdict(deque)
        self.authorize_gets = defaultdict(deque)
        self.lock = threading.Lock()

    # -- persistence ---------------------------------------------------
    def _load(self):
        try:
            data = json.loads(Path(self.cfg.oauth_file).read_text())
        except Exception:
            data = {}
        for key in ("clients", "codes", "access", "refresh", "nonces"):
            if not isinstance(data.get(key), list):
                data[key] = []
        now = time.time()
        for key in ("codes", "access", "refresh", "nonces"):
            data[key] = [r for r in data[key]
                         if r.get("expires_at", 0) > now]
        return data

    def _save(self, data):
        atomic_write_json(self.cfg.oauth_file, data)

    # -- throttling ------------------------------------------------------
    def throttled(self, ip, bucket="failures", limit=20, window=600):
        now = time.time()
        with self.lock:
            dq = getattr(self, bucket)[ip]
            while dq and dq[0] < now - window:
                dq.popleft()
            return len(dq) >= limit

    def note_failure(self, ip, bucket="failures"):
        with self.lock:
            getattr(self, bucket)[ip].append(time.time())

    # -- clients ---------------------------------------------------------
    def register_client(self, meta):
        """Validate RFC 7591 metadata; return (client, secret_or_None)
        or raise ValueError with an OAuth error code."""
        uris = meta.get("redirect_uris")
        if not isinstance(uris, list) or not uris or len(uris) > 10:
            raise ValueError("invalid_redirect_uri")
        for uri in uris:
            if not isinstance(uri, str) or len(uri) > 2048:
                raise ValueError("invalid_redirect_uri")
            # urlparse silently strips CR/LF/tab: reject control chars,
            # whitespace, backslash and fragment outright (CRLF header
            # injection via _redirect, review 2026-12-20).
            if any(ord(c) <= 32 or ord(c) == 127 or c == "\\"
                   for c in uri) or "#" in uri:
                raise ValueError("invalid_redirect_uri")
            p = urlparse(uri)
            local = p.hostname in ("localhost", "127.0.0.1", "::1")
            if p.fragment or p.username or p.password or not p.hostname:
                raise ValueError("invalid_redirect_uri")
            if p.scheme != "https" and not (p.scheme == "http" and local):
                raise ValueError("invalid_redirect_uri")
        grants = meta.get("grant_types") or ["authorization_code"]
        if not isinstance(grants, list) or not all(
                isinstance(g, str) for g in grants) or not set(grants) <= {
                "authorization_code", "refresh_token"}:
            raise ValueError("invalid_client_metadata")
        if "authorization_code" not in grants:
            grants = ["authorization_code"] + list(grants)
        responses = meta.get("response_types") or ["code"]
        if not isinstance(responses, list) or not all(
                isinstance(r, str) for r in responses) or \
                not set(responses) <= {"code"}:
            raise ValueError("invalid_client_metadata")
        auth_method = meta.get("token_endpoint_auth_method") or \
            "client_secret_basic"
        if auth_method not in ("client_secret_basic", "client_secret_post",
                               "none"):
            raise ValueError("invalid_client_metadata")
        name = str(meta.get("client_name") or "MCP client").strip()[:80] \
            or "MCP client"
        client_id = "oac_" + secrets.token_urlsafe(18)
        secret = None
        rec = {
            "client_id": client_id,
            "client_name": name,
            "redirect_uris": uris,
            "grant_types": grants,
            "response_types": responses,
            "token_endpoint_auth_method": auth_method,
            "created_at": int(time.time()),
            "last_used": 0,
        }
        if auth_method != "none":
            secret = secrets.token_urlsafe(32)
            rec["secret_sha256"] = _sha256_hex(secret)
        with STATE_LOCK:
            data = self._load()
            # Cap open registration: drop oldest never-used clients.
            while len(data["clients"]) >= 200:
                stale = [c for c in data["clients"] if not c.get("last_used")]
                if not stale:
                    break
                data["clients"].remove(
                    min(stale, key=lambda c: c.get("created_at", 0)))
            data["clients"].append(rec)
            self._save(data)
        return rec, secret

    def get_client(self, client_id):
        if not client_id:
            return None
        for rec in self._load()["clients"]:
            if hmac.compare_digest(rec["client_id"], str(client_id)):
                return rec
        return None

    def verify_client(self, client_id, secret):
        """Return client record if credentials check out, else None.
        Public clients (auth method none) need no secret; PKCE still
        protects the code exchange."""
        rec = self.get_client(client_id)
        if rec is None:
            return None
        if rec.get("token_endpoint_auth_method") == "none":
            return rec
        if secret and hmac.compare_digest(
                _sha256_hex(secret), rec.get("secret_sha256", "")):
            return rec
        return None

    # -- consent-form nonces ---------------------------------------------
    def new_nonce(self, client_id, redirect_uri, challenge):
        nonce = secrets.token_urlsafe(24)
        with STATE_LOCK:
            data = self._load()
            data["nonces"] = data["nonces"][-499:]
            data["nonces"].append({
                "sha256": _sha256_hex(nonce), "client_id": client_id,
                "redirect_uri": redirect_uri, "challenge": challenge,
                "expires_at": time.time() + 600})
            self._save(data)
        return nonce

    def consume_nonce(self, nonce, client_id, redirect_uri, challenge):
        if not nonce:
            return False
        digest = _sha256_hex(nonce)
        with STATE_LOCK:
            data = self._load()
            for rec in list(data["nonces"]):
                if hmac.compare_digest(digest, rec.get("sha256", "")):
                    data["nonces"].remove(rec)
                    self._save(data)
                    return (rec.get("client_id") == client_id
                            and rec.get("redirect_uri") == redirect_uri
                            and rec.get("challenge") == challenge)
        return False

    # -- authorization codes ----------------------------------------------
    def create_code(self, client_id, redirect_uri, challenge,
                    token_name, scope, token_sha256=""):
        code = secrets.token_urlsafe(32)
        with STATE_LOCK:
            data = self._load()
            data["codes"].append({
                "sha256": _sha256_hex(code), "client_id": client_id,
                "redirect_uri": redirect_uri, "challenge": challenge,
                "token_name": token_name, "scope": scope,
                "token_sha256": token_sha256,
                "expires_at": time.time() + OAUTH_CODE_TTL})
            self._save(data)
        return code

    def redeem_code(self, code, client_id, redirect_uri, verifier):
        """Single-use code + PKCE check. Returns code record or None."""
        if not code or not verifier:
            return None
        digest = _sha256_hex(code)
        with STATE_LOCK:
            data = self._load()
            rec = None
            for cand in list(data["codes"]):
                if hmac.compare_digest(digest, cand.get("sha256", "")):
                    rec = cand
                    data["codes"].remove(cand)
                    break
            self._save(data)
        if rec is None or rec.get("client_id") != client_id:
            return None
        if not redirect_uri or rec.get("redirect_uri") != redirect_uri:
            return None
        if not re.fullmatch(r"[A-Za-z0-9\-._~]{43,128}", verifier):
            return None
        calc = base64.urlsafe_b64encode(
            hashlib.sha256(verifier.encode()).digest()
        ).rstrip(b"=").decode()
        if not hmac.compare_digest(calc, rec.get("challenge", "")):
            return None
        return rec

    # -- access / refresh tokens -------------------------------------------
    def issue_tokens(self, client_id, token_name, scope, family=None,
                     token_sha256="", with_refresh=True):
        access = "oat_" + secrets.token_urlsafe(32)
        refresh = "ort_" + secrets.token_urlsafe(32)
        now = time.time()
        family = family or secrets.token_urlsafe(12)
        with STATE_LOCK:
            data = self._load()
            data["access"].append({
                "sha256": _sha256_hex(access), "client_id": client_id,
                "token_name": token_name, "scope": scope,
                "token_sha256": token_sha256,
                "family": family, "expires_at": now + OAUTH_ACCESS_TTL})
            if with_refresh:
                data["refresh"].append({
                    "sha256": _sha256_hex(refresh), "client_id": client_id,
                    "token_name": token_name, "scope": scope,
                    "token_sha256": token_sha256,
                    "family": family,
                    "expires_at": now + OAUTH_REFRESH_TTL})
            else:
                refresh = ""
            for client in data["clients"]:
                if client["client_id"] == client_id:
                    client["last_used"] = int(now)
            self._save(data)
        return access, refresh

    def rotate_refresh(self, refresh, client_id):
        """Rotate a refresh token. Reusing an already-rotated token
        revokes the whole family (theft signal)."""
        if not refresh:
            return None
        digest = _sha256_hex(refresh)
        with STATE_LOCK:
            data = self._load()
            rec = None
            for cand in data["refresh"]:
                if hmac.compare_digest(digest, cand.get("sha256", "")):
                    rec = cand
                    break
            if rec is None or rec.get("client_id") != client_id:
                return None
            if rec.get("rotated"):
                fam = rec.get("family")
                data["refresh"] = [r for r in data["refresh"]
                                   if r.get("family") != fam]
                data["access"] = [r for r in data["access"]
                                  if r.get("family") != fam]
                self._save(data)
                return None
            rec["rotated"] = True
            # Keep the rotated record briefly for reuse detection.
            rec["expires_at"] = min(rec["expires_at"],
                                    time.time() + 7 * 86400)
            self._save(data)
        return rec

    def lookup_access(self, token):
        if not token:
            return None
        digest = _sha256_hex(token)
        for rec in self._load()["access"]:
            if hmac.compare_digest(digest, rec.get("sha256", "")):
                return rec
        return None

    def revoke(self, token, client_id=""):
        """RFC 7009: only the owning client may revoke; revoking a
        refresh token cascades to its whole family."""
        if not token:
            return
        digest = _sha256_hex(token)
        with STATE_LOCK:
            data = self._load()
            fam = None
            for r in data["refresh"]:
                if hmac.compare_digest(digest, r.get("sha256", "")) and \
                        (not client_id or r.get("client_id") == client_id):
                    fam = r.get("family")
            def keep(r):
                if client_id and r.get("client_id") != client_id:
                    return True
                if hmac.compare_digest(digest, r.get("sha256", "")):
                    return False
                return not (fam and r.get("family") == fam)
            data["access"] = [r for r in data["access"] if keep(r)]
            data["refresh"] = [r for r in data["refresh"] if keep(r)]
            self._save(data)

    def purge_token(self, token_name, token_sha256=""):
        """Drop every grant bound to a revoked gateway token, so a
        same-named token created later cannot revive old clients."""
        with STATE_LOCK:
            data = self._load()
            for key in ("codes", "access", "refresh"):
                data[key] = [r for r in data[key]
                             if not (r.get("token_name") == token_name
                                     or (token_sha256 and r.get(
                                         "token_sha256") == token_sha256))]
            self._save(data)


class AuthGuard:
    """Bearer-token auth with per-IP failure throttling."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.oauth = OAuthStore(cfg)
        self.failures = defaultdict(deque)
        self.lock = threading.Lock()
        self._touched = {}

    def _touch(self, name, now):
        # Persist last_used at most once a minute per token.
        if now - self._touched.get(name, 0) < 60:
            return
        self._touched[name] = now
        try:
            with STATE_LOCK:
                records = self.cfg.tokens()
                for rec in records:
                    if rec["name"] == name:
                        rec["last_used"] = time.strftime(
                            "%Y-%m-%dT%H:%M:%S%z", time.localtime(now))
                atomic_write_json(self.cfg.tokens_file, records)
        except Exception:
            pass

    def check(self, ip, header):
        """Return token record dict or None. Raises PermissionError if banned."""
        now = time.time()
        with self.lock:
            dq = self.failures[ip]
            while dq and dq[0] < now - 600:
                dq.popleft()
            if len(dq) >= 20:
                raise PermissionError("too many failed auth attempts")
        token = ""
        if header and header.lower().startswith("bearer "):
            token = header[7:].strip()
        if not token:
            # No credential presented: MCP clients probe this way to
            # discover OAuth metadata; don't count it as a failure.
            return None
        digest = hashlib.sha256(token.encode()).hexdigest()
        records = self.cfg.tokens()
        matched = None
        for rec in records:
            if hmac.compare_digest(digest, rec.get("sha256", "")):
                matched = rec
                break
        if matched is None:
            # OAuth access token: resolve to its bound gateway token so
            # scope/device/tool restrictions and revocation still apply.
            grant = self.oauth.lookup_access(token)
            if grant:
                for rec in records:
                    # Immutable binding: a same-named token created
                    # after revocation must not revive the grant.
                    if grant.get("token_sha256"):
                        bound = hmac.compare_digest(
                            grant["token_sha256"], rec.get("sha256", ""))
                    else:
                        bound = rec["name"] == grant.get("token_name")
                    if bound:
                        matched = dict(rec)
                        matched["via_oauth"] = grant.get("client_id", "")
                        break
        if matched is not None:
            if matched.get("expires_at") and matched["expires_at"] < now:
                matched = None
            else:
                allow = matched.get("ip_allowlist") or []
                if allow:
                    import ipaddress
                    try:
                        addr = ipaddress.ip_address(ip)
                        if not any(addr in ipaddress.ip_network(
                                c, strict=False) for c in allow):
                            matched = None
                    except ValueError:
                        matched = None
            if matched is not None:
                self._touch(matched["name"], now)
                return matched
        with self.lock:
            self.failures[ip].append(now)
        return None


STARTED_AT = time.time()


def hash_password(salt, password):
    return hashlib.sha256(f"{salt}:{password}".encode()).hexdigest()


class Admin:
    """Password login + in-memory sessions for the web console."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.sessions = {}  # sid -> {csrf, expires}
        self.failures = defaultdict(deque)
        self.lock = threading.Lock()

    def enabled(self):
        return bool(self.cfg.admin_file and Path(self.cfg.admin_file).exists())

    def check_password(self, password):
        try:
            rec = json.loads(Path(self.cfg.admin_file).read_text())
        except Exception:
            return False
        return hmac.compare_digest(
            hash_password(rec.get("salt", ""), password), rec.get("sha256", ""))

    def set_password(self, password):
        with self.lock:
            self.sessions.clear()
        salt = secrets.token_hex(16)
        Path(self.cfg.admin_file).write_text(json.dumps(
            {"salt": salt, "sha256": hash_password(salt, password)}))
        os.chmod(self.cfg.admin_file, 0o600)

    def login(self, ip, password):
        now = time.time()
        with self.lock:
            dq = self.failures[ip]
            while dq and dq[0] < now - 600:
                dq.popleft()
            if len(dq) >= 10:
                raise PermissionError("too many failed logins")
        if not self.check_password(password):
            with self.lock:
                self.failures[ip].append(now)
            return None
        sid = secrets.token_urlsafe(32)
        csrf = secrets.token_urlsafe(24)
        with self.lock:
            self.sessions[sid] = {"csrf": csrf, "expires": now + 12 * 3600}
        return sid, csrf

    def session(self, cookie_header):
        sid = ""
        for part in (cookie_header or "").split(";"):
            part = part.strip()
            if part.startswith("lgw_admin="):
                sid = part[len("lgw_admin="):]
        with self.lock:
            rec = self.sessions.get(sid)
            if rec and rec["expires"] > time.time():
                return sid, rec
            self.sessions.pop(sid, None)
        return None, None

    def logout(self, sid):
        with self.lock:
            self.sessions.pop(sid, None)


# ---------------------------------------------------------------------------
# WebSocket agent hosts (v2): PCs connect out to wss://<domain>/agent and
# receive tool-call RPCs over that connection. No reverse SSH tunnel and
# no sshd on the PC; only outbound 443 is needed.
# ---------------------------------------------------------------------------

WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
WS_MAX_MESSAGE = 32 * 1024 * 1024


class WSConnection:
    """Minimal RFC6455 server-side connection over a hijacked socket."""

    def __init__(self, sock):
        self.sock = sock
        self.send_lock = threading.Lock()
        self.closed = False

    def _recv_exact(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise ConnectionError("socket closed")
            buf += chunk
        return buf

    def recv_message(self):
        """Return (opcode, payload bytes). Handles fragmentation/ping."""
        payload = b""
        msg_opcode = None
        while True:
            head = self._recv_exact(2)
            fin = head[0] & 0x80
            opcode = head[0] & 0x0F
            masked = head[1] & 0x80
            length = head[1] & 0x7F
            if length == 126:
                length = struct.unpack(">H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack(">Q", self._recv_exact(8))[0]
            if length > WS_MAX_MESSAGE:
                raise ConnectionError("message too large")
            mask = self._recv_exact(4) if masked else None
            data = self._recv_exact(length) if length else b""
            if mask:
                data = bytes(b ^ mask[i % 4] for i, b in enumerate(data))
            if opcode == 0x9:  # ping -> pong
                self._send_frame(0xA, data)
                continue
            if opcode == 0xA:  # pong
                continue
            if opcode == 0x8:  # close
                raise ConnectionError("client closed")
            if opcode in (0x1, 0x2):
                msg_opcode = opcode
                payload = data
            elif opcode == 0x0:
                payload += data
            if len(payload) > WS_MAX_MESSAGE:
                raise ConnectionError("message too large")
            if fin:
                return msg_opcode or 0x1, payload

    def _send_frame(self, opcode, data):
        if isinstance(data, str):
            data = data.encode()
        head = bytes([0x80 | opcode])
        n = len(data)
        if n < 126:
            head += bytes([n])
        elif n < 65536:
            head += bytes([126]) + struct.pack(">H", n)
        else:
            head += bytes([127]) + struct.pack(">Q", n)
        with self.send_lock:
            self.sock.sendall(head + data)

    def send_json(self, obj):
        self._send_frame(0x1, json.dumps(obj, ensure_ascii=False))

    def send_binary(self, data):
        self._send_frame(0x2, data)

    def close(self):
        self.closed = True
        try:
            self._send_frame(0x8, b"")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


class AgentHost:
    """One connected PC agent; RPC over its WebSocket."""

    def __init__(self, record, ws, os_name=None):
        self.record = record
        self.ws = ws
        self.os = os_name or record.get("os") or "windows"
        self.pending = {}
        self.lock = threading.Lock()
        self._id = 0
        self.tools_cache = None
        self.tools_at = 0.0
        self.connected_at = time.time()
        self.last_seen = time.time()
        self.stream_progress = None

    def call(self, method, params=None, timeout=180):
        with self.lock:
            self._id += 1
            req_id = self._id
            event = threading.Event()
            self.pending[req_id] = (event, {})
        try:
            self.ws.send_json({"type": "req", "id": req_id,
                               "method": method, "params": params or {}})
        except Exception as e:
            with self.lock:
                self.pending.pop(req_id, None)
            raise RuntimeError(f"host {self.record['name']} send failed: {e}")
        if not event.wait(timeout):
            with self.lock:
                self.pending.pop(req_id, None)
            raise RuntimeError(f"host {self.record['name']} timed out")
        with self.lock:
            _, box = self.pending.pop(req_id, (None, {}))
        if not box.get("ok"):
            raise RuntimeError(box.get("error", "agent error"))
        return box.get("result")

    def fail_all(self, error="host disconnected"):
        with self.lock:
            entries = list(self.pending.values())
        for event, box in entries:
            box["ok"] = False
            box["error"] = error
            event.set()

    def deliver(self, msg):
        req_id = msg.get("id")
        with self.lock:
            entry = self.pending.get(req_id)
        if entry:
            event, box = entry
            box.update(msg)
            event.set()
        self.last_seen = time.time()

    def tools(self, max_age=60):
        now = time.time()
        if self.tools_cache is not None and now - self.tools_at < max_age:
            return self.tools_cache
        result = self.call("tools_list", {}, timeout=30)
        tools = result["tools"] if isinstance(result, dict) else result
        self.tools_cache = tools
        self.tools_at = now
        return tools


class HostRegistry:
    """Persisted host records + enrollment codes + live connections."""

    def __init__(self, cfg, audit):
        self.cfg = cfg
        self.audit = audit
        self.lock = threading.Lock()
        self.online = {}  # host_id -> AgentHost

    # -- persistence ---------------------------------------------------
    def _load(self, path):
        try:
            return json.loads(Path(path).read_text())
        except Exception:
            return []

    def _save(self, path, records):
        with STATE_LOCK:
            atomic_write_json(path, records)

    def hosts(self):
        return self._load(self.cfg.hosts_file)

    def host_by_name(self, name):
        for h in self.hosts():
            if h["name"] == name:
                return h
        return None

    # -- enrollment ------------------------------------------------------
    def create_enroll_code(self, name_hint="", ttl=600):
        code = secrets.token_urlsafe(24)
        with self.lock:
            records = [r for r in self._load(self.cfg.enroll_file)
                       if r.get("expires", 0) > time.time()]
            records.append({
                "sha256": hashlib.sha256(code.encode()).hexdigest(),
                "name_hint": name_hint,
                "expires": time.time() + ttl,
                "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            })
            self._save(self.cfg.enroll_file, records)
        return code

    def redeem_enroll_code(self, code):
        digest = hashlib.sha256((code or "").encode()).hexdigest()
        with self.lock:
            records = self._load(self.cfg.enroll_file)
            kept, found = [], None
            for r in records:
                if (found is None and r.get("expires", 0) > time.time()
                        and hmac.compare_digest(digest, r.get("sha256", ""))):
                    found = r
                elif r.get("expires", 0) > time.time():
                    kept.append(r)
            self._save(self.cfg.enroll_file, kept)
            return found

    def register_host(self, name, hostname, username):
        base = "".join(c if c.isalnum() or c in "-_" else "-"
                       for c in (name or hostname or "pc").strip().lower())
        base = base.strip("-") or "pc"
        with self.lock:
            records = self.hosts()
            taken = {h["name"] for h in records}
            name, i = base, 2
            while name in taken:
                name = f"{base}-{i}"
                i += 1
            credential = "lgh_" + secrets.token_urlsafe(32)
            record = {
                "id": uuid.uuid4().hex[:12],
                "name": name,
                "hostname": hostname or "",
                "username": username or "",
                "credential_sha256": hashlib.sha256(
                    credential.encode()).hexdigest(),
                "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                "last_seen": "",
            }
            records.append(record)
            self._save(self.cfg.hosts_file, records)
            return record, credential

    def authenticate(self, host_id, credential):
        digest = hashlib.sha256((credential or "").encode()).hexdigest()
        for h in self.hosts():
            if h["id"] == host_id and hmac.compare_digest(
                    digest, h.get("credential_sha256", "")):
                return h
        return None

    def revoke(self, name):
        with self.lock:
            records = self.hosts()
            target = [h for h in records if h["name"] == name]
            self._save(self.cfg.hosts_file,
                       [h for h in records if h["name"] != name])
            for h in target:
                agent = self.online.pop(h["id"], None)
                if agent:
                    agent.ws.close()
            return bool(target)

    # -- live connections --------------------------------------------------
    def update_services(self, name, services):
        with self.lock:
            records = self.hosts()
            for h in records:
                if h.get("name") == name:
                    h["services"] = services if isinstance(services, list) else []
            self._save(self.cfg.hosts_file, records)

    def attach(self, record, ws, services=None, os_name=None):
        os_name = os_name if os_name in ("macos", "windows", "linux") else \
            (record.get("os") or "windows")
        agent = AgentHost(record, ws, os_name)
        with self.lock:
            old = self.online.get(record["id"])
            self.online[record["id"]] = agent
            records = self.hosts()
            for h in records:
                if h["id"] == record["id"]:
                    h["last_seen"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
                    h["services"] = services if isinstance(services, list) else ([services] if services else [])
                    h["os"] = os_name
            self._save(self.cfg.hosts_file, records)
        if old:
            old.ws.close()
        return agent

    def detach(self, agent):
        agent.fail_all()
        with self.lock:
            if self.online.get(agent.record["id"]) is agent:
                self.online.pop(agent.record["id"], None)
        # persist last_seen
        try:
            with self.lock:
                records = self.hosts()
                for h in records:
                    if h["id"] == agent.record["id"]:
                        h["last_seen"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
                self._save(self.cfg.hosts_file, records)
        except Exception:
            pass

    def agent_for_name(self, name):
        record = self.host_by_name(name)
        if not record:
            return None, None
        with self.lock:
            return record, self.online.get(record["id"])

    # -- default device ----------------------------------------------------
    def default_device(self):
        try:
            rec = json.loads(Path(self.cfg.settings_file).read_text())
            return rec.get("default_device") or ""
        except Exception:
            return ""

    def settings(self):
        try:
            return json.loads(Path(self.cfg.settings_file).read_text())
        except Exception:
            return {}

    def save_settings(self, **kw):
        with STATE_LOCK:
            rec = self.settings()
            rec.update(kw)
            atomic_write_json(self.cfg.settings_file, rec)

    def set_default_device(self, name):
        self.save_settings(default_device=name)

    def webhook_url(self):
        return self.settings().get("webhook_url") or self.cfg.webhook_url

    def notify(self, event, **kw):
        url = self.webhook_url()
        if not url:
            return
        payload = {"event": event, "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                   **kw}

        def send():
            try:
                req = urllib.request.Request(
                    url, data=json.dumps(payload).encode(),
                    headers={"Content-Type": "application/json"})
                urllib.request.urlopen(req, timeout=10).read()
            except Exception as e:
                log(f"webhook failed: {e}")
        threading.Thread(target=send, daemon=True).start()

    def set_disabled(self, name, disabled):
        with self.lock:
            records = self.hosts()
            found = False
            for h in records:
                if h["name"] == name:
                    h["disabled"] = bool(disabled)
                    found = True
                    if disabled:
                        agent = self.online.pop(h["id"], None)
                        if agent:
                            agent.ws.close()
            if found:
                self._save(self.cfg.hosts_file, records)
            return found

    def status_list(self):
        out = []
        with self.lock:
            online = dict(self.online)
        for h in self.hosts():
            agent = online.get(h["id"])
            out.append({
                "id": h["id"], "name": h["name"],
                "hostname": h.get("hostname", ""),
                "username": h.get("username", ""),
                "created": h.get("created", ""),
                "last_seen": h.get("last_seen", ""),
                "online": agent is not None,
                "disabled": bool(h.get("disabled")),
                "services": h.get("services", []),
                "os": h.get("os") or "windows",
                "connected_sec": (round(time.time() - agent.connected_at)
                                  if agent else None),
            })
        return out


REMOTE_STREAM_W = 1920
REMOTE_STREAM_H = 1200
REMOTE_DIRECT_FPS, REMOTE_DIRECT_KBPS = 60, 2500
REMOTE_RELAY_FPS, REMOTE_RELAY_KBPS = 30, 1500
# Adaptive tiers (mirror agent.ps1 $script:StreamTiers): RustDesk-
# scale bitrates (desktop frames mostly repeat; 3-9Mbps only bought
# queueing delay). Adaptation drops bitrate first, then fps, driven
# by ffmpeg speed on the client and browser lag feedback via
# /admin/api/remote/feedback. Resolution is fixed per session.
REMOTE_TIERS = [
    {"tier": 0, "fps": 60, "bitrate_kbps": 2500},
    {"tier": 1, "fps": 60, "bitrate_kbps": 1800},
    {"tier": 2, "fps": 30, "bitrate_kbps": 1500},
    {"tier": 3, "fps": 30, "bitrate_kbps": 1000},
    {"tier": 4, "fps": 15, "bitrate_kbps": 800},
]


def remote_tier(tier):
    try:
        tier = int(tier)
    except (TypeError, ValueError):
        tier = 0
    return REMOTE_TIERS[max(0, min(tier, len(REMOTE_TIERS) - 1))]


def choose_remote_channel(direct_ok):
    """Direct RTSP when reachable; else 443 relay at reduced quality."""
    if direct_ok:
        return {"channel": "direct", "fps": REMOTE_DIRECT_FPS,
                "bitrate_kbps": REMOTE_DIRECT_KBPS}
    return {"channel": "relay443", "fps": REMOTE_RELAY_FPS,
            "bitrate_kbps": REMOTE_RELAY_KBPS}


def remote_path(host_id):
    return "desktop-" + re.sub(r"[^A-Za-z0-9_-]", "-", str(host_id))


def map_remote_coord(nx, ny, real_w, real_h):
    """Normalized (0..1) video coords -> real screen pixels, clamped."""
    x = int(round(min(max(float(nx), 0.0), 1.0) * (real_w - 1)))
    y = int(round(min(max(float(ny), 0.0), 1.0) * (real_h - 1)))
    return x, y


REMOTE_KEY_ALLOW = {
    "Escape", "Tab", "Enter", "Backspace", "Delete", "Insert", "Home",
    "End", "PageUp", "PageDown", "ArrowUp", "ArrowDown", "ArrowLeft",
    "ArrowRight", "Shift", "Control", "Alt", "Meta", "CapsLock",
    "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11",
    "F12", " ", "Space",
}


def clean_remote_events(events, real_w, real_h):
    """Validate browser input events; map coords to real pixels.

    Returns list of client events. Raises ValueError on bad input.
    Text is capped; keys are allowlisted (single chars pass as text).
    """
    if not isinstance(events, list) or not events or len(events) > 200:
        raise ValueError("events must be a list of 1..200")
    out = []
    for ev in events:
        if not isinstance(ev, dict):
            raise ValueError("bad event")
        kind = ev.get("type")
        if kind in ("move", "down", "up", "wheel"):
            try:
                x, y = map_remote_coord(ev["nx"], ev["ny"],
                                        real_w, real_h)
            except (KeyError, TypeError, ValueError):
                raise ValueError("bad coordinates")
            item = {"type": kind, "x": x, "y": y}
            if kind in ("down", "up"):
                button = ev.get("button", "left")
                if button not in ("left", "right", "middle"):
                    raise ValueError("bad button")
                item["button"] = button
            if kind == "wheel":
                item["delta_y"] = max(-2400, min(2400,
                                                 int(ev.get("delta_y", 0))))
                item["delta_x"] = max(-2400, min(2400,
                                                 int(ev.get("delta_x", 0))))
            if kind == "move" and out and out[-1]["type"] == "move":
                out[-1] = item  # coalesce moves only; down/up kept
            else:
                out.append(item)
        elif kind in ("key_down", "key_up"):
            key = str(ev.get("key", ""))
            if key not in REMOTE_KEY_ALLOW and len(key) != 1:
                raise ValueError(f"key not allowed: {key[:20]}")
            out.append({"type": kind, "key": key})
        elif kind == "text":
            text = str(ev.get("text", ""))
            if not text or len(text) > 2000:
                raise ValueError("bad text")
            out.append({"type": "text", "text": text})
        else:
            raise ValueError(f"unknown event type: {kind}")
    return out


class RemoteSessions:
    """Remote-desktop sessions: random publish/view keys, expiry, audit
    hooks live in the handler. Persisted to state (keys at rest, like
    tokens, per owner choice); never in git."""

    def __init__(self, cfg):
        self.cfg = cfg
        self.lock = threading.Lock()
        self.sessions = {}
        try:
            data = json.loads(Path(cfg.remote_sessions_file).read_text())
            if isinstance(data, dict):
                self.sessions = data
        except Exception:
            pass
        self._prune()

    def _save(self):
        try:
            atomic_write_json(self.cfg.remote_sessions_file, self.sessions)
        except Exception as e:
            log(f"remote sessions save failed: {e}")

    def _prune(self):
        now = time.time()
        dead = [k for k, v in self.sessions.items()
                if v.get("expires_at", 0) <= now]
        for k in dead:
            del self.sessions[k]
        if dead:
            self._save()

    def create(self, host_name, host_id):
        with self.lock:
            self._prune()
            # one live session per host: replace any previous
            for k in [k for k, v in self.sessions.items()
                      if v.get("host") == host_name]:
                del self.sessions[k]
            sid = secrets.token_urlsafe(24)
            rec = {
                "id": sid, "host": host_name, "host_id": host_id,
                "path": remote_path(host_id),
                "publish_key": secrets.token_urlsafe(32),
                "view_key": secrets.token_urlsafe(32),
                "created_at": time.time(),
                "expires_at": time.time() + self.cfg.remote_session_ttl,
                "real_w": 0, "real_h": 0, "encoder": "",
                "channel": "", "fps": 0, "bitrate_kbps": 0,
            }
            self.sessions[sid] = rec
            self._save()
            return dict(rec)

    def get(self, sid):
        with self.lock:
            self._prune()
            rec = self.sessions.get(str(sid or ""))
            return dict(rec) if rec else None

    def update(self, sid, **kw):
        with self.lock:
            if sid in self.sessions:
                self.sessions[sid].update(kw)
                self._save()

    def delete(self, sid):
        with self.lock:
            rec = self.sessions.pop(str(sid or ""), None)
            if rec:
                self._save()
            return rec

    def authorize(self, action, path, user, password):
        """MediaMTX HTTP auth callback check."""
        with self.lock:
            self._prune()
            for rec in self.sessions.values():
                if rec["path"] != path:
                    continue
                if action == "publish" and user == "publisher" and \
                        hmac.compare_digest(password, rec["publish_key"]):
                    return True
                if action in ("read", "playback") and user == "viewer" \
                        and hmac.compare_digest(password,
                                                rec["view_key"]):
                    return True
            return False


    def authorize_tunnel(self, session_id, publish_key, path):
        """443-relay tunnel hello check: session + publish key + path
        must all match one live session."""
        with self.lock:
            self._prune()
            rec = self.sessions.get(str(session_id or ""))
            if not rec or rec["path"] != path:
                return None
            if not hmac.compare_digest(str(publish_key or ""),
                                       rec["publish_key"]):
                return None
            return dict(rec)


def _oauth_page(title, body_html):
    """Minimal consent/error page, plain language, no external assets."""
    import html as html_mod
    return f"""<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{html_mod.escape(title)} · Omni-Agent-Remote</title>
<style>
body{{font-family:system-ui,-apple-system,"PingFang SC","Microsoft YaHei",
sans-serif;background:#101418;color:#e8edf2;margin:0;padding:24px;
display:flex;justify-content:center}}
main{{max-width:460px;width:100%;background:#171d24;border:1px solid #2a333f;
border-radius:14px;padding:24px}}
h1{{font-size:20px;margin:0 0 14px}} p{{line-height:1.6;color:#c4cdd7}}
label{{display:block;margin:14px 0 6px;font-size:14px;color:#9fb0c1}}
select,input{{width:100%;box-sizing:border-box;padding:10px;border-radius:8px;
border:1px solid #2a333f;background:#101418;color:#e8edf2;font-size:15px}}
.hint{{font-size:13px;color:#8b9bab}} .err{{color:#ff9c9c}}
.row{{display:flex;gap:10px;margin-top:20px}}
button{{flex:1;padding:11px;border-radius:8px;border:1px solid #2a333f;
background:#1f2731;color:#e8edf2;font-size:15px;cursor:pointer}}
button.primary{{background:#2563eb;border-color:#2563eb;color:#fff}}
</style></head><body><main>
<h1>{html_mod.escape(title)}</h1>
{body_html}
</main></body></html>"""


def _ensure_oauth_token(cfg, client, scope, host):
    """Create (or reuse) the dedicated gateway token an OAuth client is
    bound to, named after the client (e.g. "gemini"). Reconnecting the
    same client reuses its token and applies the newly chosen
    scope/device, instead of piling up tokens."""
    base = re.sub(r"[^a-z0-9]+", "-",
                  client["client_name"].lower()).strip("-") or "oauth"
    base = base[:32]
    with STATE_LOCK:
        records = cfg.tokens()
        for rec in records:
            if rec.get("oauth_client") == client["client_id"]:
                rec["scope"] = scope
                rec.pop("expires_at", None)
                if host:
                    rec["host"] = host
                else:
                    rec.pop("host", None)
                atomic_write_json(cfg.tokens_file, records)
                return rec["name"], rec.get("sha256", "")
        name, n = base, 2
        while any(r["name"] == name for r in records):
            name = f"{base}-{n}"
            n += 1
        token = "lgw_" + secrets.token_urlsafe(32)
        rec = {"name": name, "scope": scope,
               "sha256": _sha256_hex(token), "token": token,
               "oauth_client": client["client_id"],
               "created": time.strftime("%Y-%m-%dT%H:%M:%S%z")}
        if host:
            rec["host"] = host
        records.append(rec)
        atomic_write_json(cfg.tokens_file, records)
        return name, rec["sha256"]


def make_handler(cfg, audit, guard, admin, registry=None):
    remote = RemoteSessions(cfg)
    active_tunnels = {}
    tunnels_lock = threading.Lock()
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        server_version = f"omni-agent-remote/{VERSION}"

        def log_message(self, fmt, *args):
            log(f"{self.client_address[0]} {fmt % args}")

        # -- helpers -----------------------------------------------------
        def _send_json(self, code, obj, extra_headers=None):
            body = json.dumps(obj, ensure_ascii=False).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            for k, v in (extra_headers or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(body)

        def _rpc_error(self, code, rpc_code, message, req_id=None):
            self._send_json(code, {
                "jsonrpc": "2.0", "id": req_id,
                "error": {"code": rpc_code, "message": message},
            })

        def _client_ip(self):
            # Behind OpenResty on loopback: trust X-Real-IP only from local proxy
            if self.client_address[0] in ("127.0.0.1", "::1"):
                real = self.headers.get("X-Real-IP")
                if real:
                    return real.strip()
            return self.client_address[0]

        # -- OAuth 2.1 (for Gemini / ChatGPT style connectors) ----------
        def _base_url(self):
            host = self._safe_host()
            if host:
                proto = ""
                if self.client_address[0] in ("127.0.0.1", "::1"):
                    proto = self.headers.get("X-Forwarded-Proto", "")
                if proto not in ("http", "https"):
                    proto = "http" if host.startswith(
                        ("127.0.0.1", "localhost")) else "https"
                return f"{proto}://{host}"
            if cfg.public_url:
                return cfg.public_url.rstrip("/").removesuffix("/mcp")
            return ""

        def _www_authenticate(self):
            base = self._base_url()
            if base:
                return (f'Bearer resource_metadata="{base}'
                        f'/.well-known/oauth-protected-resource/mcp", '
                        f'scope="mcp"')
            return 'Bearer realm="omni-agent-remote"'

        def _send_html(self, code, body):
            data = body.encode()
            self.send_response(code)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            self.send_header("X-Frame-Options", "DENY")
            self.send_header(
                "Content-Security-Policy",
                "default-src 'none'; style-src 'unsafe-inline'; "
                "frame-ancestors 'none'; base-uri 'none'")
            self.end_headers()
            self.wfile.write(data)

        def _redirect(self, url):
            if "\r" in url or "\n" in url:
                self._send_json(400, {"error": "invalid redirect"})
                return
            self.send_response(302)
            self.send_header("Location", url)
            self.send_header("Content-Length", "0")
            self.send_header("Cache-Control", "no-store")
            self.end_headers()

        def _oauth_error(self, code, error, description=""):
            self._send_json(code, {"error": error,
                                   "error_description": description},
                            {"Cache-Control": "no-store",
                             "Pragma": "no-cache"})

        def _oauth_metadata(self):
            base = self._base_url()
            self._send_json(200, {
                "issuer": base,
                "authorization_endpoint": f"{base}/oauth/authorize",
                "token_endpoint": f"{base}/oauth/token",
                "registration_endpoint": f"{base}/oauth/register",
                "revocation_endpoint": f"{base}/oauth/revoke",
                "response_types_supported": ["code"],
                "grant_types_supported": ["authorization_code",
                                          "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": [
                    "client_secret_basic", "client_secret_post", "none"],
                "revocation_endpoint_auth_methods_supported": [
                    "client_secret_basic", "client_secret_post", "none"],
                "scopes_supported": list(OAUTH_SCOPES),
            }, {"Access-Control-Allow-Origin": "*"})

        def _oauth_protected_resource(self):
            base = self._base_url()
            self._send_json(200, {
                "resource": f"{base}/mcp",
                "authorization_servers": [base],
                "bearer_methods_supported": ["header"],
                "scopes_supported": list(OAUTH_SCOPES),
            }, {"Access-Control-Allow-Origin": "*"})

        def _read_form_body(self):
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                return {}
            if length <= 0 or length > MAX_BODY:
                return {}
            raw = self.rfile.read(length)
            ctype = (self.headers.get("Content-Type") or "").lower()
            if "application/json" in ctype:
                try:
                    body = json.loads(raw)
                    return body if isinstance(body, dict) else {}
                except Exception:
                    return {}
            return {k: v[0] for k, v in
                    parse_qs(raw.decode("utf-8", "replace")).items()}

        def _client_credentials(self, form):
            """Client id/secret from Basic auth or form body."""
            auth = self.headers.get("Authorization") or ""
            if auth.lower().startswith("basic "):
                try:
                    decoded = base64.b64decode(
                        auth[6:].strip()).decode()
                    cid, _, secret = decoded.partition(":")
                    return unquote(cid), unquote(secret)
                except Exception:
                    return "", ""
            return (str(form.get("client_id") or ""),
                    str(form.get("client_secret") or ""))

        def _oauth_register(self):
            ip = self._client_ip()
            if guard.oauth.throttled(ip, "registrations", 30, 3600):
                self._oauth_error(429, "too_many_requests",
                                  "registration rate limit")
                return
            guard.oauth.note_failure(ip, "registrations")
            meta = self._read_json_body()
            try:
                rec, secret = guard.oauth.register_client(meta)
            except ValueError as e:
                self._oauth_error(400, str(e), "invalid client metadata")
                return
            audit.write({"event": "oauth_client_registered", "ip": ip,
                         "client": rec["client_name"]})
            out = {
                "client_id": rec["client_id"],
                "client_id_issued_at": rec["created_at"],
                "client_name": rec["client_name"],
                "redirect_uris": rec["redirect_uris"],
                "grant_types": rec["grant_types"],
                "response_types": rec["response_types"],
                "token_endpoint_auth_method":
                    rec["token_endpoint_auth_method"],
            }
            if secret:
                out["client_secret"] = secret
                out["client_secret_expires_at"] = 0
            self._send_json(201, out, {"Cache-Control": "no-store"})

        def _authorize_params(self, src):
            return {k: str(src.get(k) or "") for k in (
                "response_type", "client_id", "redirect_uri", "scope",
                "state", "code_challenge", "code_challenge_method",
                "resource")}

        def _authorize_redirect_error(self, params, error, description):
            qs = {"error": error, "error_description": description}
            if params.get("state"):
                qs["state"] = params["state"]
            sep = "&" if "?" in params["redirect_uri"] else "?"
            self._redirect(params["redirect_uri"] + sep + urlencode(qs))

        def _validate_authorize(self, params):
            """Return (client, error_page_or_None). Redirectable errors
            are sent by the caller when client+redirect are valid."""
            client = guard.oauth.get_client(params["client_id"])
            if client is None:
                return None, "unknown_client"
            if params["redirect_uri"] not in client["redirect_uris"]:
                return None, "bad_redirect"
            return client, None

        def _oauth_authorize_get(self):
            ip = self._client_ip()
            if guard.oauth.throttled(ip, "authorize_gets", 60, 600):
                self._send_html(429, _oauth_page(
                    "请求太频繁", "<p>请过几分钟再试。</p>"))
                return
            guard.oauth.note_failure(ip, "authorize_gets")
            qs = parse_qs(urlparse(self.path).query)
            params = self._authorize_params(
                {k: v[0] for k, v in qs.items()})
            client, problem = self._validate_authorize(params)
            if problem:
                self._send_html(400, _oauth_page(
                    "连接请求无效",
                    "<p>这个授权链接有问题（客户端未登记或回跳地址"
                    "不匹配）。请回到应用里重新发起连接。</p>"))
                return
            if params["response_type"] != "code":
                self._authorize_redirect_error(
                    params, "unsupported_response_type",
                    "only code is supported")
                return
            if (not re.fullmatch(r"[A-Za-z0-9\-_]{43}",
                                 params["code_challenge"])
                    or params["code_challenge_method"] != "S256"):
                self._authorize_redirect_error(
                    params, "invalid_request", "PKCE S256 is required")
                return
            scopes = params["scope"].split() or ["mcp"]
            if not set(scopes) <= set(OAUTH_SCOPES):
                self._authorize_redirect_error(
                    params, "invalid_scope", "unknown scope")
                return
            self._render_consent(params, client)

        def _render_consent(self, params, client, error=""):
            import html as html_mod
            nonce = guard.oauth.new_nonce(
                params["client_id"], params["redirect_uri"],
                params["code_challenge"])
            hidden = "".join(
                f'<input type="hidden" name="{k}" '
                f'value="{html_mod.escape(v, quote=True)}">'
                for k, v in params.items())
            devices = []
            if registry:
                try:
                    devices = [h["name"] for h in registry.status_list()]
                except Exception:
                    devices = []
            options = ['<option value="">全部设备（连接后自己选）</option>']
            for name in devices:
                esc = html_mod.escape(name, quote=True)
                options.append(f'<option value="{esc}">{esc}</option>')
            err = (f'<p class="err">{html_mod.escape(error)}</p>'
                   if error else "")
            client_name = html_mod.escape(client["client_name"])
            redirect_host = html_mod.escape(
                urlparse(params["redirect_uri"]).hostname or "")
            self._send_html(200, _oauth_page(
                "允许连接你的电脑？",
                f"""{err}
<p><b>{client_name}</b> 想通过 Omni-Agent-Remote 控制你的电脑
（授权后回跳到 {redirect_host}）。</p>
<form method="post" action="/oauth/authorize">
{hidden}
<input type="hidden" name="nonce" value="{nonce}">
<label>权限（用管理员密码时生效）
<select name="scope_choice">
<option value="full">完整控制（看屏幕、点鼠标、打字、执行命令）</option>
<option value="readonly">只读（只能看屏幕和状态）</option>
</select></label>
<label>绑定设备（用管理员密码时生效）
<select name="host_choice">{''.join(options)}</select></label>
<label>管理员密码，或已有的 token
<input type="password" name="credential" autocomplete="current-password"
 required autofocus></label>
<p class="hint">用管理员密码会新建一把专用钥匙（后台 Token 管理里可撤销、
改权限）；粘贴已有 token 则沿用它的权限。注意：设了 IP 白名单的 token
会因为应用服务器 IP 不在名单内而连不上。</p>
<div class="row">
<button type="submit" name="action" value="approve" class="primary">
同意连接</button>
<button type="submit" name="action" value="deny">拒绝</button>
</div>
</form>"""))

        def _oauth_authorize_post(self):
            ip = self._client_ip()
            form = self._read_form_body()
            params = self._authorize_params(form)
            client, problem = self._validate_authorize(params)
            if problem:
                self._send_html(400, _oauth_page(
                    "连接请求无效",
                    "<p>这个授权请求有问题，请回到应用里重新发起连接。</p>"))
                return
            if params["response_type"] != "code" or \
                    not re.fullmatch(r"[A-Za-z0-9\-_]{43}",
                                     params["code_challenge"]) or \
                    params["code_challenge_method"] != "S256":
                self._send_html(400, _oauth_page(
                    "连接请求无效",
                    "<p>这个授权请求有问题，请回到应用里重新发起连接。</p>"))
                return
            if form.get("action") == "deny":
                guard.oauth.consume_nonce(
                    str(form.get("nonce") or ""), params["client_id"],
                    params["redirect_uri"], params["code_challenge"])
                self._authorize_redirect_error(
                    params, "access_denied", "user denied")
                return
            if guard.oauth.throttled(ip, "failures", 10, 600):
                self._send_html(429, _oauth_page(
                    "尝试太多次",
                    "<p>密码错误次数太多，请过几分钟再试。</p>"))
                return
            if not guard.oauth.consume_nonce(
                    str(form.get("nonce") or ""), params["client_id"],
                    params["redirect_uri"], params["code_challenge"]):
                self._render_consent(params, client,
                                     "页面已过期，请重新确认。")
                return
            credential = str(form.get("credential") or "")
            token_name, token_sha = "", ""
            if credential and admin.enabled() and \
                    admin.check_password(credential):
                scope_choice = form.get("scope_choice")
                if scope_choice not in ("full", "readonly"):
                    scope_choice = "full"
                host_choice = str(form.get("host_choice") or "").strip()
                token_name, token_sha = _ensure_oauth_token(
                    cfg, client, scope_choice, host_choice)
                audit.write({"event": "oauth_authorized", "ip": ip,
                             "client": client["client_name"],
                             "token": token_name, "via": "admin"})
            else:
                digest = _sha256_hex(credential) if credential else ""
                for rec in cfg.tokens():
                    if credential and hmac.compare_digest(
                            digest, rec.get("sha256", "")):
                        if not (rec.get("expires_at")
                                and rec["expires_at"] < time.time()):
                            token_name = rec["name"]
                            token_sha = rec.get("sha256", "")
                        break
                if token_name:
                    audit.write({"event": "oauth_authorized", "ip": ip,
                                 "client": client["client_name"],
                                 "token": token_name, "via": "token"})
            if not token_name:
                guard.oauth.note_failure(ip, "failures")
                audit.write({"event": "oauth_authorize_fail", "ip": ip,
                             "client": client["client_name"]})
                self._render_consent(
                    params, client, "密码或 token 不对，请再试一次。")
                return
            scopes = [s for s in params["scope"].split()
                      if s in OAUTH_SCOPES] or ["mcp"]
            code = guard.oauth.create_code(
                params["client_id"], params["redirect_uri"],
                params["code_challenge"], token_name, " ".join(scopes),
                token_sha)
            qs = {"code": code}
            if params["state"]:
                qs["state"] = params["state"]
            sep = "&" if "?" in params["redirect_uri"] else "?"
            self._redirect(params["redirect_uri"] + sep + urlencode(qs))

        def _oauth_token(self):
            ip = self._client_ip()
            if guard.oauth.throttled(ip, "token_failures", 20, 600):
                self._oauth_error(429, "too_many_requests",
                                  "too many failed attempts")
                return
            form = self._read_form_body()
            client_id, secret = self._client_credentials(form)
            client = guard.oauth.verify_client(client_id, secret)
            if client is None:
                guard.oauth.note_failure(ip, "token_failures")
                self._send_json(401, {"error": "invalid_client",
                                      "error_description":
                                      "client authentication failed"},
                                {"WWW-Authenticate": 'Basic realm="oauth"',
                                 "Cache-Control": "no-store"})
                return
            grant_type = str(form.get("grant_type") or "")
            if grant_type == "authorization_code":
                rec = guard.oauth.redeem_code(
                    str(form.get("code") or ""), client_id,
                    str(form.get("redirect_uri") or ""),
                    str(form.get("code_verifier") or ""))
                if rec is None:
                    guard.oauth.note_failure(ip, "token_failures")
                    self._oauth_error(400, "invalid_grant",
                                      "code invalid, expired or PKCE "
                                      "check failed")
                    return
                token_name, scope, family = (rec["token_name"],
                                             rec["scope"], None)
                token_sha = rec.get("token_sha256", "")
            elif grant_type == "refresh_token" and \
                    "refresh_token" in client.get("grant_types", []):
                rec = guard.oauth.rotate_refresh(
                    str(form.get("refresh_token") or ""), client_id)
                if rec is None:
                    guard.oauth.note_failure(ip, "token_failures")
                    self._oauth_error(400, "invalid_grant",
                                      "refresh token invalid or revoked")
                    return
                token_name, scope, family = (rec["token_name"],
                                             rec["scope"],
                                             rec.get("family"))
                token_sha = rec.get("token_sha256", "")
            else:
                self._oauth_error(400, "unsupported_grant_type",
                                  "use authorization_code or refresh_token")
                return
            # Bound gateway token must still exist, be unexpired and
            # be the same token the grant was issued against.
            bound = None
            for r in cfg.tokens():
                if token_sha:
                    if hmac.compare_digest(token_sha, r.get("sha256", "")):
                        bound = r
                        break
                elif r["name"] == token_name:
                    bound = r
                    break
            if bound is None or (bound.get("expires_at")
                                 and bound["expires_at"] < time.time()):
                self._oauth_error(400, "invalid_grant",
                                  "bound token was revoked or expired")
                return
            with_refresh = "refresh_token" in client.get(
                "grant_types", [])
            access, refresh = guard.oauth.issue_tokens(
                client_id, token_name, scope, family, token_sha,
                with_refresh)
            audit.write({"event": "oauth_token_issued", "ip": ip,
                         "client": client["client_name"],
                         "token": token_name, "grant": grant_type})
            payload = {
                "access_token": access,
                "token_type": "Bearer",
                "expires_in": OAUTH_ACCESS_TTL,
                "scope": scope,
            }
            if refresh:
                payload["refresh_token"] = refresh
            self._send_json(200, payload,
                            {"Cache-Control": "no-store",
                             "Pragma": "no-cache"})

        def _oauth_revoke(self):
            ip = self._client_ip()
            if guard.oauth.throttled(ip, "token_failures", 20, 600):
                self._oauth_error(429, "too_many_requests",
                                  "too many failed attempts")
                return
            form = self._read_form_body()
            client_id, secret = self._client_credentials(form)
            if guard.oauth.verify_client(client_id, secret) is None:
                guard.oauth.note_failure(ip, "token_failures")
                self._oauth_error(401, "invalid_client",
                                  "client authentication failed")
                return
            guard.oauth.revoke(str(form.get("token") or ""), client_id)
            self._send_json(200, {}, {"Cache-Control": "no-store"})

        # -- routes ------------------------------------------------------
        def do_GET(self):
            path = self.path.split("?")[0].rstrip("/")
            if path in ("/healthz", "/health"):
                self._send_json(200, {"ok": True})
            elif path in ("/.well-known/oauth-authorization-server",
                          "/.well-known/openid-configuration"):
                self._oauth_metadata()
            elif path in ("/.well-known/oauth-protected-resource",
                          "/.well-known/oauth-protected-resource/mcp"):
                self._oauth_protected_resource()
            elif path == "/oauth/authorize":
                self._oauth_authorize_get()
            elif path == "/mcp":
                # No server-initiated SSE stream; but answer unauthenticated
                # probes with 401 + resource_metadata so OAuth clients can
                # discover the authorization server.
                try:
                    token = guard.check(self._client_ip(),
                                        self.headers.get("Authorization"))
                except PermissionError:
                    token = None
                if token is None:
                    self._send_json(
                        401, {"error": "missing or invalid bearer token"},
                        {"WWW-Authenticate": self._www_authenticate()})
                else:
                    self._send_json(
                        405, {"error": "stateless server; POST JSON-RPC"},
                        {"Allow": "POST"})
            elif path == "/agent":
                self._agent_ws()
            elif path == "/remote-tunnel":
                self._remote_tunnel_ws()
            elif path == "/client.ps1":
                self._serve_file(cfg.client_ps1)
            elif path == "/client.py":
                self._serve_file(str(Path(__file__).parent / "agent.py"))
            elif path == "/install.sh":
                self._serve_install_sh()
            elif path == "/uninstall.sh":
                self._serve_uninstall_sh()
            elif path == "/update.sh":
                self._serve_install_sh()
            elif path == "/install.ps1":
                self._serve_install()
            elif path == "/uninstall.ps1":
                self._serve_uninstall()
            elif path == "/downloads/manifest.json":
                vendor = Path(__file__).parent / "vendor"
                wheels = sorted(vendor.glob("windows_mcp-*.whl"))
                wheel = wheels[-1] if wheels else None
                wmcp_version = ""
                wheel_sha = ""
                if wheel:
                    wmcp_version = wheel.name.split("-")[1].replace("_", ".")
                    wheel_sha = hashlib.sha256(
                        wheel.read_bytes()).hexdigest()
                client = Path(cfg.client_ps1)
                client_version = ""
                client_sha = ""
                if client.exists():
                    text = client.read_text(errors="ignore")
                    client_sha = hashlib.sha256(
                        client.read_bytes()).hexdigest()
                    for line in text.splitlines():
                        if "ClientVersion" in line and "'" in line:
                            client_version = line.split("'")[1]
                            break
                exe = vendor / "windows-mcp.exe"
                exe_sha = ""
                if exe.is_file():
                    stamp = exe.stat().st_mtime
                    if getattr(self, "_exe_sha_stamp", None) != stamp:
                        h = hashlib.sha256()
                        with open(exe, "rb") as f:
                            for chunk in iter(lambda: f.read(1 << 20), b""):
                                h.update(chunk)
                        type(self)._exe_sha = h.hexdigest()
                        type(self)._exe_sha_stamp = stamp
                    exe_sha = type(self)._exe_sha
                exe_ver_file = vendor / "windows-mcp-version.txt"
                exe_version = (exe_ver_file.read_text().strip()
                               if exe_ver_file.is_file() else "")
                mac_client = Path(__file__).parent / "agent.py"
                mac_ver = ""
                if mac_client.is_file():
                    for line in mac_client.read_text(errors="ignore").splitlines():
                        if line.startswith("CLIENT_VERSION"):
                            mac_ver = line.split('"')[1]
                            break
                def _sha(p):
                    if not p.is_file():
                        return ""
                    h = hashlib.sha256()
                    with open(p, "rb") as f:
                        for chunk in iter(lambda: f.read(1 << 20), b""):
                            h.update(chunk)
                    return h.hexdigest()
                mac_ver_file = vendor / "macos-mcp-version.txt"
                self._send_json(200, {
                    "mac_client_version": mac_ver,
                    "mac_client_sha256": _sha(mac_client),
                    "macos_mcp_version": (mac_ver_file.read_text().strip()
                                          if mac_ver_file.is_file() else ""),
                    "macos_mcp_binary": bool(
                        (vendor / "macos-mcp-arm64").is_file()),
                    "macos_mcp_arm64_sha256": _sha(
                        vendor / "macos-mcp-arm64"),
                    "macos_mcp_x86_64_sha256": _sha(
                        vendor / "macos-mcp-x86_64"),
                    "windows_mcp_exe": "windows-mcp.exe" if exe.is_file() else "",
                    "windows_mcp_exe_sha256": exe_sha,
                    "windows_mcp_exe_version": exe_version,
                    "client_version": client_version,
                    "client_sha256": client_sha,
                    "windows_mcp_version": wmcp_version,
                    "wheel": wheel.name if wheel else "",
                    "wheel_sha256": wheel_sha,
                    "gateway_version": VERSION,
                    "ffmpeg_exe": ("ffmpeg.exe" if
                                   (vendor / "ffmpeg.exe").is_file()
                                   else ""),
                    "ffmpeg_sha256": _sha(vendor / "ffmpeg.exe"),
                    "ffmpeg_version": (
                        (vendor / "ffmpeg-version.txt").read_text().strip()
                        if (vendor / "ffmpeg-version.txt").is_file()
                        else ""),
                    # Native streamer (preferred over ffmpeg when
                    # present): hot bitrate/fps, no gear-change
                    # reconnect. Client pre-downloads like ffmpeg.
                    "streamer_exe": ("streamer.exe" if
                                     (vendor / "streamer.exe").is_file()
                                     else ""),
                    "streamer_sha256": _sha(vendor / "streamer.exe"),
                    "streamer_version": (
                        (vendor / "streamer-version.txt").read_text().strip()
                        if (vendor / "streamer-version.txt").is_file()
                        else ""),
                })
            elif path == "/update.ps1":
                proto = self.headers.get("X-Forwarded-Proto", "https")
                host = self.headers.get("Host", "")
                body = (
                    "# McpGatewayAgent one-click update: re-runs the "
                    "installer without an enrollment code, keeping the "
                    "existing registration.\n"
                    f"irm '{proto}://{host}/install.ps1' | iex\n"
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type",
                                 "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            elif path.startswith("/shots/"):
                name = path[len("/shots/"):]
                shots = (Path(cfg.tokens_file).parent / "shots").resolve()
                target = (shots / name).resolve()
                if (name.rsplit(".",1)[-1] in ("png","jpg") and "/" not in name
                        and target.parent == shots and target.is_file()
                        and time.time() - target.stat().st_mtime <= 3600):
                    self._serve_file(str(target), "image/jpeg" if name.endswith(".jpg") else "image/png")
                else:
                    self._send_json(404, {"error": "screenshot expired"})
            elif path.startswith("/files/"):
                from urllib.parse import quote, unquote
                name = unquote(path[len("/files/"):])
                files = (Path(cfg.tokens_file).parent / "files").resolve()
                target = (files / name).resolve()
                if ("/" not in name and "\\" not in name
                        and target.parent == files and target.is_file()
                        and time.time() - target.stat().st_mtime <= 3600):
                    self._serve_file(str(target),
                                     "application/octet-stream")
                else:
                    self._send_json(404, {"error": "file expired"})
            elif path.startswith("/downloads/"):
                name = path[len("/downloads/"):]
                vendor = Path(__file__).parent / "vendor"
                target = (vendor / name).resolve()
                if (name and "/" not in name and "\\" not in name
                        and target.parent == vendor.resolve()
                        and target.is_file()):
                    self._serve_file(str(target),
                                     "application/octet-stream")
                else:
                    self._send_json(404, {"error": "not found"})
            elif path in ("/static/remote.js", "/static/remote.css"):
                # Remote-desktop frontend, split out of admin.html (step 1).
                # Whitelist only; no-store like the admin page so a stale
                # cached remote.js never pairs with a newer streamer.
                name = path.rsplit("/", 1)[1]
                target = Path(__file__).parent / name
                ctype = ("text/javascript; charset=utf-8"
                         if name.endswith(".js")
                         else "text/css; charset=utf-8")
                try:
                    body = target.read_bytes()
                except Exception:
                    self._send_json(404, {"error": "file not available"})
                    return
                self.send_response(200)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Cache-Control", "no-store")
                self.send_header("X-Content-Type-Options", "nosniff")
                self.end_headers()
                self.wfile.write(body)
            elif path in ("/admin", "") and self.path.startswith("/admin"):
                self._admin_page()
            elif path.startswith("/admin/api/"):
                self._admin_api("GET", path)
            else:
                self._send_json(405, {"error": "method not allowed; POST MCP JSON-RPC to /mcp"},
                                {"Allow": "POST"})

        # -- agent websocket ---------------------------------------------
        def _serve_file(self, filepath,
                        content_type="text/plain; charset=utf-8"):
            try:
                body = Path(filepath).read_bytes()
            except Exception:
                self._send_json(404, {"error": "file not available"})
                return
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _safe_host(self):
            host = (self.headers.get("Host") or "").strip()
            if not re.fullmatch(r"[A-Za-z0-9.\-]+(:[0-9]{1,5})?", host):
                return None
            return host

        def _serve_install(self):
            from urllib.parse import urlparse, parse_qs
            qs = parse_qs(urlparse(self.path).query)
            code = (qs.get("code") or [""])[0]
            if code and not re.fullmatch(r"[A-Za-z0-9_\-]{1,128}", code):
                self._send_json(400, {"error": "invalid code"})
                return
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            ws_proto = "wss" if proto == "https" else "ws"
            try:
                script = Path(cfg.install_ps1).read_text(encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "installer not available"})
                return
            script = (script
                      .replace("__SERVER__", f"{ws_proto}://{host}/agent")
                      .replace("__CODE__", code)
                      .replace("__CLIENT_URL__",
                               f"{proto}://{host}/client.ps1"))
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_uninstall(self):
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            try:
                script = Path(cfg.uninstall_ps1).read_text(encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "uninstaller not available"})
                return
            script = script.replace("__SERVER_HTTPS__", f"{proto}://{host}")
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_install_sh(self):
            from urllib.parse import urlparse, parse_qs
            qs = parse_qs(urlparse(self.path).query)
            code = (qs.get("code") or [""])[0]
            if code and not re.fullmatch(r"[A-Za-z0-9_\-]{1,128}", code):
                self._send_json(400, {"error": "invalid code"})
                return
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            ws_proto = "wss" if proto == "https" else "ws"
            try:
                script = (Path(__file__).parent / "install.sh").read_text(
                    encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "installer not available"})
                return
            script = (script
                      .replace("__SERVER__", f"{ws_proto}://{host}/agent")
                      .replace("__CODE__", code)
                      .replace("__CLIENT_URL__",
                               f"{proto}://{host}/client.py"))
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _serve_uninstall_sh(self):
            host = self._safe_host()
            if host is None:
                self._send_json(400, {"error": "invalid host"})
                return
            proto = self.headers.get("X-Forwarded-Proto", "https")
            try:
                script = (Path(__file__).parent / "uninstall.sh").read_text(
                    encoding="utf-8")
            except Exception:
                self._send_json(404, {"error": "uninstaller not available"})
                return
            script = script.replace("__SERVER_HTTPS__", f"{proto}://{host}")
            body = script.encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _agent_ws(self):
            if registry is None:
                self._send_json(503, {"error": "agent hosts not enabled"})
                return
            key = self.headers.get("Sec-WebSocket-Key", "")
            if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
                self._send_json(400, {"error": "websocket upgrade required"})
                return
            accept = base64.b64encode(hashlib.sha1(
                (key + WS_GUID).encode()).digest()).decode()
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            self.close_connection = True
            ip = self._client_ip()
            ws = WSConnection(self.connection)
            agent = None
            try:
                self.connection.settimeout(30)
                _, payload = ws.recv_message()
                hello = json.loads(payload.decode())
                if hello.get("type") == "enroll":
                    found = registry.redeem_enroll_code(hello.get("code", ""))
                    if not found:
                        ws.send_json({"type": "error",
                                      "message": "invalid or expired enroll code"})
                        return
                    record, credential = registry.register_host(
                        found.get("name_hint") or hello.get("hostname", ""),
                        hello.get("hostname", ""), hello.get("username", ""))
                    ws.send_json({"type": "enrolled", "host_id": record["id"],
                                  "host_name": record["name"],
                                  "credential": credential})
                    audit.write({"event": "host_enrolled", "ip": ip,
                                 "host": record["name"]})
                elif hello.get("type") == "hello":
                    record = registry.authenticate(
                        hello.get("host_id", ""), hello.get("credential", ""))
                    if not record:
                        ws.send_json({"type": "error",
                                      "message": "invalid host credential"})
                        return
                    if record.get("disabled"):
                        ws.send_json({"type": "error",
                                      "message": "host disabled by owner"})
                        return
                    ws.send_json({"type": "hello_ok",
                                  "host_name": record["name"]})
                else:
                    ws.send_json({"type": "error",
                                  "message": "expected hello or enroll"})
                    return
                agent = registry.attach(record, ws, hello.get("services") or [],
                                        hello.get("os"))
                audit.write({"event": "host_connected", "ip": ip,
                             "host": record["name"]})
                registry.notify("host_connected", host=record["name"], ip=ip)
                log(f"agent host connected: {record['name']} from {ip}")
                self.connection.settimeout(None)
                while True:
                    _, payload = ws.recv_message()
                    msg = json.loads(payload.decode())
                    if msg.get("type") == "res":
                        agent.deliver(msg)
                    elif msg.get("type") == "ping":
                        agent.last_seen = time.time()
                        ws.send_json({"type": "pong"})
                    elif msg.get("type") == "stream_progress":
                        agent.last_seen = time.time()
                        agent.stream_progress = {
                            "phase": str(msg.get("phase") or "idle")[:32],
                            "file": str(msg.get("file") or "")[:64],
                            "bytes": int(msg.get("bytes") or 0),
                            "total": int(msg.get("total") or 0),
                            "pct": int(msg.get("pct") if msg.get("pct") is not None else -1),
                            "speed_bps": int(msg.get("speed_bps") or 0),
                            "version": str(msg.get("version") or "")[:32],
                            "ts": time.time(),
                        }
            except Exception as e:
                log(f"agent ws closed ({ip}): {e}")
            finally:
                if agent:
                    registry.detach(agent)
                    audit.write({"event": "host_disconnected", "ip": ip,
                                 "host": agent.record["name"]})
                    registry.notify("host_disconnected",
                                    host=agent.record["name"], ip=ip)
                ws.close()

        def _remote_tunnel_ws(self):
            """443 relay for PCs that cannot reach RTSP 8554 directly.

            Independent WSS connection (the agent RPC channel is
            request/response and must not block). First frame is a JSON
            hello bound to one live remote session + its publish key;
            after that, binary frames are raw RTSP/TCP bytes forwarded
            ONLY to the local MediaMTX RTSP port (config-fixed target,
            never client-chosen)."""
            key = self.headers.get("Sec-WebSocket-Key", "")
            if self.headers.get("Upgrade", "").lower() != "websocket" or not key:
                self._send_json(400, {"error": "websocket upgrade required"})
                return
            accept = base64.b64encode(hashlib.sha1(
                (key + WS_GUID).encode()).digest()).decode()
            self.send_response(101, "Switching Protocols")
            self.send_header("Upgrade", "websocket")
            self.send_header("Connection", "Upgrade")
            self.send_header("Sec-WebSocket-Accept", accept)
            self.end_headers()
            self.close_connection = True
            ip = self._client_ip()
            ws = WSConnection(self.connection)
            upstream = None
            rec = None
            try:
                self.connection.settimeout(15)
                _, payload = ws.recv_message()
                hello = json.loads(payload.decode())
                if hello.get("type") != "tunnel_hello":
                    ws.send_json({"type": "error",
                                  "message": "expected tunnel_hello"})
                    return
                rec = remote.authorize_tunnel(
                    hello.get("session_id", ""),
                    hello.get("publish_key", ""), hello.get("path", ""))
                if rec is None:
                    audit.write({"event": "remote_tunnel_denied",
                                 "ip": ip})
                    ws.send_json({"type": "error",
                                  "message": "invalid or expired session"})
                    return
                with tunnels_lock:
                    if rec["id"] in active_tunnels:
                        ws.send_json({"type": "error",
                                      "message": "tunnel already active"})
                        return
                    active_tunnels[rec["id"]] = ws
                upstream = socket.create_connection(
                    (cfg.remote_tunnel_target_host,
                     cfg.remote_tunnel_target_port), timeout=10)
                upstream.settimeout(30)
                ws.send_json({"type": "tunnel_ok", "path": rec["path"]})
                audit.write({"event": "remote_tunnel_open", "ip": ip,
                             "host": rec["host"], "channel": "relay443"})
                self.connection.settimeout(None)

                def pump_up():
                    # also enforces session stop/expiry mid-stream
                    try:
                        while True:
                            if remote.get(rec["id"]) is None:
                                break
                            try:
                                data = upstream.recv(65536)
                            except socket.timeout:
                                continue
                            if not data:
                                break
                            ws.send_binary(data)
                    except Exception:
                        pass
                    finally:
                        ws.close()

                threading.Thread(target=pump_up, daemon=True).start()
                while True:
                    opcode, payload = ws.recv_message()
                    if opcode == 0x2 and payload:
                        upstream.sendall(payload)
            except Exception as e:
                log(f"remote tunnel closed ({ip}): {e}")
            finally:
                if rec is not None:
                    with tunnels_lock:
                        if active_tunnels.get(rec["id"]) is ws:
                            del active_tunnels[rec["id"]]
                    audit.write({"event": "remote_tunnel_close",
                                 "ip": ip, "host": rec["host"],
                                 "channel": "relay443"})
                if upstream is not None:
                    try:
                        upstream.close()
                    except Exception:
                        pass
                ws.close()


        def do_DELETE(self):
            self._send_json(405, {"error": "stateless server; no session to delete"},
                            {"Allow": "POST"})

        def do_OPTIONS(self):
            path = self.path.split("?")[0].rstrip("/")
            if path in ("/mcp", "/oauth/token", "/oauth/register",
                        "/oauth/revoke"):
                self.send_response(204)
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Access-Control-Allow-Methods",
                                 "POST, GET, OPTIONS")
                self.send_header(
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Mcp-Session-Id, "
                    "MCP-Protocol-Version")
                self.send_header("Access-Control-Max-Age", "86400")
                self.send_header("Content-Length", "0")
                self.end_headers()
            else:
                self._send_json(405, {"error": "method not allowed"})

        def do_POST(self):
            path = self.path.split("?")[0].rstrip("/")
            if path == "/oauth/register":
                self._oauth_register()
                return
            if path == "/oauth/authorize":
                self._oauth_authorize_post()
                return
            if path == "/oauth/token":
                self._oauth_token()
                return
            if path == "/oauth/revoke":
                self._oauth_revoke()
                return
            if path == "/api/host/unregister":
                body = self._read_json_body()
                record = (registry.authenticate(body.get("host_id", ""),
                                                body.get("credential", ""))
                          if registry else None)
                if not record:
                    self._send_json(401, {"error": "invalid host credential"})
                    return
                registry.revoke(record["name"])
                audit.write({"event": "host_unregistered",
                             "ip": self._client_ip(),
                             "host": record["name"]})
                self._send_json(200, {"ok": True})
                return
            if path == "/internal/mediamtx/auth":
                # MediaMTX runs beside the gateway (same compose network);
                # never accept this callback from the public internet,
                # even though keys are long random strings.
                import ipaddress
                try:
                    peer = ipaddress.ip_address(self.client_address[0])
                    local = peer.is_loopback or peer.is_private
                except ValueError:
                    local = False
                if not local:
                    self._send_json(403, {"ok": False})
                    return
                body = self._read_json_body()
                ok = remote.authorize(
                    str(body.get("action", "")), str(body.get("path", "")),
                    str(body.get("user", "")),
                    str(body.get("password", "")))
                self._send_json(200 if ok else 401, {"ok": ok})
                return
            if path.startswith("/admin/api/"):
                self._admin_api("POST", path)
                return
            host_name = None
            if path not in ("/mcp", ""):
                self._send_json(404, {"error": "not found; MCP endpoint is /mcp "
                                               "(pick a PC with device_id)"})
                return
            if cfg.disabled_file and Path(cfg.disabled_file).exists():
                self._send_json(503, {"error": "gateway disabled by owner"})
                return
            origin = self.headers.get("Origin")
            if origin and origin not in cfg.allowed_origins:
                self._send_json(403, {"error": "origin not allowed"})
                return
            ip = self._client_ip()
            try:
                token = guard.check(ip, self.headers.get("Authorization"))
            except PermissionError:
                self._send_json(429, {"error": "too many failed auth attempts; retry later"})
                return
            if token is None:
                audit.write({"event": "auth_fail", "ip": ip})
                self._send_json(401, {"error": "missing or invalid bearer token"},
                                {"WWW-Authenticate":
                                 self._www_authenticate()})
                return
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                self._send_json(400, {"error": "bad content-length"})
                return
            if length <= 0 or length > MAX_BODY:
                self._send_json(413, {"error": "body size not accepted"})
                return
            try:
                req = json.loads(self.rfile.read(length))
                if not isinstance(req, dict):
                    raise ValueError("not an object")
            except Exception:
                self._rpc_error(400, -32700, "parse error")
                return
            # token may be bound to a host; URL host wins, mismatch denied
            bound = token.get("host")
            if bound and host_name and bound != host_name:
                self._send_json(403, {"error": "token not allowed for this host"})
                return
            self._dispatch(req, token, ip, host_name or bound)

        # -- admin console -------------------------------------------------
        def _admin_page(self):
            if not admin.enabled():
                self._send_json(404, {"error": "admin console not configured"})
                return
            try:
                body = Path(cfg.admin_html).read_bytes()
            except Exception:
                self._send_json(500, {"error": "admin page missing"})
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Cache-Control", "no-store")
            self.send_header("X-Content-Type-Options", "nosniff")
            self.end_headers()
            self.wfile.write(body)

        def _read_json_body(self):
            try:
                length = int(self.headers.get("Content-Length") or 0)
            except ValueError:
                return {}
            if length <= 0 or length > MAX_BODY:
                return {}
            try:
                body = json.loads(self.rfile.read(length))
                return body if isinstance(body, dict) else {}
            except Exception:
                return {}

        def _admin_api(self, method, path):
            if not admin.enabled():
                self._send_json(404, {"error": "admin console not configured"})
                return
            ip = self._client_ip()
            if path == "/admin/api/login" and method == "POST":
                body = self._read_json_body()
                try:
                    res = admin.login(ip, str(body.get("password", "")))
                except PermissionError:
                    self._send_json(429, {"error": "登录失败次数过多，稍后再试"})
                    return
                if res is None:
                    audit.write({"event": "admin_login_fail", "ip": ip})
                    self._send_json(401, {"error": "密码错误"})
                    return
                sid, csrf = res
                audit.write({"event": "admin_login", "ip": ip})
                self._send_json(200, {"ok": True, "csrf": csrf}, {
                    "Set-Cookie": f"lgw_admin={sid}; Path=/admin; HttpOnly; "
                                  f"Secure; SameSite=Strict; Max-Age=43200"})
                return
            sid, sess = admin.session(self.headers.get("Cookie"))
            if sess is None:
                self._send_json(401, {"error": "未登录"})
                return
            if method == "POST" and not hmac.compare_digest(
                    self.headers.get("X-Admin-CSRF", ""), sess["csrf"]):
                self._send_json(403, {"error": "CSRF 校验失败"})
                return
            body = self._read_json_body() if method == "POST" else {}
            try:
                self._admin_dispatch(method, path, body, ip, sid, sess)
            except Exception as e:
                log(f"admin api error {path}: {e}")
                self._send_json(500, {"error": str(e)})

        def _audit_entries(self, limit=5000):
            entries = []
            if cfg.audit_log and Path(cfg.audit_log).exists():
                with open(cfg.audit_log, "rb") as f:
                    f.seek(0, 2)
                    size = f.tell()
                    f.seek(max(0, size - 2 * 1024 * 1024))
                    raw = f.read().decode(errors="ignore")
                lines = raw.splitlines()[-limit:]
                for line in lines:
                    try:
                        entries.append(json.loads(line))
                    except Exception:
                        pass
            return entries

        def _public_url(self):
            """Derive MCP endpoint from the Host the admin was reached on,
            so a user-managed domain/reverse-proxy just works."""
            host = (self.headers.get("Host") or "").strip()
            if host and not host.startswith(("127.0.0.1", "localhost")):
                proto = self.headers.get("X-Forwarded-Proto", "https")
                return f"{proto}://{host}/mcp"
            return cfg.public_url

        def _cert_info(self):
            if not cfg.cert_path or not Path(cfg.cert_path).exists():
                return None
            try:
                out = subprocess.run(
                    ["openssl", "x509", "-in", cfg.cert_path,
                     "-noout", "-enddate"],
                    capture_output=True, text=True, timeout=10).stdout.strip()
                return {"enddate": out.split("=", 1)[-1]}
            except Exception:
                return None

        def _admin_dispatch(self, method, path, body, ip, sid, session_rec=None):
            if path == "/admin/api/logout":
                admin.logout(sid)
                self._send_json(200, {"ok": True}, {
                    "Set-Cookie": "lgw_admin=; Path=/admin; HttpOnly; "
                                  "Secure; SameSite=Strict; Max-Age=0"})
            elif path == "/admin/api/status" and method == "GET":
                entries = self._audit_entries()
                today = time.strftime("%Y-%m-%d")
                todays = [e for e in entries
                          if str(e.get("ts", "")).startswith(today)]
                self._send_json(200, {
                    "csrf": session_rec["csrf"] if session_rec else "",
                    "version": VERSION,
                    "uptime_sec": round(time.time() - STARTED_AT),
                    "disabled": bool(cfg.disabled_file
                                     and Path(cfg.disabled_file).exists()),
                    "tools_count": 18 + len(LOCAL_TOOLS),
                    "public_url": self._public_url(),
                    "cert": self._cert_info(),
                    "tokens": [{"name": t["name"], "scope": t["scope"],
                                "host": t.get("host", ""),
                                "token": t.get("token", ""),
                                "last_used": t.get("last_used", ""),
                                "ip_allowlist": t.get("ip_allowlist", []),
                                "allowed_tools": t.get("allowed_tools"),
                                "tool_groups": t.get("tool_groups"),
                                "expires_at": t.get("expires_at"),
                                "created": t.get("created", "")}
                               for t in cfg.tokens()],
                    "hosts": registry.status_list() if registry else [],
                    "default_device": (registry.default_device()
                                       if registry else ""),
                    "webhook_url": (registry.webhook_url()
                                    if registry else ""),
                    "stats": {
                        "today_calls": sum(
                            1 for e in todays if e.get("event") == "tool_call"),
                        "today_errors": sum(
                            1 for e in todays if e.get("event") == "tool_call"
                            and e.get("is_error")),
                        "today_auth_fails": sum(
                            1 for e in todays
                            if e.get("event") in ("auth_fail",
                                                  "admin_login_fail")),
                    },
                })
            elif path == "/admin/api/audit" and method == "GET":
                entries = self._audit_entries()
                self._send_json(200, {"entries": entries[-200:][::-1]})
            elif path == "/admin/api/tokens" and method == "POST":
                name = str(body.get("name", "")).strip()
                scope = body.get("scope", "full")
                if not name or scope not in ("full", "readonly"):
                    self._send_json(400, {"error": "名字为空或 scope 不合法"})
                    return
                records = cfg.tokens()
                if any(r["name"] == name for r in records):
                    self._send_json(409, {"error": "同名 token 已存在"})
                    return
                token = "lgw_" + secrets.token_urlsafe(32)
                rec = {
                    "name": name, "scope": scope,
                    "sha256": hashlib.sha256(token.encode()).hexdigest(),
                    "token": token,
                    "created": time.strftime("%Y-%m-%dT%H:%M:%S%z")}
                if str(body.get("host", "")).strip():
                    rec["host"] = str(body["host"]).strip()
                days = int(body.get("expires_days") or 0)
                if days > 0:
                    rec["expires_at"] = time.time() + days * 86400
                allow = [c.strip() for c in
                         str(body.get("ip_allowlist", "")).split(",")
                         if c.strip()]
                if allow:
                    import ipaddress
                    try:
                        for c in allow:
                            ipaddress.ip_network(c, strict=False)
                    except ValueError:
                        self._send_json(400, {"error": "IP 白名单格式不对，用 IP 或 CIDR，逗号分隔"})
                        return
                    rec["ip_allowlist"] = allow
                with STATE_LOCK:
                    records = cfg.tokens()
                    records.append(rec)
                    atomic_write_json(cfg.tokens_file, records)
                audit.write({"event": "admin_token_add", "ip": ip,
                             "name": name, "scope": scope})
                self._send_json(200, {"ok": True, "token": token})
            elif path == "/admin/api/tokens/revoke" and method == "POST":
                name = str(body.get("name", ""))
                with STATE_LOCK:
                    doomed = [r for r in cfg.tokens()
                              if r["name"] == name]
                    records = [r for r in cfg.tokens() if r["name"] != name]
                    atomic_write_json(cfg.tokens_file, records)
                for r in doomed:
                    guard.oauth.purge_token(name, r.get("sha256", ""))
                audit.write({"event": "admin_token_revoke", "ip": ip,
                             "name": name})
                self._send_json(200, {"ok": True})
            elif path == "/admin/api/tokens/config" and method == "POST":
                name = str(body.get("name", ""))
                records = cfg.tokens()
                rec = next((r for r in records if r["name"] == name), None)
                if rec is None:
                    self._send_json(404, {"error": "token 不存在"})
                    return
                scope = body.get("scope", rec["scope"])
                if scope not in ("full", "readonly"):
                    self._send_json(400, {"error": "scope 不合法"})
                    return
                rec["scope"] = scope
                host = str(body.get("host", "")).strip()
                if host:
                    rec["host"] = host
                else:
                    rec.pop("host", None)
                allow = [c.strip() for c in
                         str(body.get("ip_allowlist", "")).split(",")
                         if c.strip()]
                if allow:
                    import ipaddress
                    try:
                        for c in allow:
                            ipaddress.ip_network(c, strict=False)
                    except ValueError:
                        self._send_json(400, {"error": "IP 白名单格式不对"})
                        return
                    rec["ip_allowlist"] = allow
                else:
                    rec.pop("ip_allowlist", None)
                if "expires_days" in body:
                    days = int(body.get("expires_days") or 0)
                    if days > 0:
                        rec["expires_at"] = time.time() + days * 86400
                    elif days == 0:
                        rec.pop("expires_at", None)
                if "tool_groups" in body:
                    groups = body["tool_groups"]
                    if groups is None:
                        rec.pop("tool_groups", None)
                    else:
                        rec["tool_groups"] = [g for g in groups
                                              if g in TOOL_GROUPS]
                if "allowed_tools" in body:
                    tools = body["allowed_tools"]
                    if tools is None:
                        rec.pop("allowed_tools", None)
                    else:
                        rec["allowed_tools"] = [str(t) for t in tools]
                with STATE_LOCK:
                    fresh = cfg.tokens()
                    target = next((r for r in fresh
                                   if r["name"] == name), None)
                    if target is not None:
                        for k in ("scope", "host", "ip_allowlist",
                                  "expires_at", "tool_groups",
                                  "allowed_tools"):
                            if k in rec:
                                target[k] = rec[k]
                            else:
                                target.pop(k, None)
                        atomic_write_json(cfg.tokens_file, fresh)
                audit.write({"event": "admin_token_config", "ip": ip,
                             "name": name})
                self._send_json(200, {"ok": True})
            elif path == "/admin/api/toggle" and method == "POST":
                disabled = bool(body.get("disabled"))
                if disabled:
                    Path(cfg.disabled_file).write_text("disabled by admin\n")
                elif cfg.disabled_file and Path(cfg.disabled_file).exists():
                    Path(cfg.disabled_file).unlink()
                audit.write({"event": "admin_toggle", "ip": ip,
                             "disabled": disabled})
                self._send_json(200, {"ok": True, "disabled": disabled})
            elif path == "/admin/api/tool" and method == "POST":
                name = str(body.get("name", ""))
                args = body.get("arguments") or {}
                host_name = str(body.get("host", "")).strip() or None
                started = time.time()
                agent = self._agent(host_name)
                if name == "ssh_exec":
                    result = agent.call("exec", args, timeout=330)
                elif name == "gateway_status":
                    pong = agent.call("ping", {}, timeout=15)
                    result = {"content": [{"type": "text",
                                            "text": json.dumps(
                        {"host": host_name, "transport": "websocket",
                         "agent": pong})}],
                        "isError": False}
                else:
                    result = agent.call(
                        "mcp_call", {"name": name, "arguments": args},
                        timeout=300)
                audit.write({
                    "event": "admin_tool", "ip": ip, "tool": name,
                    "host": host_name or "",
                    "args": summarize_args(name, args),
                    "is_error": bool(result.get("isError")),
                    "duration_ms": round((time.time() - started) * 1000)})
                self._send_json(200, {"result": result})
            elif path == "/admin/api/hosts/enroll" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                code = registry.create_enroll_code(
                    str(body.get("name", "")).strip())
                host_hdr = (self.headers.get("Host") or "").strip()
                proto = self.headers.get("X-Forwarded-Proto", "https")
                install_url = (f"{proto}://{host_hdr}/install.ps1"
                               f"?code={code}")
                install_sh_url = (f"{proto}://{host_hdr}/install.sh"
                                  f"?code={code}")
                audit.write({"event": "admin_enroll_code", "ip": ip})
                self._send_json(200, {
                    "ok": True, "code": code, "expires_in_sec": 600,
                    "install_command": (
                        f"powershell -ExecutionPolicy Bypass -Command "
                        f"\"irm '{install_url}' | iex\""),
                    "install_command_mac": (
                        f"curl -fsSL '{install_sh_url}' | bash"),
                })
            elif path == "/admin/api/hosts/revoke" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("name", ""))
                ok = registry.revoke(name)
                if ok and registry.default_device() == name:
                    registry.set_default_device("")
                audit.write({"event": "admin_host_revoke", "ip": ip,
                             "host": name})
                self._send_json(200, {"ok": ok})
            elif path == "/admin/api/hosts/update" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("name", ""))
                record, agent = registry.agent_for_name(name)
                if record is None:
                    self._send_json(404, {"error": "未知设备"})
                    return
                if agent is None:
                    self._send_json(409, {"error": "设备离线，下次连入时会自动更新"})
                    return
                try:
                    out = agent.call("update", {}, timeout=180)
                except Exception as e:
                    out = {"note": f"更新指令已下发或连接已断开重连中: {e}"}
                audit.write({"event": "admin_host_update", "ip": ip,
                             "host": name})
                self._send_json(200, {"ok": True, "result": out})
            elif path == "/admin/api/hosts/config" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("name", ""))
                record, agent = registry.agent_for_name(name)
                if record is None:
                    self._send_json(404, {"error": "未知设备"})
                    return
                if agent is None:
                    self._send_json(409, {"error": "设备离线，无法读取/下发配置"})
                    return
                try:
                    if body.get("action") == "set":
                        push_cfg = {k: str(v) for k, v in
                               (body.get("config") or {}).items()
                               if k in ("dsh_api_key", "dsh_url",
                                        "windows_mcp_url",
                                        "windows_mcp_auth")}
                        out = agent.call("set_config", push_cfg, timeout=30)
                        if isinstance(out, dict) and "services" in out:
                            registry.update_services(name, out["services"])
                        audit.write({"event": "admin_host_config",
                                     "ip": ip, "host": name,
                                     "keys": sorted(push_cfg)})
                    else:
                        out = agent.call("get_config", {}, timeout=30)
                except Exception as e:
                    self._send_json(502, {"error": f"客户端无响应: {e}"})
                    return
                self._send_json(200, {"ok": True, "result": out})
            elif path == "/admin/api/hosts/toggle" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("name", ""))
                disabled = bool(body.get("disabled"))
                ok = registry.set_disabled(name, disabled)
                audit.write({"event": "admin_host_toggle", "ip": ip,
                             "host": name, "disabled": disabled})
                self._send_json(200, {"ok": ok, "disabled": disabled})
            elif path == "/admin/api/default-device" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("name", "")).strip()
                if name and not registry.host_by_name(name):
                    self._send_json(400, {"error": "未知设备"})
                    return
                registry.set_default_device(name)
                audit.write({"event": "admin_default_device", "ip": ip,
                             "host": name})
                self._send_json(200, {"ok": True, "default_device": name})
            elif path == "/admin/api/webhook" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                url = str(body.get("url", "")).strip()
                if url and not url.startswith(("http://", "https://")):
                    self._send_json(400, {"error": "webhook 必须是 http(s) 地址"})
                    return
                registry.save_settings(webhook_url=url)
                if body.get("test") and url:
                    registry.notify("webhook_test")
                self._send_json(200, {"ok": True})
            elif path == "/admin/api/password" and method == "POST":
                if not admin.check_password(str(body.get("current", ""))):
                    self._send_json(401, {"error": "当前密码错误"})
                    return
                new = str(body.get("new", ""))
                if len(new) < 8:
                    self._send_json(400, {"error": "新密码至少 8 位"})
                    return
                admin.set_password(new)
                audit.write({"event": "admin_password_change", "ip": ip})
                self._send_json(200, {"ok": True})

            elif path == "/admin/api/remote/start" and method == "POST":
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                name = str(body.get("host", "")).strip()
                record, agent = registry.agent_for_name(name)
                if record is None:
                    self._send_json(404, {"error": "未知设备"})
                    return
                if record.get("disabled"):
                    self._send_json(403, {"error": "设备已停用"})
                    return
                if agent is None:
                    self._send_json(409, {"error": "设备离线"})
                    return
                if (record.get("os") or "windows") != "windows":
                    self._send_json(400, {"error":
                        "远程桌面目前只支持 Windows 电脑"})
                    return
                rec = remote.create(name, record["id"])
                host_hdr = (self.headers.get("Host") or "").strip()
                rtsp_host = cfg.remote_rtsp_host or \
                    host_hdr.split(":")[0]
                rtsp_url = (f"rtsp://publisher:{rec['publish_key']}"
                            f"@{rtsp_host}:{cfg.remote_rtsp_port}"
                            f"/{rec['path']}")
                proto = self.headers.get("X-Forwarded-Proto", "https")
                base = f"{proto}://{host_hdr}"
                ws_proto = "wss" if proto == "https" else "ws"
                try:
                    out = agent.call("start_stream", {
                        "rtsp_url": rtsp_url,
                        "downloads_base": base,
                        "width": REMOTE_STREAM_W,
                        "height": REMOTE_STREAM_H,
                        "fps": REMOTE_DIRECT_FPS,
                        "bitrate_kbps": REMOTE_DIRECT_KBPS,
                        # 443 auto-fallback: client probes RTSP 3s, else
                        # tunnels RTSP bytes over wss://<host>/remote-tunnel
                        "probe_timeout_ms": 3000,
                        "tier": remote_tier(body.get("tier", 0))["tier"],
                        "tiers": REMOTE_TIERS,
                        "relay_fps": REMOTE_RELAY_FPS,
                        "relay_bitrate_kbps": REMOTE_RELAY_KBPS,
                        "tunnel_url": f"{ws_proto}://{host_hdr}/remote-tunnel",
                        "session_id": rec["id"],
                        "publish_key": rec["publish_key"],
                        "path": rec["path"],
                    }, timeout=300)
                except Exception as e:
                    agent.stream_progress = None
                    remote.delete(rec["id"])
                    audit.write({"event": "remote_start_fail", "ip": ip,
                                 "host": name, "error": str(e)[:200]})
                    self._send_json(502, {"error":
                        f"电脑启动推流失败（客户端可能还没更新）: {e}"})
                    return
                agent.stream_progress = None
                real_w = int((out or {}).get("real_w") or 0)
                real_h = int((out or {}).get("real_h") or 0)
                channel = str((out or {}).get("channel") or "direct")
                if channel not in ("direct", "relay443"):
                    channel = "direct"
                fps = int((out or {}).get("fps") or
                          choose_remote_channel(channel == "direct")["fps"])
                kbps = int((out or {}).get("bitrate_kbps") or
                           choose_remote_channel(
                               channel == "direct")["bitrate_kbps"])
                tier = remote_tier((out or {}).get("tier", 0))["tier"]
                stream_w = int((out or {}).get("stream_w") or 0)
                stream_h = int((out or {}).get("stream_h") or 0)
                remote.update(rec["id"], real_w=real_w, real_h=real_h,
                              encoder=str((out or {}).get("encoder", "")),
                              channel=channel, fps=fps, bitrate_kbps=kbps,
                              tier=tier, stream_w=stream_w,
                              stream_h=stream_h, reason="")
                audit.write({"event": "remote_start", "ip": ip,
                             "host": name, "channel": channel,
                             "fps": fps, "bitrate_kbps": kbps,
                             "encoder": str((out or {}).get("encoder", ""))})
                self._send_json(200, {
                    "ok": True, "session_id": rec["id"], "host": name,
                    "path": rec["path"],
                    "whep_url": f"{cfg.remote_whep_base}/{rec['path']}/whep",
                    "view_user": "viewer", "view_key": rec["view_key"],
                    "expires_at": rec["expires_at"],
                    "real_w": real_w, "real_h": real_h,
                    "encoder": str((out or {}).get("encoder", "")),
                    "channel": channel, "fps": fps,
                    "bitrate_kbps": kbps, "tier": tier,
                    "stream_w": stream_w, "stream_h": stream_h,
                })
            elif path == "/admin/api/remote/progress" and method == "POST":
                if registry is None:
                    self._send_json(200, {"phase": "idle"})
                    return
                name = str(body.get("host", "")).strip()
                _, agent = registry.agent_for_name(name)
                p = getattr(agent, "stream_progress", None) if agent else None
                if not p or (time.time() - p.get("ts", 0)) > 15:
                    self._send_json(200, {"phase": "idle"})
                    return
                self._send_json(200, p)
            elif path == "/admin/api/remote/status" and method == "POST":
                rec = remote.get(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                status = {"ok": True, "tier": rec.get("tier", 0),
                          "stream_w": rec.get("stream_w", 0),
                          "stream_h": rec.get("stream_h", 0),
                          "fps": rec.get("fps", 0),
                          "bitrate_kbps": rec.get("bitrate_kbps", 0),
                          "channel": rec.get("channel", ""),
                          "encoder": rec.get("encoder", ""),
                          "reason": rec.get("reason", "")}
                if registry is not None:
                    _, agent = registry.agent_for_name(rec["host"])
                    if agent is not None:
                        try:
                            out = agent.call("stream_status", {},
                                             timeout=15) or {}
                            if out.get("streaming"):
                                status.update({
                                    "tier": remote_tier(
                                        out.get("tier", 0))["tier"],
                                    "stream_w": int(
                                        out.get("stream_w") or 0),
                                    "stream_h": int(
                                        out.get("stream_h") or 0),
                                    "fps": int(out.get("fps") or 0),
                                    "bitrate_kbps": int(
                                        out.get("bitrate_kbps") or 0),
                                    "channel": str(
                                        out.get("channel") or ""),
                                    "encoder": str(
                                        out.get("encoder") or ""),
                                    "speed": out.get("speed"),
                                    "reason": str(out.get("reason") or ""),
                                })
                                remote.update(
                                    rec["id"], tier=status["tier"],
                                    stream_w=status["stream_w"],
                                    stream_h=status["stream_h"],
                                    fps=status["fps"],
                                    bitrate_kbps=status["bitrate_kbps"],
                                    reason=status["reason"])
                        except Exception:
                            pass  # old client: stored values stand
                self._send_json(200, status)
            elif path == "/admin/api/remote/stop" and method == "POST":
                rec = remote.delete(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                if registry is not None:
                    _, agent = registry.agent_for_name(rec["host"])
                    if agent is not None:
                        try:
                            agent.call("stop_stream", {}, timeout=30)
                        except Exception:
                            pass
                audit.write({"event": "remote_stop", "ip": ip,
                             "host": rec["host"],
                             "channel": rec.get("channel", "")})
                self._send_json(200, {"ok": True})
            elif path == "/admin/api/remote/feedback" and method == "POST":
                # Browser-measured end-to-end lag (jitter-buffer delay
                # / frozen picture): forward to the client monitor,
                # which steps the tier down (bitrate first) or flips
                # UDP publish to TCP on stall.
                rec = remote.get(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                action = str(body.get("action", ""))
                if action not in ("downgrade", "stall", "sample"):
                    self._send_json(400, {"error": "bad action"})
                    return
                try:
                    lag_ms = max(0, min(int(body.get("lag_ms") or 0),
                                        60000))
                except (TypeError, ValueError):
                    lag_ms = 0
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                _, agent = registry.agent_for_name(rec["host"])
                if agent is None:
                    self._send_json(409, {"error": "设备离线"})
                    return
                try:
                    out = agent.call("stream_feedback",
                                     {"action": action, "lag_ms": lag_ms},
                                     timeout=15) or {}
                except Exception:
                    out = {}  # old client without feedback: ignore
                if action != "sample":
                    audit.write({"event": "remote_feedback", "ip": ip,
                                 "host": rec["host"], "action": action,
                                 "lag_ms": lag_ms})
                self._send_json(200, {"ok": True,
                                      "tier": out.get("tier"),
                                      "transport": out.get("transport")})
            elif path == "/admin/api/remote/webrtc_offer" and method == "POST":
                rec = remote.get(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                sdp = str(body.get("sdp", ""))
                if not sdp or len(sdp) > 65536:
                    self._send_json(400, {"error": "bad sdp"})
                    return
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                _, agent = registry.agent_for_name(rec["host"])
                if agent is None:
                    self._send_json(409, {"error": "设备离线"})
                    return
                try:
                    out = agent.call("webrtc_offer", {"sdp": sdp},
                                     timeout=15) or {}
                except Exception as e:
                    self._send_json(502, {"error": f"webrtc offer failed: {e}"})
                    return
                if not out.get("ok") or not out.get("sdp"):
                    self._send_json(502, {"error": str(out.get("error") or "no answer")})
                    return
                self._send_json(200, {"ok": True, "sdp": out["sdp"]})
            elif path == "/admin/api/remote/set" and method == "POST":
                rec = remote.get(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                _, agent = registry.agent_for_name(rec["host"])
                if agent is None:
                    self._send_json(409, {"error": "设备离线"})
                    return
                params = {}
                if body.get("bitrate_kbps") is not None:
                    try:
                        params["bitrate_kbps"] = max(300, min(int(body["bitrate_kbps"]), 20000))
                    except (TypeError, ValueError):
                        self._send_json(400, {"error": "bad bitrate_kbps"})
                        return
                if body.get("fps") is not None:
                    try:
                        params["fps"] = max(5, min(int(body["fps"]), 60))
                    except (TypeError, ValueError):
                        self._send_json(400, {"error": "bad fps"})
                        return
                if body.get("auto_qos") is not None:
                    params["auto_qos"] = bool(body["auto_qos"])
                if body.get("max_width") is not None:
                    try:
                        mw = int(body["max_width"])
                        params["max_width"] = 0 if mw <= 0 else max(640, min(mw, 3840))
                    except (TypeError, ValueError):
                        self._send_json(400, {"error": "bad max_width"})
                        return
                try:
                    out = agent.call("stream_set", params, timeout=10) or {}
                except Exception as e:
                    self._send_json(502, {"error": f"stream_set failed: {e}"})
                    return
                self._send_json(200, {"ok": bool(out.get("ok")),
                                      "error": out.get("error")})
            elif path == "/admin/api/remote/input" and method == "POST":
                rec = remote.get(body.get("session_id", ""))
                if rec is None:
                    self._send_json(404, {"error": "会话不存在或已过期"})
                    return
                if not rec.get("real_w") or not rec.get("real_h"):
                    self._send_json(409, {"error": "推流还没就绪"})
                    return
                try:
                    events = clean_remote_events(
                        body.get("events"), rec["real_w"], rec["real_h"])
                except ValueError as e:
                    self._send_json(400, {"error": str(e)})
                    return
                if registry is None:
                    self._send_json(503, {"error": "agent hosts not enabled"})
                    return
                _, agent = registry.agent_for_name(rec["host"])
                if agent is None:
                    self._send_json(409, {"error": "设备离线"})
                    return
                try:
                    agent.call("remote_input", {"events": events},
                               timeout=15)
                except Exception as e:
                    self._send_json(502, {"error": f"操控失败: {e}"})
                    return
                self._send_json(200, {"ok": True, "applied": len(events)})
            else:
                self._send_json(404, {"error": "unknown admin api"})

        # -- JSON-RPC dispatch -------------------------------------------
        def _dispatch(self, req, token, ip, host_name=None):
            method = req.get("method", "")
            req_id = req.get("id")
            params = req.get("params") or {}
            if req_id is None:  # notification
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if method == "initialize":
                want = params.get("protocolVersion", "")
                proto = want if want in SUPPORTED_PROTOCOLS else "2025-03-26"
                self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                    "protocolVersion": proto,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "omni-agent-remote",
                                   "version": VERSION},
                    "instructions": (
                        "Desktop control of the owner's Windows PCs plus "
                        "ssh_exec for commands and upload_file/download_file "
                        "for file transfer (10MB max). Call list_devices to "
                        "see available PCs; pass device_id to any tool to "
                        "pick one, or omit it for the default device. Start "
                        "with gateway_status or Snapshot. Screenshot results "
                        "include a screenshot_url: show it to the user as a "
                        "markdown image instead of re-saving the file."),
                }})
            elif method == "ping":
                self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {}})
            elif method == "tools/list":
                self._tools_list(req_id, token, host_name)
            elif method == "tools/call":
                self._tools_call(req_id, params, token, ip, host_name)
            else:
                self._rpc_error(200, -32601, f"method not found: {method}", req_id)

        def _agent(self, host_name):
            """Return AgentHost for a named host."""
            if registry is None:
                raise RuntimeError("agent hosts not enabled")
            if not host_name:
                raise RuntimeError(
                    "no device selected: pass device_id or set a "
                    "default device in the admin console")
            record, agent = registry.agent_for_name(host_name)
            if record is None:
                raise RuntimeError(f"unknown host: {host_name}")
            if record.get("disabled"):
                raise RuntimeError(f"host {host_name} is disabled by owner")
            if agent is None:
                raise RuntimeError(f"host {host_name} is offline")
            return agent

        def _visible_tools(self, token, host_name=None):
            raw_tools = []
            try:
                if host_name:
                    raw_tools = list(self._agent(host_name).tools())
                elif registry is not None:
                    # No device chosen yet: advertise the desktop tools
                    # of any online computer so agents know they exist.
                    default = registry.default_device()
                    candidates = []
                    if default:
                        try:
                            candidates.append(self._agent(default))
                        except Exception:
                            pass
                    with registry.lock:
                        candidates += list(registry.online.values())
                    for agent in candidates:
                        try:
                            raw_tools = list(agent.tools())
                            break
                        except Exception:
                            continue
            except Exception as e:
                log(f"tools/list failed: {e}")
                raw_tools = []
            tools = []
            for t in raw_tools:
                t = json.loads(json.dumps(t))  # copy before mutating schema
                schema = t.setdefault("inputSchema",
                                      {"type": "object", "properties": {}})
                schema.setdefault("properties", {})["device_id"] = DEVICE_ID_PROP
                if t.get("name") in ("Screenshot", "Snapshot"):
                    schema["properties"]["max_width"] = {
                        "type": "integer", "minimum": 320, "maximum": 3840,
                        "description": "Downscale screenshot to this width "
                                       "(default 1600; 0 = original size)"}
                    schema["properties"]["quality"] = {
                        "type": "integer", "minimum": 30, "maximum": 95,
                        "description": "JPEG quality (default 80)"}
                tools.append(t)
            tools = tools + LOCAL_TOOLS
            # dsh only when some reachable PC reports it
            has_dsh = False
            if registry is not None:
                has_dsh = any("dsh" in (h.get("services") or [])
                              for h in registry.status_list()
                              if h["online"])
            if not has_dsh:
                tools = [t for t in tools if t["name"] != "dsh"]
            tools = [t for t in tools if group_allowed(token, t["name"])]
            if token.get("scope") == "readonly":
                tools = [t for t in tools if t["name"] in READONLY_TOOLS]
            allowed = token.get("allowed_tools")
            if allowed is not None:
                tools = [t for t in tools if t["name"] in allowed]
            return tools

        def _tools_list(self, req_id, token, host_name=None):
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id,
                                  "result": {"tools": self._visible_tools(
                                      token, host_name)}})

        def _file_transfer(self, name, args, agent):
            path = str(args.get("path", ""))
            if not path:
                raise RuntimeError("path is required")
            if name in ("upload_file", "download_file"):
                check_sensitive_path(args.get("path") or "")
            if name == "upload_file":
                content = str(args.get("content_base64", ""))
                raw = base64.b64decode(content, validate=True)
                if len(raw) > 10 * 1024 * 1024:
                    raise RuntimeError("file too large (max 10MB)")
                out = agent.call("file_write",
                                 {"path": path, "content_base64": content},
                                 timeout=120)
                return {"content": [{"type": "text",
                                      "text": json.dumps(out)}],
                        "isError": False}
            # download_file
            out = agent.call("file_read", {"path": path}, timeout=120)
            content = out["content_base64"]
            size = out["size"]
            raw = base64.b64decode(content)
            files = Path(cfg.tokens_file).parent / "files"
            files.mkdir(parents=True, exist_ok=True)
            for old in files.iterdir():
                if time.time() - old.stat().st_mtime > 3600:
                    old.unlink(missing_ok=True)
            fid = secrets.token_urlsafe(18)
            fname = Path(path.replace("\\", "/")).name or "file.bin"
            (files / f"{fid}__{fname}").write_bytes(raw)
            base = self._public_url().rsplit("/mcp", 1)[0]
            return {"content": [{"type": "text", "text": json.dumps({
                "path": path, "size": size,
                "download_url": f"{base}/files/{fid}__{quote(fname)}",
                "note": "link expires in 1h",
                "content_base64": content if size <= 1024 * 1024 else
                "(omitted, >1MB; use download_url)",
            })}], "isError": False}

        def _tools_call(self, req_id, params, token, ip, host_name=None):
            name = params.get("name", "")
            args = dict(params.get("arguments") or {})
            started = time.time()
            # device resolution: token binding > explicit device_id >
            # owner default device
            explicit = str(args.pop("device_id", "") or "").strip() or None
            shot_max_width = args.pop("max_width", 1600)
            shot_quality = args.pop("quality", 80)
            bound = token.get("host")
            if bound and explicit and bound != explicit:
                self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                    "content": [{"type": "text",
                                 "text": "token is bound to device "
                                         f"{bound}, cannot use {explicit}"}],
                    "isError": True}})
                return
            host_name = (bound or explicit or host_name
                         or (registry.default_device() if registry
                             else None))
            if registry is not None and host_name and not bound \
                    and not explicit \
                    and not registry.host_by_name(host_name):
                host_name = None  # stale default pointing nowhere
            if not host_name and registry is not None:
                online = [h for h in registry.status_list()
                          if h["online"] and not h.get("disabled")]
                if len(online) == 1:
                    host_name = online[0]["name"]
            allowed = token.get("allowed_tools")
            if ((token.get("scope") == "readonly"
                    and name not in READONLY_TOOLS)
                    or not group_allowed(token, name)
                    or (name == "Drag" and args.get("mode") == "window"
                        and not group_allowed(token, "ssh_exec"))
                    or (allowed is not None and name not in allowed)):
                audit.write({"event": "tool_denied", "ip": ip,
                             "token": token.get("name"), "tool": name})
                self._send_json(200, {"jsonrpc": "2.0", "id": req_id, "result": {
                    "content": [{"type": "text",
                                 "text": f"tool {name} not allowed for this token"}],
                    "isError": True}})
                return
            try:
                agent = None if name == "list_devices" else self._agent(host_name)
                if name == "list_devices":
                    default = (registry.default_device() if registry
                               else "")
                    devices = []
                    for h in (registry.status_list() if registry else []):
                        devices.append({
                            "device_id": h["name"], "name": h["name"],
                            "hostname": h["hostname"],
                            "transport": "websocket",
                            "online": h["online"],
                            "disabled": h.get("disabled", False),
                            "services": h.get("services", []),
                            "os": h.get("os") or "windows",
                            "is_default": default == h["name"],
                        })
                    result = {"content": [{"type": "text", "text": json.dumps(
                        {"default_device": default, "devices": devices},
                        ensure_ascii=False)}], "isError": False}
                elif getattr(agent, "os", "windows") == "linux" and tool_group(name) == "desktop":
                    result = {"content": [{"type": "text", "text":
                        f"tool '{name}' is not supported on linux (only ssh_exec and non-desktop tools are supported)"}],
                        "isError": True}
                elif name in ("upload_file", "download_file"):
                    result = self._file_transfer(
                        name, args, self._agent(host_name))
                elif name == "dsh":
                    result = self._agent(host_name).call(
                        "dsh_call", args, timeout=330)
                elif name == "Drag":
                    agent = self._agent(host_name)
                    def _pt(v):
                        if (not isinstance(v, (list, tuple)) or len(v) != 2
                                or any(isinstance(c, bool)
                                       or not isinstance(c, (int, float))
                                       for c in v)):
                            raise ValueError("from/to must be [x, y] numbers")
                        return int(v[0]), int(v[1])
                    x1, y1 = _pt(args.get("from")); x2, y2 = _pt(args.get("to"))
                    steps = max(1, min(50, int(args.get("steps") or 10)))
                    if args.get("mode") == "window":
                        dx, dy = x2 - x1, y2 - y1
                        ps = ("Add-Type -Namespace W -Name U -MemberDefinition "
                            "'[DllImport(\"user32.dll\")] public static extern "
                            "IntPtr GetForegroundWindow(); "
                            "[DllImport(\"user32.dll\")] public static extern "
                            "bool GetWindowRect(IntPtr h, out RECT r); "
                            "[DllImport(\"user32.dll\")] public static extern "
                            "bool MoveWindow(IntPtr h,int x,int y,int w,int hh,bool repaint); "
                            "public struct RECT{public int L,T,R,B;}' ; "
                            "$h=[W.U]::GetForegroundWindow(); $r=New-Object W.U+RECT; "
                            "[void][W.U]::GetWindowRect($h,[ref]$r); "
                            f"[void][W.U]::MoveWindow($h,$r.L+{dx},$r.T+{dy},"
                            "$r.R-$r.L,$r.B-$r.T,$true); 'moved'")
                        r0 = agent.call("exec", {"command": ps}, timeout=60)
                        _err = bool(isinstance(r0, dict) and r0.get("isError"))
                        result = {"content": [{"type": "text", "text":
                            (f"Moved foreground window by ({dx},{dy})."
                             if not _err else
                             "window mode failed (Windows only; on macOS "
                             "use mode=mouse or App move).")}],
                            "isError": _err}
                    else:
                        # One atomic drag: stepped press/release never
                        # passes the OS drag threshold for windows.
                        r0 = agent.call("mcp_call", {"name": "Move",
                            "arguments": {"loc": [x1, y1]}}, timeout=60)
                        if isinstance(r0, dict) and r0.get("isError"):
                            result = r0
                        else:
                            try:
                                r1 = agent.call("mcp_call", {"name": "Move",
                                    "arguments": {"loc": [x2, y2], "drag": True,
                                    "from_loc": [x1, y1],
                                    "duration": round(steps * 0.05, 2)}}, timeout=60)
                            except Exception:
                                r1 = {"isError": True, "content": []}
                            if isinstance(r1, dict) and r1.get("isError"):
                                # macOS-MCP Move rejects from_loc/duration
                                # with a validation error, not an exception.
                                _txt = json.dumps(r1).lower()
                                if any(k in _txt for k in
                                       ("unexpected", "validation", "from_loc")):
                                    r1 = agent.call("mcp_call",
                                        {"name": "Move", "arguments":
                                         {"loc": [x2, y2], "drag": True}},
                                        timeout=60)
                            if isinstance(r1, dict) and r1.get("isError"):
                                result = r1
                            else:
                                result = {"content": [{"type": "text", "text":
                                    f"Dragged from ({x1},{y1}) to ({x2},{y2})."}],
                                    "isError": False}
                elif name in NEW_TOOL_NAMES:
                    agent = self._agent(host_name)
                    params = clean_new_tool_args(name, args)
                    command, shell = new_tool_command(
                        name, params, getattr(agent, "os", "windows"))
                    timeout = 60
                    if name == "search_files":
                        timeout = 120
                    elif name == "http_get":
                        timeout = params["timeout_sec"] + 15
                    result = agent.call("exec", {
                        "command": command, "shell": shell,
                        "timeout_sec": timeout, "timeout": timeout},
                        timeout=timeout + 30)
                    for part in result.get("content", []):
                        if part.get("type") == "text" and \
                                len(part.get("text", "")) > MAX_OUTPUT:
                            part["text"] = part["text"][:MAX_OUTPUT] + \
                                "\n...[truncated]"
                elif name == "ssh_exec":
                    result = self._agent(host_name).call(
                        "exec", args, timeout=330)
                elif name == "gateway_status":
                    pong = self._agent(host_name).call(
                        "ping", {}, timeout=15)
                    agent_os = getattr(self._agent(host_name), "os", "windows")
                    result = {"content": [{"type": "text",
                                            "text": json.dumps({
                        "gateway": "ok", "version": VERSION,
                        "host": host_name, "os": agent_os,
                        "transport": "websocket",
                        "windows_mcp_reachable": agent_os != "linux",
                        "agent": pong,
                    })}], "isError": False}
                else:
                    result = self._agent(host_name).call(
                        "mcp_call", {"name": name, "arguments": args},
                        timeout=300)
            except Exception as e:
                result = {"content": [{"type": "text",
                                        "text": f"gateway error: {e}"}],
                          "isError": True}
            # Some agent UIs never render MCP image content to the user;
            # also hand back a short-lived link the agent can paste.
            try:
                for part in result.get("content", []):
                    if part.get("type") == "image" and part.get("data"):
                        ext = "png"
                        try:
                            if shot_max_width:
                                from io import BytesIO
                                from PIL import Image
                                img = Image.open(BytesIO(
                                    base64.b64decode(part["data"])))
                                if img.width > int(shot_max_width):
                                    img = img.resize(
                                        (int(shot_max_width),
                                         round(img.height
                                               * int(shot_max_width)
                                               / img.width)))
                                buf = BytesIO()
                                img.convert("RGB").save(
                                    buf, "JPEG",
                                    quality=int(shot_quality))
                                part["data"] = base64.b64encode(
                                    buf.getvalue()).decode()
                                part["mimeType"] = "image/jpeg"
                                ext = "jpg"
                        except Exception as e:
                            log(f"screenshot compress failed: {e}")
                        shots = Path(cfg.tokens_file).parent / "shots"
                        shots.mkdir(parents=True, exist_ok=True)
                        for old in list(shots.glob("*.png"))+list(shots.glob("*.jpg")):
                            if time.time() - old.stat().st_mtime > 3600:
                                old.unlink(missing_ok=True)
                        shot_id = secrets.token_urlsafe(18)
                        (shots / f"{shot_id}.{ext}").write_bytes(
                            base64.b64decode(part["data"]))
                        base = self._public_url().rsplit("/mcp", 1)[0]
                        result["content"].append({
                            "type": "text",
                            "text": f"screenshot_url: {base}/shots/"
                                    f"{shot_id}.{ext} (link expires in 1h; "
                                    "paste it as a markdown image so the "
                                    "user can see the screenshot)"})
                        break
            except Exception as e:
                log(f"screenshot link failed: {e}")
            audit.write({
                "event": "tool_call", "ip": ip, "token": token.get("name"),
                "host": host_name,
                "tool": name, "args": summarize_args(name, args),
                "is_error": bool(result.get("isError")),
                "duration_ms": round((time.time() - started) * 1000),
            })
            self._send_json(200, {"jsonrpc": "2.0", "id": req_id,
                                  "result": result})

    return Handler


def bootstrap(cfg):
    """First-run initialization so the image starts with zero config:
    create the admin password and an initial full token if missing.
    Values come from ADMIN_PASSWORD / INITIAL_TOKEN env vars when set,
    otherwise they are generated and printed once to the log."""
    admin = Admin(cfg)
    if not admin.enabled():
        password = os.environ.get("ADMIN_PASSWORD") or secrets.token_urlsafe(12)
        admin.set_password(password)
        log("=" * 60)
        log(f"admin console password: {password}")
        log("(set ADMIN_PASSWORD to choose your own; change it in "
            "the console after first login)")
        log("=" * 60)
    if not cfg.tokens():
        token = os.environ.get("INITIAL_TOKEN") or (
            "lgw_" + secrets.token_urlsafe(32))
        atomic_write_json(cfg.tokens_file, [{
            "name": "default", "scope": "full",
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
            "token": token,
            "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        }])
        log("=" * 60)
        log(f"initial MCP token (full): {token}")
        log("=" * 60)


def cmd_serve(args):
    cfg = Config(args.config)
    bootstrap(cfg)
    audit = Audit(cfg.audit_log)
    guard = AuthGuard(cfg)
    registry = HostRegistry(cfg, audit)
    handler = make_handler(cfg, audit, guard,
                           Admin(cfg), registry)
    server = ThreadingHTTPServer((cfg.listen_host, cfg.listen_port), handler)
    log(f"omni-agent-remote {VERSION} listening on "
        f"{cfg.listen_host}:{cfg.listen_port}")
    server.serve_forever()


def cmd_token(args):
    """Create/revoke/list bearer tokens (plaintext kept for admin copy)."""
    path = Path(args.tokens_file)
    records = json.loads(path.read_text()) if path.exists() else []
    if args.action == "add":
        if any(r["name"] == args.name for r in records):
            sys.exit(f"token name already exists: {args.name}")
        token = "lgw_" + secrets.token_urlsafe(32)
        records.append({
            "name": args.name, "scope": args.scope,
            "sha256": hashlib.sha256(token.encode()).hexdigest(),
            "token": token,
            "created": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        })
        path.write_text(json.dumps(records, indent=2))
        os.chmod(path, 0o600)
        print(token)
    elif args.action == "revoke":
        doomed = [r for r in records if r["name"] == args.name]
        records = [r for r in records if r["name"] != args.name]
        path.write_text(json.dumps(records, indent=2))
        os.chmod(path, 0o600)
        # Purge OAuth grants bound to the revoked token (same-named
        # recreation must not revive old clients).
        oauth_path = path.parent / "oauth.json"
        if oauth_path.exists():
            try:
                data = json.loads(oauth_path.read_text())
                shas = {r.get("sha256", "") for r in doomed}
                for key in ("codes", "access", "refresh"):
                    data[key] = [r for r in data.get(key, [])
                                 if not (r.get("token_name") == args.name
                                         or r.get("token_sha256") in shas)]
                atomic_write_json(str(oauth_path), data)
            except Exception:
                pass
        print(f"revoked {args.name}")
    elif args.action == "list":
        for r in records:
            print(f"{r['name']}\t{r['scope']}\t{r.get('created', '')}")


def cmd_admin_password(args):
    """Generate (or set via stdin) the admin console password."""
    cfg = Config(args.config)
    admin = Admin(cfg)
    if args.stdin:
        password = sys.stdin.readline().strip()
    else:
        password = secrets.token_urlsafe(18)
    admin.set_password(password)
    print(password)


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("serve")
    p.add_argument("--config", default="",
                   help="optional; zero-config defaults apply without it")
    p.set_defaults(fn=cmd_serve)
    p = sub.add_parser("token")
    p.add_argument("action", choices=["add", "revoke", "list"])
    p.add_argument("--tokens-file", required=True)
    p.add_argument("--name", default="")
    p.add_argument("--scope", choices=["full", "readonly"], default="full")
    p.set_defaults(fn=cmd_token)
    p = sub.add_parser("admin-password")
    p.add_argument("--config", required=True)
    p.add_argument("--stdin", action="store_true",
                   help="read password from stdin instead of generating")
    p.set_defaults(fn=cmd_admin_password)
    args = ap.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
