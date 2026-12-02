#requires -version 5.1
<#
.SYNOPSIS
    Download + extract a pinned onnxruntime native binary into core/target.

.DESCRIPTION
    Fetches Microsoft's official Microsoft.ML.OnnxRuntime NuGet package, checks
    its SHA-256, caches it under $env:LOCALAPPDATA\onnxruntime, and extracts the
    win-x64 native DLLs to core/target/onnxruntime-win-x64-<ver>/lib, the path
    the .csproj CopyOrtDll target and the release workflows read from.

    NuGet, not GitHub releases: github.com/microsoft/onnxruntime started
    answering 404 on 2026-12-02 and broke every build. The DLLs in the NuGet
    package are byte-identical to the ones in the old GitHub zip (checked).

    Pin version MUST match the ort crate's bundled-version constant. ort 2.0.0-rc.10
    targets onnxruntime 1.22.0 — bumping ort = bumping this script and its hash.

    Idempotent: skips download + extract when the destination DLL already exists.
    Safe to call from local dev and from CI (cache dir survives across runs).

.PARAMETER Force
    Re-download even if cached.
#>
param(
    [switch]$Force
)

$ErrorActionPreference = "Stop"

$Version = "1.22.0"
$NupkgSha256 = "d571e63a2329baacb713f441e65ad75284de354db6e1ac435fe4bebbb417986a"

$repoRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$targetDir = Join-Path $repoRoot "core\target\onnxruntime-win-x64-$Version"
$libDir = Join-Path $targetDir "lib"
$dllPath = Join-Path $libDir "onnxruntime.dll"

if ((Test-Path $dllPath) -and -not $Force) {
    Write-Host "[ort] cached: $dllPath" -ForegroundColor DarkGray
    exit 0
}

$cacheDir = Join-Path $env:LOCALAPPDATA "onnxruntime"
New-Item -ItemType Directory -Force -Path $cacheDir | Out-Null

$pkgPath = Join-Path $cacheDir "microsoft.ml.onnxruntime.$Version.nupkg"

function Get-Sha256([string]$path) {
    (Get-FileHash -Algorithm SHA256 -Path $path).Hash.ToLowerInvariant()
}

if ((Test-Path $pkgPath) -and ((Get-Sha256 $pkgPath) -ne $NupkgSha256)) {
    Write-Host "[ort] cached package has the wrong hash, downloading again" -ForegroundColor Yellow
    Remove-Item -Force $pkgPath
}

if (-not (Test-Path $pkgPath) -or $Force) {
    $url = "https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/$Version/microsoft.ml.onnxruntime.$Version.nupkg"
    Write-Host "[ort] downloading $url" -ForegroundColor Cyan
    # Windows PowerShell 5.1 can default to TLS 1.0, which the server refuses.
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $partPath = "$pkgPath.part"
    Invoke-WebRequest -Uri $url -OutFile $partPath -UseBasicParsing
    $actual = Get-Sha256 $partPath
    if ($actual -ne $NupkgSha256) {
        Remove-Item -Force $partPath
        Write-Error "onnxruntime package hash mismatch: expected $NupkgSha256, got $actual"
        exit 1
    }
    Move-Item -Force $partPath $pkgPath
}

if (Test-Path $targetDir) {
    Remove-Item -Recurse -Force $targetDir
}
New-Item -ItemType Directory -Force -Path $libDir | Out-Null
Write-Host "[ort] extracting to $libDir" -ForegroundColor Cyan

Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead($pkgPath)
try {
    foreach ($name in @("onnxruntime.dll", "onnxruntime_providers_shared.dll")) {
        $entry = $zip.GetEntry("runtimes/win-x64/native/$name")
        if ($null -eq $entry) {
            Write-Error "runtimes/win-x64/native/$name missing from the onnxruntime package"
            exit 1
        }
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $libDir $name), $true)
    }
} finally {
    $zip.Dispose()
}

foreach ($name in @("onnxruntime.dll", "onnxruntime_providers_shared.dll")) {
    if (-not (Test-Path (Join-Path $libDir $name))) {
        Write-Error "expected DLL not found after extract: $libDir\$name"
        exit 1
    }
}

$sizeMB = [math]::Round((Get-Item $dllPath).Length / 1MB, 1)
Write-Host "[ort] ready: $dllPath ($sizeMB MB)" -ForegroundColor Green
