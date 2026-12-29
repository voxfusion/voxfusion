<#
.SYNOPSIS
Builds VoxFusion for Windows and packages the portable ZIP and/or Inno Setup installer.

.DESCRIPTION
Mirrors packages/app/scripts/bundle-macos.sh for Windows builds.

Usage:
  pwsh packages/app/scripts/bundle-windows.ps1 [-DebugBuild] [-LlamaDir <dir>] [-Installer] [-Zip]

Output: packages/app/dist/x86_64-pc-windows-msvc/
  VoxFusion/voxfusion-app.exe
  VoxFusion-windows-x64.zip        (with -Zip)
  VoxFusion-windows-x64-setup.exe  (with -Installer)
#>
[CmdletBinding()]
param(
    [switch]$DebugBuild,
    [string]$LlamaDir = "",
    [switch]$Installer,
    [switch]$Zip
)

$ErrorActionPreference = "Stop"

$AppDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$RepoRoot = (Resolve-Path (Join-Path $AppDir "..\..")).Path
$CargoToml = Join-Path $AppDir "Cargo.toml"

$match = Select-String -Path $CargoToml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $match) {
    throw "Could not read version from $CargoToml"
}
$Version = $match.Matches[0].Groups[1].Value

$Profile = if ($DebugBuild) { "debug" } else { "release" }
$OutTarget = "x86_64-pc-windows-msvc"
$BuildArgs = @("build", "--target", $OutTarget)
$PreviousTargetDir = $env:CARGO_TARGET_DIR
if ($PreviousTargetDir) {
    $BuildDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($PreviousTargetDir)
} else {
    $BuildDir = Join-Path $AppDir "target"
}
$TargetBuildDir = Join-Path $BuildDir $OutTarget

if (-not $DebugBuild) {
    $BuildArgs += "--release"
}

$OutDir = Join-Path $AppDir (Join-Path "dist" $OutTarget)
$StageDir = Join-Path $OutDir "VoxFusion"

function Get-WhisperCaches {
    param([string]$BuildRoot)
    if (-not (Test-Path $BuildRoot)) { return @() }
    # Cargo 1.100+ stores build script outputs under build/<crate>/<hash>/out;
    # older Cargo versions use build/<crate>-<hash>/out.
    $candidates = @()
    $nestedDir = Join-Path $BuildRoot "whisper-sys"
    if (Test-Path $nestedDir) {
        $candidates += Get-ChildItem -Path $nestedDir -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName "out\build\CMakeCache.txt" }
    }
    $candidates += Get-ChildItem -Path $BuildRoot -Directory -Filter "whisper-sys-*" -ErrorAction SilentlyContinue |
        ForEach-Object { Join-Path $_.FullName "out\build\CMakeCache.txt" }
    return @($candidates | Where-Object { Test-Path $_ })
}

function Test-WhisperCacheValid {
    param(
        [string]$CachePath,
        [switch]$DebugMode
    )
    if (-not (Test-Path $CachePath)) { return $false }

    $requiredPatterns = @(
        "^GGML_NATIVE:BOOL=OFF$",
        "^GGML_SSE42:BOOL=ON$",
        "^GGML_AVX:BOOL=ON$",
        "^GGML_AVX2:BOOL=ON$",
        "^GGML_BMI2:BOOL=ON$",
        "^GGML_AVX_VNNI:BOOL=OFF$",
        "^GGML_AVX512:BOOL=OFF$",
        "^GGML_AVX512_VBMI:BOOL=OFF$",
        "^GGML_AVX512_VNNI:BOOL=OFF$",
        "^GGML_AVX512_BF16:BOOL=OFF$",
        "^CMAKE_C_FLAGS_RELEASE:STRING=.*(/O2|/Ox)",
        "^CMAKE_CXX_FLAGS_RELEASE:STRING=.*(/O2|/Ox)"
    )
    if ($DebugMode) {
        $requiredPatterns += @(
            "^CMAKE_C_FLAGS_RELWITHDEBINFO:STRING=.*(/O2|/Ox)",
            "^CMAKE_CXX_FLAGS_RELWITHDEBINFO:STRING=.*(/O2|/Ox)"
        )
    }
    foreach ($pattern in $requiredPatterns) {
        if (-not (Select-String -Path $CachePath -Pattern $pattern -Quiet)) {
            return $false
        }
    }
    return $true
}

Push-Location $AppDir
try {
    if ($PreviousTargetDir) {
        $env:CARGO_TARGET_DIR = $BuildDir
    }
    $env:VOXFUSION_REQUIRE_WINDOWS_ICON = "1"
    $env:VOXFUSION_REQUIRE_AVX2 = "1"
    # Build portable x86-64 AVX2/FMA/F16C Whisper kernels rather than probing
    # the build host CPU. GitHub's windows-latest runners have AVX-512, which
    # causes whisper.cpp (GGML_NATIVE=ON) to emit ZMM instructions that crash
    # with 0xC000001D STATUS_ILLEGAL_INSTRUCTION on consumer Intel/AMD laptops.
    $env:GGML_NATIVE = "OFF"
    $env:GGML_SSE42 = "ON"
    $env:GGML_AVX = "ON"
    $env:GGML_AVX2 = "ON"
    $env:GGML_FMA = "ON"
    $env:GGML_F16C = "ON"
    $env:GGML_BMI2 = "ON"
    $env:GGML_AVX_VNNI = "OFF"
    $env:GGML_AVX512 = "OFF"
    $env:GGML_AVX512_VBMI = "OFF"
    $env:GGML_AVX512_VNNI = "OFF"
    $env:GGML_AVX512_BF16 = "OFF"

    # cmake-rs overrides CMAKE_{C,CXX}_FLAGS_RELEASE on the Visual Studio
    # generator while stripping all /O* flags, which silently compiles
    # whisper.cpp / ggml at /Od (unoptimized, ~30x slower). Define the release
    # flags explicitly so whisper-sys passes them straight to CMake.
    $env:CMAKE_C_FLAGS_RELEASE = "/nologo /MD /O2 /Ob2 /Oi /Ot /DNDEBUG /utf-8"
    $env:CMAKE_CXX_FLAGS_RELEASE = "/nologo /MD /O2 /Ob2 /Oi /Ot /DNDEBUG /EHsc /utf-8"
    $env:CMAKE_C_FLAGS_RELWITHDEBINFO = "/nologo /MD /O2 /Ob2 /Oi /Ot /Zi /DNDEBUG /utf-8"
    $env:CMAKE_CXX_FLAGS_RELWITHDEBINFO = "/nologo /MD /O2 /Ob2 /Oi /Ot /Zi /DNDEBUG /EHsc /utf-8"

    # Drop any stale cached whisper-sys build that does not match the required
    # portable AVX2 + /O2 flags (including legacy pre-1.100 flat build dirs
    # that `cargo clean -p` leaves behind).
    $WhisperBuildRoot = Join-Path (Join-Path $TargetBuildDir $Profile) "build"
    $ExistingCaches = Get-WhisperCaches $WhisperBuildRoot
    $StaleCaches = @($ExistingCaches | Where-Object { -not (Test-WhisperCacheValid $_ -DebugMode:$DebugBuild) })
    if ($StaleCaches.Count -gt 0) {
        Write-Host "Cleaning stale whisper-sys cache..."
        foreach ($staleCache in $StaleCaches) {
            # CMakeCache.txt sits at <entry>/out/build/CMakeCache.txt
            $entryDir = Split-Path -Parent (Split-Path -Parent (Split-Path -Parent $staleCache))
            if (Test-Path $entryDir) {
                Remove-Item -Recurse -Force $entryDir
            }
        }
        $CleanArgs = @("clean", "-p", "whisper-sys", "--target", $OutTarget)
        if (-not $DebugBuild) { $CleanArgs += "--release" }
        & cargo @CleanArgs
    }

    Write-Host "Building VoxFusion $Version ($Profile) with cargo $($BuildArgs -join ' ')"
    & cargo @BuildArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    # Verify the compiled whisper-sys CMakeCache exists and matches every
    # required portable AVX2 + MSVC /O2 flag before packaging.
    $WhisperCaches = Get-WhisperCaches $WhisperBuildRoot
    if ($WhisperCaches.Count -eq 0) {
        throw "No whisper-sys CMakeCache.txt found under ${WhisperBuildRoot}; refusing to package unverified Whisper build."
    }
    foreach ($cache in $WhisperCaches) {
        if (-not (Test-WhisperCacheValid $cache -DebugMode:$DebugBuild)) {
            throw "Unexpected GGML/CMake flags in ${cache}; refusing to package unverified Whisper build."
        }
    }
} finally {
    Remove-Item Env:VOXFUSION_REQUIRE_AVX2 -ErrorAction SilentlyContinue
    if ($PreviousTargetDir) {
        $env:CARGO_TARGET_DIR = $PreviousTargetDir
    }
    Pop-Location
}

$BuiltExe = Join-Path (Join-Path $TargetBuildDir $Profile) "voxfusion-app.exe"
if (-not (Test-Path $BuiltExe)) {
    throw "Expected binary not found at $BuiltExe"
}

if (Test-Path $StageDir) {
    Remove-Item -Recurse -Force $StageDir
}
New-Item -ItemType Directory -Force -Path $StageDir | Out-Null

$StagedExe = Join-Path $StageDir "voxfusion-app.exe"
Copy-Item -Force $BuiltExe $StagedExe

# Bundle Microsoft's app-local Visual C++ CRT DLLs alongside the executable so
# fresh Windows 10/11 PCs without Visual C++ Redistributable installed can run
# both the installed app and portable ZIP without admin prompts or missing DLLs.
$CrtDirs = @()
$VsWhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $VsWhere) {
    $VsPath = (& $VsWhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Select-Object -First 1)
    if ($VsPath) {
        $RedistRoot = Join-Path $VsPath "VC\Redist\MSVC"
        if (Test-Path $RedistRoot) {
            $CrtDirs += Get-ChildItem -Path $RedistRoot -Directory -ErrorAction SilentlyContinue |
                Sort-Object Name -Descending |
                ForEach-Object { Get-ChildItem -Path (Join-Path $_.FullName "x64") -Directory -Filter "Microsoft.VC*.CRT" -ErrorAction SilentlyContinue } |
                Select-Object -ExpandProperty FullName
        }
    }
}
$CrtDirs += "$env:SystemRoot\System32"

$RequiredCrtDlls = @("vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll")
$OptionalCrtDlls = @("msvcp140_1.dll", "msvcp140_2.dll", "concrt140.dll")
$BundledCrtPaths = @()
foreach ($dll in ($RequiredCrtDlls + $OptionalCrtDlls)) {
    $src = $CrtDirs | ForEach-Object { Join-Path $_ $dll } | Where-Object { Test-Path $_ } | Select-Object -First 1
    if ($src) {
        Copy-Item -Force $src (Join-Path $StageDir $dll)
        $BundledCrtPaths += $src
        Write-Host "Bundled CRT DLL: $src"
    } elseif ($RequiredCrtDlls -contains $dll) {
        throw "Required Visual C++ runtime DLL '$dll' not found in: $($CrtDirs -join '; ')"
    }
}

if ($LlamaDir) {
    if (-not (Test-Path $LlamaDir)) {
        throw "Llama engine directory not found: $LlamaDir"
    }
    $LlamaStageDir = Join-Path $StageDir "bin\llama"
    New-Item -ItemType Directory -Force -Path $LlamaStageDir | Out-Null
    Copy-Item -Force -Path (Join-Path $LlamaDir "*") -Destination $LlamaStageDir
    # Windows searches the child executable's directory (not the parent
    # VoxFusion directory) for app-local Visual C++ CRT DLLs.
    foreach ($crt in $BundledCrtPaths) {
        Copy-Item -Force $crt (Join-Path $LlamaStageDir (Split-Path -Leaf $crt))
    }
    if (-not (Test-Path (Join-Path $LlamaStageDir "llama-server.exe"))) {
        throw "llama-server.exe missing from $LlamaStageDir"
    }
    Write-Host "Bundled llama-server engine into $LlamaStageDir"
}

$LicenseFile = Join-Path $RepoRoot "LICENSE"
if (Test-Path $LicenseFile) {
    Copy-Item -Force $LicenseFile (Join-Path $StageDir "LICENSE.txt")
}
Copy-Item -Force (Join-Path $AppDir "crates\tinyasr\LICENSE") (Join-Path $StageDir "LICENSE-tinyasr.txt")
Copy-Item -Force (Join-Path $AppDir "crates\tinyasr\models\LICENSE-silero-vad") (Join-Path $StageDir "LICENSE-silero-vad.txt")

$VerInfo = (Get-Item $StagedExe).VersionInfo
Write-Host "Embedded version info: ProductName='$($VerInfo.ProductName)' FileVersion='$($VerInfo.FileVersion)'"
if ($VerInfo.ProductName -ne "VoxFusion") {
    throw "Windows resource metadata missing from $StagedExe (ProductName='$($VerInfo.ProductName)')"
}

if ($Zip) {
    $ZipPath = Join-Path $OutDir "VoxFusion-windows-x64.zip"
    if (Test-Path $ZipPath) {
        Remove-Item -Force $ZipPath
    }
    Compress-Archive -Path $StageDir -DestinationPath $ZipPath -CompressionLevel Optimal
    Write-Host "Built $ZipPath"
}

if ($Installer) {
    $IsccCandidates = @(
        (Get-Command iscc -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -ErrorAction SilentlyContinue),
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    ) | Where-Object { $_ -and (Test-Path $_) }

    $Iscc = $IsccCandidates | Select-Object -First 1
    if (-not $Iscc) {
        throw "Inno Setup compiler (ISCC.exe) not found. Install Inno Setup 6 or add ISCC.exe to PATH."
    }

    $IssScript = Join-Path $AppDir "windows\installer.iss"
    $SetupBase = "VoxFusion-windows-x64-setup"
    $SetupPath = Join-Path $OutDir "$SetupBase.exe"
    if (Test-Path $SetupPath) {
        Remove-Item -Force $SetupPath
    }

    & $Iscc `
        "/DAppVersion=$Version" `
        "/DSourceDir=$StageDir" `
        "/DOutputDir=$OutDir" `
        "/DOutputBaseFilename=$SetupBase" `
        $IssScript
    if ($LASTEXITCODE -ne 0) {
        throw "ISCC.exe failed with exit code $LASTEXITCODE"
    }
    if (-not (Test-Path $SetupPath)) {
        throw "Expected installer not found at $SetupPath"
    }
    Write-Host "Built $SetupPath"
}

Write-Host "Built $StageDir"
