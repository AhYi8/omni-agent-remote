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
            try { ClosePseudoConsole(hPC); } catch {}
            try { inputStream.Close(); } catch {}
        });
        waiter.IsBackground = true;
        waiter.Start();
    }

    public void Write(byte[] data) {
        lock (writeLock) {
            inputStream.Write(data, 0, data.Length);
            inputStream.Flush();
        }
    }

    public void Resize(short cols, short rows) {
        COORD size; size.X = cols; size.Y = rows;
        ResizePseudoConsole(hPC, size);
    }

    public void Close() {
        try { if (hProcess != IntPtr.Zero) TerminateProcess(hProcess, 0); } catch {}
        try { ClosePseudoConsole(hPC); } catch {}
    }
}
}
'@
}

function Start-TerminalPump {
    param($Ws, $Session, [string]$SessionId)
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript({
        param($ws, $sess, $sid, $lock)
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
                    $b64 = [Convert]::ToBase64String($chunk)
                    & $send ('{"type":"term_data","session_id":"' + $sid +
                             '","data":"' + $b64 + '"}')
                } else {
                    # Event-driven wakeup: 10ms polling added ~5ms
                    # average to every keystroke echo.
                    [void]$sess.OutputReady.WaitOne(100)
                }
            }
            & $send ('{"type":"term_exit","session_id":"' + $sid +
                     '","code":' + $sess.ExitCode + '}')
        } catch {}
    }).AddArgument($Ws).AddArgument($Session).AddArgument($SessionId).AddArgument($script:WsSendLock)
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
    $pump = Start-TerminalPump $Ws $sess $sid
    $script:TermSessions[$sid] = [pscustomobject]@{
        sess = $sess; pump = $pump
    }
    Write-Log "terminal opened $sid"
    return [ordered]@{ ok = $true; shell = 'powershell.exe' }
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
            'dsh_call' {
                $result = Invoke-Dsh $Msg.params
            }
            'update' {
                $result = Invoke-UpdateCheck $script:Config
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


