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

