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

