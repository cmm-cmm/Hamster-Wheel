# A/B of two release builds on the PHP worker path on Windows: 4 workers,
# /hello, oha at C1, C8 and C32, base and head interleaved. Records requests
# per second, p99, the server's CPU per request (PHP's apart) and its thread
# count, sampled once a second. Run from the repository root with php/8.5/php.exe
# and oha present.
param(
    [string]$Base = 'bench-bin/base.exe',
    [string]$Head = 'bench-bin/head.exe',
    [string]$Oha = 'bin/oha.exe',
    [int]$Seconds = 20,
    [int]$Rounds = 3
)
$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path .).Path -replace '\\', '/'
$work = Join-Path $env:RUNNER_TEMP 'php-ab'
New-Item -ItemType Directory -Force $work | Out-Null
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
"@ | Set-Content "$work/hamster.toml"
$ohaPath = (Resolve-Path $Oha).Path

function Run-Cell([string]$Exe, [int]$C) {
    $server = Start-Process -FilePath $Exe -ArgumentList '--config', "$work/hamster.toml" -PassThru -WindowStyle Hidden -RedirectStandardError "$work/err.txt" -RedirectStandardOutput "$work/out.txt"
    try {
        Start-Sleep -Seconds 2
        & $ohaPath -n 2000 -c $C --no-tui 'http://127.0.0.1:8080/hello' | Out-Null
        $php = Get-CimInstance Win32_Process -Filter "ParentProcessId = $($server.Id)" | ForEach-Object { Get-Process -Id $_.ProcessId -ErrorAction SilentlyContinue }
        $server.Refresh()
        $cpu0 = $server.TotalProcessorTime.TotalSeconds
        $php0 = ($php | ForEach-Object { $_.TotalProcessorTime.TotalSeconds } | Measure-Object -Sum).Sum
        $job = Start-Job -ScriptBlock { param($o, $c, $s) & $o -z "$($s)s" -c $c --no-tui --output-format json 'http://127.0.0.1:8080/hello' } -ArgumentList $ohaPath, $C, $Seconds
        $threads = @()
        for ($i = 0; $i -lt $Seconds; $i++) { Start-Sleep -Seconds 1; $server.Refresh(); $threads += $server.Threads.Count }
        $data = (Receive-Job $job -Wait | Out-String) | ConvertFrom-Json
        Remove-Job $job
        $server.Refresh()
        $cpu = $server.TotalProcessorTime.TotalSeconds - $cpu0
        $phpCpu = (($php | ForEach-Object { $_.Refresh(); $_.TotalProcessorTime.TotalSeconds } | Measure-Object -Sum).Sum) - $php0
        $ok = 0; foreach ($p in $data.statusCodeDistribution.PSObject.Properties) { $ok += [int]$p.Value }
        $s = $threads | Sort-Object
        [PSCustomObject]@{
            Rps = $data.summary.requestsPerSec
            P99 = $data.latencyPercentiles.p99 * 1000
            CpuUs = $cpu * 1e6 / [math]::Max($ok, 1)
            PhpUs = $phpCpu * 1e6 / [math]::Max($ok, 1)
            Threads = $s[[int]($s.Count / 2)]
            ThreadsMax = $s[-1]
            Errors = ($data.errorDistribution.PSObject.Properties | Measure-Object).Count
        }
    }
    finally {
        Stop-Process -Id $server.Id -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 2
    }
}

$rows = @()
foreach ($round in 1..$Rounds) {
    foreach ($c in 1, 8, 32) {
        foreach ($build in 'base', 'head') {
            $exe = if ($build -eq 'base') { $Base } else { $Head }
            $r = Run-Cell $exe $c
            $rows += [PSCustomObject]@{ Round = $round; Build = $build; C = $c; Rps = $r.Rps; P99 = $r.P99; CpuUs = $r.CpuUs; PhpUs = $r.PhpUs; Threads = $r.Threads; ThreadsMax = $r.ThreadsMax; Errors = $r.Errors }
            Write-Output ("{0} {1} C{2}: {3:F0} rps, p99 {4:F3} ms, server {5:F1} us/req, php {6:F1} us/req, threads {7} (max {8}), error kinds {9}" -f $round, $build, $c, $r.Rps, $r.P99, $r.CpuUs, $r.PhpUs, $r.Threads, $r.ThreadsMax, $r.Errors)
        }
    }
}
Write-Output '--- medians (head / base) ---'
$med = { param($xs) $s = @($xs | Sort-Object); $s[[int][Math]::Floor(($s.Count - 1) / 2)] }
foreach ($c in 1, 8, 32) {
    $b = $rows | Where-Object { $_.C -eq $c -and $_.Build -eq 'base' }
    $h = $rows | Where-Object { $_.C -eq $c -and $_.Build -eq 'head' }
    Write-Output ("C{0}: base {1:F0} rps p99 {2:F3} srv {3:F1} us php {4:F1} us thr {5} | head {6:F0} rps p99 {7:F3} srv {8:F1} us php {9:F1} us thr {10} | rps x{11:F2} srv cpu x{12:F2}" -f $c,
        (& $med $b.Rps), (& $med $b.P99), (& $med $b.CpuUs), (& $med $b.PhpUs), (& $med $b.Threads),
        (& $med $h.Rps), (& $med $h.P99), (& $med $h.CpuUs), (& $med $h.PhpUs), (& $med $h.Threads),
        ((& $med $h.Rps) / (& $med $b.Rps)), ((& $med $h.CpuUs) / (& $med $b.CpuUs)))
}
$rows | ConvertTo-Json | Set-Content bench-bin/php.json
