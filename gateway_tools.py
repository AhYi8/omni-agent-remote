"""MCP tool definitions and built-in convenience-tool command builders.

Split from gateway.py (step 2 modularization); gateway.py re-exports
these names so existing imports keep working.
"""
import base64
import json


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
              "write_file", "search_files", "file_ops"},
    "dsh": {"dsh"},
    "system": {"gateway_status", "list_devices"},
    "terminal": {"terminal"},
}
LOCAL_TOOL_NAMES = {"Drag", "ssh_exec", "gateway_status", "upload_file",
                    "download_file", "list_devices", "dsh",
                    "list_dir", "read_file", "write_file", "search_files",
                    "system_info", "list_processes", "list_windows",
                    "focus_window", "open_url", "http_get", "file_ops"}
NEW_TOOL_NAMES = {"list_dir", "read_file", "write_file", "search_files",
                  "system_info", "list_processes", "list_windows",
                  "focus_window", "open_url", "http_get", "file_ops"}

# Core preset for token config: local tools + the desktop tools that
# audit logs show actually get used. Mirrored as CORE_SET in
# admin.html; tests/test_gateway.py asserts the two stay in sync.
CORE_DESKTOP_TOOLS = {"Screenshot", "Snapshot", "Click", "Type",
                      "Shortcut", "Scroll", "Move", "ControlStatus",
                      "Wait"}

# Short replacements for verbose upstream desktop-tool descriptions;
# tools/list is paid for in context on every session.
DESKTOP_SHORT_DESCRIPTIONS = {
    "Snapshot": "UI element tree with coordinates; use_vision=true "
                "also returns a screenshot. region=[left,top,right,"
                "bottom]. Start here to see clickable elements.",
    "Screenshot": "Plain screenshot image. region=[left,top,right,"
                  "bottom].",
    "Click": "Click at loc=[x, y] or on label (left/right/middle, "
             "single/double).",
    "Type": "Type text; provide loc=[x, y] or label of the field, "
            "optionally clear first and press Enter after.",
    "Scroll": "Scroll at loc=[x, y] or the current cursor position.",
    "Move": "Move the mouse to loc=[x, y]; drag=true drags from "
            "from_loc.",
    "Shortcut": "Press a keyboard shortcut, e.g. ctrl+c.",
    "Wait": "Wait a number of seconds.",
    "WaitFor": "Wait until condition holds: text_exists / "
               "active_window / element_exists / element_enabled / "
               "focused_element (or timeout).",
    "Scrape": "Extract readable text/content from the current page.",
    "MultiSelect": "Select multiple UI elements at once.",
    "MultiEdit": "Edit multiple fields: locs=[[x,y,text],...] or "
                 "labels=[[label,text],...].",
    "Clipboard": "Read or write the system clipboard text.",
    "App": "mode=launch / launch_executable / resize / switch an "
           "application or window (no close mode).",
    "Process": "List or kill processes.",
    "Notification": "Show a system notification (title + message; "
                    "app_id is an AppUserModelID, not a display name).",
    "ControlStatus": "Whether desktop control is enabled; "
                     "release=true hands control back to the user.",
    "DisplayInventory": "List displays with size and scaling.",
    "PowerShell": "Run a PowerShell command (prefer ssh_exec).",
}


def slim_desktop_tool(tool):
    """Shrink a forwarded desktop tool for tools/list: short tool
    description, parameter descriptions truncated (not dropped --
    some carry the only format/enum hints), schema noise removed.
    Never pop keys from a properties mapping: those are parameter
    names (e.g. Notification.title), not schema metadata."""
    name = tool.get("name", "")
    if name in DESKTOP_SHORT_DESCRIPTIONS:
        tool["description"] = DESKTOP_SHORT_DESCRIPTIONS[name]
    elif len(tool.get("description", "")) > 200:
        tool["description"] = tool["description"][:200].rstrip() + "..."
    def strip(node):
        if isinstance(node, dict):
            desc = node.get("description")
            if isinstance(desc, str) and len(desc) > 140:
                node["description"] = desc[:140].rstrip() + "..."
            node.pop("title", None)
            node.pop("examples", None)
            for key, v in node.items():
                if key in ("properties", "$defs", "definitions") \
                        and isinstance(v, dict):
                    for sub in v.values():
                        strip(sub)
                else:
                    strip(v)
        elif isinstance(node, list):
            for v in node:
                strip(v)
    strip(tool.get("inputSchema") or {})
    return tool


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
                "cwd": {"type": "string",
                        "description": "Working directory to cd into "
                                       "before running"},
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
            "prompt: dispatch a message asynchronously to a session and return "
            "immediately with job_id (session_id, message); check progress with "
            "read/stats/todos. Only available on PCs with DSH."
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
    {
        "name": "file_ops",
        "description": "File operations without shell quoting: move, "
                       "copy, delete (file or empty dir; recursive=true "
                       "for a tree), or mkdir. Paths are absolute.",
        "inputSchema": {"type": "object", "properties": {
            "action": {"type": "string",
                       "enum": ["move", "copy", "delete", "mkdir"]},
            "path": {"type": "string"},
            "dest": {"type": "string",
                     "description": "Destination for move/copy"},
            "recursive": {"type": "boolean", "default": False},
            "overwrite": {"type": "boolean", "default": False},
            "device_id": DEVICE_ID_PROP},
            "required": ["action", "path"]},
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
    "file_ops": r"""
switch ($p.action) {
  'mkdir' { New-Item -ItemType Directory -Path $p.path -Force | Out-Null
            "mkdir: $($p.path)" }
  'delete' {
    if (-not (Test-Path -LiteralPath $p.path)) { throw "not found: $($p.path)" }
    if ($p.recursive) { Remove-Item -LiteralPath $p.path -Recurse -Force }
    else { Remove-Item -LiteralPath $p.path -Force -Confirm:$false }
    "deleted: $($p.path)" }
  default {
    if (-not (Test-Path -LiteralPath $p.path)) { throw "not found: $($p.path)" }
    $srcFull = [IO.Path]::GetFullPath($p.path)
    $dstFull = [IO.Path]::GetFullPath($p.dest)
    if ($srcFull -ieq $dstFull) { throw "source and dest are the same path" }
    if (Test-Path -LiteralPath $p.dest) {
      if (-not $p.overwrite) { throw "dest exists (pass overwrite=true): $($p.dest)" }
      Remove-Item -LiteralPath $p.dest -Recurse -Force -Confirm:$false }
    if ($p.action -eq 'move') {
      Move-Item -LiteralPath $p.path -Destination $p.dest
      "moved: $($p.path) -> $($p.dest)" }
    else {
      Copy-Item -LiteralPath $p.path -Destination $p.dest -Recurse
      "copied: $($p.path) -> $($p.dest)" } }
}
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
    disk = shutil.disk_usage("/")
    if sys.platform.startswith("linux"):
        # This script also runs on Linux agents; it used to report
        # "macOS " with empty sysctl fields there.
        os_name = ""
        try:
            for line in Path("/etc/os-release").read_text().splitlines():
                if line.startswith("PRETTY_NAME="):
                    os_name = line.split("=", 1)[1].strip().strip('"')
                    break
        except Exception:
            pass
        cpu = ""
        mem_kb = 0
        try:
            for line in Path("/proc/cpuinfo").read_text().splitlines():
                if line.lower().startswith("model name"):
                    cpu = line.split(":", 1)[1].strip()
                    break
        except Exception:
            pass
        try:
            for line in Path("/proc/meminfo").read_text().splitlines():
                if line.startswith("MemTotal:"):
                    mem_kb = int(line.split()[1])
                    break
        except Exception:
            pass
        out({"hostname": platform.node(),
             "user": os.environ.get("USER", ""),
             "os": os_name or ("Linux " + platform.release()),
             "cpu": cpu, "cpu_cores": os.cpu_count(),
             "ram_total_gb": round(mem_kb / 1048576, 1) if mem_kb else None,
             "disk_root_size_gb": round(disk.total / 1e9, 1),
             "disk_root_free_gb": round(disk.free / 1e9, 1),
             "uptime": sh("uptime")})
    else:
        mem = sh("sysctl", "-n", "hw.memsize")
        out({"hostname": platform.node(),
             "user": os.environ.get("USER", ""),
             "os": "macOS " + platform.mac_ver()[0],
             "cpu": sh("sysctl", "-n", "machdep.cpu.brand_string"),
             "cpu_cores": os.cpu_count(),
             "ram_total_gb": round(int(mem) / 1e9, 1)
             if mem.isdigit() else None,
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
elif tool == "file_ops":
    src, dest = Path(p["path"]), Path(p.get("dest") or "")
    if p["action"] == "mkdir":
        src.mkdir(parents=True, exist_ok=True); print(f"mkdir: {src}")
    elif p["action"] == "delete":
        if not src.exists() and not src.is_symlink():
            raise SystemExit(f"not found: {src}")
        if src.is_dir() and not src.is_symlink():
            shutil.rmtree(src) if p.get("recursive") else src.rmdir()
        else:
            src.unlink()
        print(f"deleted: {src}")
    elif p["action"] in ("move", "copy"):
        if not src.exists() and not src.is_symlink():
            raise SystemExit(f"not found: {src}")
        if os.path.abspath(src) == os.path.abspath(dest):
            raise SystemExit("source and dest are the same path")
        if dest.exists() or dest.is_symlink():
            if not p.get("overwrite"):
                raise SystemExit(
                    f"dest exists (pass overwrite=true): {dest}")
            if dest.is_dir() and not dest.is_symlink():
                shutil.rmtree(dest)
            else:
                dest.unlink()
        if p["action"] == "move":
            shutil.move(str(src), str(dest)); print(f"moved: {src} -> {dest}")
        elif src.is_dir() and not src.is_symlink():
            shutil.copytree(src, dest); print(f"copied: {src} -> {dest}")
        else:
            shutil.copy2(src, dest); print(f"copied: {src} -> {dest}")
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
    low = (path or "").replace("/", "\\").lower().rstrip("\\") + "\\"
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
    elif name == "file_ops":
        action = req_str("action")
        if action not in ("move", "copy", "delete", "mkdir"):
            raise ValueError("action must be move/copy/delete/mkdir")
        out = {"action": action, "path": req_str("path"),
               "dest": opt_str("dest"),
               "recursive": args.get("recursive") is True,
               "overwrite": args.get("overwrite") is True}
        if action in ("move", "copy") and not out["dest"]:
            raise ValueError("dest is required for move/copy")
    if out.get("path"):
        check_sensitive_path(out["path"])
    if out.get("dest"):
        check_sensitive_path(out["dest"])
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
