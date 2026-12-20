# ---------- Windows-MCP (local JSON-RPC over HTTP) ----------

function Invoke-McpPost {
    param([string]$Body)
    $cfg = $script:Config
    $req = [Net.HttpWebRequest]::Create($cfg.windows_mcp_url)
    $req.Method = 'POST'
    $req.ContentType = 'application/json'
    $req.Accept = 'application/json, text/event-stream'
    $req.Timeout = 180000
    $req.ReadWriteTimeout = 180000
    if ($cfg.windows_mcp_auth) {
        $req.Headers['Authorization'] = "Bearer $($cfg.windows_mcp_auth)"
    }
    if ($script:McpSession) {
        $req.Headers['Mcp-Session-Id'] = $script:McpSession
    }
    $bytes = [Text.Encoding]::UTF8.GetBytes($Body)
    $req.ContentLength = $bytes.Length
    $stream = $req.GetRequestStream()
    try { $stream.Write($bytes, 0, $bytes.Length) } finally { $stream.Close() }

    try {
        $resp = $req.GetResponse()
    } catch [Net.WebException] {
        if ($_.Exception.Response) { $resp = $_.Exception.Response }
        else { throw }
    }
    try {
        $sid = $resp.Headers['Mcp-Session-Id']
        if ($sid) { $script:McpSession = $sid }
        $reader = New-Object IO.StreamReader($resp.GetResponseStream(), [Text.Encoding]::UTF8)
        try { return $reader.ReadToEnd() } finally { $reader.Close() }
    } finally {
        $resp.Close()
    }
}

function Parse-McpResponse {
    param([string]$Text)
    if ([string]::IsNullOrWhiteSpace($Text)) { return $null }
    $trimmed = $Text.TrimStart()
    if ($trimmed.StartsWith('{')) {
        return ($Text | ConvertFrom-Json)
    }
    # SSE: take the last data: line that parses as JSON-RPC
    $found = $null
    foreach ($line in ($Text -split "`r?`n")) {
        if ($line.StartsWith('data:')) {
            $payload = $line.Substring(5).Trim()
            if ($payload) {
                try { $found = $payload | ConvertFrom-Json } catch {}
            }
        }
    }
    return $found
}

function Invoke-McpRpc {
    param([string]$Method, $Params)
    $script:RpcId++
    $payload = [ordered]@{
        jsonrpc = '2.0'
        id      = $script:RpcId
        method  = $Method
        params  = $Params
    }
    $text = Invoke-McpPost ($payload | ConvertTo-Json -Depth 100 -Compress)
    $parsed = Parse-McpResponse $text
    if ($null -eq $parsed) { throw "empty response from windows-mcp for $Method" }
    if ($parsed.PSObject.Properties['error'] -and $parsed.error) {
        throw "windows-mcp error: $($parsed.error | ConvertTo-Json -Depth 10 -Compress)"
    }
    return $parsed.result
}

function Initialize-Mcp {
    $script:McpSession = $null
    $params = [ordered]@{
        protocolVersion = '2025-03-26'
        capabilities    = [ordered]@{}
        clientInfo      = [ordered]@{ name = 'mcp-gateway-agent'; version = '2.0' }
    }
    Invoke-McpRpc 'initialize' $params | Out-Null
    try {
        $note = [ordered]@{ jsonrpc = '2.0'; method = 'notifications/initialized' }
        Invoke-McpPost ($note | ConvertTo-Json -Depth 10 -Compress) | Out-Null
    } catch {}
    $script:McpReady = $true
}

function Invoke-McpWithRetry {
    param([string]$Method, $Params)
    try {
        if (-not $script:McpReady) { Initialize-Mcp }
        return Invoke-McpRpc $Method $Params
    } catch {
        # Retry only idempotent calls; a write tool (Click/Type/...) may
        # already have executed before the response was lost.
        $toolName = if ($Params -and $Params.name) { "$($Params.name)" } else { '' }
        $safe = ($Method -ne 'tools/call') -or $toolName -in @(
            'Snapshot','Screenshot','Scrape','ControlStatus',
            'DisplayInventory','Wait','WaitFor')
        if (-not $safe) {
            $script:McpReady = $false
            throw
        }
        Write-Log "mcp $Method failed ($($_.Exception.Message)), re-initializing"
        $script:McpReady = $false
        Initialize-Mcp
        return Invoke-McpRpc $Method $Params
    }
}

