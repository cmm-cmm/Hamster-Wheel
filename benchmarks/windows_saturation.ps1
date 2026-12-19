<#
.SYNOPSIS
Concurrency sweep with a declared saturation point, for Windows.

.DESCRIPTION
Mirrors benchmarks/linux_saturation.py using the .NET SocketsHttpHandler
closed-loop driver. For each cell, runs rising concurrency levels with
-Runs trials per step, takes the median trial by RPS, and declares:

- peak: highest median RPS of the sweep;
- saturation: lowest concurrency whose median reaches 95% of the peak;
- p50 and p99 at saturation and at the highest concurrency measured.

Outputs one JSON line per step and one summary JSON line per cell.
Port 8080 must be free.
#>
param(
    [ValidateSet('all', 'static', 'static_inline', 'php_w1', 'php_w4')]
    [string[]]$Cells = @('static', 'php_w1', 'php_w4'),
    [int]$Runs = 3,
    [int]$WarmupRequests = 1000,
    [string]$Executable = '.\target\x86_64-pc-windows-msvc\release\hamster-wheel.exe',
    [string]$PhpExecutable = '.\php\8.5\php.exe',
    [string]$OutputPath = ''
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.Net;
using System.Net.Http;
using System.Threading;
using System.Threading.Tasks;

public sealed class SaturationStepOutput
{
    public double Seconds;
    public int Unexpected;
    public int Errors;
    public double[] Milliseconds = Array.Empty<double>();
}

public sealed class SaturationBenchClient : IDisposable
{
    private readonly SocketsHttpHandler handler;
    private readonly HttpClient client;
    private readonly string requestPath;
    private readonly HttpStatusCode expectedStatus;

    public SaturationBenchClient(string url, string requestPath, int expectedStatus, int concurrency)
    {
        handler = new SocketsHttpHandler {
            MaxConnectionsPerServer = concurrency,
            PooledConnectionLifetime = TimeSpan.FromMinutes(10)
        };
        client = new HttpClient(handler) {
            BaseAddress = new Uri(url),
            Timeout = TimeSpan.FromSeconds(30)
        };
        client.DefaultRequestHeaders.Host = "localhost";
        this.requestPath = requestPath;
        this.expectedStatus = (HttpStatusCode)expectedStatus;
    }

    public async Task Warmup(int requests)
    {
        for (int i = 0; i < requests; i++)
        {
            using (HttpResponseMessage response = await client.GetAsync(requestPath, HttpCompletionOption.ResponseContentRead))
            {
                if (response.StatusCode != expectedStatus)
                    throw new InvalidOperationException("Unexpected warm-up status: " + response.StatusCode);
            }
        }
    }

    public async Task<SaturationStepOutput> Run(int requests, int concurrency)
    {
        var milliseconds = new double[requests];
        int next = -1;
        int unexpected = 0;
        int errors = 0;
        var tasks = new Task[concurrency];
        var elapsed = Stopwatch.StartNew();
        for (int worker = 0; worker < concurrency; worker++)
        {
            tasks[worker] = Task.Run(async () => {
                while (true)
                {
                    int index = Interlocked.Increment(ref next);
                    if (index >= requests) break;
                    long started = Stopwatch.GetTimestamp();
                    try
                    {
                        using (HttpResponseMessage response = await client.GetAsync(requestPath, HttpCompletionOption.ResponseContentRead))
                        {
                            if (response.StatusCode != expectedStatus)
                                Interlocked.Increment(ref unexpected);
                        }
                    }
                    catch
                    {
                        Interlocked.Increment(ref errors);
                    }
                    milliseconds[index] = Stopwatch.GetElapsedTime(started).TotalMilliseconds;
                }
            });
        }
        await Task.WhenAll(tasks);
        elapsed.Stop();
        Array.Sort(milliseconds);
        return new SaturationStepOutput {
            Seconds = elapsed.Elapsed.TotalSeconds,
            Unexpected = unexpected,
            Errors = errors,
            Milliseconds = milliseconds
        };
    }

    public void Dispose()
    {
        client.Dispose();
        handler.Dispose();
    }
}
'@

function Get-Percentile([double[]]$Values, [double]$Percentile) {
    if ($Values.Length -eq 0) { return 0.0 }
    $index = [Math]::Floor(($Values.Length - 1) * $Percentile)
    return $Values[$index]
}

function Get-Median([double[]]$Values) {
    $sorted = @($Values | Sort-Object)
    return $sorted[[Math]::Floor($sorted.Count / 2)]
}

function Get-PhpChildren([int]$ParentId) {
    $infos = Get-CimInstance Win32_Process -Filter "ParentProcessId = $ParentId AND Name = 'php.exe'" -ErrorAction SilentlyContinue
    $procs = @()
    foreach ($info in $infos) {
        $p = Get-Process -Id $info.ProcessId -ErrorAction SilentlyContinue
        if ($null -ne $p) { $procs += $p }
    }
    return $procs
}

function Write-JsonLine([hashtable]$Record) {
    $line = $Record | ConvertTo-Json -Compress
    Write-Output $line
    if ($OutputPath -ne '') {
        Add-Content -LiteralPath $OutputPath -Value $line -Encoding utf8
    }
}

$repoRoot = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$binary = (Resolve-Path -LiteralPath $Executable).Path
$publicDir = (Resolve-Path -LiteralPath (Join-Path $repoRoot 'public')).Path
$workerScript = (Resolve-Path -LiteralPath (Join-Path $repoRoot 'fixtures\php-worker\worker.php')).Path

$selected = if ($Cells -contains 'all') {
    @('static', 'static_inline', 'php_w1', 'php_w4')
}
else {
    $Cells
}

$needsPhp = ($selected -contains 'php_w1') -or ($selected -contains 'php_w4')
$phpPath = ''
if ($needsPhp) {
    $phpPath = (Resolve-Path -LiteralPath $PhpExecutable).Path
}

if ($OutputPath -ne '') {
    $outDir = Split-Path -Parent $OutputPath
    if ($outDir -and -not (Test-Path -LiteralPath $outDir)) {
        New-Item -ItemType Directory -Path $outDir -Force | Out-Null
    }
    Set-Content -LiteralPath $OutputPath -Value $null -Encoding utf8
}

$tempDir = Join-Path ([IO.Path]::GetTempPath()) "hamster-win-sat-$PID"
New-Item -ItemType Directory -Path $tempDir -Force | Out-Null

function New-CellConfig([string]$CellName) {
    $path = Join-Path $tempDir "$CellName.toml"
    $toml = switch ($CellName) {
        'static' {
@"
[server]
listen = "127.0.0.1:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = '$publicDir'
"@
        }
        'static_inline' {
@"
[server]
listen = "127.0.0.1:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = '$publicDir'
static_io = "inline"
"@
        }
        'php_w1' {
@"
[server]
listen = "127.0.0.1:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "php_worker"

[hosts.locations.php]
executable = '$phpPath'
script = '$workerScript'
workers = 1
queue_capacity = 64
"@
        }
        'php_w4' {
@"
[server]
listen = "127.0.0.1:8080"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "php_worker"

[hosts.locations.php]
executable = '$phpPath'
script = '$workerScript'
workers = 4
queue_capacity = 64
"@
        }
    }
    Set-Content -LiteralPath $path -Value $toml -Encoding utf8
    return $path
}

function Invoke-Trial([string]$ConfigPath, [string]$RequestPath, [int]$Requests, [int]$Concurrency, [int]$ExpectedWorkers) {
    $server = Start-Process -FilePath $binary -ArgumentList @('--config', $ConfigPath) -PassThru -WindowStyle Hidden
    try {
        $ready = $false
        for ($attempt = 0; $attempt -lt 250; $attempt++) {
            try {
                $probe = [Net.Sockets.TcpClient]::new()
                $probe.Connect('127.0.0.1', 8080)
                $probe.Dispose()
                $ready = $true
                break
            }
            catch {
                if ($server.HasExited) { throw "Server exited early with code $($server.ExitCode)" }
                Start-Sleep -Milliseconds 20
            }
        }
        if (-not $ready) { throw 'Server did not become ready' }

        $phpProcs = @()
        if ($ExpectedWorkers -gt 0) {
            for ($attempt = 0; $attempt -lt 100 -and $phpProcs.Count -lt $ExpectedWorkers; $attempt++) {
                $phpProcs = @(Get-PhpChildren $server.Id)
                if ($phpProcs.Count -lt $ExpectedWorkers) { Start-Sleep -Milliseconds 20 }
            }
        }

        $client = [SaturationBenchClient]::new('http://127.0.0.1:8080', $RequestPath, 200, $Concurrency)
        try {
            $null = $client.Warmup($WarmupRequests).GetAwaiter().GetResult()
            $server.Refresh()
            $serverCpuBefore = $server.TotalProcessorTime.TotalSeconds
            $phpCpuBefore = 0.0
            foreach ($p in $phpProcs) {
                $p.Refresh()
                $phpCpuBefore += $p.TotalProcessorTime.TotalSeconds
            }

            $out = $client.Run($Requests, $Concurrency).GetAwaiter().GetResult()

            $server.Refresh()
            $serverCpuAfter = $server.TotalProcessorTime.TotalSeconds
            $hamsterRssMib = [Math]::Round($server.WorkingSet64 / 1MB, 1)
            $phpCpuAfter = 0.0
            $phpRssMib = 0.0
            foreach ($p in $phpProcs) {
                $p.Refresh()
                $phpCpuAfter += $p.TotalProcessorTime.TotalSeconds
                $phpRssMib += $p.WorkingSet64 / 1MB
            }

            return [PSCustomObject]@{
                rps = [Math]::Round($Requests / $out.Seconds, 1)
                p50 = [Math]::Round((Get-Percentile $out.Milliseconds 0.50), 3)
                p99 = [Math]::Round((Get-Percentile $out.Milliseconds 0.99), 3)
                hamster_us = [Math]::Round(($serverCpuAfter - $serverCpuBefore) * 1000000.0 / $Requests, 1)
                php_us = [Math]::Round(($phpCpuAfter - $phpCpuBefore) * 1000000.0 / $Requests, 1)
                hamster_rss_mib = $hamsterRssMib
                php_rss_mib = [Math]::Round($phpRssMib, 1)
                unexpected = $out.Unexpected
                errors = $out.Errors
            }
        }
        finally {
            $client.Dispose()
        }
    }
    finally {
        if (-not $server.HasExited) {
            Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $server.Id -ErrorAction SilentlyContinue
        }
        foreach ($p in (Get-PhpChildren $server.Id)) {
            if (-not $p.HasExited) {
                Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
            }
        }
    }
}

$allSteps = @(1, 2, 4, 8, 16, 32, 64, 128, 256)
$cellSpecs = @{
    static        = @{ Path = '/';      Highest = 256; Workers = 0; RequestsAt = { param($c) [Math]::Max(15000, 1000 * $c) } }
    static_inline = @{ Path = '/';      Highest = 256; Workers = 0; RequestsAt = { param($c) [Math]::Max(15000, 1000 * $c) } }
    php_w1        = @{ Path = '/hello'; Highest = 64;  Workers = 1; RequestsAt = { param($c) [Math]::Max(10000, 500 * $c) } }
    php_w4        = @{ Path = '/hello'; Highest = 64;  Workers = 4; RequestsAt = { param($c) [Math]::Max(20000, 1000 * $c) } }
}

try {
    foreach ($cell in $selected) {
        $spec = $cellSpecs[$cell]
        $cfg = New-CellConfig $cell
        $steps = @()
        foreach ($c in ($allSteps | Where-Object { $_ -le $spec.Highest })) {
            $reqs = & $spec.RequestsAt $c
            $trials = @()
            for ($r = 1; $r -le $Runs; $r++) {
                $trials += Invoke-Trial $cfg $spec.Path $reqs $c $spec.Workers
            }
            $sortedTrials = @($trials | Sort-Object rps)
            $median = $sortedTrials[[Math]::Floor($sortedTrials.Count / 2)]
            $step = [ordered]@{
                cell = $cell
                concurrency = $c
                requests = $reqs
                rps_min = $sortedTrials[0].rps
                rps_median = $median.rps
                rps_max = $sortedTrials[$sortedTrials.Count - 1].rps
                p50 = $median.p50
                p99 = $median.p99
                hamster_us = $median.hamster_us
                php_us = $median.php_us
                hamster_rss_mib = $median.hamster_rss_mib
                php_rss_mib = $median.php_rss_mib
                unexpected = ($trials | Measure-Object -Property unexpected -Sum).Sum
                errors = ($trials | Measure-Object -Property errors -Sum).Sum
            }
            $steps += [PSCustomObject]$step
            Write-JsonLine $step
        }

        $peak = $steps | Sort-Object rps_median -Descending | Select-Object -First 1
        $threshold = 0.95 * $peak.rps_median
        $knee = $steps | Where-Object { $_.rps_median -ge $threshold } | Select-Object -First 1
        $last = $steps[$steps.Count - 1]
        $spreads = @($steps | ForEach-Object { ($_.rps_max - $_.rps_min) / $_.rps_median })
        $summary = [ordered]@{
            cell = $cell
            summary = $true
            peak_rps = $peak.rps_median
            peak_concurrency = $peak.concurrency
            saturation_concurrency = $knee.concurrency
            saturation_rps = $knee.rps_median
            saturation_p50 = $knee.p50
            saturation_p99 = $knee.p99
            last_concurrency = $last.concurrency
            last_rps = $last.rps_median
            last_p50 = $last.p50
            last_p99 = $last.p99
            spread = [Math]::Round((Get-Median $spreads), 4)
        }
        Write-JsonLine $summary
    }
}
finally {
    Remove-Item -LiteralPath $tempDir -Recurse -Force -ErrorAction SilentlyContinue
}
