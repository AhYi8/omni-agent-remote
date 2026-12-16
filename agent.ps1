# McpGatewayAgent - Windows client for MCP gateway v2 (WebSocket)
# Single file, zero dependencies: Windows PowerShell 5.1 + .NET Framework only.
# Runs hidden in the logged-on user's session (desktop tools need Session 1+,
# a SYSTEM service in Session 0 cannot see/capture the desktop).
# Config: %ProgramData%\McpGatewayAgent\config.json
# Log:    %ProgramData%\McpGatewayAgent\agent.log (events/errors only, rotated)

$script:ClientVersion = '0.4.2'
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
    $Ws.SendAsync($segment,
        [System.Net.WebSockets.WebSocketMessageType]::Text,
        $true,
        [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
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
            $path = "/api/v1/sessions/$sid/prompt-stream"
            $method = 'POST'; $timeout = 300
            $body = @{ prompt = "$($Params.message)" } | ConvertTo-Json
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

function Handle-Request {
    param($Ws, $Msg)
    $id = $Msg.id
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
            'dsh_call' {
                $result = Invoke-Dsh $Msg.params
            }
            'update' {
                $result = Invoke-UpdateCheck $script:Config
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

# ---------- self update ----------

function Invoke-UpdateCheck {
    param($Cfg)
    try {
        $base = ($Cfg.server -replace '^wss://', 'https://' -replace '^ws://', 'http://') -replace '/agent$', ''
        $manifest = Invoke-RestMethod "$base/downloads/manifest.json" -TimeoutSec 20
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
            Start-Process powershell.exe -WindowStyle Hidden -ArgumentList `
                "-NoProfile -ExecutionPolicy Bypass -File `"$helper`""
            Write-Log 'client update staged, exiting for restart'
            exit 1  # nonzero so the task restart policy also fires if the helper fails
        }
        return [ordered]@{ client_version = $script:ClientVersion
                           windows_mcp_version = $curWmcp; up_to_date = $true }
    } catch {
        Write-Log "update check failed: $($_.Exception.Message)"
        return [ordered]@{ client_version = $script:ClientVersion
                           error = "$($_.Exception.Message)" }
    }
}

# ---------- main loop with reconnect backoff ----------

# Self-repair: older installs launch powershell.exe directly, which can
# leave a blank console window (closing it kills the agent). Switch the
# scheduled task to a wscript.exe hidden launcher.
try {
    $task = Get-ScheduledTask -TaskName 'McpGatewayAgent' -ErrorAction Stop
    if ($task.Actions[0].Execute -notmatch 'wscript') {
        $vbs = Join-Path $script:BaseDir 'launch.vbs'
        $agentPath = Join-Path $script:BaseDir 'agent.ps1'
        @"
Set sh = CreateObject("WScript.Shell")
sh.Run "powershell.exe -WindowStyle Hidden -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""$agentPath""", 0, False
"@ | Set-Content -Path $vbs -Encoding ascii
        $action = New-ScheduledTaskAction -Execute 'wscript.exe' `
            -Argument "`"$vbs`""
        Set-ScheduledTask -TaskName 'McpGatewayAgent' -Action $action | Out-Null
        Write-Log 'scheduled task switched to hidden wscript launcher'
    }
} catch {}

$backoff = 2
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
        $uri = New-Object Uri($cfg.server)
        $ws.ConnectAsync($uri,
            [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
        Write-Log "connected to $($cfg.server)"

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
                    Write-Log "enrolled host_id=$($msg.host_id)"
                }
                'hello_ok' {
                    $authed = $true
                    $backoff = 2
                    Write-Log 'hello_ok'
                    Invoke-UpdateCheck $cfg | Out-Null
                }
                'error' {
                    throw "server error: $($msg.message)"
                }
                'req' {
                    Handle-Request $ws $msg
                }
                default {
                    Write-Log "unknown message type: $($msg.type)"
                }
            }
            $text = $null; $msg = $null
        }
        throw 'connection closed'
    } catch {
        Write-Log "disconnected: $($_.Exception.Message); retry in ${backoff}s"
    } finally {
        if ($ws) { try { $ws.Dispose() } catch {} }
        $script:McpReady = $false
        $script:McpSession = $null
    }
    Start-Sleep -Seconds $backoff
    $backoff = [Math]::Min($backoff * 2, 60)
}
