#Requires -Version 5.1
<#
.SYNOPSIS
    Builds and tests the BlueCaster (Bluetooth Hi-Fi) workspace cleanly using portable relative paths.
.DESCRIPTION
    Derives workspace root from $PSScriptRoot, uses the standard rustc/cargo toolchain
    from PATH (respecting rust-toolchain.toml), defaults to portable x86-64-v3 + Control Flow Guard
    from .cargo/config.toml, and never modifies any Windows Bluetooth driver or service.
.PARAMETER Release
    Builds optimized release binaries (bluecaster-core.exe, bluecaster-driver.exe).
.PARAMETER Test
    Runs non-destructive workspace unit and integration tests.
.PARAMETER Clippy
    Runs cargo clippy across the workspace with -D warnings.
.PARAMETER Native
    Optional local-only override: targets -C target-cpu=native instead of portable x86-64-v3.
#>
[CmdletBinding()]
param(
    [switch]$Release,
    [switch]$Test,
    [switch]$Clippy,
    [switch]$Native
)

$ErrorActionPreference = "Stop"

$Root    = Split-Path -Parent $PSScriptRoot
$RepoDir = if (Test-Path (Join-Path $Root "repo\Cargo.toml")) { Join-Path $Root "repo" } else { $Root }

if (-not (Get-Command "cargo.exe" -ErrorAction SilentlyContinue)) {
    throw "cargo.exe not found in PATH. Install Rust (rustup.rs) so rust-toolchain.toml can be resolved."
}

if (-not $env:CARGO_TARGET_DIR) {
    $env:CARGO_TARGET_DIR = Join-Path $Root "target"
}

if ($Native) {
    $env:RUSTFLAGS = "-C target-feature=+crt-static -C target-cpu=native -C control-flow-guard=yes"
}

Push-Location $RepoDir
try {
    Write-Host "Workspace : $Root" -ForegroundColor Cyan
    Write-Host "Toolchain :" -ForegroundColor Cyan
    & rustc --version
    & cargo --version

    if ($Release) {
        $archNote = if ($Native) { "native CPU + CFG" } else { "portable x86-64-v3 + CFG" }
        Write-Host "`nBuilding release binaries (${archNote}: bluecaster-core, bluecaster-driver)..." -ForegroundColor Cyan
        & cargo build --release -p bluecaster-core-exe -p bluecaster-driver
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    } elseif (-not $Test -and -not $Clippy) {
        Write-Host "`nBuilding debug binaries (bluecaster-core, bluecaster-driver)..." -ForegroundColor Cyan
        & cargo build -p bluecaster-core-exe -p bluecaster-driver
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    if ($Clippy) {
        Write-Host "`nRunning cargo clippy --workspace --all-targets -- -D warnings..." -ForegroundColor Cyan
        & cargo clippy --workspace --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }

    if ($Test) {
        Write-Host "`nRunning full workspace unit and integration test suite..." -ForegroundColor Cyan
        & cargo test --workspace
        if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    }
} finally {
    Pop-Location
}
