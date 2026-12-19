# Claude Code's status line on Windows: the same as quota-statusline ( Mac, Linux ) - draws one line, and keeps the
# rate limits Claude Code passes it in %USERPROFILE%\.claude\quota-now.json ( atomically ) for quota-poller and
# quota-hook.
#
# %USERPROFILE%\.claude\settings.json: "statusLine": { "type": "command",
#   "command": "powershell -NoProfile -ExecutionPolicy Bypass -File C:\\path\\to\\task-graph-mcp\\quota\\quota-statusline.ps1" }
# The pool's state comes from $env:QUOTA_STATUS_FILE, else status.json in $env:TASK_GRAPH_QUOTA_DIR, if either is set.
$ErrorActionPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$raw = [Console]::In.ReadToEnd()
try { $d = $raw | ConvertFrom-Json } catch { 'status: bad input'; exit 0 }

$rl = $d.rate_limits
if ($rl -and ($rl.five_hour -or $rl.seven_day)) {
    $rec = [ordered]@{
        written_at     = [int][double]::Parse((Get-Date -UFormat %s))
        host           = $env:COMPUTERNAME.ToLower()
        session_id     = $d.session_id
        claude_version = $d.version
        rate_limits    = $rl
    }
    $path = if ($env:QUOTA_NOW_FILE) { $env:QUOTA_NOW_FILE } else { Join-Path $env:USERPROFILE '.claude\quota-now.json' }
    $tmp = "$path.$PID.tmp"
    $json = $rec | ConvertTo-Json -Depth 6 -Compress
    [System.IO.File]::WriteAllText($tmp, $json, (New-Object System.Text.UTF8Encoding $false))
    Move-Item -Force $tmp $path
}

$parts = @()
if ($d.model.display_name) { $parts += $d.model.display_name }
$cwd = if ($d.workspace.current_dir) { $d.workspace.current_dir } else { $d.cwd }
if ($cwd) { $parts += (Split-Path -Leaf $cwd) }
foreach ($k in @(@('five_hour', '5h', 'HH:mm'), @('seven_day', 'wk', 'ddd HH:mm'))) {
    $w = $rl.($k[0])
    if ($w -and $null -ne $w.used_percentage) {
        $left = 100 - [double]$w.used_percentage
        $when = if ($w.resets_at) { [DateTimeOffset]::FromUnixTimeSeconds([int64]$w.resets_at).LocalDateTime.ToString($k[2]) } else { '?' }
        $parts += ('{0} {1:N0}% left ({2})' -f $k[1], $left, $when)
    }
}
if ($null -ne $d.context_window.used_percentage) { $parts += ('ctx {0:N0}%' -f [double]$d.context_window.used_percentage) }
$status = if ($env:QUOTA_STATUS_FILE) { $env:QUOTA_STATUS_FILE } elseif ($env:TASK_GRAPH_QUOTA_DIR) { Join-Path $env:TASK_GRAPH_QUOTA_DIR 'status.json' } else { '' }
if ($status -and (Test-Path $status)) {
    $st = (Get-Content -Raw $status | ConvertFrom-Json).pools.claude.state
    if ($st -and $st -ne 'OK') { $parts += "quota: $st" }
}
$parts -join ' | '
