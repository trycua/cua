# Regression test for install.ps1 meeting something already at a junction
# path (#6265): an empty directory is replaced by the junction; a directory
# with files in it, or a file, is refused with the exact message and left
# alone. Run from the repository root with powershell.exe -File or pwsh -File.

param(
    [string]$LinkPath,
    [string]$TargetPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$installer = Join-Path $PSScriptRoot "..\install.ps1"
$tokens = $null
$parseErrors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    $installer,
    [ref]$tokens,
    [ref]$parseErrors
)
if ($parseErrors.Count -ne 0) {
    throw "install.ps1 parse failed: $($parseErrors -join '; ')"
}

$wanted = @(
    "Write-Step", "Write-WarningStep", "Write-ErrorStep", "Add-JunctionSupportType",
    "Test-IsJunction", "Test-IsEmptyDirectory", "Get-JunctionTarget",
    "Invoke-MklinkJunction", "Set-JunctionTarget", "Ensure-Junction"
)
foreach ($name in $wanted) {
    $definition = $ast.Find({
        param($node)
        $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
            $node.Name -eq $name
    }, $true)
    if (-not $definition) { throw "function $name not found in install.ps1" }
    . ([scriptblock]::Create($definition.Extent.Text))
}

# The installer's top level sets this before any junction call.
$script:JunctionTypeUnavailable = $false

# Child mode: Ensure-Junction exits the process when it refuses, so the
# parent runs each refusal case in its own process.
if ($LinkPath) {
    Ensure-Junction $LinkPath $TargetPath
    exit 0
}

$shell = (Get-Process -Id $PID).Path
$root = Join-Path ([System.IO.Path]::GetTempPath()) ("cua-junction-existing-" + [guid]::NewGuid().ToString("N"))
$target = Join-Path $root "release"

function Invoke-Child([string]$link) {
    $output = & $shell -NoProfile -ExecutionPolicy Bypass -File $PSCommandPath -LinkPath $link -TargetPath $target 2>&1
    return [pscustomobject]@{ ExitCode = $LASTEXITCODE; Output = ($output | Out-String) }
}

try {
    New-Item -ItemType Directory -Force -Path $target | Out-Null
    Set-Content -LiteralPath (Join-Path $target "marker.txt") -Value "release"

    # An empty directory becomes the junction.
    $empty = Join-Path $root "empty-bin"
    New-Item -ItemType Directory -Force -Path $empty | Out-Null
    $result = Invoke-Child $empty
    if ($result.ExitCode -ne 0) {
        throw "empty directory was not replaced (exit $($result.ExitCode)): $($result.Output)"
    }
    if (-not (Test-IsJunction $empty)) { throw "empty directory is not a junction after install" }
    if (-not (Test-Path -LiteralPath (Join-Path $empty "marker.txt"))) {
        throw "junction at $empty does not reach $target"
    }

    # A relative path resolves against PowerShell's location, not the
    # process working directory.
    $relative = Join-Path $root "relative-bin"
    New-Item -ItemType Directory -Force -Path $relative | Out-Null
    $output = & $shell -NoProfile -ExecutionPolicy Bypass -Command "& { Set-Location -LiteralPath '$root'; [System.IO.Directory]::SetCurrentDirectory([System.IO.Path]::GetTempPath()); & '$PSCommandPath' -LinkPath 'relative-bin' -TargetPath '$target'; exit `$LASTEXITCODE }" 2>&1
    if ($LASTEXITCODE -ne 0) { throw "relative path was not replaced (exit $LASTEXITCODE): $($output | Out-String)" }
    if (-not (Test-IsJunction $relative)) { throw "relative empty directory is not a junction after install" }

    # A directory with a file in it is refused and kept.
    $full = Join-Path $root "full-bin"
    New-Item -ItemType Directory -Force -Path $full | Out-Null
    Set-Content -LiteralPath (Join-Path $full "mine.txt") -Value "keep"
    $result = Invoke-Child $full
    if ($result.ExitCode -ne 1) { throw "non-empty directory: expected exit 1, got $($result.ExitCode): $($result.Output)" }
    $expected = "cannot create the junction ${full}: a directory that is not empty is already there; refusing to replace it"
    if (-not $result.Output.Contains($expected)) { throw "non-empty directory: refusal message missing: $($result.Output)" }
    if ((Get-Content -LiteralPath (Join-Path $full "mine.txt")) -ne "keep") { throw "non-empty directory was changed" }
    if (Test-IsJunction $full) { throw "non-empty directory was turned into a junction" }

    # A file is refused and kept.
    $file = Join-Path $root "file-bin"
    Set-Content -LiteralPath $file -Value "keep"
    $result = Invoke-Child $file
    if ($result.ExitCode -ne 1) { throw "file: expected exit 1, got $($result.ExitCode): $($result.Output)" }
    $expected = "cannot create the junction ${file}: a file is already there; refusing to replace it"
    if (-not $result.Output.Contains($expected)) { throw "file: refusal message missing: $($result.Output)" }
    if ((Get-Content -LiteralPath $file) -ne "keep") { throw "file was changed" }

    Write-Host "PASS: an empty directory becomes the junction; a non-empty directory or file is refused and kept"
} finally {
    if (Test-Path -LiteralPath $root) {
        Get-ChildItem -LiteralPath $root -Force | Where-Object {
            ($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0
        } | ForEach-Object { [System.IO.Directory]::Delete($_.FullName, $false) }
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}

# The refusal cases leave $LASTEXITCODE at 1; the step passes only on reaching here.
exit 0
