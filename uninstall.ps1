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

# 2a) Stop and remove the SYSTEM lock-screen helper task.
try { Stop-ScheduledTask -TaskName 'McpGatewaySecureDesktop' -ErrorAction SilentlyContinue } catch {}
try { Unregister-ScheduledTask -TaskName 'McpGatewaySecureDesktop' -Confirm:$false -ErrorAction SilentlyContinue } catch {}
Get-Process secure-helper -ErrorAction SilentlyContinue |
    ForEach-Object { try { Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue } catch {} }
$secureDir = Join-Path $env:ProgramFiles 'McpGatewayAgentSecure'
if (Test-Path $secureDir) {
    try { Remove-Item $secureDir -Recurse -Force -ErrorAction SilentlyContinue } catch {}
}
Write-Host 'lock-screen helper task removed'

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
Write-Host 'McpGatewayAgent uninstalled.'
