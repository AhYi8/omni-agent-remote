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

