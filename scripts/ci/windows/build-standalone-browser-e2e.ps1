# Build everything the Windows standalone-browser jobs run, once.
#
# The Chrome and Edge jobs run the same driver, the same test binary, the same
# report binary and the same Electron foreground sentinel. Building them in each
# job cost about 15 minutes per job and the two jobs raced on one cache key.
# This script builds them once and stages them into -OutputDir, which the
# workflow uploads and each browser job downloads for
# run-rust-standalone-browser-e2e.ps1 -PrebuiltDir.
#
# Layout of -OutputDir:
#   driver\cua-driver.exe (CD and the full Windows gate supply their own)
#   tests\standalone_browser_behavior_test.exe
#   report\cua-e2e-report.exe
#   test-apps\harness-electron\...   (the Electron foreground sentinel)
param(
    [Parameter(Mandatory = $true)]
    [string]$OutputDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..\..\..")).Path
$rustRoot = Join-Path $repoRoot "libs\cua-driver\rust"
$OutputDir = [System.IO.Path]::GetFullPath($OutputDir)

if ((Test-Path $OutputDir) -and
    $null -ne (Get-ChildItem -Force $OutputDir -ErrorAction SilentlyContinue | Select-Object -First 1)) {
    throw "Prebuilt output directory is not empty: $OutputDir. Use a fresh directory."
}

function Invoke-Cargo {
    param([Parameter(Mandatory = $true)][string[]]$Arguments)
    Write-Host "[RUN] cargo $($Arguments -join ' ')" -ForegroundColor Yellow
    Push-Location $rustRoot
    try {
        & cargo @Arguments
        if ($LASTEXITCODE -ne 0) { throw "cargo $($Arguments -join ' ') failed with exit code $LASTEXITCODE" }
    } finally {
        Pop-Location
    }
}

$externalDriver = $env:CUA_E2E_BROWSER_DRIVER_FROM_CD -eq "1" -or $env:CUA_E2E_BROWSER_DRIVER_FROM_GATE -eq "1"
if (-not $externalDriver) {
    Invoke-Cargo @("build", "--locked", "--release", "-p", "cua-driver")
}
Invoke-Cargo @("build", "--locked", "--release", "-p", "cua-driver-testkit", "--bin", "cua-e2e-report")

# `cargo test --no-run` prints the test binary's path only in its JSON
# messages; the file name carries a hash, so read it from there.
Write-Host "[RUN] cargo test --no-run standalone_browser_behavior_test" -ForegroundColor Yellow
Push-Location $rustRoot
try {
    $messages = @(& cargo test --locked --release -p cua-driver-e2e --test standalone_browser_behavior_test --no-run --message-format=json)
    if ($LASTEXITCODE -ne 0) { throw "building the standalone-browser test binary failed with exit code $LASTEXITCODE" }
} finally {
    Pop-Location
}
$testExe = $null
foreach ($line in $messages) {
    if ($line -notlike '{*') { continue }
    $message = $line | ConvertFrom-Json
    if ($message.reason -eq "compiler-artifact" -and
        $message.target.name -eq "standalone_browser_behavior_test" -and
        $message.executable) {
        $testExe = $message.executable
    }
}
if (-not $testExe -or -not (Test-Path $testExe)) {
    throw "cargo did not report the standalone_browser_behavior_test executable"
}

# The Electron foreground sentinel; the browser jobs never build it.
& (Join-Path $scriptDir "build-harnesses.ps1") -Targets @("electron")
$sentinelDir = Join-Path $rustRoot "test-apps\harness-electron"
if (-not (Test-Path (Join-Path $sentinelDir "CuaTestHarness.Electron.exe"))) {
    throw "Electron foreground sentinel was not built: $sentinelDir"
}

New-Item -ItemType Directory -Force (Join-Path $OutputDir "driver"), (Join-Path $OutputDir "tests"), (Join-Path $OutputDir "report"), (Join-Path $OutputDir "test-apps") | Out-Null
if (-not $externalDriver) {
    Copy-Item -LiteralPath (Join-Path $rustRoot "target\release\cua-driver.exe") -Destination (Join-Path $OutputDir "driver\cua-driver.exe")
}
Copy-Item -LiteralPath $testExe -Destination (Join-Path $OutputDir "tests\standalone_browser_behavior_test.exe")
Copy-Item -LiteralPath (Join-Path $rustRoot "target\release\cua-e2e-report.exe") -Destination (Join-Path $OutputDir "report\cua-e2e-report.exe")
Copy-Item -LiteralPath $sentinelDir -Destination (Join-Path $OutputDir "test-apps\harness-electron") -Recurse
Write-Host "Prebuilt standalone-browser binaries staged in $OutputDir" -ForegroundColor Green
