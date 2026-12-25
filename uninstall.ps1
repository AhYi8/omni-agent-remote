# McpGatewayAgent uninstaller. Run as administrator:
#   irm 'https://<gateway>/uninstall.ps1' | iex
$ErrorActionPreference = 'Continue'
try {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $pr = New-Object Security.Principal.WindowsPrincipal($id)
    if (-not $pr.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Write-Host 'Please run the uninstaller as administrator.' -ForegroundColor Yellow
        exit 1
    }
} catch {}
$dir = Join-Path $env:ProgramData 'McpGatewayAgent'
$cfgPath = Join-Path $dir 'config.json'

# 1) Tell the gateway to revoke this host (best effort)
try {
    if (Test-Path $cfgPath) {
        $cfg = Get-Content $cfgPath -Raw | ConvertFrom-Json
        if ($cfg.host_id -and $cfg.credential) {
            $body = @{ host_id = $cfg.host_id; credential = $cfg.credential } |
                ConvertTo-Json
            Invoke-RestMethod -Method Post -Uri '__SERVER_HTTPS__/api/host/unregister' `
                -ContentType 'application/json' -Body $body -TimeoutSec 15 | Out-Null
            Write-Host 'host unregistered from gateway'
        }
    }
} catch {
    Write-Host "unregister failed (continuing local cleanup): $($_.Exception.Message)"
}

# 2) Stop and remove the scheduled task
try { Stop-ScheduledTask -TaskName 'McpGatewayAgent' -ErrorAction SilentlyContinue } catch {}
try { Unregister-ScheduledTask -TaskName 'McpGatewayAgent' -Confirm:$false -ErrorAction SilentlyContinue } catch {}
Write-Host 'scheduled task removed'

# 2a) Stop and remove the SYSTEM lock-screen streamer task.
try { Stop-ScheduledTask -TaskName 'McpGatewaySecureDesktop' -ErrorAction SilentlyContinue } catch {}
try { Unregister-ScheduledTask -TaskName 'McpGatewaySecureDesktop' -Confirm:$false -ErrorAction SilentlyContinue } catch {}
$secureDir = Join-Path $env:ProgramFiles 'McpGatewayAgentSecure'
$securePrefix = $secureDir.TrimEnd('\') + '\'
$userStreamer = Join-Path $dir 'streamer.exe'
$secureCleanupFailed = $false
try {
    Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction Stop |
        Where-Object { $_.CommandLine -like '*McpGatewayAgentSecure\launcher.ps1*' } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue } catch {} }
} catch {
    $secureCleanupFailed = $true
    Write-Host "warning: launcher process query failed: $($_.Exception.Message)" -ForegroundColor Yellow
}
Start-Sleep -Milliseconds 300
try {
    Get-CimInstance Win32_Process -ErrorAction Stop |
        Where-Object {
            $_.Name -in @('streamer.exe', 'secure-helper.exe') -and
            (($_.ExecutablePath -and
              ($_.ExecutablePath -like "$securePrefix*" -or $_.ExecutablePath -ieq $userStreamer)) -or
             $_.CommandLine -like "*$securePrefix*")
        } |
        ForEach-Object { try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue } catch {} }
} catch {
    $secureCleanupFailed = $true
    Write-Host "warning: streamer process query failed: $($_.Exception.Message)" -ForegroundColor Yellow
}
$deadline = (Get-Date).AddSeconds(3)
do {
    $left = @()
    try {
        $left = @(Get-CimInstance Win32_Process -ErrorAction Stop | Where-Object {
            ($_.Name -eq 'powershell.exe' -and
             $_.CommandLine -like '*McpGatewayAgentSecure\launcher.ps1*') -or
            ($_.Name -in @('streamer.exe', 'secure-helper.exe') -and
             (($_.ExecutablePath -and
               ($_.ExecutablePath -like "$securePrefix*" -or $_.ExecutablePath -ieq $userStreamer)) -or
              $_.CommandLine -like "*$securePrefix*"))
        })
    } catch {
        $secureCleanupFailed = $true
        Write-Host "warning: could not verify residual lock-screen processes: $($_.Exception.Message)" -ForegroundColor Yellow
        break
    }
    if ($left.Count -eq 0) { break }
    Start-Sleep -Milliseconds 250
} while ((Get-Date) -lt $deadline)
if ($left.Count -gt 0) {
    $secureCleanupFailed = $true
    Write-Host "warning: lock-screen processes still running (PIDs: $($left.ProcessId -join ', '))" -ForegroundColor Yellow
}
if (Test-Path -LiteralPath $secureDir) {
    for ($i = 0; $i -lt 5 -and (Test-Path -LiteralPath $secureDir); $i++) {
        try { Remove-Item -LiteralPath $secureDir -Recurse -Force -ErrorAction SilentlyContinue } catch {}
        if (Test-Path -LiteralPath $secureDir) { Start-Sleep -Milliseconds 300 }
    }
}
if (Test-Path -LiteralPath $secureDir) {
    $secureCleanupFailed = $true
    Write-Host "warning: lock-screen directory still exists: $secureDir" -ForegroundColor Yellow
}
if (-not $secureCleanupFailed) {
    Write-Host 'lock-screen streamer mode task removed'
}

# 2b) Remove the Windows-MCP task if our installer created it
$ourWmcp = Get-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue
if ($ourWmcp) {
    try { Stop-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -ErrorAction SilentlyContinue } catch {}
    try { Unregister-ScheduledTask -TaskName 'McpGatewayWindowsMCP' -Confirm:$false -ErrorAction SilentlyContinue } catch {}
    Get-Process windows-mcp -ErrorAction SilentlyContinue |
        ForEach-Object { try { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue } catch {} }
    Write-Host 'Windows-MCP task removed (uv/windows-mcp package left in place)'
}

# 3) Kill any running agent process
Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" -ErrorAction SilentlyContinue |
    Where-Object { $_.CommandLine -like '*McpGatewayAgent*agent.ps1*' } |
    ForEach-Object {
        try { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue } catch {}
    }
Start-Sleep -Seconds 1

# 4) Remove files
if (Test-Path $dir) {
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
}
if (Test-Path $dir) {
    Write-Host "some files remain in $dir (in use?); delete manually after reboot"
} else {
    Write-Host "removed $dir"
}
if ($secureCleanupFailed) {
    Write-Host 'McpGatewayAgent uninstall completed with lock-screen cleanup failures.' -ForegroundColor Yellow
    exit 1
}
Write-Host 'McpGatewayAgent uninstalled.'
