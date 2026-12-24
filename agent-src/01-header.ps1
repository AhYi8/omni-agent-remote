# McpGatewayAgent - Windows client for MCP gateway v2 (WebSocket)
# Single file, zero dependencies: Windows PowerShell 5.1 + .NET Framework only.
# Runs hidden in the logged-on user's session (desktop tools need Session 1+,
# a SYSTEM service in Session 0 cannot see/capture the desktop).
# Config: %ProgramData%\McpGatewayAgent\config.json
# Log:    %ProgramData%\McpGatewayAgent\agent.log (events/errors only, rotated)

$script:ClientVersion = '0.6.26'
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

