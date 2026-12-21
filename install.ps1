# McpGatewayAgent installer template.
# The gateway replaces __SERVER__, __CODE__ and __CLIENT_URL__ when serving
# this file. Run as administrator, in the user account that will use the PC.
#
# Why a logon scheduled task instead of a Windows service:
# desktop tools (screenshot/click/type) must run inside the logged-on user's
# session. A SYSTEM service runs in Session 0 and cannot see the desktop.
# So the agent is registered as an AtLogOn task for the current user,
# started hidden (no window, no taskbar icon), restarting on failure.

$ErrorActionPreference = 'Stop'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch {}

$Server    = '__SERVER__'
$Code      = '__CODE__'
$ClientUrl = '__CLIENT_URL__'

$BaseDir    = Join-Path $env:ProgramData 'McpGatewayAgent'
$AgentPath  = Join-Path $BaseDir 'agent.ps1'
$ConfigPath = Join-Path $BaseDir 'config.json'
$LogPath    = Join-Path $BaseDir 'agent.log'
$TaskName   = 'McpGatewayAgent'
$CurrentUser = "$env:USERDOMAIN\$env:USERNAME"

# --- must run elevated (writes ProgramData, registers the task) ---
$identity  = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host 'Please re-run this installer as administrator.' -ForegroundColor Red
    exit 1
}

New-Item -ItemType Directory -Path $BaseDir -Force | Out-Null

# The agent runs as the (possibly non-admin) logon user and must be able to
# write config.json / agent.log inside ProgramData.
try {
    $acl = Get-Acl $BaseDir
    $rule = New-Object Security.AccessControl.FileSystemAccessRule(
        $CurrentUser, 'Modify',
        'ContainerInherit,ObjectInherit', 'None', 'Allow')
    $acl.SetAccessRule($rule)
    Set-Acl -Path $BaseDir -AclObject $acl
} catch {
    Write-Host "warning: could not set ACL on ${BaseDir}: $($_.Exception.Message)"
}

# --- stop a previous instance so the new script/config take effect ---
try { Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue } catch {}
try {
    Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
        Where-Object { $_.CommandLine -like "*$AgentPath*" } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
} catch {}

# --- download the client (single file, zero dependencies) ---
Write-Host "downloading agent from $ClientUrl"
Invoke-WebRequest -Uri $ClientUrl -OutFile $AgentPath -UseBasicParsing

# --- write config, preserving an existing credential unless a new
#     enrollment code was supplied (idempotent re-runs) ---
$cfg = [ordered]@{
    server           = $Server
    code             = ''
    host_id          = ''
    credential       = ''
    windows_mcp_url  = 'http://127.0.0.1:8765/mcp'
    windows_mcp_auth = ''
    dsh_url          = 'http://127.0.0.1:31800'
    dsh_api_key      = ''
}
if (Test-Path $ConfigPath) {
    try {
        $old = Get-Content $ConfigPath -Raw -Encoding UTF8 | ConvertFrom-Json
        foreach ($k in @('host_id', 'credential', 'windows_mcp_url', 'windows_mcp_auth', 'dsh_url', 'dsh_api_key')) {
            if ($null -ne $old.$k -and "$($old.$k)" -ne '') { $cfg[$k] = "$($old.$k)" }
        }
    } catch {}
}
if ($Code -and $Code -ne ('__' + 'CODE__')) {
    # new enrollment code: re-enroll from scratch
    $cfg.code = $Code
    $cfg.host_id = ''
    $cfg.credential = ''
}

# --- ensure Windows-MCP (desktop tools) is installed and running ---
function Test-WindowsMcp {
    try {
        $tcp = New-Object Net.Sockets.TcpClient
        $tcp.Connect('127.0.0.1', 8765)
        $tcp.Close()
        return $true
    } catch { return $false }
}
$baseUrl = $ClientUrl -replace '/client\.ps1$', ''
$exePath = Join-Path $BaseDir 'windows-mcp.exe'
$managedTask = Get-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
# Migrate installer-managed installs to the single-file exe; leave a
# foreign/pre-existing Windows-MCP (no managed task) untouched.
$needInstall = -not (Test-WindowsMcp)
$needMigrate = (Test-WindowsMcp) -and $managedTask -and -not (Test-Path $exePath)
if ((Test-WindowsMcp) -and -not $needMigrate) {
    Write-Host 'Windows-MCP already running on 127.0.0.1:8765'
    if (-not $cfg.windows_mcp_auth) {
        foreach ($existingKey in @(
            (Join-Path $env:USERPROFILE '.windows-mcp\auth-key.txt'),
            'C:\ProgramData\Muse\mcp-auth-key.txt',
            (Join-Path $BaseDir 'windows-mcp-auth.txt'))) {
            if (Test-Path $existingKey) {
                $cfg.windows_mcp_auth = (Get-Content $existingKey -Raw).Trim()
                break
            }
        }
    }
} else {
    if ($needMigrate) { Write-Host 'Migrating Windows-MCP to single-file exe...' }
    else { Write-Host 'Windows-MCP not found, installing single-file exe...' }
    $wmcpExe = $null
    $wmcpVersion = '0.9.1'
    try {
        $manifest = Invoke-RestMethod "$baseUrl/downloads/manifest.json" -TimeoutSec 20
        if ($manifest.windows_mcp_exe) {
            $tmpExe = "$exePath.download"
            Invoke-WebRequest "$baseUrl/downloads/windows-mcp.exe" -OutFile $tmpExe -UseBasicParsing -TimeoutSec 600
            if ($manifest.windows_mcp_exe_sha256 -and
                (Get-FileHash $tmpExe -Algorithm SHA256).Hash.ToLower() -ne $manifest.windows_mcp_exe_sha256) {
                throw 'exe hash mismatch'
            }
            if ($needMigrate) {
                Stop-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
                Get-Process windows-mcp -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
                Start-Sleep -Seconds 2
            }
            Move-Item $tmpExe $exePath -Force
            $wmcpExe = $exePath
            if ($manifest.windows_mcp_exe_version) { $wmcpVersion = $manifest.windows_mcp_exe_version }
        }
    } catch {
        Write-Host "exe download failed ($($_.Exception.Message)), falling back to uv + wheel"
    }
    if (-not $wmcpExe) {
        $uv = Join-Path $env:USERPROFILE '.local\bin\uv.exe'
        if (-not (Test-Path $uv)) {
            Invoke-RestMethod https://astral.sh/uv/install.ps1 | Invoke-Expression
        }
        if (-not (Test-Path $uv)) { $uv = 'uv' }
        $wheelName = 'windows_mcp-0.9.1-py3-none-any.whl'
        $wheelPath = Join-Path $BaseDir $wheelName
        try {
            Invoke-WebRequest -Uri "$baseUrl/downloads/$wheelName" `
                -OutFile $wheelPath -UseBasicParsing
            & $uv tool install --python 3.12 $wheelPath
            if ($LASTEXITCODE -ne 0) { throw "uv install wheel failed ($LASTEXITCODE)" }
        } catch {
            Write-Host "gateway download failed, falling back to PyPI: $($_.Exception.Message)"
            & $uv tool install --python 3.12 windows-mcp
            if ($LASTEXITCODE -ne 0) { Write-Host "uv install from PyPI failed ($LASTEXITCODE)" -ForegroundColor Yellow }
        }
        $uvExe = Join-Path $env:USERPROFILE '.local\bin\windows-mcp.exe'
        if (Test-Path $uvExe) { $wmcpExe = $uvExe }
    }
    if (-not $wmcpExe) {
        Write-Host 'windows-mcp install failed; desktop tools unavailable' -ForegroundColor Yellow
    } else {
        $keyFile = Join-Path $BaseDir 'windows-mcp-auth.txt'
        if (Test-Path $keyFile) {
            $wmcpKey = (Get-Content $keyFile -Raw).Trim()
        } elseif ($cfg.windows_mcp_auth) {
            $wmcpKey = $cfg.windows_mcp_auth
            Set-Content -Path $keyFile -Value $wmcpKey -Encoding ascii -NoNewline
        } else {
            $bytes = New-Object byte[] 32
            [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
            $wmcpKey = [Convert]::ToBase64String($bytes).Replace('+','-').Replace('/','_').TrimEnd('=')
            Set-Content -Path $keyFile -Value $wmcpKey -Encoding ascii -NoNewline
        }
        $cfg.windows_mcp_auth = $wmcpKey
        $bat = Join-Path $BaseDir 'windows-mcp-start.bat'
        $logFile = Join-Path $BaseDir 'windows-mcp.log'
        $batContent = @"
@echo off
set /p WINDOWS_MCP_AUTH_KEY=<"$keyFile"
set DO_NOT_TRACK=1
set WINDOWS_MCP_CONTROL=0
set POSTHOG_DISABLED=1
"$wmcpExe" serve --transport streamable-http --host 127.0.0.1 --port 8765 --stateless-http --exclude-tools PowerShell,FileSystem,Registry >> "$logFile" 2>&1
"@
        Set-Content -Path $bat -Value $batContent -Encoding ascii
        $wmcpVbs = Join-Path $BaseDir 'windows-mcp-launch.vbs'
        @"
Set sh = CreateObject("WScript.Shell")
sh.Run Chr(34) & "$bat" & Chr(34), 0, True
"@ | Set-Content $wmcpVbs -Encoding ascii
        $wmcpAction = New-ScheduledTaskAction -Execute 'wscript.exe' -Argument "`"$wmcpVbs`""
        $wmcpTrigger = New-ScheduledTaskTrigger -AtLogOn -User $CurrentUser
        $wmcpSettings = New-ScheduledTaskSettingsSet `
            -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
            -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
            -ExecutionTimeLimit ([TimeSpan]::Zero) `
            -MultipleInstances IgnoreNew -StartWhenAvailable
        $wmcpPrincipal = New-ScheduledTaskPrincipal -UserId $CurrentUser `
            -LogonType Interactive -RunLevel Limited
        Register-ScheduledTask -TaskName 'McpGatewayWindowsMCP' `
            -Action $wmcpAction -Trigger $wmcpTrigger -Settings $wmcpSettings `
            -Principal $wmcpPrincipal -Force | Out-Null
        Start-ScheduledTask -TaskName 'McpGatewayWindowsMCP'
        $wmcpDeadline = (Get-Date).AddSeconds(90)
        while ((Get-Date) -lt $wmcpDeadline -and -not (Test-WindowsMcp)) {
            Start-Sleep -Seconds 3
        }
        if (Test-WindowsMcp) {
            Set-Content (Join-Path $BaseDir 'wmcp-version.txt') $wmcpVersion -Encoding ascii -NoNewline
            Write-Host 'Windows-MCP installed and running on 127.0.0.1:8765' -ForegroundColor Green
        } else {
            Write-Host "Windows-MCP installed but not listening yet; check $logFile" -ForegroundColor Yellow
        }
    }
}
$cfg | ConvertTo-Json -Depth 5 | Set-Content -Path $ConfigPath -Encoding UTF8

# --- register logon task: hidden, restart on failure, no time limit,
#     runs on battery. Launch via wscript.exe: powershell.exe with
#     -WindowStyle Hidden can still leave a blank console window, and
#     closing it kills the agent. ---
$launcher = Join-Path $BaseDir 'launch.vbs'
@"
Set sh = CreateObject("WScript.Shell")
rc = sh.Run("powershell.exe -WindowStyle Hidden -NoProfile -NonInteractive -ExecutionPolicy Bypass -File ""$AgentPath""", 0, True)
WScript.Quit rc
"@ | Set-Content -Path $launcher -Encoding ascii
$action = New-ScheduledTaskAction -Execute 'wscript.exe' `
    -Argument "`"$launcher`""
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $CurrentUser
$settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries `
    -DontStopIfGoingOnBatteries `
    -RestartCount 999 `
    -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero) `
    -MultipleInstances IgnoreNew `
    -StartWhenAvailable
$taskPrincipal = New-ScheduledTaskPrincipal -UserId $CurrentUser `
    -LogonType Interactive -RunLevel Limited

Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger `
    -Settings $settings -Principal $taskPrincipal -Force | Out-Null
Write-Host "scheduled task '$TaskName' registered (AtLogOn, $CurrentUser, hidden)"

# --- start now and wait up to 30s for hello_ok / enrolled in the log ---
$logOffset = 0
if (Test-Path $LogPath) { $logOffset = (Get-Item $LogPath).Length }
Start-ScheduledTask -TaskName $TaskName

$deadline = (Get-Date).AddSeconds(30)
$ok = $false
while ((Get-Date) -lt $deadline) {
    Start-Sleep -Seconds 2
    if (Test-Path $LogPath) {
        try {
            $fs = [IO.File]::Open($LogPath, 'Open', 'Read', 'ReadWrite')
            try {
                if ($fs.Length -lt $logOffset) { $logOffset = 0 }
                [void]$fs.Seek($logOffset, 'Begin')
                $reader = New-Object IO.StreamReader($fs, [Text.Encoding]::UTF8)
                $newText = $reader.ReadToEnd()
            } finally { $fs.Close() }
            if ($newText -match 'hello_ok|enrolled') { $ok = $true; break }
        } catch {}
    }
}

if ($ok) {
    Write-Host 'McpGatewayAgent connected successfully (hello_ok/enrolled in log).' -ForegroundColor Green
    exit 0
} else {
    Write-Host "Agent started but no hello_ok/enrolled within 30s. Check log: $LogPath" -ForegroundColor Yellow
    if (Test-Path $LogPath) { Get-Content $LogPath -Tail 10 }
    exit 1
}
