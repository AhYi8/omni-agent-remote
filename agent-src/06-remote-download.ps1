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
