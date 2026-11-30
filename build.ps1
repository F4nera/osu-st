# Builds osu!ST and puts the runnable binaries into the project root.
#
# Usage:
#   .\build.ps1             # debug build
#   .\build.ps1 -Release    # release build
#
# Plain `cargo build` still works, but Cargo writes its artifacts to
# target\<profile> and cannot copy its own final binaries.

[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$BuildGateway
)

$ErrorActionPreference = "Stop"
$root = $PSScriptRoot
Push-Location $root
try {
    # The GNU Rust toolchain needs binutils (dlltool/as). Some environments do
    # not have them on PATH, so fall back to Scoop's mingw or Rust's bundled
    # self-contained tools.
    if (-not (Get-Command dlltool -ErrorAction SilentlyContinue)) {
        $candidates = @(
            (Join-Path $env:USERPROFILE "scoop\apps\mingw\current\bin"),
            (Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained")
        )
        foreach ($dir in $candidates) {
            if (Test-Path (Join-Path $dir "dlltool.exe")) {
                $env:PATH = "$dir;$env:PATH"
                break
            }
        }
    }

    $cargo = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -ne $cargo) {
        $cargoExe = $cargo.Source
    } else {
        $fallback = Join-Path $env:USERPROFILE ".cargo\bin\cargo.exe"
        if (-not (Test-Path $fallback)) {
            throw "cargo was not found. Install Rust or add it to PATH."
        }
        $cargoExe = $fallback
    }

    $cargoArgs = @("build", "--workspace")
    $profile = "debug"
    if ($Release) {
        $cargoArgs += "--release"
        $profile = "release"
    }

    & $cargoExe @cargoArgs
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }

    $targetDir = Join-Path $root "target\$profile"
    $manager = Join-Path $targetDir "osu-st.exe"
    $gateway = Join-Path $root "crates\gateway\prebuilt\osu-gate.exe"
    if ($BuildGateway) {
        $gatewayTarget = Join-Path $root 'target/gateway'
        $gatewayArgs = @(
            'build', '--locked', '--manifest-path',
            (Join-Path $root 'crates/gateway/Cargo.toml'),
            '--target-dir', $gatewayTarget
        )
        if ($Release) {
            $gatewayArgs += '--release'
        }
        & $cargoExe @gatewayArgs
        if ($LASTEXITCODE -ne 0) {
            throw "gateway build failed with exit code $LASTEXITCODE"
        }
        $builtGateway = Join-Path $gatewayTarget "$profile/osu-local.exe"
        if ($Release) {
            Copy-Item -LiteralPath $builtGateway -Destination $gateway -Force
        } else {
            $gateway = $builtGateway
        }
    }
    if (-not (Test-Path -LiteralPath $manager) -or -not (Test-Path -LiteralPath $gateway)) {
        throw "missing osu-st manager or osu-direct-gateway binary"
    }
    Copy-Item -LiteralPath $gateway -Destination (Join-Path $targetDir "osu-gate.exe") -Force
    Copy-Item -LiteralPath $gateway -Destination (Join-Path $root "osu-gate.exe") -Force
    Copy-Item -LiteralPath $manager -Destination (Join-Path $root "osu-st.exe") -Force

    Write-Host ""
    Write-Host "Binaries copied to ${root}:"
    foreach ($name in @("osu-st.exe", "osu-gate.exe")) {
        Write-Host "  $name"
    }
} finally {
    Pop-Location
}

