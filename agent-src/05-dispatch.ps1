# ---------- request dispatch ----------

function Get-Services {
    $svcs = @()
    if (Test-Dsh) { $svcs += 'dsh' }
    return $svcs
}
function Test-Dsh {
    # dsh-webapi present and key configured?
    $cfg = $script:Config
    if (-not $cfg -or -not $cfg.dsh_api_key) { return $false }
    try {
        $req = [Net.HttpWebRequest]::Create("$($cfg.dsh_url)/api/v1/system/status")
        $req.Timeout = 3000
        $req.Headers.Add('X-API-Key', $cfg.dsh_api_key)
        $resp = $req.GetResponse()
        $resp.Close()
        return $true
    } catch { return $false }
}

function Cleanup-DshJobs {
    if (-not $script:DshJobs) { return }
    for ($i = $script:DshJobs.Count - 1; $i -ge 0; $i--) {
        $j = $script:DshJobs[$i]
        if ($j.ar.IsCompleted) {
            try { [void]$j.ps.EndInvoke($j.ar) } catch {}
            try { $j.ps.Dispose() } catch {}
            try { $j.rs.Dispose() } catch {}
            $script:DshJobs.RemoveAt($i)
        }
    }
}

function Start-DshPromptAsync {
    param(
        [string]$Url,
        [string]$ApiKey,
        [string]$Body,
        [string]$SessionId,
        [string]$JobId,
        [string]$LogPath
    )
    # Run in an isolated runspace with no reference to the WebSocket or
    # $script:* state so heartbeats and concurrent RPCs are never blocked
    # and responses can never interleave on the shared connection.
    Cleanup-DshJobs
    $rs = [runspacefactory]::CreateRunspace()
    $rs.Open()
    $ps = [powershell]::Create()
    $ps.Runspace = $rs
    [void]$ps.AddScript({
        param($u, $k, $b, $sid, $jid, $lp)
        $writeLine = {
            param([string]$msg)
            try {
                $line = '{0} {1}' -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg
                Add-Content -Path $lp -Value $line -Encoding UTF8
            } catch {}
        }
        try {
            & $writeLine "dsh prompt async started job_id=$jid session_id=$sid"
            $req = [Net.HttpWebRequest]::Create($u)
            $req.Method = 'POST'
            $req.Timeout = 300000
            $req.ReadWriteTimeout = 300000
            $req.Headers.Add('X-API-Key', $k)
            $bytes = [Text.Encoding]::UTF8.GetBytes($b)
            $req.ContentType = 'application/json'
            $req.ContentLength = $bytes.Length
            $stream = $req.GetRequestStream()
            $stream.Write($bytes, 0, $bytes.Length)
            $stream.Close()
            $resp = $req.GetResponse()
            $reader = New-Object IO.StreamReader($resp.GetResponseStream())
            [void]$reader.ReadToEnd()
            $reader.Close()
            $resp.Close()
            & $writeLine "dsh prompt async done job_id=$jid session_id=$sid"
        } catch {
            & $writeLine "dsh prompt async failed job_id=$jid session_id=$sid err=$($_.Exception.Message)"
        }
    }).AddArgument($Url).AddArgument($ApiKey).AddArgument($Body).AddArgument($SessionId).AddArgument($JobId).AddArgument($LogPath)
    $ar = $ps.BeginInvoke()
    $script:DshJobs.Add([pscustomobject]@{
        ps = $ps; rs = $rs; ar = $ar; job_id = $JobId
    })
}

function Invoke-Dsh {
    param($Params)
    $cfg = $script:Config
    if (-not $cfg.dsh_api_key) { throw 'dsh_api_key not configured on this PC' }
    $action = "$($Params.action)"
    $sid = [Uri]::EscapeDataString("$($Params.session_id)")
    $wid = [Uri]::EscapeDataString("$($Params.workspace_id)")
    $limit = 50
    if ($Params.limit) { $limit = [int]$Params.limit }
    $path = $null; $method = 'GET'; $body = $null; $timeout = 60
    switch ($action) {
        'status'     { $path = '/api/v1/system/status' }
        'workspaces' { $path = '/api/v1/workspaces' }
        'sessions' {
            $path = '/api/v1/sessions'
            $qs = @()
            if ($wid) { $qs += "workspaceId=$wid" }
            if ($Params.search) {
                $qs += "search=$([Uri]::EscapeDataString("$($Params.search)"))"
            }
            if ($qs.Count) { $path += '?' + ($qs -join '&') }
        }
        'create_session' {
            $path = '/api/v1/sessions'; $method = 'POST'
            $obj = @{}
            if ($wid) { $obj.workspaceId = $wid }
            if ($Params.title) { $obj.title = "$($Params.title)" }
            $body = $obj | ConvertTo-Json
        }
        'create_workspace' {
            if (-not $Params.path) { throw 'path required for create_workspace' }
            $path = '/api/v1/workspaces'; $method = 'POST'
            $obj = @{ path = "$($Params.path)" }
            if ($Params.title) { $obj.title = "$($Params.title)" }
            $body = $obj | ConvertTo-Json
        }
        'delete_session' {
            if (-not $sid) { throw 'session_id required for delete_session' }
            $path = "/api/v1/sessions/$sid"; $method = 'DELETE'
        }
        'questions' {
            if (-not $sid) { throw 'session_id required for questions' }
            $path = "/api/v1/sessions/$sid/questions"
        }
        'todos' {
            if (-not $sid) { throw 'session_id required for todos' }
            $path = "/api/v1/sessions/$sid/todos"
        }
        'stats' {
            if (-not $sid) { throw 'session_id required for stats' }
            $path = "/api/v1/sessions/$sid/stats"
        }
        'read' {
            if (-not $sid) { throw 'session_id required for read' }
            $path = "/api/v1/sessions/$sid/history?limit=$limit"
        }
        'prompt' {
            if (-not $sid) { throw 'session_id required for prompt' }
            if (-not $Params.message) { throw 'message required for prompt' }
            $jobId = [guid]::NewGuid().ToString('N').Substring(0, 8)
            $url = "$($cfg.dsh_url)/api/v1/sessions/$sid/prompt-stream"
            $body = @{ prompt = "$($Params.message)" } | ConvertTo-Json -Compress
            Start-DshPromptAsync -Url $url -ApiKey "$($cfg.dsh_api_key)" -Body $body -SessionId "$($Params.session_id)" -JobId $jobId -LogPath $script:LogPath
            $reply = [ordered]@{
                ok = $true
                status = 'accepted'
                async = $true
                job_id = $jobId
                session_id = "$($Params.session_id)"
                message = 'Task dispatched to DSH asynchronously. Use dsh action=read/stats/todos to check progress.'
            } | ConvertTo-Json -Compress
            return [ordered]@{
                content = @([ordered]@{ type = 'text'; text = $reply })
                isError = $false
            }
        }
        default { throw "unknown dsh action: $action" }
    }
    $req = [Net.HttpWebRequest]::Create("$($cfg.dsh_url)$path")
    $req.Method = $method
    $req.Timeout = $timeout * 1000
    $req.Headers.Add('X-API-Key', $cfg.dsh_api_key)
    if ($body) {
        $bytes = [Text.Encoding]::UTF8.GetBytes($body)
        $req.ContentType = 'application/json'
        $req.ContentLength = $bytes.Length
        $stream = $req.GetRequestStream()
        $stream.Write($bytes, 0, $bytes.Length)
        $stream.Close()
    }
    $resp = $req.GetResponse()
    $reader = New-Object IO.StreamReader($resp.GetResponseStream())
    $text = $reader.ReadToEnd()
    $reader.Close(); $resp.Close()
    if ($action -eq 'sessions' -and $Params.limit) {
        try {
            $parsed = $text | ConvertFrom-Json
            if ($parsed.data -and $parsed.data.Count -gt $limit) {
                $parsed.data = @($parsed.data | Select-Object -First $limit)
                $text = $parsed | ConvertTo-Json -Depth 10 -Compress
            }
        } catch {}
    }
    if ($text.Length -gt 200000) {
        $text = $text.Substring(0, 200000) + "`n...[truncated]"
    }
    return [ordered]@{
        content = @([ordered]@{ type = 'text'; text = $text })
        isError = $false
    }
}

function Handle-Request {
    param($Ws, $Msg)
    $id = $Msg.id
    $script:ActiveWs = $Ws
    try {
        switch ("$($Msg.method)") {
            'ping' {
                $result = [ordered]@{ pong = $true }
            }
            'tools_list' {
                $result = Invoke-McpWithRetry 'tools/list' ([ordered]@{})
            }
            'mcp_call' {
                $args = $Msg.params.arguments
                if ($null -eq $args) { $args = [ordered]@{} }
                $params = [ordered]@{ name = "$($Msg.params.name)"; arguments = $args }
                $result = Invoke-McpWithRetry 'tools/call' $params
            }
            'exec' {
                $result = Invoke-Exec $Msg.params
            }
            'dsh_call' {
                $result = Invoke-Dsh $Msg.params
            }
            'update' {
                $result = Invoke-UpdateCheck $script:Config
            }
            'start_stream' {
                $result = Invoke-StartStream $Msg.params
            }
            'stop_stream' {
                $result = Invoke-StopStream
            }
            'remote_input' {
                $result = Invoke-RemoteInput $Msg.params
            }
            'stream_status' {
                $result = Invoke-StreamStatus
            }
            'stream_feedback' {
                $result = Invoke-StreamFeedback $Msg.params
            }
            'webrtc_offer' {
                $result = Invoke-WebRtcOffer $Msg.params
            }
            'stream_set' {
                $result = Invoke-StreamSet $Msg.params
            }
            'get_config' {
                $c = $script:Config
                $mask = { param($v) if ($v) { '********' } else { '' } }
                $result = [ordered]@{
                    server = "$($c.server)"; host_id = "$($c.host_id)"
                    credential = (& $mask "$($c.credential)")
                    windows_mcp_url = "$($c.windows_mcp_url)"
                    windows_mcp_auth = (& $mask "$($c.windows_mcp_auth)")
                    dsh_url = "$($c.dsh_url)"
                    dsh_api_key = (& $mask "$($c.dsh_api_key)")
                    services = @(Get-Services)
                    client_version = $script:ClientVersion
                }
            }
            'set_config' {
                $c = $script:Config
                foreach ($k in 'dsh_api_key','dsh_url','windows_mcp_url','windows_mcp_auth') {
                    if ($null -ne $Msg.params.$k) {
$c[$k] = "$($Msg.params.$k)"
                    }
                }
                Save-Config
                Write-Log "config updated via admin; services: $((Get-Services) -join ',')"
                $result = [ordered]@{ ok = $true; services = @(Get-Services) }
            }
            'file_write' {
                $path = "$($Msg.params.path)"
                $bytes = [Convert]::FromBase64String("$($Msg.params.content_base64)")
                $dir = Split-Path -Parent $path
                if ($dir -and -not (Test-Path $dir)) {
                    New-Item -ItemType Directory -Path $dir -Force | Out-Null
                }
                [IO.File]::WriteAllBytes($path, $bytes)
                $result = [ordered]@{ path = $path; size = $bytes.Length }
            }
            'file_read' {
                $path = "$($Msg.params.path)"
                $fi = Get-Item -LiteralPath $path
                if ($fi.Length -gt 10485760) { throw "file too large (max 10MB)" }
                $bytes = [IO.File]::ReadAllBytes($path)
                if ($bytes.Length -gt 10485760) { throw 'file too large (max 10MB)' }
                $result = [ordered]@{
                    path = $path; size = $bytes.Length
                    content_base64 = [Convert]::ToBase64String($bytes)
                }
            }
            default {
                throw "unknown method: $($Msg.method)"
            }
        }
        Send-Json $Ws ([ordered]@{
            type = 'res'; id = $id; ok = $true; result = $result
        })
    } catch {
        Write-Log "request $($Msg.method) failed: $($_.Exception.Message)"
        try {
            Send-Json $Ws ([ordered]@{
                type = 'res'; id = $id; ok = $false
                error = "$($_.Exception.Message)"
            })
        } catch {}
    }
}


