# 443 relay bridge: ffmpeg publishes RTSP to a loopback listener; this
# runspace forwards those bytes over an independent WSS connection to
# the gateway /remote-tunnel (the RPC channel must not block). Used
# automatically when RTSP 8554 is unreachable (443-only networks).
function Start-RelayTunnel {
    param($Params)
    $state = [hashtable]::Synchronized(@{
        TunnelUrl = "$($Params.tunnel_url)"
        HelloJson = ([ordered]@{
            type = 'tunnel_hello'; session_id = "$($Params.session_id)"
            publish_key = "$($Params.publish_key)"
            path = "$($Params.path)" } | ConvertTo-Json -Compress)
        Ready = $false; Port = 0; Error = ''; Stop = $false
        Listener = $null; Client = $null; Ws = $null })
    $script:TunnelState = $state
    $bridge = {
        param($State)
        try {
            $listener = New-Object Net.Sockets.TcpListener(
                [Net.IPAddress]::Loopback, 0)
            $listener.Start()
            $State.Listener = $listener
            $State.Port = $listener.LocalEndpoint.Port
            $State.Ready = $true
            # Re-accept loop: adaptive tier restart kills ffmpeg, which
            # drops this TCP connection; accept the new ffmpeg and open
            # a fresh tunnel WSS on the same loopback port.
            while (-not $State.Stop) {
            try {
            $client = $listener.AcceptTcpClient()
            $State.Client = $client
            $stream = $client.GetStream()
            # Hello retry: after an adaptive restart the previous
            # tunnel may still be deregistering at the gateway.
            $ws = $null; $reply = ''
            foreach ($try in 1..6) {
            $ws = New-Object System.Net.WebSockets.ClientWebSocket
            $ws.Options.KeepAliveInterval = [TimeSpan]::FromSeconds(30)
            $State.Ws = $ws
            $ws.ConnectAsync((New-Object Uri($State.TunnelUrl)),
                [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
            $hello = [Text.Encoding]::UTF8.GetBytes($State.HelloJson)
            $seg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $hello)
            $ws.SendAsync($seg,
                [System.Net.WebSockets.WebSocketMessageType]::Text, $true,
                [Threading.CancellationToken]::None).GetAwaiter().GetResult() | Out-Null
            $buf = New-Object byte[] 65536
            $seg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $buf)
            $res = $ws.ReceiveAsync($seg,
                [Threading.CancellationToken]::None).GetAwaiter().GetResult()
            $reply = [Text.Encoding]::UTF8.GetString($buf, 0, $res.Count)
            if ($reply -match 'tunnel_ok') { break }
            try { $ws.Dispose() } catch {}
            $ws = $null
            if ($try -eq 6) { throw "tunnel denied: $reply" }
            Start-Sleep -Seconds 2
            }
            $State.Ws = $ws
            $tcpBuf = New-Object byte[] 65536
            $wsBuf = New-Object byte[] 65536
            $tcpTask = $stream.ReadAsync($tcpBuf, 0, $tcpBuf.Length)
            $wsSeg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $wsBuf)
            $wsTask = $ws.ReceiveAsync($wsSeg,
                [Threading.CancellationToken]::None)
            while (-not $State.Stop) {
                $done = [Threading.Tasks.Task]::WaitAny(
                    @($tcpTask, $wsTask), 1000)
                if ($done -lt 0) { continue }
                if ($done -eq 0) {
                    $n = $tcpTask.Result
                    if ($n -le 0) { break }
                    $out = New-Object byte[] $n
                    [Array]::Copy($tcpBuf, $out, $n)
                    $outSeg = New-Object 'System.ArraySegment[byte]' -ArgumentList (, $out)
                    $ws.SendAsync($outSeg,
                        [System.Net.WebSockets.WebSocketMessageType]::Binary,
                        $true, [Threading.CancellationToken]::None
                        ).GetAwaiter().GetResult() | Out-Null
                    $tcpTask = $stream.ReadAsync($tcpBuf, 0, $tcpBuf.Length)
                } else {
                    $r = $wsTask.Result
                    if ($r.MessageType -eq
                        [System.Net.WebSockets.WebSocketMessageType]::Close) {
                        break }
                    if ($r.Count -gt 0) {
                        $stream.Write($wsBuf, 0, $r.Count) }
                    $wsTask = $ws.ReceiveAsync($wsSeg,
                        [Threading.CancellationToken]::None)
                }
            }
            } catch {
                if (-not $State.Stop) {
                    $State.Error = "$($_.Exception.Message)" }
            } finally {
                try { if ($State.Ws) { $State.Ws.Dispose() } } catch {}
                try { if ($State.Client) { $State.Client.Close() } } catch {}
                $State.Ws = $null; $State.Client = $null
            }
            }
        } catch {
            if (-not $State.Stop) { $State.Error = "$($_.Exception.Message)" }
        } finally {
            try { if ($State.Listener) { $State.Listener.Stop() } } catch {}
        }
    }
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript($bridge).AddArgument($state)
    $state.PowerShell = $ps
    $state.Async = $ps.BeginInvoke()
    $deadline = (Get-Date).AddSeconds(10)
    while (-not $state.Ready -and -not $state.Error -and
           (Get-Date) -lt $deadline) { Start-Sleep -Milliseconds 100 }
    if (-not $state.Ready) {
        throw "relay tunnel failed to start: $($state.Error)" }
    return $state
}

function Stop-RelayTunnel {
    $state = $script:TunnelState
    if (-not $state) { return }
    $script:TunnelState = $null
    $state.Stop = $true
    try { if ($state.Ws) { $state.Ws.Dispose() } } catch {}
    try { if ($state.Client) { $state.Client.Close() } } catch {}
    try { if ($state.Listener) { $state.Listener.Stop() } } catch {}
}


