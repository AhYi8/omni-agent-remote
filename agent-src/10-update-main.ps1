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
