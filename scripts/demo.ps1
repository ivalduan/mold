# The Mold demo, from a fresh clone, in one command (Windows):
#
#   .\scripts\demo.ps1              # build, fetch the shader compiler, open the demo
#   .\scripts\demo.ps1 -SelfTest    # the same, then drive the window and exit 0/1
#   .\scripts\demo.ps1 -NoDxc       # skip Microsoft's shader compiler (see below)
#   .\scripts\demo.ps1 -NoLaunch    # build and fetch only
#
# Needs Rust (https://rustup.rs) and a GPU with DirectX 12 or Vulkan. No Python, no
# CUDA, no GPU worker: the demo co-folds with the deterministic mock worker. It opens
# crates/app/demo/egfr_mock_300.toml; press F5 in the app to run it.
#
# The shader compiler: the 3D view compiles its DirectX 12 shaders with Microsoft's
# DXC (`dxcompiler.dll`) when one is beside the app, which makes them 3-4x faster
# than Windows' built-in FXC. This script downloads the official release from
# Microsoft's GitHub, checks its SHA-256, and puts the DLL beside mold-app.exe. It is
# Microsoft's software under the Microsoft Software License Terms (copied next to it
# into target\release\dxc-licenses); Mold does not redistribute it. -NoDxc skips it:
# the app then uses the Windows SDK's DXC if installed, else FXC.
param(
    [switch]$SelfTest,
    [switch]$NoDxc,
    [switch]$NoLaunch
)
$ErrorActionPreference = "Stop"
$started = Get-Date

# Pinned: a new release means a new version, file name and SHA-256 here (from the
# release page's asset digest), and a re-run of `mold-app --self-test`.
$DxcVersion = "v1.9.2609"
$DxcZip = "dxc_2026_09_29.zip"
$DxcSha256 = "ad31b1fc8443175d204f77a611fdb3ef2ec42759bdc2f1167368de24a4a7e7f1"
$DxcUrl = "https://github.com/microsoft/DirectXShaderCompiler/releases/download/$DxcVersion/$DxcZip"

$Recipe = "crates\app\demo\egfr_mock_300.toml"

function Step($text) { Write-Host "`n==> $text" -ForegroundColor Cyan }

$root = Split-Path $PSScriptRoot -Parent
Set-Location $root

# ---- Rust ---------------------------------------------------------------------------
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
        $env:PATH = "$cargoBin;$env:PATH"
    } else {
        Write-Host "Rust is not installed. Install it from https://rustup.rs, then re-run this script." -ForegroundColor Yellow
        exit 2
    }
}

# ---- Build --------------------------------------------------------------------------
Step "Building the app, the mock worker and the mold CLI (release; the first build takes a few minutes)"
cargo build --release --locked -p mold-app -p mold-mock-cofold -p mold-cli
if ($LASTEXITCODE -ne 0) { Write-Host "The build failed." -ForegroundColor Red; exit 1 }
$bin = Join-Path $root "target\release"

# ---- DXC ----------------------------------------------------------------------------
function Install-Dxc {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "arm64" } else { "x64" }
    $cache = Join-Path $root "target\dxc"
    New-Item -ItemType Directory -Force $cache | Out-Null
    $zip = Join-Path $cache $DxcZip
    $ok = (Test-Path $zip) -and ((Get-FileHash $zip -Algorithm SHA256).Hash -eq $DxcSha256.ToUpper())
    if (-not $ok) {
        Step "Downloading Microsoft's DirectX Shader Compiler $DxcVersion"
        Write-Host "    $DxcUrl"
        Invoke-WebRequest -Uri $DxcUrl -OutFile $zip -UseBasicParsing
        $hash = (Get-FileHash $zip -Algorithm SHA256).Hash
        if ($hash -ne $DxcSha256.ToUpper()) {
            Remove-Item $zip -Force
            throw "The download's SHA-256 is $hash, not the pinned $DxcSha256. Nothing was installed."
        }
    }
    $unpacked = Join-Path $cache $DxcVersion
    if (-not (Test-Path (Join-Path $unpacked "bin\$arch\dxcompiler.dll"))) {
        Remove-Item -Recurse -Force $unpacked -ErrorAction SilentlyContinue
        Expand-Archive -Path $zip -DestinationPath $unpacked
    }
    foreach ($dll in "dxcompiler.dll", "dxil.dll") {
        Copy-Item (Join-Path $unpacked "bin\$arch\$dll") $bin -Force
    }
    $licenses = Join-Path $bin "dxc-licenses"
    New-Item -ItemType Directory -Force $licenses | Out-Null
    Copy-Item (Join-Path $unpacked "LICENSE-*.txt"), (Join-Path $unpacked "LICENCE-*.txt") $licenses -Force
    Write-Host "    dxcompiler.dll is Microsoft's, under the Microsoft Software License Terms:"
    Write-Host "    $licenses\LICENSE-MS.txt"
}
if ($NoDxc) {
    Step "Skipping DXC: the 3D view uses the Windows SDK's DXC if installed, else FXC"
} else {
    Install-Dxc
}

$elapsed = (Get-Date) - $started
Write-Host ("`nReady in {0:mm\:ss}." -f $elapsed) -ForegroundColor Green
if ($NoLaunch) { exit 0 }

# ---- Run ----------------------------------------------------------------------------
$app = Join-Path $bin "mold-app.exe"
if ($SelfTest) {
    Step "Self-test: opening $Recipe, running it, checking the window"
    & $app --self-test $Recipe
    exit $LASTEXITCODE
}
Step "Opening $Recipe. Press F5 to run it; click a row or a ligand to select a pose."
& $app $Recipe
