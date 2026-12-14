<#
.SYNOPSIS
Builds a self-contained Windows x86_64 ZIP package for Hamster Wheel.

.DESCRIPTION
Stages:
  hamster-wheel-VERSION-windows-x86_64/
    hamster-wheel.exe          (built with +crt-static by default unless --Binary is passed)
    hamster.toml               (minimal static + admin configuration)
    public/index.html
    php-worker/                (all files listed in packaging/php-worker-files.txt)
    winsw/                     (examples/winsw/ service templates)
    doc/                       (BUILDING, DEPLOYMENT, WINDOWS_OPERATIONS, CONFIGURATION,
                                PHP_WORKER, FASTCGI_V1, SECURITY_REVIEW_0_9, hamster.reference.toml, BUILD)
    LICENSE
    THIRD_PARTY_LICENSES.md

Verifies that THIRD_PARTY_LICENSES.md matches Cargo.lock and that every PHP
`require __DIR__ . '/...'` inside packaging/php-worker-files.txt is shipped,
then writes the ZIP and its `.sha256` file under target/package/.
#>
[CmdletBinding()]
param(
    [string]$Binary = "",
    [string]$OutDir = "",
    [switch]$DynamicCrt
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
if (-not $OutDir) {
    $OutDir = Join-Path $RepoRoot 'target\package'
}

# 1. Verify THIRD_PARTY_LICENSES.md matches Cargo.lock (LF-normalized SHA-256).
$lockBytes = [System.IO.File]::ReadAllBytes((Join-Path $RepoRoot 'Cargo.lock'))
$lockLf = [System.Collections.Generic.List[byte]]::new($lockBytes.Length)
foreach ($b in $lockBytes) {
    if ($b -ne 13) { $lockLf.Add($b) }
}
$sha256 = [System.Security.Cryptography.SHA256]::Create()
$actualLockHash = ([System.BitConverter]::ToString($sha256.ComputeHash($lockLf.ToArray())) -replace '-', '').ToLowerInvariant()
$licenseHeader = Select-String -Path (Join-Path $RepoRoot 'THIRD_PARTY_LICENSES.md') -Pattern '^Cargo\.lock sha256 \(line endings normalised\): ([0-9a-f]+)$' | Select-Object -First 1
if (-not $licenseHeader -or $licenseHeader.Matches[0].Groups[1].Value -ne $actualLockHash) {
    throw "THIRD_PARTY_LICENSES.md is out of date with Cargo.lock; run python packaging/third-party-licenses.py"
}

# 2. Read version from Cargo.toml.
$versionLine = Select-String -Path (Join-Path $RepoRoot 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $versionLine) { throw "Could not read version from Cargo.toml" }
$Version = $versionLine.Matches[0].Groups[1].Value

# 3. Build release binary if not provided.
if (-not $Binary) {
    Push-Location $RepoRoot
    try {
        if ($DynamicCrt) {
            Write-Host "Building hamster-wheel $Version (x86_64-pc-windows-msvc, dynamic CRT)..."
            cargo build --release --target x86_64-pc-windows-msvc --locked
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
            $Binary = Join-Path $RepoRoot 'target\x86_64-pc-windows-msvc\release\hamster-wheel.exe'
        } else {
            Write-Host "Building hamster-wheel $Version (x86_64-pc-windows-msvc, +crt-static)..."
            $prevRustflags = $env:RUSTFLAGS
            $prevTargetDir = $env:CARGO_TARGET_DIR
            try {
                $env:RUSTFLAGS = '-C target-feature=+crt-static'
                $env:CARGO_TARGET_DIR = Join-Path $RepoRoot 'target\crt-static'
                cargo build --release --target x86_64-pc-windows-msvc --locked
                if ($LASTEXITCODE -ne 0) { throw "cargo build (+crt-static) failed" }
                $Binary = Join-Path $RepoRoot 'target\crt-static\x86_64-pc-windows-msvc\release\hamster-wheel.exe'
            } finally {
                if ($null -eq $prevRustflags) { Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue } else { $env:RUSTFLAGS = $prevRustflags }
                if ($null -eq $prevTargetDir) { Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue } else { $env:CARGO_TARGET_DIR = $prevTargetDir }
            }
        }
    } finally {
        Pop-Location
    }
}
$Binary = (Resolve-Path $Binary).Path

# 4. Validate PHP worker file list completeness.
$workerListPath = Join-Path $RepoRoot 'packaging\php-worker-files.txt'
$workerFiles = Get-Content $workerListPath | ForEach-Object { $_.Trim() } | Where-Object { $_ -and -not $_.StartsWith('#') }
$workerSet = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)
foreach ($f in $workerFiles) { [void]$workerSet.Add($f) }
foreach ($f in $workerFiles) {
    $full = Join-Path $RepoRoot "fixtures\php-worker\$f"
    if (-not (Test-Path $full)) { throw "Missing PHP worker file: $full" }
    $content = Get-Content $full -Raw
    foreach ($m in [regex]::Matches($content, "require(?:_once)?\s+__DIR__\s*\.\s*'\/([^']+)'")) {
        $dep = $m.Groups[1].Value
        if (-not $workerSet.Contains($dep)) {
            throw "PHP worker file '$f' requires unlisted sibling '$dep'"
        }
    }
}

# 5. Stage package tree.
$PkgName = "hamster-wheel-$Version-windows-x86_64"
$TempRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("hamster-winpkg-" + [System.Guid]::NewGuid().ToString('N'))
$StageDir = Join-Path $TempRoot $PkgName
New-Item -ItemType Directory -Force $StageDir, (Join-Path $StageDir 'public'), (Join-Path $StageDir 'php-worker'), (Join-Path $StageDir 'winsw'), (Join-Path $StageDir 'doc') | Out-Null

try {
    Copy-Item $Binary (Join-Path $StageDir 'hamster-wheel.exe')
    Copy-Item (Join-Path $RepoRoot 'LICENSE') (Join-Path $StageDir 'LICENSE')
    Copy-Item (Join-Path $RepoRoot 'THIRD_PARTY_LICENSES.md') (Join-Path $StageDir 'THIRD_PARTY_LICENSES.md')
    Copy-Item (Join-Path $RepoRoot 'packaging\linux\public\index.html') (Join-Path $StageDir 'public\index.html')

    # Minimal Windows-ready starter configuration (relative paths resolve beside hamster.toml).
    $starterConfig = @"
[server]
listen = "127.0.0.1:8080"

[server.admin]
listen = "127.0.0.1:9090"

[[hosts]]
name = "localhost"
aliases = ["127.0.0.1"]

[[hosts.locations]]
path = "/"
handler = "static"
root = "public"
"@
    Set-Content -Path (Join-Path $StageDir 'hamster.toml') -Value $starterConfig -Encoding UTF8

    foreach ($f in $workerFiles) {
        Copy-Item (Join-Path $RepoRoot "fixtures\php-worker\$f") (Join-Path $StageDir "php-worker\$f")
    }

    if (Test-Path (Join-Path $RepoRoot 'examples\winsw')) {
        Copy-Item -Path (Join-Path $RepoRoot 'examples\winsw\*') -Destination (Join-Path $StageDir 'winsw') -Recurse
    }

    foreach ($doc in @(
        'GUIDE_WINDOWS.md',
        'INSTALL_WINDOWS_LINUX_DOCKER.md',
        'BUILDING.md',
        'DEPLOYMENT.md',
        'WINDOWS_OPERATIONS.md',
        'CONFIGURATION.md',
        'PHP_WORKER.md',
        'FASTCGI_V1.md',
        'SECURITY_REVIEW_0_9.md',
        'hamster.reference.toml'
    )) {
        Copy-Item (Join-Path $RepoRoot "doc\$doc") (Join-Path $StageDir "doc\$doc")
    }

    # Smoke-check the staged binary against the staged starter configuration.
    $valOut = & (Join-Path $StageDir 'hamster-wheel.exe') --config (Join-Path $StageDir 'hamster.toml') --validate 2>&1
    if ($LASTEXITCODE -ne 0) {
        throw "Staged binary failed --validate: $valOut"
    }
    $stamp = ($valOut | Select-String -Pattern 'build=(\S+)' | ForEach-Object { $_.Matches[0].Groups[1].Value } | Select-Object -First 1)
    if (-not $stamp) { $stamp = 'unknown' }
    Set-Content -Path (Join-Path $StageDir 'doc\BUILD') -Value "$Version $stamp" -Encoding UTF8

    New-Item -ItemType Directory -Force $OutDir | Out-Null
    $ZipPath = Join-Path $OutDir "$PkgName.zip"
    if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
    Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal

    $zipHash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    Set-Content -Path "$ZipPath.sha256" -Value "$zipHash  $PkgName.zip" -Encoding ASCII
    Write-Host "Built: $ZipPath ($zipHash)"
} finally {
    if (Test-Path $TempRoot) { Remove-Item -Recurse -Force $TempRoot }
}
