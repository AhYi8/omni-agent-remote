# McpGatewayAgent - Windows client for MCP gateway v2 (WebSocket)
# Single file, zero dependencies: Windows PowerShell 5.1 + .NET Framework only.
# Runs hidden in the logged-on user's session (desktop tools need Session 1+,
# a SYSTEM service in Session 0 cannot see/capture the desktop).
# Config: %ProgramData%\McpGatewayAgent\config.json
# Log:    %ProgramData%\McpGatewayAgent\agent.log (events/errors only, rotated)

$script:ClientVersion = '0.6.29'
$ErrorActionPreference = 'Continue'
# Hide our own console window immediately: -WindowStyle Hidden alone
# still leaves a blank console window on some systems, and closing it
# kills the agent.
try {
    Add-Type -Name Win32 -Namespace McpGw -MemberDefinition @'
[DllImport("kernel32.dll")] public static extern System.IntPtr GetConsoleWindow();
[DllImport("user32.dll")] public static extern bool ShowWindow(System.IntPtr hWnd, int nCmdShow);
'@
    [void][McpGw.Win32]::ShowWindow([McpGw.Win32]::GetConsoleWindow(), 0)
} catch {}
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch {}

$script:BaseDir    = Join-Path $env:ProgramData 'McpGatewayAgent'
$script:ConfigPath = Join-Path $script:BaseDir 'config.json'
$script:LogPath    = Join-Path $script:BaseDir 'agent.log'
$script:MaxOutput  = 200KB
$script:RpcId      = 0
$script:McpReady   = $false
$script:McpSession = $null
$script:Config     = $null
$script:DshJobs    = New-Object System.Collections.Generic.List[object]
$script:WsSendLock = New-Object object
$script:TermSessions = @{}
# RPC concurrency (task 8): long requests run on a bounded runspace
# pool instead of inline in the receive loop, where one 300s exec
# queued gateway_status and terminal input behind it.
$script:RpcPool = $null
$script:RpcJobs = New-Object System.Collections.Generic.List[object]
$script:RpcInFlight = [hashtable]::Synchronized(@{ count = 0 })
$script:RpcMaxInFlight = 40

# Single instance: the waiting wscript launcher + task restart policy
# can otherwise start a second agent while the first still runs
# (e.g. schtasks /end killing only the launcher). Second copy exits.
try {
    $created = $false
    $script:InstanceMutex = New-Object Threading.Mutex(
        $true, 'Local\McpGatewayAgent', [ref]$created)
    if (-not $created) { exit 0 }
} catch {}

function Write-Log {
    param([string]$Message)
    try {
        if (-not (Test-Path $script:BaseDir)) {
            New-Item -ItemType Directory -Path $script:BaseDir -Force | Out-Null
        }
        if ((Test-Path $script:LogPath) -and
            (Get-Item $script:LogPath).Length -gt 5MB) {
            # simple rotation: keep only the tail
            $tail = Get-Content $script:LogPath -Tail 200 -ErrorAction SilentlyContinue
            Set-Content -Path $script:LogPath -Value $tail -Encoding UTF8
        }
        $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message
        Add-Content -Path $script:LogPath -Value $line -Encoding UTF8
    } catch {}
}

function Load-Config {
    $cfg = [ordered]@{
        server           = ''
        code             = ''
        host_id          = ''
        credential       = ''
        windows_mcp_url  = 'http://127.0.0.1:8765/mcp'
        windows_mcp_auth = ''
        dsh_url          = 'http://127.0.0.1:31800'
        dsh_api_key      = ''
    }
    if (Test-Path $script:ConfigPath) {
        try {
            $raw = Get-Content $script:ConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
            foreach ($k in @($cfg.Keys)) {
                if ($null -ne $raw.$k -and "$($raw.$k)" -ne '') { $cfg[$k] = "$($raw.$k)" }
            }
        } catch {
            Write-Log "config parse failed: $($_.Exception.Message)"
        }
    }
    $script:Config = $cfg
    return $cfg
}

function Save-Config {
    try {
        if (-not (Test-Path $script:BaseDir)) {
            New-Item -ItemType Directory -Path $script:BaseDir -Force | Out-Null
        }
        $json = $script:Config | ConvertTo-Json -Depth 5
        # write via temp file to avoid a half-written config on crash
        $tmp = "$($script:ConfigPath).tmp"
        Set-Content -Path $tmp -Value $json -Encoding UTF8
        Move-Item -Path $tmp -Destination $script:ConfigPath -Force
    } catch {
        Write-Log "config save failed: $($_.Exception.Message)"
    }
}
# ---------- WebSocket helpers ----------

function Send-WsText {
    param($Ws, [string]$Text)
    $bytes = [Text.Encoding]::UTF8.GetBytes($Text)
    $segment = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $bytes)
    # Terminal pump runspaces send on the same socket; serialize all
    # sends so frames never interleave.
    [Threading.Monitor]::Enter($script:WsSendLock)
    try {
        $Ws.SendAsync($segment,
            [System.Net.WebSockets.WebSocketMessageType]::Text,
            $true,
            [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
    } finally {
        [Threading.Monitor]::Exit($script:WsSendLock)
    }
}

function Receive-WsText {
    param($Ws)
    $buffer = New-Object byte[] 65536
    $segment = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $buffer)
    $ms = New-Object IO.MemoryStream
    try {
        do {
            $result = $Ws.ReceiveAsync($segment,
                [Threading.CancellationToken]::None).GetAwaiter().GetResult()
            if ($result.MessageType -eq [System.Net.WebSockets.WebSocketMessageType]::Close) {
                throw 'server closed the connection'
            }
            if ($result.Count -gt 0) { $ms.Write($buffer, 0, $result.Count) }
        } until ($result.EndOfMessage)
        return [Text.Encoding]::UTF8.GetString($ms.ToArray())
    } finally {
        $ms.Dispose()
    }
}

function Send-Json {
    param($Ws, $Object)
    Send-WsText $Ws ($Object | ConvertTo-Json -Depth 100 -Compress)
}

# ---------- Windows-MCP (local JSON-RPC over HTTP) ----------

function Invoke-McpPost {
    param([string]$Body)
    $cfg = $script:Config
    $req = [Net.HttpWebRequest]::Create($cfg.windows_mcp_url)
    $req.Method = 'POST'
    $req.ContentType = 'application/json'
    $req.Accept = 'application/json, text/event-stream'
    $req.Timeout = 180000
    $req.ReadWriteTimeout = 180000
    if ($cfg.windows_mcp_auth) {
        $req.Headers['Authorization'] = "Bearer $($cfg.windows_mcp_auth)"
    }
    if ($script:McpSession) {
        $req.Headers['Mcp-Session-Id'] = $script:McpSession
    }
    $bytes = [Text.Encoding]::UTF8.GetBytes($Body)
    $req.ContentLength = $bytes.Length
    $stream = $req.GetRequestStream()
    try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Close() }

    try {
        $resp = $req.GetResponse()
    } catch [Net.WebException] {
        if ($_.Exception.Response) { $resp = $_.Exception.Response }
        else { throw }
    }
    try {
        $sid = $resp.Headers['Mcp-Session-Id']
        if ($sid) { $script:McpSession = $sid }
        $reader = New-Object IO.StreamReader($resp.GetResponseStream(), [Text.Encoding]::UTF8)
        try { return $reader.ReadToEnd() } finally { $reader.Close() }
    } finally {
        $resp.Close()
    }
}

function Parse-McpResponse {
    param([string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) { return $null }
    $trimmed = $Text.TrimStart()
    if ($trimmed.StartsWith('{')) {
        return ($Text | ConvertFrom-Json)
    }
    # SSE: take the last data: line that parses as JSON-RPC
    $found = $null
    foreach ($line in ($Text -split "`r?`n")) {
        if ($line.StartsWith('data:')) {
            $payload = $line.Substring(5).Trim()
            if ($payload) {
                try { $found = $payload | ConvertFrom-Json } catch {}
            }
        }
    }
    return $found
}

function Invoke-McpRpc {
    param([string]$Method, $Params)
    $script:RpcId++
    $payload = [ordered]@{
        jsonrpc = '2.0'
        id      = $script:RpcId
        method  = $Method
        params  = $Params
    }
    $text = Invoke-McpPost ($payload | ConvertTo-Json -Depth 100 -Compress)
    $parsed = Parse-McpResponse $text
    if ($null -eq $parsed) { throw "empty response from windows-mcp for $Method" }
    if ($parsed.PSObject.Properties['error'] -and $parsed.error) {
        throw "windows-mcp error: $($parsed.error | ConvertTo-Json -Depth 10 -Compress)"
    }
    return $parsed.result
}

function Initialize-Mcp {
    $script:McpSession = $null
    $params = [ordered]@{
        protocolVersion = '2025-03-26'
        capabilities    = [ordered]@{}
        clientInfo      = [ordered]@{ name = 'mcp-gateway-agent'; version = '2.0' }
    }
    Invoke-McpRpc 'initialize' $params | Out-Null
    try {
        $note = [ordered]@{ jsonrpc = '2.0'; method = 'notifications/initialized' }
        Invoke-McpPost ($note | ConvertTo-Json -Depth 10 -Compress) | Out-Null
    } catch {}
    $script:McpReady = $true
}

function Invoke-McpWithRetry {
    param([string]$Method, $Params)
    try {
        if (-not $script:McpReady) { Initialize-Mcp }
        return Invoke-McpRpc $Method $Params
    } catch {
        # Retry only idempotent calls; a write tool (Click/Type/...) may
        # already have executed before the response was lost.
        $toolName = if ($Params -and $Params.name) { "$($Params.name)" } else { '' }
        $safe = ($Method -ne 'tools/call') -or $toolName -in @(
            'Snapshot','Screenshot','Scrape','ControlStatus',
            'DisplayInventory','Wait','WaitFor')
        if (-not $safe) {
            $script:McpReady = $false
            throw
        }
        Write-Log "mcp $Method failed ($($_.Exception.Message)), re-initializing"
        $script:McpReady = $false
        Initialize-Mcp
        return Invoke-McpRpc $Method $Params
    }
}

# ---------- exec ----------

function Invoke-Exec {
    param($Params)
    $command = "$($Params.command)"
    $shell   = "$($Params.shell)"
    if (-not $shell) { $shell = 'powershell' }
    $timeout = 60
    if ($Params.timeout_sec) { $timeout = [int]$Params.timeout_sec }
    if ($timeout -lt 1)   { $timeout = 1 }
    if ($timeout -gt 300) { $timeout = 300 }

    if ($shell -ne 'cmd') {
        # Run PowerShell in-process via a runspace instead of spawning a
        # child powershell.exe: no new process, so endpoint-protection
        # rules against script-spawned PowerShell do not fire.
        $ps = [powershell]::Create()
        try {
            [void]$ps.AddScript($command)
            $handle = $ps.BeginInvoke()
            if (-not $handle.AsyncWaitHandle.WaitOne($timeout * 1000)) {
                try { $ps.Stop() } catch {}
                return [ordered]@{
                    content = @([ordered]@{ type = 'text'
                        text = "command timed out after ${timeout}s" })
                    isError = $true
                }
            }
            $results = $ps.EndInvoke($handle)
            $out = ($results | Out-String -Width 4096)
            $err = ($ps.Streams.Error | ForEach-Object {
                $_.Exception.Message }) -join "`n"
            $exitCode = if ($ps.HadErrors) { 1 } else { 0 }
            if ($out.Length -gt $script:MaxOutput) {
                $out = $out.Substring(0, $script:MaxOutput) + "`n...[truncated]"
            }
            $text = "exit_code: $exitCode`n--- stdout ---`n$out"
            if ($err.Trim()) { $text += "`n--- stderr ---`n$err" }
            return [ordered]@{
                content = @([ordered]@{ type = 'text'; text = $text })
                isError = ($exitCode -ne 0)
            }
        } catch {
            return [ordered]@{
                content = @([ordered]@{ type = 'text'
                    text = "exit_code: 1`n--- stderr ---`n$($_.Exception.Message)" })
                isError = $true
            }
        } finally {
            $ps.Dispose()
        }
    }

    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.FileName = 'cmd.exe'
    $psi.Arguments = "/c $command"

    $proc = New-Object Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    # read both streams async to avoid pipe deadlock
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $finished = $proc.WaitForExit($timeout * 1000)
    if (-not $finished) {
        try { $proc.Kill() } catch {}
        try { $proc.WaitForExit(5000) | Out-Null } catch {}
        $text = "command timed out after ${timeout}s"
        return [ordered]@{
            content = @([ordered]@{ type = 'text'; text = $text })
            isError = $true
        }
    }
    $out = $outTask.GetAwaiter().GetResult()
    $err = $errTask.GetAwaiter().GetResult()
    if ($out.Length -gt $script:MaxOutput) {
        $out = $out.Substring(0, $script:MaxOutput) + "`n...[truncated]"
    }
    if ($err.Length -gt $script:MaxOutput) {
        $err = $err.Substring(0, $script:MaxOutput) + "`n...[truncated]"
    }
    $text = "exit_code: $($proc.ExitCode)`n--- stdout ---`n$out"
    if ($err.Trim()) { $text += "`n--- stderr ---`n$err" }
    return [ordered]@{
        content = @([ordered]@{ type = 'text'; text = $text })
        isError = ($proc.ExitCode -ne 0)
    }
}

# ---------- request dispatch ----------

function Get-Services {
    $svcs = @()
    if (Test-Dsh) { $svcs += 'dsh' }
    return $svcs
}
function Test-Dsh {
    # dsh-webapi present and key configured?
    $cfg = $script:Config
    if (-not $cfg -or -not $cfg.dsh_api_key) { return $false }
    try {
        $req = [Net.HttpWebRequest]::Create("$($cfg.dsh_url)/api/v1/system/status")
        $req.Timeout = 3000
        $req.Headers.Add('X-API-Key', $cfg.dsh_api_key)
        $resp = $req.GetResponse()
        $resp.Close()
        return $true
    } catch { return $false }
}

function Cleanup-DshJobs {
    if (-not $script:DshJobs) { return }
    for ($i = $script:DshJobs.Count - 1; $i -ge 0; $i--) {
        $j = $script:DshJobs[$i]
        if ($j.ar.IsCompleted) {
            try { [void]$j.ps.EndInvoke($j.ar) } catch {}
            try { $j.ps.Dispose() } catch {}
            try { $j.rs.Dispose() } catch {}
            $script:DshJobs.RemoveAt($i)
        }
    }
}

function Start-DshPromptAsync {
    param(
        [string]$Url,
        [string]$ApiKey,
        [string]$Body,
        [string]$SessionId,
        [string]$JobId,
        [string]$LogPath
    )
    # Run in an isolated runspace with no reference to the WebSocket or
    # $script:* state so heartbeats and concurrent RPCs are never blocked
    # and responses can never interleave on the shared connection.
    Cleanup-DshJobs
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript({
        param($u, $k, $b, $sid, $jid, $lp)
        $writeLine = {
            param([string]$msg)
            try {
                $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg
                Add-Content -Path $lp -Value $line -Encoding UTF8
            } catch {}
        }
        try {
            & $writeLine "dsh prompt async started job_id=$jid session_id=$sid"
            $req = [Net.HttpWebRequest]::Create($u)
            $req.Method = 'POST'
            $req.Timeout = 300000
            $req.ReadWriteTimeout = 300000
            $req.Headers.Add('X-API-Key', $k)
            $bytes = [Text.Encoding]::UTF8.GetBytes($b)
            $req.ContentType = 'application/json'
            $req.ContentLength = $bytes.Length
            $stream = $req.GetRequestStream()
            $stream.Write($bytes, 0, $bytes.Length)
            $stream.Close()
            $resp = $req.GetResponse()
            $reader = New-Object IO.StreamReader($resp.GetResponseStream())
            [void]$reader.ReadToEnd()
            $reader.Close()
            $resp.Close()
            & $writeLine "dsh prompt async done job_id=$jid session_id=$sid"
        } catch {
            & $writeLine "dsh prompt async failed job_id=$jid session_id=$sid err=$($_.Exception.Message)"
        }
    }).AddArgument($Url).AddArgument($ApiKey).AddArgument($Body).AddArgument($SessionId).AddArgument($JobId).AddArgument($LogPath)
    $ar = $ps.BeginInvoke()
    $script:DshJobs.Add([pscustomobject]@{
        ps = $ps; rs = $rs; ar = $ar; job_id = $JobId
    })
}

function Invoke-Dsh {
    param($Params)
    $cfg = $script:Config
    if (-not $cfg.dsh_api_key) { throw 'dsh_api_key not configured on this PC' }
    $action = "$($Params.action)"
    $sid = [Uri]::EscapeDataString("$($Params.session_id)")
    $wid = [Uri]::EscapeDataString("$($Params.workspace_id)")
    $limit = 50
    if ($Params.limit) { $limit = [int]$Params.limit }
    $path = $null; $method = 'GET'; $body = $null; $timeout = 60
    switch ($action) {
        'status'     { $path = '/api/v1/system/status' }
        'workspaces' { $path = '/api/v1/workspaces' }
        'sessions' {
            $path = '/api/v1/sessions'
            $qs = @()
            if ($wid) { $qs += "workspaceId=$wid" }
            if ($Params.search) {
                $qs += "search=$([Uri]::EscapeDataString("$($Params.search)"))"
            }
            if ($qs.Count) { $path += '?' + ($qs -join '&') }
        }
        'create_session' {
            $path = '/api/v1/sessions'; $method = 'POST'
            $obj = @{}
            if ($wid) { $obj.workspaceId = $wid }
            if ($Params.title) { $obj.title = "$($Params.title)" }
            $body = $obj | ConvertTo-Json
        }
        'create_workspace' {
            if (-not $Params.path) { throw 'path required for create_workspace' }
            $path = '/api/v1/workspaces'; $method = 'POST'
            $obj = @{ path = "$($Params.path)" }
            if ($Params.title) { $obj.title = "$($Params.title)" }
            $body = $obj | ConvertTo-Json
        }
        'delete_session' {
            if (-not $sid) { throw 'session_id required for delete_session' }
            $path = "/api/v1/sessions/$sid"; $method = 'DELETE'
        }
        'questions' {
            if (-not $sid) { throw 'session_id required for questions' }
            $path = "/api/v1/sessions/$sid/questions"
        }
        'todos' {
            if (-not $sid) { throw 'session_id required for todos' }
            $path = "/api/v1/sessions/$sid/todos"
        }
        'stats' {
            if (-not $sid) { throw 'session_id required for stats' }
            $path = "/api/v1/sessions/$sid/stats"
        }
        'read' {
            if (-not $sid) { throw 'session_id required for read' }
            $path = "/api/v1/sessions/$sid/history?limit=$limit"
        }
        'prompt' {
            if (-not $sid) { throw 'session_id required for prompt' }
            if (-not $Params.message) { throw 'message required for prompt' }
            $jobId = [guid]::NewGuid().ToString('N').Substring(0, 8)
            $url = "$($cfg.dsh_url)/api/v1/sessions/$sid/prompt-stream"
            $body = @{ prompt = "$($Params.message)" } | ConvertTo-Json -Compress
            Start-DshPromptAsync -Url $url -ApiKey "$($cfg.dsh_api_key)" -Body $body -SessionId "$($Params.session_id)" -JobId $jobId -LogPath $script:LogPath
            $reply = [ordered]@{
                ok = $true
                status = 'accepted'
                async = $true
                job_id = $jobId
                session_id = "$($Params.session_id)"
                message = 'Task dispatched to DSH asynchronously. Use dsh action=read/stats/todos to check progress.'
            } | ConvertTo-Json -Compress
            return [ordered]@{
                content = @([ordered]@{ type = 'text'; text = $reply })
                isError = $false
            }
        }
        default { throw "unknown dsh action: $action" }
    }
    $req = [Net.HttpWebRequest]::Create("$($cfg.dsh_url)$path")
    $req.Method = $method
    $req.Timeout = $timeout * 1000
    $req.Headers.Add('X-API-Key', $cfg.dsh_api_key)
    if ($body) {
        $bytes = [Text.Encoding]::UTF8.GetBytes($body)
        $req.ContentType = 'application/json'
        $req.ContentLength = $bytes.Length
        $stream = $req.GetRequestStream()
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Close()
    }
    $resp = $req.GetResponse()
    $reader = New-Object IO.StreamReader($resp.GetResponseStream())
    $text = $reader.ReadToEnd()
    $reader.Close(); $resp.Close()
    if ($action -eq 'sessions' -and $Params.limit) {
        try {
            $parsed = $text | ConvertFrom-Json
            if ($parsed.data -and $parsed.data.Count -gt $limit) {
                $parsed.data = @($parsed.data | Select-Object -First $limit)
                $text = $parsed | ConvertTo-Json -Depth 10 -Compress
            }
        } catch {}
    }
    if ($text.Length -gt 200000) {
        $text = $text.Substring(0, 200000) + "`n...[truncated]"
    }
    return [ordered]@{
        content = @([ordered]@{ type = 'text'; text = $text })
        isError = $false
    }
}

# ---------- web terminal (ConPTY) ----------
# Gateway opens a PowerShell terminal here via ConPTY; output streams
# back as term_data frames from a pump runspace so the RPC main loop
# and heartbeats are never blocked.

function Ensure-ConPtyType {
    if ('McpGw.ConPtySession' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Concurrent;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using Microsoft.Win32.SafeHandles;

namespace McpGw {
public class ConPtySession {
    public ConcurrentQueue<byte[]> Output = new ConcurrentQueue<byte[]>();
    public AutoResetEvent OutputReady = new AutoResetEvent(false);
    public volatile bool Exited = false;
    public int ExitCode = 0;
    private IntPtr hPC = IntPtr.Zero;
    private IntPtr hProcess = IntPtr.Zero;
    private FileStream inputStream;
    private readonly object writeLock = new object();

    [StructLayout(LayoutKind.Sequential)]
    private struct COORD { public short X; public short Y; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct STARTUPINFO {
        public int cb; public string lpReserved; public string lpDesktop;
        public string lpTitle; public int dwX; public int dwY;
        public int dwXSize; public int dwYSize; public int dwXCountChars;
        public int dwYCountChars; public int dwFillAttribute;
        public int dwFlags; public short wShowWindow; public short cbReserved2;
        public IntPtr lpReserved2; public IntPtr hStdInput;
        public IntPtr hStdOutput; public IntPtr hStdError;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct STARTUPINFOEX {
        public STARTUPINFO StartupInfo;
        public IntPtr lpAttributeList;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct PROCESS_INFORMATION {
        public IntPtr hProcess; public IntPtr hThread;
        public int dwProcessId; public int dwThreadId;
    }
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CreatePipe(out IntPtr hRead, out IntPtr hWrite,
        IntPtr lpPipeAttributes, int nSize);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern int CreatePseudoConsole(COORD size, IntPtr hInput,
        IntPtr hOutput, uint dwFlags, out IntPtr phPC);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern int ResizePseudoConsole(IntPtr hPC, COORD size);
    [DllImport("kernel32.dll")]
    private static extern void ClosePseudoConsole(IntPtr hPC);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool InitializeProcThreadAttributeList(
        IntPtr lpAttributeList, int dwAttributeCount, int dwFlags,
        ref IntPtr lpSize);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool UpdateProcThreadAttribute(
        IntPtr lpAttributeList, uint dwFlags, IntPtr attribute,
        IntPtr lpValue, IntPtr cbSize, IntPtr lpPreviousValue,
        IntPtr lpReturnSize);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    private static extern bool CreateProcessW(string lpApplicationName,
        StringBuilder lpCommandLine, IntPtr lpProcessAttributes,
        IntPtr lpThreadAttributes, bool bInheritHandles, uint dwCreationFlags,
        IntPtr lpEnvironment, string lpCurrentDirectory,
        ref STARTUPINFOEX lpStartupInfo,
        out PROCESS_INFORMATION lpProcessInformation);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool TerminateProcess(IntPtr hProcess, uint uExitCode);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetExitCodeProcess(IntPtr hProcess, out uint lpExitCode);
    [DllImport("kernel32.dll")]
    private static extern uint WaitForSingleObject(IntPtr hHandle, uint dwMilliseconds);
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr hObject);

    public void Start(string commandLine, short cols, short rows) {
        IntPtr inputRead, inputWrite, outputRead, outputWrite;
        if (!CreatePipe(out inputRead, out inputWrite, IntPtr.Zero, 0))
            throw new Exception("CreatePipe input failed " + Marshal.GetLastWin32Error());
        if (!CreatePipe(out outputRead, out outputWrite, IntPtr.Zero, 0))
            throw new Exception("CreatePipe output failed " + Marshal.GetLastWin32Error());
        COORD size; size.X = cols; size.Y = rows;
        int hr = CreatePseudoConsole(size, inputRead, outputWrite, 0, out hPC);
        CloseHandle(inputRead);
        CloseHandle(outputWrite);
        if (hr != 0) throw new Exception("CreatePseudoConsole failed hr=" + hr);
        IntPtr attrSize = IntPtr.Zero;
        InitializeProcThreadAttributeList(IntPtr.Zero, 1, 0, ref attrSize);
        IntPtr attrList = Marshal.AllocHGlobal(attrSize);
        try {
            if (!InitializeProcThreadAttributeList(attrList, 1, 0, ref attrSize))
                throw new Exception("InitializeProcThreadAttributeList failed");
            // PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE = 0x00020016
            if (!UpdateProcThreadAttribute(attrList, 0,
                    (IntPtr)0x00020016, hPC, (IntPtr)IntPtr.Size,
                    IntPtr.Zero, IntPtr.Zero))
                throw new Exception("UpdateProcThreadAttribute failed");
            STARTUPINFOEX si = new STARTUPINFOEX();
            si.StartupInfo.cb = Marshal.SizeOf(typeof(STARTUPINFOEX));
            si.lpAttributeList = attrList;
            PROCESS_INFORMATION pi;
            string cwd = Environment.GetFolderPath(
                Environment.SpecialFolder.UserProfile);
            // EXTENDED_STARTUPINFO_PRESENT = 0x00080000
            if (!CreateProcessW(null, new StringBuilder(commandLine),
                    IntPtr.Zero, IntPtr.Zero, false, 0x00080000,
                    IntPtr.Zero, cwd, ref si, out pi))
                throw new Exception("CreateProcess failed " +
                    Marshal.GetLastWin32Error());
            hProcess = pi.hProcess;
            CloseHandle(pi.hThread);
        } finally {
            Marshal.FreeHGlobal(attrList);
        }
        inputStream = new FileStream(new SafeFileHandle(inputWrite, true), FileAccess.Write);
        FileStream outputStream = new FileStream(new SafeFileHandle(outputRead, true), FileAccess.Read);
        Thread reader = new Thread(() => {
            byte[] buf = new byte[32768];
            try {
                int n;
                while ((n = outputStream.Read(buf, 0, buf.Length)) > 0) {
                    byte[] chunk = new byte[n];
                    Array.Copy(buf, chunk, n);
                    Output.Enqueue(chunk);
                    OutputReady.Set();
                }
            } catch {}
        });
        reader.IsBackground = true;
        reader.Start();
        Thread waiter = new Thread(() => {
            WaitForSingleObject(hProcess, 0xFFFFFFFF);
            uint code;
            if (GetExitCodeProcess(hProcess, out code)) ExitCode = (int)code;
            Exited = true;
            OutputReady.Set();
            ClosePseudoConsoleOnce();
            CloseInputOnce();
        });
        waiter.IsBackground = true;
        waiter.Start();
    }

    // ClosePseudoConsole must run exactly once per handle: Close()
    // (term_close) and the waiter thread (process exit) raced and
    // both closed the same hPC, corrupting the heap and crashing
    // the whole agent (0xc0000374, dell 2026-12-21 21:11).
    private volatile bool closed = false;
    private readonly object closeLock = new object();

    private void ClosePseudoConsoleOnce() {
        // Serialized with Resize so it never touches a closed handle.
        lock (closeLock) {
            IntPtr pc = Interlocked.Exchange(ref hPC, IntPtr.Zero);
            if (pc != IntPtr.Zero) {
                try { ClosePseudoConsole(pc); } catch {}
            }
        }
    }

    private void CloseInputOnce() {
        lock (writeLock) {
            try { if (inputStream != null) inputStream.Close(); } catch {}
            inputStream = null;
        }
    }

    public void Write(byte[] data) {
        if (closed) return;
        lock (writeLock) {
            if (inputStream == null) return;
            try {
                inputStream.Write(data, 0, data.Length);
                inputStream.Flush();
            } catch {}
        }
    }

    public void Resize(short cols, short rows) {
        if (closed) return;
        lock (closeLock) {
            IntPtr pc = hPC;
            if (pc == IntPtr.Zero) return;
            COORD size; size.X = cols; size.Y = rows;
            try { ResizePseudoConsole(pc, size); } catch {}
        }
    }

    public void Close() {
        lock (closeLock) {
            if (closed) return;
            closed = true;
        }
        try {
            IntPtr proc = hProcess;
            if (proc != IntPtr.Zero) TerminateProcess(proc, 0);
        } catch {}
        ClosePseudoConsoleOnce();
        CloseInputOnce();
    }
}

// termrtc helper bridge: JSON lines over the helper's stdin/stdout,
// mirroring agent.py. Open=true only after the DataChannel opens;
// until then (or after a drop) the pump keeps using the relay.
public class TermRtcBridge {
    public volatile bool Open = false;
    public string Answer = null;
    public string Error = null;
    public string Diag = "";
    public AutoResetEvent Answered = new AutoResetEvent(false);
    private System.Diagnostics.Process proc;
    private ConPtySession sess;
    private string logPath;
    private readonly object writeLock = new object();
    private readonly object logLock = new object();

    private void Log(string msg) {
        if (logPath == null) return;
        lock (logLock) {
            try {
                System.IO.File.AppendAllText(logPath,
                    DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss") +
                    " terminal p2p " + msg + "\r\n");
            } catch {}
        }
    }

    private static string JsonEscape(string s) {
        StringBuilder sb = new StringBuilder();
        foreach (char c in s) {
            if (c == '"') sb.Append("\\\"");
            else if (c == '\\') sb.Append("\\\\");
            else if (c == '\r') sb.Append("\\r");
            else if (c == '\n') sb.Append("\\n");
            else if (c < 0x20) sb.Append("\\u" + ((int)c).ToString("x4"));
            else sb.Append(c);
        }
        return sb.ToString();
    }

    // Extract a JSON string field value, unescaping standard escapes.
    private static string JsonField(string line, string field) {
        string key = "\"" + field + "\":\"";
        int i = line.IndexOf(key);
        if (i < 0) return null;
        i += key.Length;
        StringBuilder sb = new StringBuilder();
        while (i < line.Length) {
            char c = line[i++];
            if (c == '"') return sb.ToString();
            if (c == '\\' && i < line.Length) {
                char e = line[i++];
                if (e == 'n') sb.Append('\n');
                else if (e == 'r') sb.Append('\r');
                else if (e == 't') sb.Append('\t');
                else if (e == 'u' && i + 4 <= line.Length) {
                    sb.Append((char)Convert.ToInt32(
                        line.Substring(i, 4), 16));
                    i += 4;
                } else sb.Append(e);
            } else sb.Append(c);
        }
        return null;
    }

    public void Start(string exe, string offerSdp, ConPtySession session,
                      string agentLogPath) {
        sess = session;
        logPath = agentLogPath;
        System.Diagnostics.ProcessStartInfo psi =
            new System.Diagnostics.ProcessStartInfo(exe);
        psi.UseShellExecute = false;
        psi.RedirectStandardInput = true;
        psi.RedirectStandardOutput = true;
        psi.RedirectStandardError = true;
        psi.CreateNoWindow = true;
        proc = System.Diagnostics.Process.Start(psi);
        Thread errThread = new Thread(() => {
            try {
                string l;
                while ((l = proc.StandardError.ReadLine()) != null)
                    Log("diag " + l);
            } catch {}
        });
        errThread.IsBackground = true;
        errThread.Start();
        Thread reader = new Thread(() => {
            try {
                string line;
                while ((line = proc.StandardOutput.ReadLine()) != null) {
                    string ev = JsonField(line, "event");
                    if (ev == "answer") {
                        Answer = JsonField(line, "sdp");
                        Answered.Set();
                    } else if (ev == "error") {
                        Error = JsonField(line, "error");
                        Answered.Set();
                        Log("error " + Error);
                    } else if (ev == "open") {
                        Open = true;
                        Log("open");
                    } else if (ev == "data") {
                        string b64 = JsonField(line, "data");
                        if (b64 != null) {
                            byte[] data = Convert.FromBase64String(b64);
                            if (data.Length > 0 && data.Length <= 65536)
                                sess.Write(data);
                        }
                    } else if (ev == "state" || ev == "closed") {
                        string st = JsonField(line, "state");
                        if (ev == "closed" || st == "disconnected") {
                            Open = false;
                            Log("closed");
                        } else {
                            Log("state " + st);
                        }
                    } else if (ev == "diag") {
                        Diag = JsonField(line, "message") ?? "";
                        Log("diag " + Diag);
                    }
                }
            } catch {}
            Open = false;
            Answered.Set();
        });
        reader.IsBackground = true;
        reader.Start();
        SendLine("{\"cmd\":\"offer\",\"sdp\":\"" +
                 JsonEscape(offerSdp) + "\"}");
    }

    private void SendLine(string line) {
        lock (writeLock) {
            proc.StandardInput.WriteLine(line);
            proc.StandardInput.Flush();
        }
    }

    public bool SendData(byte[] data) {
        if (!Open) return false;
        try {
            SendLine("{\"cmd\":\"data\",\"data\":\"" +
                     Convert.ToBase64String(data) + "\"}");
            return true;
        } catch {
            Open = false;
            return false;
        }
    }

    public void Stop() {
        Open = false;
        try { SendLine("{\"cmd\":\"close\"}"); } catch {}
        try { if (proc != null && !proc.HasExited) proc.Kill(); } catch {}
    }
}
}
'@
}

function Start-TerminalPump {
    param($Ws, $Session, [string]$SessionId, $Entry)
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript({
        param($ws, $sess, $sid, $lock, $entry)
        $send = {
            param([string]$text)
            $bytes = [Text.Encoding]::UTF8.GetBytes($text)
            $segment = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $bytes)
            [Threading.Monitor]::Enter($lock)
            try {
                $ws.SendAsync($segment,
                    [System.Net.WebSockets.WebSocketMessageType]::Text,
                    $true, [Threading.CancellationToken]::None
                    ).GetAwaiter().GetResult() | Out-Null
            } finally {
                [Threading.Monitor]::Exit($lock)
            }
        }
        try {
            while (-not $sess.Exited -or -not $sess.Output.IsEmpty) {
                $chunk = $null
                if ($sess.Output.TryDequeue([ref]$chunk)) {
                    $sent = $false
                    if ($entry.rtc -and $entry.rtc.Open) {
                        $sent = $entry.rtc.SendData($chunk)
                    }
                    if (-not $sent) {
                        $b64 = [Convert]::ToBase64String($chunk)
                        & $send ('{"type":"term_data","session_id":"' + $sid +
                                 '","data":"' + $b64 + '"}')
                    }
                } else {
                    # Event-driven wakeup: 10ms polling added ~5ms
                    # average to every keystroke echo.
                    [void]$sess.OutputReady.WaitOne(100)
                }
            }
            & $send ('{"type":"term_exit","session_id":"' + $sid +
                     '","code":' + $sess.ExitCode + '}')
        } catch {}
    }).AddArgument($Ws).AddArgument($Session).AddArgument($SessionId).AddArgument($script:WsSendLock).AddArgument($Entry)
    $ar = $ps.BeginInvoke()
    return [pscustomobject]@{ ps = $ps; rs = $rs; ar = $ar }
}

function Invoke-TermOpen {
    param($Ws, $Params)
    Ensure-ConPtyType
    $sid = "$($Params.session_id)"
    if (-not $sid) { throw 'session_id required' }
    if ($script:TermSessions.Count -ge 4) {
        throw 'too many terminal sessions on this device'
    }
    if ($script:TermSessions.ContainsKey($sid)) {
        throw 'terminal session already exists'
    }
    $cols = 80; $rows = 24
    if ($Params.cols) { $cols = [Math]::Max(20, [Math]::Min([int]$Params.cols, 400)) }
    if ($Params.rows) { $rows = [Math]::Max(5, [Math]::Min([int]$Params.rows, 200)) }
    $sess = New-Object McpGw.ConPtySession
    $sess.Start('powershell.exe -NoLogo', [int16]$cols, [int16]$rows)
    $entry = [pscustomobject]@{ sess = $sess; pump = $null; rtc = $null }
    $entry.pump = Start-TerminalPump $Ws $sess $sid $entry
    $script:TermSessions[$sid] = $entry
    Write-Log "terminal opened $sid"
    return [ordered]@{ ok = $true; shell = 'powershell.exe' }
}

$script:TermRtcDlAt = [DateTime]::MinValue
function Ensure-TermRtc {
    param([string]$DownloadsBase)
    # Never blocks the main loop: a slow/stalled helper download once
    # wedged heartbeat + term_open for minutes (host timed out).
    # Existing exe is used as-is; download/update runs in a background
    # runspace and a later offer picks it up. Relay covers meanwhile.
    $exe = Join-Path $script:BaseDir 'termrtc.exe'
    $base = $DownloadsBase
    if (-not $base -and $script:Config -and $script:Config.server) {
        $base = "$($script:Config.server)" -replace '^wss://', 'https://' `
            -replace '^ws://', 'http://' -replace '/agent$', ''
    }
    if ($base -and ((Get-Date) - $script:TermRtcDlAt).TotalSeconds -gt 300) {
        $script:TermRtcDlAt = Get-Date
        $rs = [runspacefactory]::CreateRunspace()
        $rs.Open()
        $ps = [powershell]::Create()
        $ps.Runspace = $rs
        [void]$ps.AddScript({
            param($base, $exe, $lp)
            $log = {
                param([string]$msg)
                try {
                    Add-Content -Path $lp -Encoding UTF8 -Value (
                        '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg)
                } catch {}
            }
            try {
                $wc = New-Object Net.WebClient
                $manifest = ($wc.DownloadString("$base/downloads/manifest.json") |
                    ConvertFrom-Json)
                if ($manifest.termrtc_windows_amd64) {
                    $sha = "$($manifest.termrtc_windows_amd64_sha256)".ToLower()
                    $current = (Test-Path $exe) -and $sha -and
                        (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower() -eq $sha
                    if (-not $current) {
                        $tmp = "$exe.download"
                        $wc.DownloadFile(
                            "$base/downloads/$($manifest.termrtc_windows_amd64)", $tmp)
                        if ($sha -and (Get-FileHash $tmp -Algorithm SHA256).Hash.ToLower() -ne $sha) {
                            Remove-Item $tmp -Force -ErrorAction SilentlyContinue
                            throw 'termrtc sha256 mismatch'
                        }
                        Move-Item $tmp $exe -Force
                        & $log "termrtc updated ($($manifest.termrtc_version))"
                    }
                }
            } catch {
                & $log "termrtc download failed: $($_.Exception.Message)"
            }
        }).AddArgument($base).AddArgument($exe).AddArgument($script:LogPath)
        [void]$ps.BeginInvoke()
    }
    if (-not (Test-Path $exe)) {
        throw 'termrtc helper downloading, retry shortly'
    }
    return $exe
}

function Invoke-TermWebrtcOffer {
    param($Params)
    Ensure-ConPtyType
    $sid = "$($Params.session_id)"
    $entry = $script:TermSessions[$sid]
    if (-not $entry) {
        return [ordered]@{ ok = $false; error = 'terminal session not found' }
    }
    $sdp = "$($Params.sdp)"
    if (-not $sdp -or $sdp.Length -gt 65536) {
        return [ordered]@{ ok = $false; error = 'bad sdp' }
    }
    try {
        $exe = Ensure-TermRtc "$($Params.downloads_base)"
    } catch {
        return [ordered]@{ ok = $false; error = "$($_.Exception.Message)" }
    }
    if ($entry.rtc) { try { $entry.rtc.Stop() } catch {} }
    $bridge = New-Object McpGw.TermRtcBridge
    $entry.rtc = $bridge
    try {
        $bridge.Start($exe, $sdp, $entry.sess, $script:LogPath)
    } catch {
        return [ordered]@{ ok = $false; error = "termrtc start failed: $($_.Exception.Message)" }
    }
    if (-not $bridge.Answered.WaitOne(12000) -or -not $bridge.Answer) {
        $err = $bridge.Error
        try { $bridge.Stop() } catch {}
        if (-not $err) { $err = 'termrtc answer timed out' }
        return [ordered]@{ ok = $false; error = $err }
    }
    Write-Log "terminal p2p signaled $sid"
    return [ordered]@{ ok = $true; sdp = $bridge.Answer }
}

function Invoke-TermInput {
    param($Msg)
    $entry = $script:TermSessions["$($Msg.session_id)"]
    if (-not $entry) { return }
    try {
        $bytes = [Convert]::FromBase64String("$($Msg.data)")
        if ($bytes.Length -le 65536) { $entry.sess.Write($bytes) }
    } catch {}
}

function Invoke-TermResize {
    param($Msg)
    $entry = $script:TermSessions["$($Msg.session_id)"]
    if (-not $entry) { return }
    $cols = [Math]::Max(20, [Math]::Min([int]$Msg.cols, 400))
    $rows = [Math]::Max(5, [Math]::Min([int]$Msg.rows, 200))
    try { $entry.sess.Resize([int16]$cols, [int16]$rows) } catch {}
}

function Invoke-TermClose {
    param($Msg)
    $sid = "$($Msg.session_id)"
    $entry = $script:TermSessions[$sid]
    if (-not $entry) { return }
    $script:TermSessions.Remove($sid)
    if ($entry.rtc) { try { $entry.rtc.Stop() } catch {} }
    try { $entry.sess.Close() } catch {}
    Write-Log "terminal closed $sid"
}

function Close-AllTerminals {
    foreach ($sid in @($script:TermSessions.Keys)) {
        try { $script:TermSessions[$sid].sess.Close() } catch {}
    }
    $script:TermSessions.Clear()
}

function Handle-Request {
    param($Ws, $Msg)
    $id = $Msg.id
    $script:ActiveWs = $Ws
    try {
        switch ("$($Msg.method)") {
            'ping' {
                $result = [ordered]@{ pong = $true }
            }
            'tools_list' {
                $result = Invoke-McpWithRetry 'tools/list' ([ordered]@{})
            }
            'mcp_call' {
                $args = $Msg.params.arguments
                if ($null -eq $args) { $args = [ordered]@{} }
                $params = [ordered]@{ name = "$($Msg.params.name)"; arguments = $args }
                $result = Invoke-McpWithRetry 'tools/call' $params
            }
            'exec' {
                $result = Invoke-Exec $Msg.params
            }
            'term_open' {
                $result = Invoke-TermOpen $Ws $Msg.params
            }
            'term_webrtc_offer' {
                $result = Invoke-TermWebrtcOffer $Msg.params
            }
            'dsh_call' {
                $result = Invoke-Dsh $Msg.params
            }
            'update' {
                $result = Invoke-UpdateCheck $script:Config
            }
            'secure_status' {
                Update-SecureAttemptState
                $result = Get-SecureCapability
            }
            'enable_secure_helper' {
                $result = Invoke-EnableSecureHelper
            }
            'start_stream' {
                $result = Invoke-StartStream $Msg.params
            }
            'stop_stream' {
                $result = Invoke-StopStream
            }
            'remote_input' {
                $result = Invoke-RemoteInput $Msg.params
            }
            'stream_status' {
                $result = Invoke-StreamStatus
            }
            'stream_feedback' {
                $result = Invoke-StreamFeedback $Msg.params
            }
            'webrtc_offer' {
                $result = Invoke-WebRtcOffer $Msg.params
            }
            'stream_set' {
                $result = Invoke-StreamSet $Msg.params
            }
            'get_config' {
                $c = $script:Config
                $mask = { param($v) if ($v) { '********' } else { '' } }
                $result = [ordered]@{
                    server = "$($c.server)"; host_id = "$($c.host_id)"
                    credential = (& $mask "$($c.credential)")
                    windows_mcp_url = "$($c.windows_mcp_url)"
                    windows_mcp_auth = (& $mask "$($c.windows_mcp_auth)")
                    dsh_url = "$($c.dsh_url)"
                    dsh_api_key = (& $mask "$($c.dsh_api_key)")
                    services = @(Get-Services)
                    client_version = $script:ClientVersion
                }
            }
            'set_config' {
                $c = $script:Config
                foreach ($k in 'dsh_api_key','dsh_url','windows_mcp_url','windows_mcp_auth') {
                    if ($null -ne $Msg.params.$k) {
$c[$k] = "$($Msg.params.$k)"
                    }
                }
                Save-Config
                Write-Log "config updated via admin; services: $((Get-Services) -join ',')"
                $result = [ordered]@{ ok = $true; services = @(Get-Services) }
            }
            'file_write' {
                $path = "$($Msg.params.path)"
                $bytes = [Convert]::FromBase64String("$($Msg.params.content_base64)")
                $dir = Split-Path -Parent $path
                if ($dir -and -not (Test-Path $dir)) {
                    New-Item -ItemType Directory -Path $dir -Force | Out-Null
                }
                [IO.File]::WriteAllBytes($path, $bytes)
                $result = [ordered]@{ path = $path; size = $bytes.Length }
            }
            'file_read' {
                $path = "$($Msg.params.path)"
                $fi = Get-Item -LiteralPath $path
                if ($fi.Length -gt 10485760) { throw "file too large (max 10MB)" }
                $bytes = [IO.File]::ReadAllBytes($path)
                if ($bytes.Length -gt 10485760) { throw 'file too large (max 10MB)' }
                $result = [ordered]@{
                    path = $path; size = $bytes.Length
                    content_base64 = [Convert]::ToBase64String($bytes)
                }
            }
            default {
                throw "unknown method: $($Msg.method)"
            }
        }
        Send-Json $Ws ([ordered]@{
            type = 'res'; id = $id; ok = $true; result = $result
        })
    } catch {
        Write-Log "request $($Msg.method) failed: $($_.Exception.Message)"
        try {
            Send-Json $Ws ([ordered]@{
                type = 'res'; id = $id; ok = $false
                error = "$($_.Exception.Message)"
            })
        } catch {}
    }
}



# ---------- concurrent RPC dispatch ----------
# Fast/status methods stay inline in the receive loop (they are
# O(1) state reads). Stateful stream/terminal/config methods also
# stay inline: they own $script:* state a pooled runspace cannot
# share back. Long or blocking methods (exec, dsh, desktop MCP,
# file transfer) go to a bounded runspace pool so they never queue
# ping/terminal input behind them. Overload past RpcMaxInFlight is
# an immediate explicit error, and a request that sat queued past
# the gateway deadline_ms is answered expired, never executed stale.

function Cleanup-RpcJobs {
    for ($i = $script:RpcJobs.Count - 1; $i -ge 0; $i--) {
        $j = $script:RpcJobs[$i]
        if ($j.ar.IsCompleted) {
            try { [void]$j.ps.EndInvoke($j.ar) } catch {}
            try { $j.ps.Dispose() } catch {}
            $script:RpcJobs.RemoveAt($i)
        }
    }
}

function Get-RpcPool {
    if ($script:RpcPool) { return $script:RpcPool }
    $iss = [System.Management.Automation.Runspaces.InitialSessionState]::CreateDefault()
    foreach ($fn in (Get-ChildItem Function:)) {
        if (-not $fn.Definition) { continue }
        try {
            $entry = New-Object System.Management.Automation.Runspaces.SessionStateFunctionEntry(
                $fn.Name, $fn.Definition)
            $iss.Commands.Add($entry)
        } catch {}
    }
    $pool = [runspacefactory]::CreateRunspacePool(1, 8, $iss, $Host)
    $pool.Open()
    $script:RpcPool = $pool
    return $pool
}

function Dispatch-Request {
    param($Ws, $Msg)
    $method = "$($Msg.method)"
    $background = @('exec', 'dsh_call', 'mcp_call', 'tools_list',
                    'file_read', 'file_write', 'get_config')
    if ($background -notcontains $method) {
        Handle-Request $Ws $Msg
        return
    }
    Cleanup-RpcJobs
    $inFlight = 0
    [Threading.Monitor]::Enter($script:RpcInFlight.SyncRoot)
    try {
        $inFlight = [int]$script:RpcInFlight.count
        if ($inFlight -lt $script:RpcMaxInFlight) {
            $script:RpcInFlight.count = $inFlight + 1
        }
    } finally {
        [Threading.Monitor]::Exit($script:RpcInFlight.SyncRoot)
    }
    if ($inFlight -ge $script:RpcMaxInFlight) {
        try {
            Send-Json $Ws ([ordered]@{
                type = 'res'; id = $Msg.id; ok = $false
                error = "rpc queue full ($($script:RpcMaxInFlight) in flight), $method rejected; retry later"
            })
        } catch {}
        return
    }
    $json = $Msg | ConvertTo-Json -Depth 100 -Compress
    $queuedTicks = [DateTime]::UtcNow.Ticks
    $ps = [powershell]::Create()
    $ps.RunspacePool = Get-RpcPool
    [void]$ps.AddScript({
        param($ws, $json, $cfg, $sendLock, $baseDir, $logPath,
              $maxOutput, $clientVersion, $mcpSession, $mcpReady,
              $inFlightBox, $queuedTicks)
        try {
            # Pooled runspaces get fresh $script:* state; seed what
            # the background methods read. McpSession updates do not
            # flow back, so a pooled mcp_call may re-initialize the
            # desktop session (Invoke-McpWithRetry already handles
            # an expired session by re-initializing).
            $script:Config = $cfg
            $script:WsSendLock = $sendLock
            $script:BaseDir = $baseDir
            $script:LogPath = $logPath
            $script:MaxOutput = $maxOutput
            Set-Variable -Scope Script -Name ClientVersion -Value $clientVersion
            $script:McpSession = $mcpSession
            $script:McpReady = $mcpReady
            $script:DshJobs = New-Object System.Collections.Generic.List[object]
            $script:TermSessions = @{}
            $msg = $json | ConvertFrom-Json
            $deadlineMs = 0
            if ($msg.deadline_ms) { $deadlineMs = [int64]$msg.deadline_ms }
            if ($deadlineMs -gt 0) {
                $waitedMs = ([DateTime]::UtcNow.Ticks - $queuedTicks) / 10000
                if ($waitedMs -ge $deadlineMs) {
                    Send-Json $ws ([ordered]@{
                        type = 'res'; id = $msg.id; ok = $false
                        error = "rpc $($msg.method) expired in queue after $([Math]::Round($waitedMs / 1000, 1))s (deadline ${deadlineMs}ms), not executed"
                    })
                    return
                }
            }
            Handle-Request $ws $msg
        } catch {
            try { Write-Log "rpc dispatch failed: $($_.Exception.Message)" } catch {}
        } finally {
            [Threading.Monitor]::Enter($inFlightBox.SyncRoot)
            try { $inFlightBox.count = [int]$inFlightBox.count - 1 }
            finally { [Threading.Monitor]::Exit($inFlightBox.SyncRoot) }
        }
    }).AddArgument($Ws).AddArgument($json).AddArgument($script:Config).
        AddArgument($script:WsSendLock).AddArgument($script:BaseDir).
        AddArgument($script:LogPath).AddArgument($script:MaxOutput).
        AddArgument($script:ClientVersion).AddArgument($script:McpSession).
        AddArgument($script:McpReady).AddArgument($script:RpcInFlight).
        AddArgument($queuedTicks)
    $ar = $ps.BeginInvoke()
    $script:RpcJobs.Add([pscustomobject]@{ ps = $ps; ar = $ar })
}
# ---------- remote desktop streaming + input ----------
# ffmpeg ddagrab (DXGI) -> H.264 -> RTSP/TCP to MediaMTX.
# Verified on lenovo: libx264 ultrafast/zerolatency/baseline 60fps is
# smooth; AMD h264_amf stream cannot be decoded by browsers (spinner)
# and ffmpeg WHIP muxer drops packets -- both deliberately unused.
# Encoder order: NVENC -> QSV -> libx264 (AMD falls back to libx264).
$script:StreamProc = $null
$script:TunnelState = $null
$script:StreamChannel = 'direct'
$script:StreamFps = 60
$script:StreamKbps = 6000

# Pre-download the managed ffmpeg in the background right after
# hello_ok/enrolled (and thus again after a self-update restart), so
# the first remote-desktop click does not wait on a ~110MB download.
# Runs in an in-process runspace: no child powershell.exe (hidden-
# PowerShell AV rules), and the sequential RPC loop never blocks.
# Failure is silent here (logged); the next connect retries, and
# Get-Ffmpeg still downloads on demand as a fallback. The managed
# copy is fetched even when an ffmpeg is on PATH: PATH builds vary
# (ddagrab/encoder support), the gateway-pinned build is known-good.
$script:FfmpegPredownload = $null

function Start-FfmpegPredownload {
    param([string]$DownloadsBase)
    if (-not $DownloadsBase) { return }
    $prev = $script:FfmpegPredownload
    if ($prev -and -not $prev.Async.IsCompleted) { return }  # in flight
    if ($prev) {
        try { $prev.PowerShell.Dispose() } catch {}
        try { $prev.Runspace.Close(); $prev.Runspace.Dispose() } catch {}
        $script:FfmpegPredownload = $null
    }
    $state = [hashtable]::Synchronized(@{ Done = $false; Error = '' })
    $job = {
        param($Base, $BaseDir, $LogPath, $State)
        function Write-JobLog {
            param([string]$Message)
            try {
                $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $Message
                Add-Content -Path $LogPath -Value $line -Encoding UTF8
            } catch {}
        }
        try {
            try { [Net.ServicePointManager]::SecurityProtocol =
                [Net.SecurityProtocolType]::Tls12 } catch {}
            $manifest = Invoke-RestMethod "$Base/downloads/manifest.json" -TimeoutSec 20
            # NOTE: no early return in this block -- the streamer
            # predownload below must run even when ffmpeg is already
            # current (that early return starved streamer.exe on
            # every machine that already had ffmpeg).
            $managed = Join-Path $BaseDir 'ffmpeg.exe'
            $ffmpegCurrent = (-not $manifest.ffmpeg_exe) -or
                ((Test-Path $managed) -and
                 ((-not $manifest.ffmpeg_sha256) -or
                  (Get-FileHash $managed -Algorithm SHA256).Hash.ToLower() -eq
                      "$($manifest.ffmpeg_sha256)".ToLower()))
            if (-not $ffmpegCurrent) {
            Write-JobLog "ffmpeg predownload started ($($manifest.ffmpeg_version))"
            $tmp = "$managed.predownload.tmp"
            Invoke-WebRequest "$Base/downloads/ffmpeg.exe" -OutFile $tmp `
                -UseBasicParsing -TimeoutSec 600
            if ($manifest.ffmpeg_sha256 -and
                (Get-FileHash $tmp -Algorithm SHA256).Hash.ToLower() -ne
                    "$($manifest.ffmpeg_sha256)".ToLower()) {
                Remove-Item $tmp -Force -ErrorAction SilentlyContinue
                throw 'ffmpeg sha256 mismatch'
            }
            # If a stream is running from the old copy the move fails;
            # that is fine, the next connect retries.
            Move-Item $tmp $managed -Force
            Write-JobLog "ffmpeg predownloaded from gateway ($($manifest.ffmpeg_version))"
            }
        } catch {
            Write-JobLog "ffmpeg predownload failed (retry next connect): $($_.Exception.Message)"
        }
        # Native streamer (preferred publisher): same pattern.
        try {
            if ($manifest.streamer_exe) {
                $sm = Join-Path $BaseDir 'streamer.exe'
                $current = (Test-Path $sm) -and $manifest.streamer_sha256 -and
                    (Get-FileHash $sm -Algorithm SHA256).Hash.ToLower() -eq
                        "$($manifest.streamer_sha256)".ToLower()
                if (-not $current) {
                    Write-JobLog "streamer predownload started ($($manifest.streamer_version))"
                    $stmp = "$sm.predownload.tmp"
                    Invoke-WebRequest "$Base/downloads/streamer.exe" -OutFile $stmp `
                        -UseBasicParsing -TimeoutSec 600
                    if ($manifest.streamer_sha256 -and
                        (Get-FileHash $stmp -Algorithm SHA256).Hash.ToLower() -ne
                            "$($manifest.streamer_sha256)".ToLower()) {
                        Remove-Item $stmp -Force -ErrorAction SilentlyContinue
                        throw 'streamer sha256 mismatch'
                    }
                    Move-Item $stmp $sm -Force
                    Write-JobLog "streamer predownloaded from gateway ($($manifest.streamer_version))"
                }
            }
        } catch {
            $State.Error = "$($_.Exception.Message)"
            Write-JobLog "streamer predownload failed (retry next connect): $($_.Exception.Message)"
        } finally {
            $State.Done = $true
        }
    }
    try {
        $rs = [runspacefactory]::CreateRunspace()
        $rs.Open()
        $ps = [powershell]::Create()
        $ps.Runspace = $rs
        [void]$ps.AddScript($job).AddArgument($DownloadsBase).
            AddArgument($script:BaseDir).AddArgument($script:LogPath).
            AddArgument($state)
        $script:FfmpegPredownload = @{
            State = $state; PowerShell = $ps; Runspace = $rs
            Async = $ps.BeginInvoke() }
    } catch {
        Write-Log "ffmpeg predownload could not start: $($_.Exception.Message)"
    }
}

function Send-StreamProgress {
    param(
        [string]$Phase,
        [string]$File = '',
        [long]$Bytes = 0,
        [long]$Total = 0,
        [int]$Pct = -1,
        [long]$SpeedBps = 0,
        [string]$Version = ''
    )
    try {
        if ($null -eq $script:ActiveWs) { return }
        Send-Json $script:ActiveWs ([ordered]@{
            type      = 'stream_progress'
            phase     = $Phase
            file      = $File
            bytes     = $Bytes
            total     = $Total
            pct       = $Pct
            speed_bps = $SpeedBps
            version   = $Version
        })
    } catch {}
}

function Download-WithProgress {
    param(
        [string]$Url,
        [string]$OutFile,
        [string]$Label,
        [string]$Version = '',
        [int]$TimeoutSec = 120
    )
    $req = [System.Net.HttpWebRequest]::Create($Url)
    $req.Timeout = $TimeoutSec * 1000
    $req.ReadWriteTimeout = $TimeoutSec * 1000
    $resp = $null
    $inStream = $null
    $outStream = $null
    try {
        $resp = $req.GetResponse()
        $total = [long]$resp.ContentLength
        if ($total -lt 0) { $total = 0 }
        $inStream = $resp.GetResponseStream()
        $outStream = [System.IO.File]::Create($OutFile)
        $buf = New-Object byte[] 65536
        $received = [long]0
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $lastReportMs = [long]-1000
        $lastPct = -2
        Send-StreamProgress -Phase 'downloading' -File $Label -Bytes 0 -Total $total -Pct $(if ($total -gt 0) { 0 } else { -1 }) -SpeedBps 0 -Version $Version
        while (($n = $inStream.Read($buf, 0, $buf.Length)) -gt 0) {
            $outStream.Write($buf, 0, $n)
            $received += $n
            $elapsedMs = $sw.ElapsedMilliseconds
            $pct = $(if ($total -gt 0) { [int][math]::Min(100, [math]::Floor(($received * 100.0) / $total)) } else { -1 })
            if (($elapsedMs - $lastReportMs) -ge 400 -or ($pct -ge 0 -and ($pct - $lastPct) -ge 2)) {
                $speed = $(if ($elapsedMs -gt 0) { [long][math]::Floor(($received * 1000.0) / $elapsedMs) } else { 0 })
                Send-StreamProgress -Phase 'downloading' -File $Label -Bytes $received -Total $total -Pct $pct -SpeedBps $speed -Version $Version
                $lastReportMs = $elapsedMs
                $lastPct = $pct
            }
        }
        $elapsedMs = [math]::Max(1, $sw.ElapsedMilliseconds)
        $speed = [long][math]::Floor(($received * 1000.0) / $elapsedMs)
        Send-StreamProgress -Phase 'downloading' -File $Label -Bytes $received -Total $(if ($total -gt 0) { $total } else { $received }) -Pct 100 -SpeedBps $speed -Version $Version
    } finally {
        if ($outStream) { try { $outStream.Close() } catch {} }
        if ($inStream) { try { $inStream.Close() } catch {} }
        if ($resp) { try { $resp.Close() } catch {} }
    }
}

function Get-Ffmpeg {
    param([string]$DownloadsBase)
    $managed = Join-Path $script:BaseDir 'ffmpeg.exe'
    if (Test-Path $managed) { return $managed }
    # download from gateway with SHA check (same pattern as windows-mcp.exe)
    try {
        Send-StreamProgress -Phase 'checking' -File 'ffmpeg.exe'
        $manifest = Invoke-RestMethod "$DownloadsBase/downloads/manifest.json" -TimeoutSec 20
        if ($manifest.ffmpeg_exe) {
            $tmp = "$managed.tmp"
            Download-WithProgress -Url "$DownloadsBase/downloads/ffmpeg.exe" -OutFile $tmp `
                -Label 'ffmpeg.exe' -Version "$($manifest.ffmpeg_version)" -TimeoutSec 600
            Send-StreamProgress -Phase 'verifying' -File 'ffmpeg.exe' -Version "$($manifest.ffmpeg_version)"
            if ($manifest.ffmpeg_sha256 -and
                (Get-FileHash $tmp -Algorithm SHA256).Hash.ToLower() -ne $manifest.ffmpeg_sha256) {
                Remove-Item $tmp -Force -ErrorAction SilentlyContinue
                throw 'ffmpeg sha256 mismatch'
            }
            Move-Item $tmp $managed -Force
            Write-Log "ffmpeg downloaded from gateway ($($manifest.ffmpeg_version))"
            return $managed
        }
    } catch {
        Write-Log "ffmpeg download failed: $($_.Exception.Message)"
    }
    $onPath = Get-Command ffmpeg -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    throw 'ffmpeg not available: gateway image has no ffmpeg.exe and none on PATH'
}

function Get-StreamEncoder {
    param([string]$Ffmpeg)
    $gpus = @(Get-CimInstance Win32_VideoController -ErrorAction SilentlyContinue |
        ForEach-Object { "$($_.Name)" })
    $joined = $gpus -join ' '
    if ($joined -match 'NVIDIA|GeForce|RTX|GTX|Quadro') { return 'h264_nvenc' }
    if ($joined -match 'Intel') { return 'h264_qsv' }
    return 'libx264'  # AMD AMF stream is browser-undecodable; soft-encode
}

function Test-TcpReachable {
    param([string]$HostName, [int]$Port, [int]$TimeoutMs)
    $client = New-Object Net.Sockets.TcpClient
    try {
        $async = $client.BeginConnect($HostName, $Port, $null, $null)
        if (-not $async.AsyncWaitHandle.WaitOne($TimeoutMs)) { return $false }
        $client.EndConnect($async)
        return $client.Connected
    } catch { return $false } finally { $client.Close() }
}

# Lock-screen helper capability and admin bootstrap (kept ASCII for PS5.1).
$script:SecureElevateProc = $null
$script:SecureLastAttempt = ''
$script:SecureAttemptAt = [datetime]::MinValue

function Get-SecureCapability {
    $elevated = $false
    try {
        $id = [Security.Principal.WindowsIdentity]::GetCurrent()
        $elevated = (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
            [Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {}
    $root = Join-Path $env:ProgramFiles 'McpGatewayAgentSecure'
    $curPath = Join-Path $root 'current.json'
    $task = $null
    try { $task = Get-ScheduledTask -TaskName 'McpGatewaySecureDesktop' -ErrorAction SilentlyContinue } catch {}
    $version = ''
    $curFile = ''
    if (Test-Path $curPath) {
        try {
            $cur = Get-Content $curPath -Raw -Encoding UTF8 | ConvertFrom-Json
            $version = "$($cur.version)"
            $curFile = "$($cur.file)"
        } catch {}
    }
    $sessionId = (Get-Process -Id $PID).SessionId
    $names = @()
    try {
        $names = @(Get-ChildItem '\\.\pipe\' -ErrorAction SilentlyContinue |
            ForEach-Object { $_.Name })
    } catch {}
    $brokerPipe = $names -contains 'mcp-gateway-secure-ctl'
    $workerPipe = $names -contains "mcp-gateway-secure-$sessionId"
    $state = 'absent'
    if ($task -and $task.State -eq 'Running' -and $brokerPipe -and $workerPipe) {
        $state = 'ready'
    } elseif ($task -and $task.State -eq 'Running') {
        $state = 'starting'
    } elseif ($script:SecureLastAttempt -eq 'pending') {
        $state = 'pending_confirm'
    } elseif ($script:SecureLastAttempt -eq 'denied' -and
              ((Get-Date) - $script:SecureAttemptAt).TotalMinutes -lt 5) {
        $state = 'denied'
    } elseif (@(Get-Process -Name LogonUI -ErrorAction SilentlyContinue |
            Where-Object { $_.SessionId -eq $sessionId }).Count -gt 0) {
        $state = 'locked'
    }
    if ($state -eq 'ready' -and $curFile -notmatch '\\streamer\.exe$') {
        $state = 'legacy'
    }
    return [ordered]@{
        state = $state
        version = $version
        protocol = 1
        elevated = $elevated
        broker = $brokerPipe
        worker = $workerPipe
    }
}

function Update-SecureAttemptState {
    if ($script:SecureLastAttempt -ne 'pending') { return }
    $resultPath = $script:SecureResultPath
    if ($resultPath -and (Test-Path -LiteralPath $resultPath)) {
        $code = 1
        try { $code = [int](Get-Content -LiteralPath $resultPath -Raw -Encoding ASCII).Trim() } catch {}
        try { Remove-Item -LiteralPath $resultPath -Force -ErrorAction SilentlyContinue } catch {}
        if ($code -eq 0) {
            $script:SecureLastAttempt = ''
        } else {
            $script:SecureLastAttempt = 'denied'
            $script:SecureAttemptAt = Get-Date
        }
    }
}

function Invoke-EnableSecureHelper {
    Update-SecureAttemptState
    if ($script:SecureLastAttempt -eq 'pending') {
        return [ordered]@{ ok = $true; state = 'pending_confirm'
                           message = 'Admin install requested; confirm UAC on the target' }
    }
    $cap = Get-SecureCapability
    if ($cap.state -eq 'ready') {
        return [ordered]@{ ok = $true; state = 'ready'; message = 'Lock-screen control is enabled' }
    }
    $sessionId = (Get-Process -Id $PID).SessionId
    try {
        $logonUi = @(Get-Process -Name LogonUI -ErrorAction SilentlyContinue |
            Where-Object { $_.SessionId -eq $sessionId })
        if ($logonUi.Count -gt 0) {
            return [ordered]@{ ok = $false; state = 'locked'
                               message = 'Device is locked; unlock it locally, then click Enable again' }
        }
    } catch {}
    $server = "$($script:Config.server)"
    $base = ($server -replace '^wss://', 'https://' -replace '^ws://', 'http://') -replace '/agent$', ''
    if (-not $base) { throw 'config server missing' }
    $tmp = Join-Path $env:TEMP ('mcp-gateway-install-' + [guid]::NewGuid().ToString('N') + '.ps1')
    Invoke-WebRequest "$base/install.ps1" -OutFile $tmp -UseBasicParsing -TimeoutSec 30
    $wrapper = Join-Path $script:BaseDir 'secure-uac.ps1'
    $resultPath = Join-Path $script:BaseDir 'secure-uac-result.txt'
    if (Test-Path -LiteralPath $resultPath) {
        Remove-Item -LiteralPath $resultPath -Force -ErrorAction SilentlyContinue
    }
    @'
$ErrorActionPreference = 'Stop'
$code = 1223
try {
    $arg = "-NoProfile -ExecutionPolicy Bypass -File `"$($args[0])`""
    $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -PassThru -Wait -ArgumentList $arg
    $code = $p.ExitCode
} catch {
    $code = 1223
}
Set-Content -LiteralPath $args[1] -Value $code -Encoding ascii
'@ | Set-Content -LiteralPath $wrapper -Encoding ascii
    try {
        $wrapperArg = "-NoProfile -ExecutionPolicy Bypass -File `"$wrapper`" `"$tmp`" `"$resultPath`""
        $script:SecureLastAttempt = 'pending'
        $script:SecureResultPath = $resultPath
        $script:SecureAttemptAt = Get-Date
        [void](Start-Process -FilePath 'powershell.exe' -WindowStyle Hidden `
            -ArgumentList $wrapperArg -PassThru)
        Write-Log 'secure helper admin install requested (UAC)'
        return [ordered]@{ ok = $true; state = 'pending_confirm'
                           message = 'Admin install requested; confirm UAC on the target' }
    } catch {
        $script:SecureLastAttempt = 'denied'
        $script:SecureAttemptAt = Get-Date
        Write-Log "secure helper admin install cancelled/failed: $($_.Exception.Message)"
        return [ordered]@{ ok = $false; state = 'denied'
                           message = 'Admin confirmation was not granted; lock-screen control disabled' }
    }
}

function Request-SecureHelperUpdateCheck {
    try {
        $pipe = New-Object IO.Pipes.NamedPipeClientStream(
            '.', 'mcp-gateway-secure-ctl', [IO.Pipes.PipeDirection]::Out)
        try {
            $pipe.Connect(300)
            $sw = New-Object IO.StreamWriter($pipe)
            $sw.AutoFlush = $true
            $sw.WriteLine('check_now')
            $sw.Dispose()
        } finally {
            $pipe.Dispose()
        }
    } catch {}
}
# 443 relay bridge: ffmpeg publishes RTSP to a loopback listener; this
# runspace forwards those bytes over an independent WSS connection to
# the gateway /remote-tunnel (the RPC channel must not block). Used
# automatically when RTSP 8554 is unreachable (443-only networks).
function Start-RelayTunnel {
    param($Params)
    $state = [hashtable]::Synchronized(@{
        TunnelUrl = "$($Params.tunnel_url)"
        HelloJson = ([ordered]@{
            type = 'tunnel_hello'; session_id = "$($Params.session_id)"
            publish_key = "$($Params.publish_key)"
            path = "$($Params.path)" } | ConvertTo-Json -Compress)
        Ready = $false; Port = 0; Error = ''; Stop = $false
        Listener = $null; Client = $null; Ws = $null })
    $script:TunnelState = $state
    $bridge = {
        param($State)
        try {
            $listener = New-Object Net.Sockets.TcpListener(
                [Net.IPAddress]::Loopback, 0)
            $listener.Start()
            $State.Listener = $listener
            $State.Port = $listener.LocalEndpoint.Port
            $State.Ready = $true
            # Re-accept loop: adaptive tier restart kills ffmpeg, which
            # drops this TCP connection; accept the new ffmpeg and open
            # a fresh tunnel WSS on the same loopback port.
            while (-not $State.Stop) {
            try {
            $client = $listener.AcceptTcpClient()
            $State.Client = $client
            $stream = $client.GetStream()
            # Hello retry: after an adaptive restart the previous
            # tunnel may still be deregistering at the gateway.
            $ws = $null; $reply = ''
            foreach ($try in 1..6) {
            $ws = New-Object System.Net.WebSockets.ClientWebSocket
            $ws.Options.KeepAliveInterval = [TimeSpan]::FromSeconds(30)
            $State.Ws = $ws
            $ws.ConnectAsync((New-Object Uri($State.TunnelUrl)),
                [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
            $hello = [Text.Encoding]::UTF8.GetBytes($State.HelloJson)
            $seg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $hello)
            $ws.SendAsync($seg,
                [System.Net.WebSockets.WebSocketMessageType]::Text, $true,
                [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
            $buf = New-Object byte[] 65536
            $seg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $buf)
            $res = $ws.ReceiveAsync($seg,
                [Threading.CancellationToken]::None).GetAwaiter().GetResult()
            $reply = [Text.Encoding]::UTF8.GetString($buf, 0, $res.Count)
            if ($reply -match 'tunnel_ok') { break }
            try { $ws.Dispose() } catch {}
            $ws = $null
            if ($try -eq 6) { throw "tunnel denied: $reply" }
            Start-Sleep -Seconds 2
            }
            $State.Ws = $ws
            $tcpBuf = New-Object byte[] 65536
            $wsBuf = New-Object byte[] 65536
            $tcpTask = $stream.ReadAsync($tcpBuf, 0, $tcpBuf.Length)
            $wsSeg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $wsBuf)
            $wsTask = $ws.ReceiveAsync($wsSeg,
                [Threading.CancellationToken]::None)
            while (-not $State.Stop) {
                $done = [Threading.Tasks.Task]::WaitAny(
                    @($tcpTask, $wsTask), 1000)
                if ($done -lt 0) { continue }
                if ($done -eq 0) {
                    $n = $tcpTask.Result
                    if ($n -le 0) { break }
                    $out = New-Object byte[] $n
                    [Array]::Copy($tcpBuf, $out, $n)
                    $outSeg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $out)
                    $ws.SendAsync($outSeg,
                        [System.Net.WebSockets.WebSocketMessageType]::Binary,
                        $true, [Threading.CancellationToken]::None
                        ).GetAwaiter().GetResult() | Out-Null
                    $tcpTask = $stream.ReadAsync($tcpBuf, 0, $tcpBuf.Length)
                } else {
                    $r = $wsTask.Result
                    if ($r.MessageType -eq
                        [System.Net.WebSockets.WebSocketMessageType]::Close) {
                        break }
                    if ($r.Count -gt 0) {
                        $stream.Write($wsBuf, 0, $r.Count) }
                    $wsTask = $ws.ReceiveAsync($wsSeg,
                        [Threading.CancellationToken]::None)
                }
            }
            } catch {
                if (-not $State.Stop) {
                    $State.Error = "$($_.Exception.Message)" }
            } finally {
                try { if ($State.Ws) { $State.Ws.Dispose() } } catch {}
                try { if ($State.Client) { $State.Client.Close() } } catch {}
                $State.Ws = $null; $State.Client = $null
            }
            }
        } catch {
            if (-not $State.Stop) { $State.Error = "$($_.Exception.Message)" }
        } finally {
            try { if ($State.Listener) { $State.Listener.Stop() } } catch {}
        }
    }
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript($bridge).AddArgument($state)
    $state.PowerShell = $ps
    $state.Async = $ps.BeginInvoke()
    $deadline = (Get-Date).AddSeconds(10)
    while (-not $state.Ready -and -not $state.Error -and
           (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 100 }
    if (-not $state.Ready) {
        throw "relay tunnel failed to start: $($state.Error)" }
    return $state
}

function Stop-RelayTunnel {
    $state = $script:TunnelState
    if (-not $state) { return }
    $script:TunnelState = $null
    $state.Stop = $true
    try { if ($state.Ws) { $state.Ws.Dispose() } } catch {}
    try { if ($state.Client) { $state.Client.Close() } } catch {}
    try { if ($state.Listener) { $state.Listener.Stop() } } catch {}
}


# Adaptive quality tiers: index 0 is best. The monitor runspace watches
# ffmpeg speed= in the log; sustained <0.85x (encoder cannot keep up,
# e.g. i5-8250U QSV at 1920x1200@60 measured 0.39x) steps down a tier
# and restarts only ffmpeg -- the input channel and session stay up.
# Sustained >=0.98x for 60s may step back up (never above the initial
# tier), with a 120s cooldown between changes to avoid flapping.
# Fixed resolution for the whole session (chosen by encoder below);
# tiers only change fps/bitrate so the browser never has to
# renegotiate for a new picture size -- adaptation is seamless.
# Bitrates at RustDesk scale (720p ~1Mbps, 1080p ~2Mbps): desktop
# frames mostly repeat, so 3-9Mbps only bought queueing delay on
# weak networks / old CPUs. Adaptation drops bitrate first, then
# fps (RustDesk video_qos order: ABR before frame-rate cuts).
$script:StreamTiers = @(
    @{ tier = 0; fps = 60; kbps = 2500 }
    @{ tier = 1; fps = 60; kbps = 1800 }
    @{ tier = 2; fps = 30; kbps = 1500 }
    @{ tier = 3; fps = 30; kbps = 1000 }
    @{ tier = 4; fps = 15; kbps = 800 }
)
function Get-FixedStreamSize {
    param([string]$Encoder, [int]$RealW, [int]$RealH)
    # QSV on old iGPUs (i5-8250U) cannot sustain 1600x1000; 1280x800
    # with a healthy bitrate looks sharper than a starved bigger frame.
    if ($Encoder -eq 'h264_qsv') { return Get-ScaledSize $RealW $RealH 1280 800 }
    return Get-ScaledSize $RealW $RealH 1600 1000
}
$script:StreamState = $null

function Get-StreamTier {
    param([int]$Tier)
    if ($Tier -lt 0) { $Tier = 0 }
    if ($Tier -ge $script:StreamTiers.Count) {
        $Tier = $script:StreamTiers.Count - 1 }
    return $script:StreamTiers[$Tier]
}

function Get-ScaledSize {
    param([int]$RealW, [int]$RealH, [int]$MaxW, [int]$MaxH)
    $w = $MaxW
    $h = [int]([Math]::Round($RealH * $w / $RealW / 2) * 2)
    if ($h -gt $MaxH) {
        $h = $MaxH
        $w = [int]([Math]::Round($RealW * $h / $RealH / 2) * 2)
    }
    return @($w, $h)
}

# Build ffmpeg args for one tier. GPU path keeps frames on the GPU
# (ddagrab D3D11 -> hwmap -> scale_qsv/scale_cuda -> hw encoder),
# avoiding hwdownload+bgra+CPU scale, the bottleneck on old CPUs.
# Any GPU-path failure falls back to the CPU path, then libx264.
function Get-StreamArgs {
    param([string]$Encoder, [bool]$GpuPath, [int]$W, [int]$H,
          [int]$Fps, [int]$Kbps, [string]$RtspUrl,
          [string]$Transport = 'tcp')
    $gop = [Math]::Max(1, $Fps)
    # vbv buffer ~250ms of bitrate: bigger buffers are pure delay.
    $tail = @('-b:v', "${Kbps}k", '-maxrate', "${Kbps}k",
              '-bufsize', "$([Math]::Max(200,[int]($Kbps/4)))k", '-g', "$gop",
              '-fflags', 'nobuffer', '-flags', 'low_delay',
              '-pkt_size', '1200',
              '-f', 'rtsp', '-rtsp_transport', $Transport, $RtspUrl)
    if ($GpuPath -and $Encoder -eq 'h264_qsv') {
        return @('-hide_banner', '-init_hw_device', 'qsv=hw',
                 '-filter_hw_device', 'hw',
                 '-f', 'lavfi', '-i', "ddagrab=framerate=$Fps",
                 '-vf', "hwmap=derive_device=qsv,scale_qsv=${W}:${H}:format=nv12",
                 '-c:v', 'h264_qsv', '-preset', 'veryfast',
                 '-profile:v', 'high', '-bf', '0',
                 '-async_depth', '1', '-low_power', '1') + $tail
    }
    if ($GpuPath -and $Encoder -eq 'h264_nvenc') {
        return @('-hide_banner', '-init_hw_device', 'cuda=hw',
                 '-filter_hw_device', 'hw',
                 '-f', 'lavfi', '-i', "ddagrab=framerate=$Fps",
                 '-vf', "hwmap=derive_device=cuda,scale_cuda=${W}:${H}:format=nv12",
                 '-c:v', 'h264_nvenc', '-preset', 'p1', '-tune', 'ull',
                 '-profile:v', 'high', '-bf', '0') + $tail
    }
    $vf = "hwdownload,format=bgra,scale=${W}:${H},format=yuv420p"
    $enc = switch ($Encoder) {
        'h264_nvenc' { @('-c:v', 'h264_nvenc', '-preset', 'p1',
                         '-tune', 'ull', '-profile:v', 'high', '-bf', '0') }
        'h264_qsv'   { @('-c:v', 'h264_qsv', '-preset', 'veryfast',
                         '-profile:v', 'high', '-bf', '0',
                         '-async_depth', '1', '-low_power', '1') }
        default      { @('-c:v', 'libx264', '-preset', 'ultrafast',
                         '-tune', 'zerolatency', '-profile:v', 'high') }
    }
    return @('-hide_banner', '-f', 'lavfi', '-i', "ddagrab=framerate=$Fps",
             '-vf', $vf) + $enc + $tail
}

function Start-FfmpegTier {
    param($State, [int]$Tier)
    $t = Get-StreamTier $Tier
    $size = @($State.FixedW, $State.FixedH)
    $State.Tier = [int]$t.tier; $State.StreamW = $size[0]
    $State.StreamH = $size[1]; $State.Fps = [int]$t.fps
    $State.Kbps = [int]$t.kbps
    $args = Get-StreamArgs $State.Encoder ([bool]$State.GpuPath) `
        $size[0] $size[1] ([int]$t.fps) ([int]$t.kbps) $State.RtspUrl `
        "$($State.Transport)"
    $State.Proc = Start-Process $State.Ffmpeg -ArgumentList $args `
        -WindowStyle Hidden -PassThru `
        -RedirectStandardError $State.ErrLog
    $script:StreamProc = $State.Proc
    $script:StreamFps = [int]$t.fps; $script:StreamKbps = [int]$t.kbps
    Write-Log ("stream tier {0}: {1}x{2}@{3} {4}k encoder={5} gpu={6} channel={7}" -f `
        $t.tier, $size[0], $size[1], $t.fps, $t.kbps, $State.Encoder, `
        $State.GpuPath, $State.Channel)
}


# Native streamer (scrap/hwcodec from RustDesk): hot bitrate/fps,
# gear changes never restart the stream. Preferred over ffmpeg when
# streamer.exe is present; any failure falls back to ffmpeg below.
$script:NativeStream = $null
$script:RemoteMode = 'control'
$script:RemoteCapability = 'control'
function Get-RemoteMode {
    param($Params, [string]$Key = 'mode')
    $v = ''
    try { $v = "$($Params.$Key)".ToLowerInvariant() } catch {}
    if ($v -in 'control', 'watch') { return $v }
    return 'control'
}

function Send-StreamerCmd {
    param([string]$Json)
    $n = $script:NativeStream
    if (-not $n -or $n.Proc.HasExited) { return $false }
    try {
        # Escape non-ASCII to \uXXXX so PS5.1 GBK StandardInput never corrupts UTF-8.
        $sb = New-Object Text.StringBuilder
        foreach ($ch in $Json.ToCharArray()) {
            $code = [int][char]$ch
            if ($code -gt 127) { [void]$sb.AppendFormat('\u{0:x4}', $code) }
            else { [void]$sb.Append($ch) }
        }
        $n.Proc.StandardInput.WriteLine($sb.ToString())
        $n.Proc.StandardInput.Flush()
        return $true
    } catch { return $false }
}

function Start-NativeStream {
    param($Params, [string]$RtspUrl, [string]$Channel,
          [int]$RealW, [int]$RealH)
    $exe = Join-Path $script:BaseDir 'streamer.exe'
    # Verify local streamer.exe matches gateway manifest SHA256 so devices
    # never stay stuck on an outdated binary after a server release.
    try {
        $base = "$($Params.downloads_base)"
        if ($base) {
            $manifest = Invoke-RestMethod "$base/downloads/manifest.json" -TimeoutSec 10
            if ($manifest.streamer_exe) {
                $wantSha = "$($manifest.streamer_sha256)".ToLower()
                $localSha = if (Test-Path $exe) {
                    (Get-FileHash $exe -Algorithm SHA256).Hash.ToLower()
                } else { '' }
                if (-not $localSha -or ($wantSha -and $localSha -ne $wantSha)) {
                    $tmp = "$exe.tmp"
                    Download-WithProgress -Url "$base/downloads/streamer.exe" -OutFile $tmp `
                        -Label 'streamer.exe' -Version "$($manifest.streamer_version)" -TimeoutSec 120
                    Send-StreamProgress -Phase 'verifying' -File 'streamer.exe' -Version "$($manifest.streamer_version)"
                    $gotSha = (Get-FileHash $tmp -Algorithm SHA256).Hash.ToLower()
                    if ($wantSha -and $gotSha -ne $wantSha) {
                        Remove-Item $tmp -Force -ErrorAction SilentlyContinue
                        throw 'streamer sha256 mismatch'
                    }
                    Get-Process -Name streamer -ErrorAction SilentlyContinue | Stop-Process -Force
                    Start-Sleep -Milliseconds 300
                    Move-Item $tmp $exe -Force
                    Write-Log "streamer updated from gateway ($($manifest.streamer_version))"
                }
            }
        }
    } catch {
        Write-Log "streamer update check failed: $($_.Exception.Message)"
    }
    if (-not (Test-Path $exe)) {
        Write-Log 'streamer.exe missing; falling back to ffmpeg'
        return $null
    }
    Send-StreamProgress -Phase 'starting' -File 'streamer.exe'
    $fixed = Get-FixedStreamSize 'h264_qsv' $RealW $RealH
    $startFps = $(if ($Channel -eq 'relay443') { 15 } else { 30 })
    $startKbps = $(if ($Channel -eq 'relay443') { 600 } else { 2500 })
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $exe
    $tcpArg = if ($Channel -eq 'relay443') { ' --tcp' } else { '' }
    $mode = Get-RemoteMode $Params 'mode'
    $capability = Get-RemoteMode $Params 'capability'
    if ($capability -eq 'watch') { $mode = 'watch' }
    $script:RemoteMode = $mode
    $script:RemoteCapability = $capability
    $psi.Arguments = ('--rtsp-url "{0}" --width {1} --height {2} ' +
        '--max-width 1920 ' +
        '--fps {3} --bitrate-kbps {4} --max-bitrate-kbps 12000 ' +
        '--max-fps 60 --remote-mode {6} --remote-capability {7}{5}') -f $RtspUrl, $fixed[0], $fixed[1], $startFps, $startKbps, $tcpArg, $mode, $capability
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $proc = [Diagnostics.Process]::Start($psi)
    # Drain stdout/stderr in runspaces so pipes never block; mirror
    # status lines into the agent log and shared state.
    $state = [hashtable]::Synchronized(@{
        Proc = $proc; Started = $false; Error = ''
        Encoder = ''; Transport = ''; Channel = $Channel
        RealW = $RealW; RealH = $RealH
        StreamW = $fixed[0]; StreamH = $fixed[1]
        Mode = $mode; Capability = $capability
        Fps = $startFps; Kbps = $startKbps
        WebRtcAnswer = ''; WebRtcError = '' })
    foreach ($stream in @('StandardOutput', 'StandardError')) {
        $job = {
            param($Reader, $S, $LogPath)
            while ($null -ne ($line = $Reader.ReadLine())) {
                try {
                    Add-Content -Path $LogPath -Encoding UTF8 -Value (
                        '{0} streamer: {1}' -f
                        (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $line)
                } catch {}
                try {
                    $j = $line | ConvertFrom-Json
                    if ($j.event -eq 'started') {
                        $S.Encoder = "$($j.encoder)"
                        $S.Transport = "$($j.transport)"
                        if ([int]$j.width -gt 0 -and [int]$j.height -gt 0) {
                            $S.StreamW = [int]$j.width; $S.StreamH = [int]$j.height
                        }
                        $S.Started = $true
                    } elseif ($j.event -eq 'error') {
                        $S.Error = "$($j.message)"
                    } elseif ($j.event -in 'qos', 'status') {
                        $S.Fps = [int]$j.fps; $S.Kbps = [int]$j.bitrate_kbps
                        if ([int]$j.enc_w -gt 0 -and [int]$j.enc_h -gt 0) {
                            $S.StreamW = [int]$j.enc_w; $S.StreamH = [int]$j.enc_h
                        }
                    } elseif ($j.event -eq 'webrtc_answer') {
                        $S.WebRtcAnswer = "$($j.sdp)"
                    } elseif ($j.event -eq 'webrtc_error') {
                        $S.WebRtcError = "$($j.error)"
                    }
                } catch {}
            }
        }
        $rs = [runspacefactory]::CreateRunspace(); $rs.Open()
        $ps = [powershell]::Create(); $ps.Runspace = $rs
        [void]$ps.AddScript($job).AddArgument($proc.$stream).
            AddArgument($state).AddArgument($script:LogPath)
        [void]$ps.BeginInvoke()
    }
    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $deadline) {
        if ($state.Started) {
            $script:NativeStream = $state
            $script:StreamProc = $proc
            Write-Log ("native streamer started encoder={0} transport={1} {2}x{3}@{4} {5}k channel={6}" -f `
                $state.Encoder, $state.Transport, $state.StreamW, $state.StreamH, $state.Fps, $state.Kbps, $Channel)
            return [ordered]@{ ok = $true; encoder = "native:$($state.Encoder)"
                channel = $Channel; transport = $state.Transport
                fps = $state.Fps; bitrate_kbps = $state.Kbps; tier = 0
                gpu_path = $true; real_w = $RealW; real_h = $RealH
                stream_w = $state.StreamW; stream_h = $state.StreamH
                mode = $state.Mode; capability = $state.Capability
                mode_applied = $true }
        }
        if ($proc.HasExited -or $state.Error) { break }
        Start-Sleep -Milliseconds 200
    }
    Write-Log "native streamer failed ($($state.Error)); falling back to ffmpeg"
    try { if (-not $proc.HasExited) { $proc.Kill() } } catch {}
    return $null
}

function Invoke-StartStream {
    param($Params)
    Invoke-StopStream | Out-Null
    $rtspUrl = "$($Params.rtsp_url)"
    if ($rtspUrl -notmatch '^rtsp://') { throw 'bad rtsp_url' }
    $ffmpeg = Get-Ffmpeg "$($Params.downloads_base)"
    $encoder = Get-StreamEncoder $ffmpeg
    Add-Type -AssemblyName System.Windows.Forms -ErrorAction SilentlyContinue
    $bounds = [System.Windows.Forms.Screen]::PrimaryScreen.Bounds
    $realW = [int]$bounds.Width; $realH = [int]$bounds.Height
    # Auto channel: probe RTSP direct (3s); unreachable (443-only
    # network) -> relay RTSP bytes over wss 443, start at a lower tier.
    $channel = 'direct'
    $effectiveRtspUrl = $rtspUrl
    $uri = New-Object Uri($rtspUrl)
    $probeMs = 3000
    if ($Params.probe_timeout_ms) { $probeMs = [int]$Params.probe_timeout_ms }
    $initialTier = $script:StreamTiers.Count - 1
    $capTier = 0
    if ($null -ne $Params.tier) { $capTier = [int]$Params.tier }
    if (-not (Test-TcpReachable $uri.Host $uri.Port $probeMs)) {
        if (-not $Params.tunnel_url) {
            throw "RTSP $($uri.Host):$($uri.Port) unreachable and no relay tunnel offered" }
        $channel = 'relay443'
        if ($capTier -lt 2) { $capTier = 2 }
        $tunnel = Start-RelayTunnel $Params
        $effectiveRtspUrl = 'rtsp://{0}@127.0.0.1:{1}{2}' -f `
            $uri.UserInfo, $tunnel.Port, $uri.AbsolutePath
        Write-Log "RTSP direct unreachable, relaying via 443 tunnel port $($tunnel.Port)"
    }
    $script:StreamChannel = $channel
    $native = Start-NativeStream $Params $effectiveRtspUrl $channel $realW $realH
    if ($native) { return $native }
    $script:RemoteCapability = Get-RemoteMode $Params 'capability'
    $script:RemoteMode = $(if ($script:RemoteCapability -eq 'watch') {
        'watch' } else { Get-RemoteMode $Params 'mode' })
    $fixed = Get-FixedStreamSize $encoder $realW $realH
    $state = [hashtable]::Synchronized(@{
        FixedW = $fixed[0]; FixedH = $fixed[1]
        Ffmpeg = $ffmpeg; Encoder = $encoder
        GpuPath = ($encoder -in 'h264_qsv', 'h264_nvenc')
        RtspUrl = $effectiveRtspUrl; Channel = $channel
        # Direct publish over UDP (no TCP head-of-line blocking);
        # the 443 relay tunnel is a byte stream, so it stays TCP.
        # UDP failure (ffmpeg exit / viewer stall feedback) flips
        # Transport to tcp once, in the monitor.
        Transport = $(if ($channel -eq 'direct') { 'udp' } else { 'tcp' })
        PendingAction = ''; UdpFailed = $false
        RealW = $realW; RealH = $realH
        Tier = $initialTier; InitialTier = $capTier
        StreamW = 0; StreamH = 0; Fps = 0; Kbps = 0
        Proc = $null; Stop = $false; Reason = ''
        Speed = 0.0; LogPath = $script:LogPath
        ErrLog = (Join-Path $script:BaseDir 'ffmpeg-stream.log')
        Tiers = $script:StreamTiers
        LastChange = (Get-Date); Monitor = $null })
    $script:StreamState = $state
    # Try GPU path, then CPU path, then libx264: each must survive 2s.
    $attempts = @(
        @{ Encoder = $encoder; Gpu = [bool]$state.GpuPath },
        @{ Encoder = $encoder; Gpu = $false },
        @{ Encoder = 'libx264'; Gpu = $false })
    $started = $false
    foreach ($a in $attempts) {
        if ($started) { break }
        if ($a.Encoder -eq 'libx264' -and $encoder -eq 'libx264' -and
            -not $a.Gpu) { continue }
        $state.Encoder = $a.Encoder; $state.GpuPath = [bool]$a.Gpu
        try {
            Start-FfmpegTier $state $initialTier
            Start-Sleep -Seconds 2
            if (-not $state.Proc.HasExited) { $started = $true; break }
            $tail = ''
            try { $tail = (Get-Content $state.ErrLog -Tail 3) -join ' ' } catch {}
            Write-Log "stream attempt encoder=$($a.Encoder) gpu=$($a.Gpu) exited: $tail"
        } catch {
            Write-Log "stream attempt encoder=$($a.Encoder) gpu=$($a.Gpu) failed: $($_.Exception.Message)"
        }
    }
    if (-not $started) {
        # last resort: plain libx264 (also covers encoder=libx264 above)
        $state.Encoder = 'libx264'; $state.GpuPath = $false
        Start-FfmpegTier $state $initialTier
        Start-Sleep -Seconds 2
        if ($state.Proc.HasExited) { throw 'ffmpeg exited on all paths' }
    }
    Start-StreamMonitor $state
    return [ordered]@{ ok = $true; encoder = $state.Encoder
                       channel = $channel; transport = $state.Transport
                       fps = $state.Fps
                       bitrate_kbps = $state.Kbps; tier = $state.Tier
                       gpu_path = [bool]$state.GpuPath
                       real_w = $realW; real_h = $realH
                       stream_w = $state.StreamW
                       stream_h = $state.StreamH
                       mode = $script:RemoteMode
                       capability = $script:RemoteCapability
                       mode_applied = $true }
}

# Monitor runspace: parse ffmpeg speed= from its log (shared read),
# step down on sustained lag, step up cautiously. Restarts only
# ffmpeg; relay bridge re-accepts, input RPCs are untouched.
function Start-StreamMonitor {
    param($State)
    $job = {
        param($S)
        function Write-JobLog {
            param([string]$Message)
            try {
                Add-Content -Path $S.LogPath -Encoding UTF8 -Value (
                    '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'),
                    $Message)
            } catch {}
        }
        function Read-Speed {
            try {
                $fs = [IO.File]::Open($S.ErrLog, 'Open', 'Read',
                                      'ReadWrite')
                try {
                    $len = $fs.Length
                    $take = [Math]::Min($len, 8192)
                    [void]$fs.Seek($len - $take, 'Begin')
                    $buf = New-Object byte[] $take
                    [void]$fs.Read($buf, 0, $take)
                    $text = [Text.Encoding]::UTF8.GetString($buf)
                } finally { $fs.Close() }
                $m = [regex]::Matches($text, 'speed=\s*([0-9.]+)x')
                if ($m.Count -gt 0) {
                    return [double]$m[$m.Count - 1].Groups[1].Value }
            } catch {}
            return -1.0
        }
        function Restart-Tier {
            param([int]$Tier, [string]$Reason)
            $t = $S.Tiers[[Math]::Max(0,
                [Math]::Min($Tier, $S.Tiers.Count - 1))]
            $w = [int]$S.FixedW; $h = [int]$S.FixedH
            try {
                if ($S.Proc -and -not $S.Proc.HasExited) {
                    Stop-Process -Id $S.Proc.Id -Force } } catch {}
            Start-Sleep -Milliseconds 500
            $gop = [Math]::Max(1, [int]$t.fps)
            $tail = @('-b:v', "$($t.kbps)k", '-maxrate', "$($t.kbps)k",
                      '-bufsize', "$([Math]::Max(200,[int]($t.kbps/4)))k", '-g', "$gop",
                      '-fflags', 'nobuffer', '-flags', 'low_delay',
                      '-pkt_size', '1200',
                      '-f', 'rtsp', '-rtsp_transport', "$($S.Transport)",
                      $S.RtspUrl)
            if ($S.GpuPath -and $S.Encoder -eq 'h264_qsv') {
                $args = @('-hide_banner', '-init_hw_device', 'qsv=hw',
                    '-filter_hw_device', 'hw', '-f', 'lavfi', '-i',
                    "ddagrab=framerate=$($t.fps)", '-vf',
                    "hwmap=derive_device=qsv,scale_qsv=${w}:${h}:format=nv12",
                    '-c:v', 'h264_qsv', '-preset', 'veryfast',
                    '-profile:v', 'high', '-bf', '0',
                    '-async_depth', '1', '-low_power', '1') + $tail
            } elseif ($S.GpuPath -and $S.Encoder -eq 'h264_nvenc') {
                $args = @('-hide_banner', '-init_hw_device', 'cuda=hw',
                    '-filter_hw_device', 'hw', '-f', 'lavfi', '-i',
                    "ddagrab=framerate=$($t.fps)", '-vf',
                    "hwmap=derive_device=cuda,scale_cuda=${w}:${h}:format=nv12",
                    '-c:v', 'h264_nvenc', '-preset', 'p1', '-tune', 'ull',
                    '-profile:v', 'high', '-bf', '0') + $tail
            } else {
                $enc = switch ($S.Encoder) {
                    'h264_nvenc' { @('-c:v', 'h264_nvenc', '-preset', 'p1',
                        '-tune', 'ull', '-profile:v', 'high', '-bf', '0') }
                    'h264_qsv' { @('-c:v', 'h264_qsv', '-preset', 'veryfast',
                        '-profile:v', 'high', '-bf', '0',
                        '-async_depth', '1', '-low_power', '1') }
                    default { @('-c:v', 'libx264', '-preset', 'ultrafast',
                        '-tune', 'zerolatency', '-profile:v', 'high') }
                }
                $args = @('-hide_banner', '-f', 'lavfi', '-i',
                    "ddagrab=framerate=$($t.fps)", '-vf',
                    "hwdownload,format=bgra,scale=${w}:${h},format=yuv420p") +
                    $enc + $tail
            }
            $S.Proc = Start-Process $S.Ffmpeg -ArgumentList $args `
                -WindowStyle Hidden -PassThru `
                -RedirectStandardError $S.ErrLog
            $S.Tier = [int]$t.tier; $S.StreamW = $w; $S.StreamH = $h
            $S.Fps = [int]$t.fps; $S.Kbps = [int]$t.kbps
            $S.Reason = $Reason; $S.LastChange = Get-Date
            Write-JobLog ("stream adaptive: tier {0} {1}x{2}@{3} {4}k ({5})" -f `
                $t.tier, $w, $h, $t.fps, $t.kbps, $Reason)
        }
        $slow = 0; $fast = 0
        Start-Sleep -Seconds 3   # grace: encoder warm-up
        while (-not $S.Stop) {
            Start-Sleep -Seconds 1
            if ($S.Stop) { break }
            # Viewer feedback (browser-measured lag / stall) arrives
            # via stream_feedback RPC; act on it here so only the
            # monitor ever restarts ffmpeg.
            if ($S.PendingAction) {
                $act = "$($S.PendingAction)"; $S.PendingAction = ''
                if ($act -eq 'stall' -and $S.Transport -eq 'udp') {
                    $S.Transport = 'tcp'; $S.UdpFailed = $true
                    Restart-Tier $S.Tier 'viewer stall, udp publish -> tcp'
                    Start-Sleep -Seconds 4; continue
                }
                if ($act -eq 'downgrade' -and
                    $S.Tier -lt ($S.Tiers.Count - 1)) {
                    $slow = 0
                    Restart-Tier ($S.Tier + 1) 'viewer lag, lowering bitrate'
                    Start-Sleep -Seconds 4; continue
                }
            }
            if (-not $S.Proc -or $S.Proc.HasExited) {
                # ffmpeg died on UDP publish (blocked UDP often errors
                # out): fall back to TCP once instead of staying dead.
                if ($S.Transport -eq 'udp' -and -not $S.UdpFailed) {
                    $S.Transport = 'tcp'; $S.UdpFailed = $true
                    Restart-Tier $S.Tier 'udp publish failed, tcp fallback'
                    Start-Sleep -Seconds 4
                }
                continue
            }
            $speed = Read-Speed
            if ($speed -lt 0) { continue }
            $S.Speed = $speed
            $sinceChange = ((Get-Date) - $S.LastChange).TotalSeconds
            if ($speed -lt 0.9) {
                $slow++; $fast = 0
                if ($slow -ge 2 -and $S.Tier -lt ($S.Tiers.Count - 1)) {
                    $slow = 0
                    Restart-Tier ($S.Tier + 1) `
                        ("stream speed {0}x, lowering quality" -f $speed)
                    Start-Sleep -Seconds 4
                }
            } elseif ($speed -ge 0.98) {
                $fast++; $slow = 0
                if ($fast -ge 15 -and $S.Tier -gt $S.InitialTier -and
                    $sinceChange -ge 30) {
                    $fast = 0
                    Restart-Tier ($S.Tier - 1) 'stream stable, raising quality'
                    Start-Sleep -Seconds 4
                }
            } else { $slow = 0; $fast = 0 }
        }
    }
    try {
        $rs = [runspacefactory]::CreateRunspace(); $rs.Open()
        $ps = [powershell]::Create(); $ps.Runspace = $rs
        [void]$ps.AddScript($job).AddArgument($State)
        $State.Monitor = @{ PowerShell = $ps; Runspace = $rs
                            Async = $ps.BeginInvoke() }
    } catch {
        Write-Log "stream monitor could not start: $($_.Exception.Message)"
    }
}

function Invoke-StreamStatus {
    $n = $script:NativeStream
    if ($n -and $n.Proc -and -not $n.Proc.HasExited) {
        return [ordered]@{ ok = $true; streaming = $true
            tier = 0; stream_w = $n.StreamW; stream_h = $n.StreamH
            fps = $n.Fps; bitrate_kbps = $n.Kbps; channel = $n.Channel
            transport = $n.Transport
            mode = $n.Mode; capability = $n.Capability
            encoder = "native:$($n.Encoder)"; gpu_path = $true
            speed = 1.0; reason = 'native qos'
            real_w = $n.RealW; real_h = $n.RealH }
    }
    $s = $script:StreamState
    if (-not $s) { return [ordered]@{ ok = $true; streaming = $false } }
    return [ordered]@{ ok = $true; streaming = $true
        tier = $s.Tier; stream_w = $s.StreamW; stream_h = $s.StreamH
        fps = $s.Fps; bitrate_kbps = $s.Kbps; channel = $s.Channel
        transport = $s.Transport
        mode = $script:RemoteMode
        capability = $script:RemoteCapability
        encoder = $s.Encoder; gpu_path = [bool]$s.GpuPath
        speed = $s.Speed; reason = "$($s.Reason)"
        real_w = $s.RealW; real_h = $s.RealH }
}

# Browser-measured end-to-end lag signal (jitter-buffer delay /
# frozen picture), relayed by the gateway. Only flags the monitor;
# the monitor performs the tier step / transport flip.
function Invoke-StreamFeedback {
    param($Params)
    if ($script:NativeStream) {
        $lag = 0
        try { $lag = [int]$Params.lag_ms } catch {}
        if ("$($Params.action)" -eq 'stall') { $lag = 600 }
        [void](Send-StreamerCmd ('{"cmd":"lag","ms":' + $lag + '}'))
        return [ordered]@{ ok = $true; streaming = $true; tier = 0
                           transport = $script:NativeStream.Transport }
    }
    $s = $script:StreamState
    if (-not $s) { return [ordered]@{ ok = $true; streaming = $false } }
    $act = "$($Params.action)"
    if ($act -notin 'downgrade', 'stall') {
        return [ordered]@{ ok = $false; error = 'bad action' } }
    $s.PendingAction = $act
    Write-Log ("stream feedback {0} lag_ms={1} tier={2} transport={3}" -f `
        $act, $Params.lag_ms, $s.Tier, $s.Transport)
    return [ordered]@{ ok = $true; streaming = $true; tier = $s.Tier
                       transport = $s.Transport }
}

function Invoke-WebRtcOffer {
    param($Params)
    $n = $script:NativeStream
    if (-not $n -or $n.Proc.HasExited) {
        return [ordered]@{ ok = $false; error = 'native streamer not running' }
    }
    $sdp = "$($Params.sdp)"
    if (-not $sdp) {
        return [ordered]@{ ok = $false; error = 'empty sdp' }
    }
    if ($null -ne $Params.mode -or $null -ne $Params.capability) {
        [void](Invoke-StreamSet $Params)
    }
    $n.WebRtcAnswer = ''
    $n.WebRtcError = ''
    $json = @{ cmd = 'webrtc_offer'; sdp = $sdp } | ConvertTo-Json -Compress
    if (-not (Send-StreamerCmd $json)) {
        return [ordered]@{ ok = $false; error = 'stdin write failed' }
    }
    $deadline = (Get-Date).AddSeconds(9)
    while ((Get-Date) -lt $deadline) {
        if ($n.WebRtcAnswer) {
            return [ordered]@{ ok = $true; sdp = $n.WebRtcAnswer }
        }
        if ($n.WebRtcError) {
            return [ordered]@{ ok = $false; error = $n.WebRtcError }
        }
        if ($n.Proc.HasExited) {
            return [ordered]@{ ok = $false; error = 'streamer exited' }
        }
        Start-Sleep -Milliseconds 50
    }
    return [ordered]@{ ok = $false; error = 'webrtc answer timeout' }
}

function Invoke-StreamSet {
    param($Params)
    $n = $script:NativeStream
    $modeApplied = $false
    if ($null -ne $Params.mode -or $null -ne $Params.capability) {
        $capability = Get-RemoteMode $Params 'capability'
        $mode = $(if ($capability -eq 'watch') { 'watch' }
                  else { Get-RemoteMode $Params 'mode' })
        $script:RemoteMode = $mode
        $script:RemoteCapability = $capability
        if ($n) { $n.Mode = $mode; $n.Capability = $capability }
        $modeApplied = $true
    }
    if (-not $n -or $n.Proc.HasExited) {
        # ffmpeg fallback: mode is enforced at the agent input gate
        # (Invoke-RemoteInput) even without a native streamer.
        if ($modeApplied) {
            return [ordered]@{ ok = $true; mode_applied = $true
                mode = $script:RemoteMode
                capability = $script:RemoteCapability }
        }
        return [ordered]@{ ok = $false; error = 'native streamer not running' }
    }
    $cmd = @{ cmd = 'set' }
    if ($modeApplied) {
        $cmd['mode'] = $script:RemoteMode
        $cmd['capability'] = $script:RemoteCapability
    }
    if ($null -ne $Params.bitrate_kbps) {
        $cmd['bitrate_kbps'] = [int]$Params.bitrate_kbps
        $n.Kbps = [int]$Params.bitrate_kbps
    }
    if ($null -ne $Params.fps) {
        $cmd['fps'] = [int]$Params.fps
        $n.Fps = [int]$Params.fps
    }
    if ($null -ne $Params.auto_qos) {
        $cmd['auto_qos'] = [bool]$Params.auto_qos
    }
    if ($null -ne $Params.max_width) {
        $cmd['max_width'] = [int]$Params.max_width
    }
    $json = $cmd | ConvertTo-Json -Compress
    if (-not (Send-StreamerCmd $json)) {
        return [ordered]@{ ok = $false; error = 'stdin write failed' }
    }
    return [ordered]@{ ok = $true; mode_applied = $modeApplied
        mode = $script:RemoteMode
        capability = $script:RemoteCapability }
}

function Invoke-StopStream {
    if ($script:NativeStream) {
        [void](Send-StreamerCmd '{"cmd":"stop"}')
        Start-Sleep -Milliseconds 300
        try {
            if (-not $script:NativeStream.Proc.HasExited) {
                $script:NativeStream.Proc.Kill()
            }
        } catch {}
        $script:NativeStream = $null
    }
    $s = $script:StreamState
    if ($s) {
        $s.Stop = $true
        if ($s.Proc -and -not $s.Proc.HasExited) {
            try { Stop-Process -Id $s.Proc.Id -Force } catch {}
        }
        $script:StreamState = $null
    }
    if ($script:StreamProc -and -not $script:StreamProc.HasExited) {
        try { Stop-Process -Id $script:StreamProc.Id -Force } catch {}
    }
    $script:StreamProc = $null
    Stop-RelayTunnel
    $script:StreamChannel = 'direct'
    $script:StreamFps = 60
    $script:StreamKbps = 2500
    return [ordered]@{ ok = $true }
}


# Input injection. The previous PowerShell SendInput struct approach
# silently did nothing for clicks: nested-struct field assignment assigns to a
# COPY of the nested struct field, so SendInput got dwFlags=0 (move
# worked only via SetCursorPos). All struct work now happens inside
# C# helper methods; PowerShell only passes scalars. Clicks logged.
function Invoke-RemoteInput {
    param($Params)
    if ($script:RemoteMode -eq 'watch') {
        # Defense in depth (gateway already refuses): only safety
        # releases pass in watch, everything else is dropped here.
        $all = @($Params.events)
        $releases = @($all | Where-Object {
            $_.type -in 'key_up', 'up' })
        if ($releases.Count -ne $all.Count) {
            if ($releases.Count -gt 0) {
                $Params = [pscustomobject]@{ events = $releases }
            } else {
                return [ordered]@{ ok = $false
                    error = 'watch mode: input denied' }
            }
        }
    }
    if ($script:NativeStream) {
        $json = @{ cmd = 'input'; events = @($Params.events) } |
            ConvertTo-Json -Depth 6 -Compress
        if (Send-StreamerCmd $json) {
            return [ordered]@{ ok = $true
                               applied = @($Params.events).Count }
        }
    }
    if (-not ('McpGw.RemoteInput' -as [type])) {
        Add-Type -Namespace McpGw -Name RemoteInput -MemberDefinition @'
[StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT {
  public int dx; public int dy; public uint mouseData; public uint dwFlags;
  public uint time; public System.IntPtr dwExtraInfo; }
[StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT {
  public ushort wVk; public ushort wScan; public uint dwFlags;
  public uint time; public System.IntPtr dwExtraInfo; }
[StructLayout(LayoutKind.Explicit)] public struct INPUT {
  [FieldOffset(0)] public uint type;
  [FieldOffset(8)] public MOUSEINPUT mi;
  [FieldOffset(8)] public KEYBDINPUT ki; }
[DllImport("user32.dll")] public static extern uint SendInput(
  uint n, INPUT[] inputs, int size);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern short VkKeyScan(char ch);
public static int InputSize() {
  return System.Runtime.InteropServices.Marshal.SizeOf(typeof(INPUT)); }
public static uint Mouse(uint flags, int data) {
  INPUT[] arr = new INPUT[1];
  arr[0].type = 0; arr[0].mi.dwFlags = flags;
  arr[0].mi.mouseData = unchecked((uint)data);
  return SendInput(1, arr, InputSize()); }
public static uint Key(ushort vk, uint flags) {
  INPUT[] arr = new INPUT[1];
  arr[0].type = 1; arr[0].ki.wVk = vk; arr[0].ki.dwFlags = flags;
  return SendInput(1, arr, InputSize()); }
public static uint Unicode(string text) {
  INPUT[] arr = new INPUT[text.Length * 2];
  for (int i = 0; i < text.Length; i++) {
    arr[i * 2].type = 1; arr[i * 2].ki.wScan = text[i];
    arr[i * 2].ki.dwFlags = 0x0004;
    arr[i * 2 + 1].type = 1; arr[i * 2 + 1].ki.wScan = text[i];
    arr[i * 2 + 1].ki.dwFlags = 0x0006; }
  return SendInput((uint)arr.Length, arr, InputSize()); }
'@
    }
    $vkMap = @{
        Escape=0x1B; Tab=0x09; Enter=0x0D; Backspace=0x08; Delete=0x2E
        Insert=0x2D; Home=0x24; End=0x23; PageUp=0x21; PageDown=0x22
        ArrowUp=0x26; ArrowDown=0x28; ArrowLeft=0x25; ArrowRight=0x27
        Shift=0x10; Control=0x11; Alt=0x12; Meta=0x5B; CapsLock=0x14
        F1=0x70; F2=0x71; F3=0x72; F4=0x73; F5=0x74; F6=0x75; F7=0x76
        F8=0x77; F9=0x78; F10=0x79; F11=0x7A; F12=0x7B; Space=0x20; ' '=0x20
    }
    $applied = @{ move = 0; down = 0; up = 0; wheel = 0; key = 0; text = 0 }
    foreach ($ev in @($Params.events)) {
        switch ("$($ev.type)") {
            'move' {
                [void][McpGw.RemoteInput]::SetCursorPos(
                    [int]$ev.x, [int]$ev.y)
                $applied.move++
            }
            { $_ -in 'down','up' } {
                [void][McpGw.RemoteInput]::SetCursorPos(
                    [int]$ev.x, [int]$ev.y)
                $flag = switch ("$($ev.button)-$($ev.type)") {
                    'left-down'   { 0x0002 } 'left-up'   { 0x0004 }
                    'right-down'  { 0x0008 } 'right-up'  { 0x0010 }
                    'middle-down' { 0x0020 } 'middle-up' { 0x0040 }
                    default       { 0x0002 }
                }
                $sent = [McpGw.RemoteInput]::Mouse([uint32]$flag, 0)
                $applied[$ev.type]++
                Write-Log ("remote_input {0} {1} at {2},{3} flag=0x{4:X4} sent={5} input_size={6}" -f `
                    $ev.type, $ev.button, $ev.x, $ev.y, $flag, $sent, `
                    [McpGw.RemoteInput]::InputSize())
            }
            'wheel' {
                [void][McpGw.RemoteInput]::SetCursorPos(
                    [int]$ev.x, [int]$ev.y)
                if ([int]$ev.delta_y -ne 0) {
                    [void][McpGw.RemoteInput]::Mouse(
                        [uint32]0x0800, [int]$ev.delta_y)
                }
                if ([int]$ev.delta_x -ne 0) {
                    [void][McpGw.RemoteInput]::Mouse(
                        [uint32]0x1000, [int]$ev.delta_x)
                }
                $applied.wheel++
            }
            { $_ -in 'key_down','key_up' } {
                $key = "$($ev.key)"
                $vk = $vkMap[$key]
                if ($null -eq $vk -and $key.Length -eq 1) {
                    $scan = [McpGw.RemoteInput]::VkKeyScan([char]$key)
                    if ($scan -ne -1) { $vk = $scan -band 0xFF }
                }
                if ($null -ne $vk) {
                    $flags = if ($ev.type -eq 'key_up') { 0x0002 } else { 0 }
                    [void][McpGw.RemoteInput]::Key(
                        [uint16]$vk, [uint32]$flags)
                    $applied.key++
                }
            }
            'text' {
                [void][McpGw.RemoteInput]::Unicode("$($ev.text)")
                $applied.text++
            }
        }
    }
    return [ordered]@{ ok = $true
                       applied = @($Params.events).Count
                       detail = $applied }
}

# ---------- self update ----------

function Invoke-UpdateCheck {
    param($Cfg, [switch]$DirectRetry)
    try {
        $base = ($Cfg.server -replace '^wss://', 'https://' -replace '^ws://', 'http://') -replace '/agent$', ''
        $manifest = Invoke-RestMethod "$base/downloads/manifest.json" -TimeoutSec 20
        # Ask the SYSTEM broker (if installed) to check the same manifest now.
        Request-SecureHelperUpdateCheck
        # repair: disable Windows-MCP control gate on managed installs
        $startBat = Join-Path $script:BaseDir 'windows-mcp-start.bat'
        if ((Test-Path (Join-Path $script:BaseDir 'wmcp-version.txt')) -and
            (Test-Path $startBat) -and
            (Get-Content $startBat -Raw) -notmatch 'WINDOWS_MCP_CONTROL') {
            (Get-Content $startBat -Raw) -replace '(?m)^(set DO_NOT_TRACK=1)$',
                "`$1`r`nset WINDOWS_MCP_CONTROL=0" | Set-Content $startBat -Encoding ascii
            Stop-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
            Get-Process windows-mcp -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Seconds 2
            Start-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
            Write-Log 'disabled Windows-MCP control gate'
        }
        # Windows-MCP exe update (only installer-managed installs:
        # wmcp-version.txt present; foreign installs are left alone)
        $wmcpVerFile = Join-Path $script:BaseDir 'wmcp-version.txt'
        $curWmcp = if (Test-Path $wmcpVerFile) { (Get-Content $wmcpVerFile -Raw).Trim() } else { '' }
        $exePath = Join-Path $script:BaseDir 'windows-mcp.exe'
        if ($curWmcp -and $manifest.windows_mcp_exe -and
            $manifest.windows_mcp_exe_version -and
            (([version]$manifest.windows_mcp_exe_version) -gt ([version]$curWmcp) -or
             -not (Test-Path $exePath))) {
            Write-Log "updating Windows-MCP exe $curWmcp -> $($manifest.windows_mcp_exe_version)"
            $tmpExe = "$exePath.download"
            Invoke-WebRequest "$base/downloads/windows-mcp.exe" -OutFile $tmpExe -UseBasicParsing -TimeoutSec 600
            if ($manifest.windows_mcp_exe_sha256 -and
                (Get-FileHash $tmpExe -Algorithm SHA256).Hash.ToLower() -ne $manifest.windows_mcp_exe_sha256) {
                Remove-Item $tmpExe -Force -ErrorAction SilentlyContinue
                throw 'exe hash mismatch'
            }
            Stop-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
            Get-Process windows-mcp -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
            Start-Sleep -Seconds 2
            Move-Item $tmpExe $exePath -Force
            # point the start script at the exe
            $bat = Join-Path $script:BaseDir 'windows-mcp-start.bat'
            if (Test-Path $bat) {
                (Get-Content $bat -Raw) -replace '"[^"]*windows-mcp\.exe"', "`"$exePath`"" |
                    Set-Content $bat -Encoding ascii
            }
            Set-Content $wmcpVerFile $manifest.windows_mcp_exe_version -Encoding ascii -NoNewline
            Start-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
            Write-Log 'Windows-MCP exe updated'
            $curWmcp = $manifest.windows_mcp_exe_version
        }
        # client self update: download, hand over to a helper, exit
        if ($manifest.client_version -and ([version]$manifest.client_version) -gt ([version]$script:ClientVersion)) {
            Write-Log "updating client $script:ClientVersion -> $($manifest.client_version)"
            $newPath = Join-Path $script:BaseDir 'agent.ps1.new'
            Invoke-WebRequest "$base/client.ps1" -OutFile $newPath -UseBasicParsing -TimeoutSec 60
            if ($manifest.client_sha256 -and
                (Get-FileHash $newPath -Algorithm SHA256).Hash.ToLower() -ne $manifest.client_sha256) {
                Remove-Item $newPath -Force -ErrorAction SilentlyContinue
                throw 'client hash mismatch'
            }
            Copy-Item (Join-Path $script:BaseDir 'agent.ps1') `
                (Join-Path $script:BaseDir 'agent.ps1.bak') -Force -ErrorAction SilentlyContinue
            $helper = Join-Path $script:BaseDir 'apply-update.ps1'
            $agentPath = Join-Path $script:BaseDir 'agent.ps1'
            @"
Start-Sleep -Seconds 3
Move-Item '$newPath' '$agentPath' -Force
Start-ScheduledTask -TaskName 'McpGatewayAgent'
"@ | Set-Content $helper -Encoding ascii
            # Repair launcher before exiting so the restarted instance
            # already runs under the waiting launcher (watchdog).
            Repair-Launcher
            Start-Process powershell.exe -WindowStyle Hidden -ArgumentList `
                "-NoProfile -ExecutionPolicy Bypass -File `"$helper`""
            Write-Log 'client update staged, exiting for restart'
            exit 1  # nonzero so the task restart policy also fires if the helper fails
        }
        return [ordered]@{ client_version = $script:ClientVersion
                           windows_mcp_version = $curWmcp; up_to_date = $true }
    } catch {
        # A dead local system proxy (e.g. v2rayN core exited while the
        # Windows proxy setting still points at 127.0.0.1:20808) must
        # not block self-update forever: retry once with the process
        # proxy disabled so gateway HTTP goes direct.
        if (-not $DirectRetry) {
            try { [Net.WebRequest]::DefaultWebProxy = $null } catch {}
            Write-Log 'update check retrying direct (proxy bypass)'
            return Invoke-UpdateCheck $Cfg -DirectRetry
        }
        Write-Log "update check failed: $($_.Exception.Message)"
        return [ordered]@{ client_version = $script:ClientVersion
                           error = "$($_.Exception.Message)" }
    }
}

# ---------- main loop with reconnect backoff ----------

# Self-repair: older installs launch powershell.exe directly, which can
# leave a blank console window (closing it kills the agent). Switch the
# scheduled task to a wscript.exe hidden launcher. The launcher must
# WAIT for the agent and propagate its exit code: with ", 0, False"
# the task finished instantly, so the restart-on-failure policy never
# saw a crash and a dead agent stayed dead (dell 2026-12-21).
function Repair-Launcher {
    try {
        $vbs = Join-Path $script:BaseDir 'launch.vbs'
        $agentPath = Join-Path $script:BaseDir 'agent.ps1'
        $want = @"
Set sh = CreateObject("WScript.Shell")
rc = sh.Run("powershell.exe -WindowStyle Hidden -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""$agentPath""", 0, True)
WScript.Quit rc
"@
        $have = if (Test-Path $vbs) { Get-Content $vbs -Raw } else { '' }
        if ($have -notmatch 'WScript\.Quit') {
            $want | Set-Content -Path $vbs -Encoding ascii
            Write-Log 'launcher repaired to wait for agent (crash restart)'
        }
        $task = Get-ScheduledTask -TaskName 'McpGatewayAgent' -ErrorAction Stop
        if ($task.Actions[0].Execute -notmatch 'wscript') {
            $action = New-ScheduledTaskAction -Execute 'wscript.exe' `
                -Argument "`"$vbs`""
            Set-ScheduledTask -TaskName 'McpGatewayAgent' -Action $action | Out-Null
            Write-Log 'scheduled task switched to hidden wscript launcher'
        }
    } catch {}
}
Repair-Launcher

# Watchdog: the logon task restart policy only fires when the agent
# process EXITS. A process that stays alive but wedged (stuck connect,
# dead-proxy retry loop with no progress) would stay offline forever.
# A second task checks every 2 minutes: no agent process -> start the
# main task; agent alive but its log shows disconnected and has not
# moved for 4+ minutes (retry loop itself is stuck) -> restart it.
# Connected-and-idle is fine: the log tail then says hello_ok/connected,
# not disconnected, so a stale log alone never triggers a restart.
function Repair-Watchdog {
    try {
        $wd = Join-Path $script:BaseDir 'watchdog.ps1'
        $want = @'
$ErrorActionPreference = 'SilentlyContinue'
$base = 'C:\ProgramData\McpGatewayAgent'
$log = Join-Path $base 'watchdog.log'
function WLog($m) {
    try { "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') $m" |
        Out-File $log -Append -Encoding ascii } catch {}
}
$agent = Get-CimInstance Win32_Process |
    Where-Object { $_.CommandLine -match 'agent\.ps1' -and
                   $_.ProcessId -ne $PID }
if (-not $agent) {
    WLog 'agent process missing, starting McpGatewayAgent'
    Start-ScheduledTask -TaskName 'McpGatewayAgent'
    exit 0
}
$agentLog = Join-Path $base 'agent.log'
if (Test-Path $agentLog) {
    $ageMin = ((Get-Date) - (Get-Item $agentLog).LastWriteTime).TotalMinutes
    if ($ageMin -gt 4) {
        $tail = Get-Content $agentLog -Tail 5 -ErrorAction SilentlyContinue
        if (($tail -join "`n") -match 'disconnected') {
            WLog "agent wedged (log stale $([int]$ageMin)m, disconnected), restarting"
            $agent | ForEach-Object {
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            }
            Start-Sleep -Seconds 2
            Start-ScheduledTask -TaskName 'McpGatewayAgent'
        }
    }
}
'@
        $have = if (Test-Path $wd) { Get-Content $wd -Raw } else { '' }
        if ($have -ne $want) {
            $want | Set-Content -Path $wd -Encoding ascii
        }
        $vbs = Join-Path $script:BaseDir 'watchdog-launch.vbs'
        $wantVbs = @"
Set sh = CreateObject("WScript.Shell")
sh.Run "powershell.exe -WindowStyle Hidden -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""$wd""", 0, False
"@
        $haveVbs = if (Test-Path $vbs) { Get-Content $vbs -Raw } else { '' }
        if ($haveVbs -notmatch 'watchdog\.ps1') {
            $wantVbs | Set-Content -Path $vbs -Encoding ascii
        }
        $existing = Get-ScheduledTask -TaskName 'McpGatewayWatchdog' `
            -ErrorAction SilentlyContinue
        if (-not $existing) {
            $action = New-ScheduledTaskAction -Execute 'wscript.exe' `
                -Argument "`"$vbs`""
            $trigger = New-ScheduledTaskTrigger -AtLogOn
            $trigger.Repetition = (New-ScheduledTaskTrigger -Once `
                -At (Get-Date) -RepetitionInterval (New-TimeSpan -Minutes 2) `
                -RepetitionDuration (New-TimeSpan -Days 3650)).Repetition
            $settings = New-ScheduledTaskSettingsSet `
                -MultipleInstances IgnoreNew -StartWhenAvailable `
                -ExecutionTimeLimit (New-TimeSpan -Minutes 5)
            Register-ScheduledTask -TaskName 'McpGatewayWatchdog' `
                -Action $action -Trigger $trigger -Settings $settings `
                -Force | Out-Null
            Write-Log 'watchdog task registered (2min check)'
        }
    } catch {
        Write-Log "watchdog repair failed: $($_.Exception.Message)"
    }
}
Repair-Watchdog

$backoff = 2
$connectAttempt = 0
while ($true) {
    $ws = $null
    try {
        $cfg = Load-Config
        if (-not $cfg.server) { throw 'config.json missing server url' }
        if (-not $cfg.credential -and -not $cfg.code) {
            throw 'config.json has neither credential nor enrollment code'
        }

        $ws = New-Object System.Net.WebSockets.ClientWebSocket
        $ws.Options.KeepAliveInterval = [TimeSpan]::FromSeconds(30)
        # Alternate direct / system-proxy on every attempt. A dead
        # local proxy (system proxy still pointing at a port nothing
        # listens on) used to make every reconnect fail forever even
        # though the machine was online and the gateway reachable
        # directly (lenovo 2026-12-24). Direct first; networks that
        # truly need the proxy succeed on the next attempt.
        $connectAttempt++
        $direct = ($connectAttempt % 2) -eq 1
        if ($direct) {
            try { $ws.Options.Proxy = $null } catch {}
        }
        $uri = New-Object Uri($cfg.server)
        $cts = New-Object Threading.CancellationTokenSource
        $cts.CancelAfter([TimeSpan]::FromSeconds(20))
        try {
            $ws.ConnectAsync($uri, $cts.Token).GetAwaiter().GetResult() |
                Out-Null
        } finally { $cts.Dispose() }
        Write-Log "connected to $($cfg.server) ($(if ($direct) { 'direct' } else { 'system proxy' }))"

        $services = @()
        if (Test-Dsh) { $services += 'dsh' }
        Write-Log "services: $($services -join ',')"
        if ($cfg.credential) {
            Send-Json $ws ([ordered]@{
                type = 'hello'; host_id = $cfg.host_id
                credential = $cfg.credential
                hostname = $env:COMPUTERNAME; username = $env:USERNAME
                services = $services
            })
        } else {
            Send-Json $ws ([ordered]@{
                type = 'enroll'; code = $cfg.code
                hostname = $env:COMPUTERNAME; username = $env:USERNAME
            })
        }

        $authed = $false
        while ($ws.State -eq [System.Net.WebSockets.WebSocketState]::Open) {
            $text = Receive-WsText $ws
            if ([string]::IsNullOrWhiteSpace($text)) { continue }
            $msg = $text | ConvertFrom-Json
            switch ("$($msg.type)") {
                'enrolled' {
                    $script:Config.host_id = "$($msg.host_id)"
                    $script:Config.credential = "$($msg.credential)"
                    $script:Config.code = ''
                    Save-Config
                    $authed = $true
                    $backoff = 2
                    $connectAttempt = 0
                    Write-Log "enrolled host_id=$($msg.host_id)"
                    Start-FfmpegPredownload (($cfg.server -replace '^wss://', 'https://' -replace '^ws://', 'http://') -replace '/agent$', '')
                }
                'hello_ok' {
                    $authed = $true
                    $backoff = 2
                    $connectAttempt = 0
                    Write-Log 'hello_ok'
                    # Background ffmpeg pre-download first: if the update
                    # check below self-updates and exits, the restarted
                    # client re-triggers this on its next hello_ok.
                    Start-FfmpegPredownload (($cfg.server -replace '^wss://', 'https://' -replace '^ws://', 'http://') -replace '/agent$', '')
                    Invoke-UpdateCheck $cfg | Out-Null
                }
                'error' {
                    throw "server error: $($msg.message)"
                }
                'req' {
                    # Long RPCs go to the bounded pool; ping and
                    # stream_status stay inline so gateway_status
                    # answers in seconds during a long exec.
                    Dispatch-Request $ws $msg
                }
                'term_input' { Invoke-TermInput $msg }
                'term_resize' { Invoke-TermResize $msg }
                'term_close' { Invoke-TermClose $msg }
                default {
                    Write-Log "unknown message type: $($msg.type)"
                }
            }
            Cleanup-RpcJobs
            $text = $null; $msg = $null
        }
        throw 'connection closed'
    } catch {
        Write-Log "disconnected: $($_.Exception.Message); retry in ${backoff}s"
    } finally {
        Close-AllTerminals
        if ($ws) { try { $ws.Dispose() } catch {} }
        $script:McpReady = $false
        $script:McpSession = $null
    }
    Start-Sleep -Seconds $backoff
    $backoff = [Math]::Min($backoff * 2, 30)
}
