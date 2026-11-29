<#
.SYNOPSIS
Downloads and installs the pinned `llama-server.exe` engine used to run local
text cleanup GGUF models on Windows (`backend::native::cleanup`).

.DESCRIPTION
Extracts only `llama-server.exe` and its required runtime DLLs into DestDir,
keeping it isolated from other files. In release builds, `bundle-windows.ps1`
stages these files into `bin\llama\` alongside `voxfusion-app.exe`.

Usage:
  pwsh packages/app/scripts/fetch-llama-engine.ps1 [-DestDir <dir>]
#>
[CmdletBinding()]
param(
    [string]$DestDir = (Join-Path (Join-Path $env:LOCALAPPDATA "io.voxfusion.app") "bin\llama"),
    [string]$LlamaTag = "b12844"
)

$ErrorActionPreference = "Stop"

$Asset = "llama-$LlamaTag-bin-win-cpu-x64.zip"
$ExpectedSha256 = "8d0c4c09d1cca80013fa850309579181b85df4d43909c933170fdebe36fab6f2"
$Url = "https://github.com/ggml-org/llama.cpp/releases/download/$LlamaTag/$Asset"

$WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("voxfusion-llama-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null

try {
    $Archive = Join-Path $WorkDir $Asset
    Write-Host "==> Downloading $Url"
    Invoke-WebRequest -Uri $Url -OutFile $Archive

    if ($LlamaTag -eq "b12844") {
        $ActualSha256 = (Get-FileHash -Path $Archive -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($ActualSha256 -ne $ExpectedSha256) {
            throw "Checksum mismatch for ${Asset}: expected $ExpectedSha256, got $ActualSha256"
        }
        Write-Host "==> SHA-256 verified: $ActualSha256"
    }

    $ExtractDir = Join-Path $WorkDir "extracted"
    Expand-Archive -Path $Archive -DestinationPath $ExtractDir -Force

    $ServerExe = Get-ChildItem -Path $ExtractDir -Recurse -Filter "llama-server.exe" -File | Select-Object -First 1
    if (-not $ServerExe) {
        throw "llama-server.exe not found inside $Asset"
    }
    $SrcDir = $ServerExe.DirectoryName

    if (Test-Path $DestDir) {
        Remove-Item -Recurse -Force $DestDir
    }
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null

    $IncludePatterns = @(
        "llama-server.exe",
        "llama-server-impl.dll",
        "llama-common.dll",
        "llama.dll",
        "mtmd.dll",
        "ggml*.dll",
        "libomp.dll",
        "LICENSE*"
    )

    foreach ($pattern in $IncludePatterns) {
        Get-ChildItem -Path $SrcDir -Filter $pattern -File -ErrorAction SilentlyContinue | ForEach-Object {
            $targetName = if ($_.Name -eq "LICENSE") { "LICENSE.txt" } else { $_.Name }
            Copy-Item -Force $_.FullName (Join-Path $DestDir $targetName)
        }
    }

    if (-not (Test-Path (Join-Path $DestDir "llama-server.exe"))) {
        throw "Failed to stage llama-server.exe into $DestDir"
    }

    Write-Host "==> Installed llama-server engine into: $DestDir"
    Get-ChildItem -Path $DestDir | Format-Table Name, Length -AutoSize
} finally {
    if (Test-Path $WorkDir) {
        Remove-Item -Recurse -Force $WorkDir -ErrorAction SilentlyContinue
    }
}
