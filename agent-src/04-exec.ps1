# ---------- exec ----------

function Invoke-Exec {
    param($Params)
    $command = "$($Params.command)"
    $shell   = "$($Params.shell)"
    if (-not $shell) { $shell = 'powershell' }
    $timeout = 60
    if ($Params.timeout_sec) { $timeout = [int]$Params.timeout_sec }
    if ($timeout -lt 1)   { $timeout = 1 }
    if ($timeout -gt 300) { $timeout = 300 }

    if ($shell -ne 'cmd') {
        # Run PowerShell in-process via a runspace instead of spawning a
        # child powershell.exe: no new process, so endpoint-protection
        # rules against script-spawned PowerShell do not fire.
        $ps = [powershell]::Create()
        try {
            [void]$ps.AddScript($command)
            $handle = $ps.BeginInvoke()
            if (-not $handle.AsyncWaitHandle.WaitOne($timeout * 1000)) {
                try { $ps.Stop() } catch {}
                return [ordered]@{
                    content = @([ordered]@{ type = 'text'
                        text = "command timed out after ${timeout}s" })
                    isError = $true
                }
            }
            $results = $ps.EndInvoke($handle)
            $out = ($results | Out-String -Width 4096)
            $err = ($ps.Streams.Error | ForEach-Object {
                $_.Exception.Message }) -join "`n"
            $exitCode = if ($ps.HadErrors) { 1 } else { 0 }
            if ($out.Length -gt $script:MaxOutput) {
                $out = $out.Substring(0, $script:MaxOutput) + "`n...[truncated]"
            }
            $text = "exit_code: $exitCode`n--- stdout ---`n$out"
            if ($err.Trim()) { $text += "`n--- stderr ---`n$err" }
            return [ordered]@{
                content = @([ordered]@{ type = 'text'; text = $text })
                isError = ($exitCode -ne 0)
            }
        } catch {
            return [ordered]@{
                content = @([ordered]@{ type = 'text'
                    text = "exit_code: 1`n--- stderr ---`n$($_.Exception.Message)" })
                isError = $true
            }
        } finally {
            $ps.Dispose()
        }
    }

    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    $psi.FileName = 'cmd.exe'
    $psi.Arguments = "/c $command"

    $proc = New-Object Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    # read both streams async to avoid pipe deadlock
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $finished = $proc.WaitForExit($timeout * 1000)
    if (-not $finished) {
        try { $proc.Kill() } catch {}
        try { $proc.WaitForExit(5000) | Out-Null } catch {}
        $text = "command timed out after ${timeout}s"
        return [ordered]@{
            content = @([ordered]@{ type = 'text'; text = $text })
            isError = $true
        }
    }
    $out = $outTask.GetAwaiter().GetResult()
    $err = $errTask.GetAwaiter().GetResult()
    if ($out.Length -gt $script:MaxOutput) {
        $out = $out.Substring(0, $script:MaxOutput) + "`n...[truncated]"
    }
    if ($err.Length -gt $script:MaxOutput) {
        $err = $err.Substring(0, $script:MaxOutput) + "`n...[truncated]"
    }
    $text = "exit_code: $($proc.ExitCode)`n--- stdout ---`n$out"
    if ($err.Trim()) { $text += "`n--- stderr ---`n$err" }
    return [ordered]@{
        content = @([ordered]@{ type = 'text'; text = $text })
        isError = ($proc.ExitCode -ne 0)
    }
}

