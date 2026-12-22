# Which load fills Tokio's blocking pool on Windows: samples the server's
# thread count once a second while oha runs one kind of load at a time.
param(
    [string]$Executable = 'target/x86_64-pc-windows-msvc/release/hamster-wheel.exe',
    [string]$Oha = 'bin/oha.exe',
    [int]$Seconds = 30
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path .).Path -replace '\\', '/'
$work = Join-Path $env:RUNNER_TEMP 'threads'
New-Item -ItemType Directory -Force "$work/site" | Out-Null
Set-Content "$work/site/index.html" ('x' * 22) -NoNewline
Set-Content "$work/site/big.bin" ('y' * 200000) -NoNewline
$w = $work -replace '\\', '/'
@"
[server]
listen = "127.0.0.1:8080"
max_connections = 1024

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/hello"
handler = "php_worker"

[hosts.locations.php]
executable = "$repo/php/8.5/php.exe"
script = "$repo/fixtures/php-worker/worker.php"
workers = 4
queue_capacity = 64

[[hosts.locations]]
path = "/"
handler = "static"
root = "$w/site"
"@ | Set-Content "$work/hamster.toml"
$server = Start-Process -FilePath $Executable -ArgumentList '--config', "$work/hamster.toml" -PassThru -WindowStyle Hidden -RedirectStandardError "$work/err.txt" -RedirectStandardOutput "$work/out.txt"
Start-Sleep -Seconds 3
function Sample([string]$Name, [string[]]$OhaArgs) {
    $job = Start-Job -ScriptBlock { param($oha, $a) & $oha @a } -ArgumentList (Resolve-Path $Oha).Path, (@('-z', "$($Seconds)s", '--no-tui', '--output-format', 'json') + $OhaArgs)
    $counts = @()
    for ($i = 0; $i -lt $Seconds; $i++) {
        Start-Sleep -Seconds 1
        $server.Refresh()
        $counts += $server.Threads.Count
    }
    $out = Receive-Job $job -Wait | Out-String
    Remove-Job $job
    $rps = 0
    try { $rps = [math]::Round(($out | ConvertFrom-Json).summary.requestsPerSec) } catch {}
    $s = $counts | Sort-Object
    Write-Output ("{0,-28} rps {1,7}  threads min {2,4} median {3,4} max {4,4}" -f $Name, $rps, $s[0], $s[[int]($s.Count / 2)], $s[-1])
    # Let idle blocking threads retire (Tokio keeps them 10 s).
    Start-Sleep -Seconds 15
    $server.Refresh()
    Write-Output ("{0,-28} threads after 15 s idle: {1}" -f '', $server.Threads.Count)
}
$server.Refresh(); Write-Output "idle threads: $($server.Threads.Count)"
Sample 'static 22 B C16' @('-c', '16', 'http://127.0.0.1:8080/index.html')
Sample 'static 200 KB C16 (streamed)' @('-c', '16', 'http://127.0.0.1:8080/big.bin')
Sample 'php hello C8' @('-c', '8', 'http://127.0.0.1:8080/hello')
Sample 'php hello C32' @('-c', '32', 'http://127.0.0.1:8080/hello')
Stop-Process -Id $server.Id
