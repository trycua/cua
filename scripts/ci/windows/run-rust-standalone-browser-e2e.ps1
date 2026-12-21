# Run installed Chrome/Edge browser scenarios in independent Windows processes.
param(
    [switch]$NoBuild,
    # Directory staged by build-standalone-browser-e2e.ps1: the driver, test
    # binary, report binary and Electron sentinel, built once for every browser
    # job. Nothing is compiled here when it is given.
    [string]$PrebuiltDir = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Definition
$repoRoot = (Resolve-Path (Join-Path $scriptDir "..\..\..")).Path
$rustRoot = Join-Path $repoRoot "libs\cua-driver\rust"
$artifactDir = if ([string]::IsNullOrWhiteSpace($env:CUA_E2E_ARTIFACT_DIR)) {
    Join-Path $repoRoot "artifacts\cua-driver\standalone-browser"
} else {
    [System.IO.Path]::GetFullPath($env:CUA_E2E_ARTIFACT_DIR)
}

if ((Test-Path $artifactDir) -and
    $null -ne (Get-ChildItem -Force $artifactDir -ErrorAction SilentlyContinue | Select-Object -First 1)) {
    throw "Standalone-browser artifact directory is not empty: $artifactDir. Use a fresh CUA_E2E_ARTIFACT_DIR."
}

$recordings = Join-Path $artifactDir "recordings"
New-Item -ItemType Directory -Force $recordings | Out-Null
$env:CUA_E2E_DECLARATIONS_FILE = Join-Path $artifactDir "cases.jsonl"
$env:CUA_E2E_ENVIRONMENT_FILE = Join-Path $artifactDir "environment.jsonl"
$env:CUA_E2E_BROWSER_PROVENANCE_FILE = Join-Path $artifactDir "browser-provenance.jsonl"
$env:CUA_E2E_RESULTS_FILE = Join-Path $artifactDir "results.jsonl"
$env:CUA_E2E_RECORDINGS_ROOT = $recordings
$env:CUA_TEST_WORKSPACE_ROOT = $rustRoot
$prebuilt = -not [string]::IsNullOrWhiteSpace($PrebuiltDir)
if ($prebuilt) {
    $PrebuiltDir = (Resolve-Path -LiteralPath $PrebuiltDir).Path
    $prebuiltTestExe = Join-Path $PrebuiltDir "tests\standalone_browser_behavior_test.exe"
    $prebuiltReportExe = Join-Path $PrebuiltDir "report\cua-e2e-report.exe"
    $env:CUA_TEST_DRIVER_BIN = Join-Path $PrebuiltDir "driver\cua-driver.exe"
    foreach ($required in @($prebuiltTestExe, $prebuiltReportExe, $env:CUA_TEST_DRIVER_BIN)) {
        if (-not (Test-Path -LiteralPath $required)) { throw "Prebuilt binary not found: $required" }
    }
} else {
    $env:CUA_TEST_DRIVER_BIN = Join-Path $rustRoot "target\release\cua-driver.exe"
}
$env:CUA_TEST_APPS_ROOT = Join-Path $rustRoot "test-apps"
$env:CUA_TEST_REQUIRE_EXTERNAL_BROWSERS = "1"
$env:CUA_E2E_FORBID_SKIPS = "1"
$env:CUA_TEST_DRIVER_STDERR = "1"

foreach ($path in @(
    $env:CUA_E2E_DECLARATIONS_FILE,
    $env:CUA_E2E_ENVIRONMENT_FILE,
    $env:CUA_E2E_BROWSER_PROVENANCE_FILE,
    $env:CUA_E2E_RESULTS_FILE
)) {
    New-Item -ItemType File -Path $path | Out-Null
}

if ([string]::IsNullOrWhiteSpace($env:CUA_E2E_SOURCE_SHA)) {
    $sourceMarker = Join-Path $repoRoot ".cua-e2e-source-sha"
    if (Test-Path $sourceMarker) {
        $env:CUA_E2E_SOURCE_MARKER = $sourceMarker
        $env:CUA_E2E_SOURCE_SHA = (Get-Content -Raw $sourceMarker).Trim()
    } else {
        $env:CUA_E2E_SOURCE_SHA = (& git -C $repoRoot rev-parse HEAD).Trim()
    }
}
if ($env:CUA_E2E_SOURCE_SHA -notmatch "^[0-9a-fA-F]{40}$") {
    throw "CUA_E2E_SOURCE_SHA must be a full 40-character commit SHA"
}

foreach ($tool in @("ffmpeg.exe", "ffprobe.exe")) {
    if ($null -eq (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "$tool is required for standalone-browser trajectory evidence"
    }
}

& (Join-Path $scriptDir "verify-user-session.ps1")

$sentinelFixture = Join-Path $rustRoot "test-apps\harness-electron\CuaTestHarness.Electron.exe"
if ($prebuilt -and -not (Test-Path $sentinelFixture)) {
    Write-Host "[FIXTURE] Restoring the prebuilt Electron foreground sentinel" -ForegroundColor Yellow
    New-Item -ItemType Directory -Force (Join-Path $rustRoot "test-apps") | Out-Null
    Copy-Item -LiteralPath (Join-Path $PrebuiltDir "test-apps\harness-electron") -Destination (Join-Path $rustRoot "test-apps\harness-electron") -Recurse
}
if (-not (Test-Path $sentinelFixture)) {
    Write-Host "[FIXTURE] Staging the Electron foreground sentinel" -ForegroundColor Yellow
    & (Join-Path $scriptDir "build-harnesses.ps1") -Targets @("electron")
}
if (-not (Test-Path $sentinelFixture)) {
    throw "Electron foreground sentinel was not staged: $sentinelFixture"
}

function Invoke-CargoStep {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Name,
        [Parameter(Mandatory = $true)]
        [string[]]$Arguments,
        [Parameter(Mandatory = $true)]
        [string]$LogPath
    )

    Write-Host "[RUN] $Name" -ForegroundColor Yellow
    Push-Location $rustRoot
    try {
        $previousPreference = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $output = @(& cargo @Arguments 2>&1) | ForEach-Object {
                if ($_ -is [System.Management.Automation.ErrorRecord]) {
                    $_.Exception.Message
                } else {
                    $_.ToString()
                }
            }
            $exitCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $previousPreference
        }
        $output | Tee-Object -FilePath $LogPath | Out-Host
        return $exitCode
    } finally {
        Pop-Location
    }
}

# Runs a prebuilt test or report binary the way `cargo test` / `cargo run`
# would: in the crate's directory, with its manifest directory in the
# environment, and the same output handling as Invoke-CargoStep.
function Invoke-PrebuiltStep {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Name,
        [Parameter(Mandatory = $true)]
        [string]$Executable,
        [Parameter(Mandatory = $true)]
        [string]$CrateDir,
        [Parameter(Mandatory = $true)]
        [string[]]$Arguments,
        [Parameter(Mandatory = $true)]
        [string]$LogPath
    )

    Write-Host "[RUN] $Name" -ForegroundColor Yellow
    $manifestDir = Join-Path $rustRoot "crates\$CrateDir"
    $previousManifestDir = $env:CARGO_MANIFEST_DIR
    $env:CARGO_MANIFEST_DIR = $manifestDir
    Push-Location $manifestDir
    try {
        $previousPreference = $ErrorActionPreference
        $ErrorActionPreference = "Continue"
        try {
            $output = @(& $Executable @Arguments 2>&1) | ForEach-Object {
                if ($_ -is [System.Management.Automation.ErrorRecord]) {
                    $_.Exception.Message
                } else {
                    $_.ToString()
                }
            }
            $exitCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $previousPreference
        }
        $output | Tee-Object -FilePath $LogPath | Out-Host
        return $exitCode
    } finally {
        Pop-Location
        $env:CARGO_MANIFEST_DIR = $previousManifestDir
    }
}

if (-not $NoBuild -and -not $prebuilt) {
    $buildExit = Invoke-CargoStep -Name "source driver" -Arguments @(
        "build", "--release", "-p", "cua-driver"
    ) -LogPath (Join-Path $artifactDir "build.log")
    if ($buildExit -ne 0) { throw "cua-driver build failed with exit code $buildExit" }
}
if (-not (Test-Path $env:CUA_TEST_DRIVER_BIN)) {
    throw "Driver binary not found: $($env:CUA_TEST_DRIVER_BIN)"
}

$tests = @(
    "standalone_browser_background_type",
    "standalone_browser_type_replace",
    "standalone_browser_type_trailing_newline",
    "standalone_browser_owned_permission_prompt",
    "standalone_browser_dialogs",
    "standalone_browser_download",
    "standalone_browser_existing_profile_standard_refusal",
    "standalone_browser_existing_profile",
    "standalone_browser_existing_profile_setup",
    "standalone_browser_frames",
    "standalone_browser_multi_tab",
    "standalone_browser_pointer_actions",
    "standalone_browser_prepare_isolated",
    "standalone_browser_roundtrip",
    "standalone_browser_same_title_tabs",
    "standalone_browser_semantic_state",
    "standalone_browser_stale_ref",
    "standalone_browser_trust_gated_dom_click",
    "standalone_browser_trusted_click",
    "standalone_browser_trusted_click_covered_ref",
    "standalone_browser_upload",
    "standalone_browser_window_collision"
)
$failureCount = 0
$nextProduct = $env:CUA_E2E_BROWSER_SHARD
foreach ($testName in $tests) {
    if ($nextProduct) {
        $env:CUA_E2E_BROWSER_PRODUCTS = $nextProduct
        $nextProduct = switch ($nextProduct) {
            "chrome" { "edge" }
            "edge" { "chrome" }
            default { throw "Invalid browser shard: $nextProduct" }
        }
    }
    $before = (Get-Item $env:CUA_E2E_RESULTS_FILE).Length
    Write-Host "[PRODUCT] $env:CUA_E2E_BROWSER_PRODUCTS"
    if ($prebuilt) {
        $testExit = Invoke-PrebuiltStep -Name $testName -Executable $prebuiltTestExe -CrateDir "cua-driver-e2e" -Arguments @(
            $testName, "--ignored", "--exact", "--nocapture", "--test-threads=1"
        ) -LogPath (Join-Path $artifactDir "$testName.log")
    } else {
        $testExit = Invoke-CargoStep -Name $testName -Arguments @(
            "test", "--release", "-p", "cua-driver-e2e",
            "--test", "standalone_browser_behavior_test", $testName, "--",
            "--ignored", "--exact", "--nocapture", "--test-threads=1"
        ) -LogPath (Join-Path $artifactDir "$testName.log")
    }
    if ($testExit -ne 0) {
        $failureCount++
    } elseif ($nextProduct -and (Get-Item $env:CUA_E2E_RESULTS_FILE).Length -le $before) {
        throw "No result for $testName on $env:CUA_E2E_BROWSER_PRODUCTS"
    }
}

$evidenceFlag = if ($env:CUA_E2E_VIDEO -eq "retry") { "--require-trajectory" } else { "--require-video" }
$reportArguments = @(
    "--declarations", $env:CUA_E2E_DECLARATIONS_FILE,
    "--environment", $env:CUA_E2E_ENVIRONMENT_FILE,
    "--results", $env:CUA_E2E_RESULTS_FILE,
    "--artifact-root", $artifactDir,
    $evidenceFlag,
    "--output", (Join-Path $artifactDir "summary.md")
)
if ($prebuilt) {
    $reportExit = Invoke-PrebuiltStep -Name "standalone browser report" -Executable $prebuiltReportExe -CrateDir "cua-driver-testkit" -Arguments $reportArguments -LogPath (Join-Path $artifactDir "report.log")
} else {
    $reportExit = Invoke-CargoStep -Name "standalone browser report" -Arguments (@(
        "run", "--release", "-p", "cua-driver-testkit", "--bin", "cua-e2e-report", "--"
    ) + $reportArguments) -LogPath (Join-Path $artifactDir "report.log")
}
if ($reportExit -ne 0) { $failureCount++ }

if ($failureCount -ne 0) {
    throw "Standalone-browser E2E had $failureCount failing step(s)"
}
Write-Host "Standalone-browser E2E completed" -ForegroundColor Green
