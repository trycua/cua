<#
.SYNOPSIS
Cua installer for Windows: the `cua` CLI, the Cua Spaces app and agent extras.

.DESCRIPTION
    irm https://cua.ai/install.ps1 | iex
    & ([scriptblock]::Create((irm https://cua.ai/install.ps1))) -Select cua-driver
    & ([scriptblock]::Create((irm https://cua.ai/install.ps1))) -CliOnly -Yes
    & ([scriptblock]::Create((irm https://cua.ai/install.ps1))) -Pair K7QM-4XPB-2RHD

At a console it first says what Cua Spaces is, then shows a numbered list of
what to add to the command-line tools (the `cua` program: always installed,
except with -AppOnly). Items:
    spaces      the Cua Spaces app (the Electron app's setup.exe; on by default)
    cua-driver  Cua Driver, which lets AI agents use apps while you keep
                working: installs it and adds its skill and MCP server to
                your agents (off by default)
Signing in adds this computer to your account: after `cua auth login`
succeeds, the installer runs `cua host setup`, so your other devices can use
it through the relay (a computer set up before keeps its settings). -NoHost
signs in only. `-Select host` and `-Only host` run `cua host setup` even
without a sign-in here (kept for scripts).
Set CUA_INSTALL_NONINTERACTIVE=1 to never prompt. Add -Verbose to see every
step (manifest, downloads, signature checks).

Reads release-artifacts.json (see scripts/install/README.md), downloads the
artifacts for this machine, verifies their sha256 and signatures (cosign, or
minisign with a key set, must verify wherever one is available; without either,
-RequireSignature refuses to go on), checks that the programs carry a valid
Authenticode signature by Cua AI, Inc., installs `cua` to
%LOCALAPPDATA%\Programs\cua\bin
(or -Prefix\bin) and adds that directory to your user PATH (-NoModifyPath
skips it), then runs `cua auth login` when a user is at the console (not
with -CliOnly, -Pair or -NoOnboarding).
-AppOnly, -Mode and the `spaces` item install the Cua Spaces app: its signed
setup.exe (or .msi) for this machine's architecture, run silently after checking
sha256, cosign (when available) and its Authenticode signature (signer Cua AI,
Inc.), which is always required.

.PARAMETER Select
Preselect items (comma list: spaces, cua-driver, host); the list still shows.
.PARAMETER Only
Install exactly these items plus the CLI, without the checklist.
.PARAMETER CliOnly
Install only the `cua` CLI (same as -Only cli), without prompts or sign-in.
.PARAMETER AppOnly
Install only the Cua Spaces app (no CLI).
.PARAMETER Mode
Preselect the app's first-run choice: host or client (implies spaces).
.PARAMETER Pair
Add this machine to your account with a one-time code from the Cua Spaces app
(Add a computer): installs the CLI and runs `cua host setup --pair <code>`, with
no sign-in and no checklist. A computer that already has a cua with
`host setup --pair` uses it instead of downloading again; -Prefix, -Version or
CUA_INSTALL_REINSTALL=1 install anyway.
.PARAMETER Relay
Relay for -Pair (default https://relay.cua.ai).
.PARAMETER Version
Install this CLI release (default: latest). A release manifest that lists
another CLI version is refused.
.PARAMETER Prefix
Install the CLI under Prefix\bin.
.PARAMETER ModifyPath
Kept for older commands: the CLI directory is added to the user PATH by default.
.PARAMETER NoModifyPath
Do not add the CLI directory to the user PATH.
.PARAMETER NoOnboarding
Do not run `cua auth login` afterwards (nor add this computer).
.PARAMETER NoHost
Sign in only: do not add this computer to your account.
.PARAMETER NoProvideSpaces
Add this computer without creating Spaces for your other devices on it
(`cua host setup --no-provide-spaces`).
.PARAMETER NoSkills
With cua-driver, add only its MCP server to your agents, not its skill (by default both are added).
.PARAMETER RequireSignature
Fail unless a cosign or minisign signature verifies. With cosign installed, or
CUA_INSTALL_MINISIGN_PUBKEY set, that is already so.
.PARAMETER Installer
App installer to use: nsis (default, the Electron app's setup.exe) or msi (used only when a release has one).
.PARAMETER DryRun
Print what would happen; change nothing.
.PARAMETER Yes
Accept the selection and every prompt.
#>
[CmdletBinding()]
param(
    [string]$Select = '',
    [string]$Only = '',
    [switch]$CliOnly,
    [switch]$AppOnly,
    [ValidateSet('host', 'client', '')][string]$Mode = '',
    [string]$Pair = '',
    [string]$Relay = '',
    [string]$Version = '',
    [string]$Prefix = '',
    [switch]$ModifyPath,
    [switch]$NoModifyPath,
    [switch]$NoOnboarding,
    [switch]$NoHost,
    [switch]$NoProvideSpaces,
    [switch]$NoSkills,
    [switch]$RequireSignature,
    [ValidateSet('msi', 'nsis')][string]$Installer = 'nsis',
    [switch]$DryRun,
    [switch]$Yes
)

# Windows PowerShell 5.1 started from PowerShell 7 (a pwsh terminal, or
# `cua-driver update --apply` launched from one) inherits pwsh's
# PSModulePath. Autoload then finds PowerShell 7's Core-only copies of
# Microsoft.PowerShell.Utility / .Security / .Archive first, fails to load
# them, and Get-FileHash, Get-AuthenticodeSignature and Expand-Archive are
# "not recognized". Put this edition's own modules first and drop the
# PowerShell 7 module paths before any of them is used.
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    $desktopModules = Join-Path $PSHOME 'Modules'
    $modulePaths = @($desktopModules) + @(($env:PSModulePath -split ';') | Where-Object {
            $_ -and ($_ -notmatch '\\PowerShell\\') -and ($_.TrimEnd('\') -ne $desktopModules.TrimEnd('\'))
        })
    $env:PSModulePath = $modulePaths -join ';'
}

$Repo = if ($env:CUA_INSTALL_REPO) { $env:CUA_INSTALL_REPO } else { 'trycua/cua' }
$BaseUrl = if ($env:CUA_INSTALL_BASE_URL) { $env:CUA_INSTALL_BASE_URL } else { "https://github.com/$Repo/releases/download" }
$LatestTag = 'cua-install-latest'
# Releases are signed with cosign and publish no minisign signatures, so there
# is no built-in key. A mirror that signs its own copies sets one; from then on
# an artifact without a verified signature is refused.
$MinisignPubkey = $env:CUA_INSTALL_MINISIGN_PUBKEY
# The subject of the Azure Artifact Signing certificate on every Windows
# release (cd-cua-spaces.yml, cd-cua-sdk.yml). Not configurable. The
# certificate is renewed every few days, so its thumbprint cannot be pinned.
$AuthenticodePublisher = 'Cua AI, Inc.'
$CuaItems = @('spaces', 'cua-driver', 'host')
$script:Picked = $false
# Cua Spaces ships for Windows as the Electron app's NSIS setup.exe
# (cd-cua-spaces.yml). Set this to $false to skip a selected `spaces` with a note.
$script:SpacesSupported = $true
$script:SigNoted = $false
# Whether the CLI and the app had a signature verified, for the summary.
$script:CliSigned = $false
$script:AppSigned = $false
$script:DidCli = $null
$script:DidApp = $false
$script:DidDriver = $false
$script:SignedIn = $false
$script:DidHost = $false
$script:PathHint = $null

function Get-Sha256Hex([string]$Path) {
    # .NET directly: Get-FileHash is missing when the Utility module is not
    # loaded (e.g. under `cua-driver update --apply` on older drivers).
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try { return ([System.BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant() }
    finally { $stream.Dispose(); $sha.Dispose() }
}

# Write-Step: one plain line per thing the installer does. Write-Info: detail
# for -Verbose (manifest URLs, file names, signature checks).
function Write-Step([string]$Message) { Write-Host $Message }
function Write-Info([string]$Message) { Write-Verbose "cua-install: $Message" }
function Stop-Install([string]$Message) { throw "cua-install: error: $Message" }

# ---------------------------------------------------------------- telemetry
# Three anonymous events about this install (cua_installer_step):
# installer_started, then installer_completed or installer_failed with the
# stage that was running and a fixed reason word. The same switches as every
# Cua program (DO_NOT_TRACK, CUA_TELEMETRY, `[telemetry] enabled = "off"` in
# $CUA_HOME\config.toml, off in CI) and the same anonymous install id. Never a
# name, a path, a URL or an error message; nothing with -DryRun. Best effort:
# a send never fails the install and waits at most 3 seconds.
$script:TelKeyProd = 'phc_eSkLnbLxsnYFaXksif1ksbrNzYlJShr35miFLDppF14'
$script:TelKeyStaging = 'phc_xDNLpzypNLVGmzQeBZEgZDZK7Ea6yYAmAnGZ6hMtHNKG'
$script:TelCiVars = @('CI', 'CONTINUOUS_INTEGRATION', 'GITHUB_ACTIONS', 'GITLAB_CI', 'JENKINS_URL', 'CIRCLECI', 'BUILDKITE',
    'TF_BUILD', 'TEAMCITY_VERSION', 'TRAVIS', 'APPVEYOR', 'BITBUCKET_BUILD_NUMBER', 'CODEBUILD_BUILD_ID', 'DRONE', 'HUDSON_URL')
$script:Tel = $null
$script:TelStage = 'other'
$script:TelVersion = ''

# 'on', 'off' or $null for a switch word.
function ConvertTo-TelSwitch([string]$Value) {
    if ($null -eq $Value) { return $null }
    switch -Regex ($Value.Trim().ToLowerInvariant()) {
        '^(0|false|no|off|disable|disabled)$' { return 'off' }
        '^(1|true|yes|on|enable|enabled)$' { return 'on' }
    }
    return $null
}

# A TOML value as a switch: 'off' unless it clearly says on.
function ConvertFrom-TelConfigValue([string]$Value) {
    if ($Value -match '^"([^"]*)"' -or $Value -match "^'([^']*)'") {
        if ((ConvertTo-TelSwitch $Matches[1]) -eq 'on') { return 'on' }
        return 'off'
    }
    $bare = ($Value -replace '[#,}].*$', '').Trim()
    if ($bare -ceq 'true' -or ($bare -match '^[+-]?[0-9][0-9_]*$' -and $bare -match '[1-9]')) { return 'on' }
    return 'off'
}

# The telemetry switch in config.toml ('on', 'off' or $null): enabled under
# [telemetry], telemetry.enabled, telemetry = { enabled = ... } or
# telemetry = "off". As in config.rs, doubt means off: a file that cannot be
# read, or a value that is neither on nor off.
function Get-TelConfigSwitch([string]$CuaHome) {
    $f = Join-Path $CuaHome 'config.toml'
    if (-not (Test-Path -LiteralPath $f)) { return $null }
    try { $lines = @(Get-Content -LiteralPath $f -ErrorAction Stop) } catch { return 'off' }
    $section = ''
    foreach ($line in $lines) {
        if ($line -match '^\s*\[+([^\]]*)\]+\s*(#.*)?$') { $section = $Matches[1] -replace '[\s"'']', ''; continue }
        if ($line -match '^\s*#' -or $line -notmatch '^([^=]*)=\s*(.*)$') { continue }
        $value = $Matches[2]
        $key = $Matches[1] -replace '[\s"'']', ''
        if ($section) { $key = "$section.$key" }
        if ($key -ceq 'telemetry' -and $value.StartsWith('{')) {
            if ($value -cnotmatch '[{,]\s*["'']?enabled["'']?\s*=\s*(.*)$') { return $null }
            return (ConvertFrom-TelConfigValue $Matches[1])
        }
        if ($key -ceq 'telemetry' -or $key -ceq 'telemetry.enabled') { return (ConvertFrom-TelConfigValue $value) }
    }
    return $null
}

# Whether install events may be sent here (the rules of cua-telemetry's config.rs).
function Test-TelemetryEnabled([string]$CuaHome) {
    $dnt = "$env:DO_NOT_TRACK".Trim().ToLowerInvariant()
    if ($dnt -and $dnt -ne '0' -and $dnt -ne 'false') { return $false }
    $sw = ConvertTo-TelSwitch $env:CUA_TELEMETRY
    if ($sw) { return ($sw -eq 'on') }
    if ((ConvertTo-TelSwitch $env:CUA_TELEMETRY_ENABLED) -eq 'off') { return $false }
    if ((ConvertTo-TelSwitch $env:CUA_TELEMETRY_DISABLED) -eq 'on') { return $false }
    $sw = Get-TelConfigSwitch $CuaHome
    if ($sw) { return ($sw -eq 'on') }
    return -not (Test-TelCi)
}

function Test-TelCi {
    foreach ($v in $script:TelCiVars) {
        $x = "$([Environment]::GetEnvironmentVariable($v))".Trim().ToLowerInvariant()
        if ($x -and $x -ne 'false' -and $x -ne '0') { return $true }
    }
    return $false
}

function New-TelHex {
    $b = New-Object byte[] 16
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b)
    return (($b | ForEach-Object { $_.ToString('x2') }) -join '')
}

# Decides, shows the notice, and loads or creates the anonymous install id.
function Initialize-CuaTelemetry {
    $script:Tel = $null
    if ($DryRun) { return }
    $key = if ($env:CUA_POSTHOG_KEY) { $env:CUA_POSTHOG_KEY } elseif ("$env:CUA_ENV".Trim().ToLowerInvariant() -eq 'staging') { $script:TelKeyStaging } else { $script:TelKeyProd }
    if (-not $key) { return }
    $cuaHome = if ($env:CUA_HOME) { $env:CUA_HOME } else { Join-Path $HOME '.cua' }
    if (-not (Test-TelemetryEnabled $cuaHome)) { return }
    $endpoint = if ($env:CUA_TELEMETRY_ENDPOINT) { $env:CUA_TELEMETRY_ENDPOINT } else { 'https://eu.i.posthog.com/batch/' }
    if ((ConvertTo-TelSwitch $env:CUA_TELEMETRY_FORBID_NETWORK) -eq 'on' -and $endpoint -notmatch '^http://(127\.0\.0\.1|localhost|\[::1\])[:/]') { return }
    $dir = Join-Path $cuaHome 'telemetry'
    $idFile = Join-Path $dir 'install_id'
    $id = $null
    try { $id = (Get-Content -Raw -LiteralPath $idFile -ErrorAction Stop).Trim() } catch { }
    if ($id -notmatch '^[0-9a-f]{32}$') {
        $id = New-TelHex
        try {
            New-Item -ItemType Directory -Force -Path $dir | Out-Null
            Set-Content -LiteralPath $idFile -Value $id -NoNewline
        } catch { Write-Verbose "could not store the telemetry id: $_" }
    }
    $script:Tel = @{ Key = $key; Endpoint = $endpoint; Id = $id; Session = (New-TelHex); Ci = (Test-TelCi); Ended = $false }
    Write-Host 'Cua sends anonymous data about this install (whether it worked, and where it stopped if not). Never names, file paths or anything you type.'
    Write-Host 'To turn it off, set DO_NOT_TRACK=1. Details: https://cua.ai/docs/cua-sdk/concepts/telemetry'
}

# The fixed reason word for an install error message.
function Get-CuaInstallErrorKind([string]$Message) {
    switch -Wildcard ($Message) {
        '*checksum mismatch*' { return 'checksum' }
        '*signature*' { return 'signature' }
        '*release identity*' { return 'signature' }
        '*unsupported CPU*' { return 'unsupported_platform' }
        '*cannot create*' { return 'permission_denied' }
        '*ermission*' { return 'permission_denied' }
        '*Access*denied*' { return 'permission_denied' }
        '*cancelled*' { return 'cancelled' }
        '*download failed*' { return 'network' }
        '*unsupported release manifest*' { return 'network' }
        '*Unable to connect*' { return 'network' }
        '*could not be resolved*' { return 'network' }
        '*timed out*' { return 'network' }
        '*No such host*' { return 'network' }
        '*404*' { return 'network' }
    }
    return 'other'
}

# The cua_installer_step payload (one batch body).
function New-CuaInstallerStepBody($Sel, [string]$Step, [string]$Stage = 'none', [string]$Kind = 'none') {
    $failed = $Step -eq 'installer_failed'
    if (-not $failed) { $Stage = 'none'; $Kind = 'none' }
    $outcome = if (-not $failed) { 'ok' } elseif ($Kind -eq 'cancelled') { 'cancelled' } else { 'error' }
    $items = @()
    if ($Sel) {
        if ($Sel.cli) { $items += 'cli' }
        if ($Sel.spaces) { $items += 'spaces' }
        if ($Sel['cua-driver']) { $items += 'cua_driver' }
        if ($Sel.host) { $items += 'host' }
    }
    $pv = if ($script:TelVersion) { $script:TelVersion } elseif ($Version) { $Version.TrimStart('v') } else { '' }
    if ($pv -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$') { $pv = '0.0.0' }
    $isWin = (-not (Test-Path variable:IsWindows)) -or $IsWindows
    $os = if ($isWin) { 'windows' } elseif ($IsMacOS) { 'macos' } elseif ($IsLinux) { 'linux' } else { 'other' }
    $major = [int][Environment]::OSVersion.Version.Major
    if ($major -gt 999 -or $major -lt 0) { $major = 0 }
    $archRaw = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } elseif ($env:PROCESSOR_ARCHITECTURE) { $env:PROCESSOR_ARCHITECTURE } else { [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() }
    $arch = switch -Regex ($archRaw) { '^(AMD64|x64|X64|x86_64)$' { 'x86_64' } '^(ARM64|Arm64|aarch64)$' { 'arm64' } default { 'other' } }
    $u = New-TelHex
    $uuid = '{0}-{1}-4{2}-8{3}-{4}' -f $u.Substring(0, 8), $u.Substring(8, 4), $u.Substring(13, 3), $u.Substring(17, 3), $u.Substring(20, 12)
    $props = [ordered]@{
        telemetry_schema_version = 1; event_version = 1; product = 'cli'; product_version = $pv
        os_family = $os; os_major = $major; arch = $arch; is_ci = [bool]$script:Tel.Ci
        is_synthetic = ((ConvertTo-TelSwitch $env:CUA_TELEMETRY_SYNTHETIC) -eq 'on'); process_session_id = $script:Tel.Session
        sample_rate = 1; '$process_person_profile' = $false; '$geoip_disable' = $true
        '$lib' = 'cua-installer'; '$lib_version' = '1.0.0'
        step = $Step; outcome = $outcome; install_stage = $Stage; error_kind = $Kind; installer = 'ps1'
        items = $(if ($items.Count) { $items -join '+' } else { 'none' })
    }
    $event = [ordered]@{ event = 'cua_installer_step'; distinct_id = $script:Tel.Id; uuid = $uuid
        timestamp = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ'); properties = $props }
    return (ConvertTo-Json -Depth 6 -Compress ([ordered]@{ api_key = $script:Tel.Key; batch = @($event) }))
}

function Send-CuaInstallerStep($Sel, [string]$Step, [string]$Stage = 'none', [string]$Kind = 'none') {
    if (-not $script:Tel -or $script:Tel.Ended) { return }
    if ($Step -ne 'installer_started') { $script:Tel.Ended = $true }
    try {
        $body = New-CuaInstallerStepBody $Sel $Step $Stage $Kind
        if ((ConvertTo-TelSwitch $env:CUA_TELEMETRY_DEBUG) -eq 'on') { Write-Host "[cua telemetry] $body" }
        Invoke-RestMethod -Method Post -Uri $script:Tel.Endpoint -ContentType 'application/json' -Body $body -TimeoutSec 3 | Out-Null
    } catch { Write-Verbose "install telemetry not sent: $_" }
}

function Get-CuaPlatform {
    param([string]$Arch = $env:CUA_INSTALL_ARCH)
    if (-not $Arch) {
        $Arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
        if (-not $Arch) { $Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString() }
    }
    switch -Regex ($Arch) {
        '^(AMD64|x64|x86_64)$' { return 'windows-x64' }
        '^(ARM64|Arm64|aarch64)$' { return 'windows-arm64' }
        default { Stop-Install "unsupported CPU architecture: $Arch" }
    }
}

function Test-Interactive {
    try { return [Environment]::UserInteractive -and -not [Console]::IsInputRedirected } catch { return $false }
}

function Confirm-Step([string]$Question, [bool]$Default = $true) {
    # Answered once the checklist was confirmed.
    if ($Yes -or $script:Picked -or -not (Test-Interactive)) { return $Default }
    $hint = if ($Default) { '[Y/n]' } else { '[y/N]' }
    $answer = Read-Host "$Question $hint"
    if ($answer -match '^(y|yes)$') { return $true }
    if ($answer -match '^(n|no)$') { return $false }
    return $Default
}

# The item ids in a comma list (cli dropped), or an error.
function ConvertTo-CuaItems([string]$List) {
    $out = @()
    foreach ($item in @($List -split '[,\s]+' | Where-Object { $_ })) {
        if ($item -eq 'cli') { continue }
        if ($CuaItems -notcontains $item) { Stop-Install "unknown item '$item' (valid: cli, spaces, cua-driver, host)" }
        if ($out -notcontains $item) { $out += $item }
    }
    return $out
}

# The selection before the checklist: defaults, legacy switches, -Select/-Only.
function Get-CuaSelection {
    param([string]$SelectList = $Select, [string]$OnlyList = $Only, [bool]$Cli = [bool]$CliOnly,
        [bool]$App = [bool]$AppOnly, [string]$InstallMode = $Mode)
    if ($Cli -and $App) { Stop-Install '-CliOnly and -AppOnly are mutually exclusive' }
    if ($OnlyList -and $SelectList) { Stop-Install '-Only and -Select are mutually exclusive' }
    $extra = @(ConvertTo-CuaItems "$SelectList,$OnlyList")
    if ($Cli -and $extra.Count -and -not $Pair) { Stop-Install "-CliOnly installs only the CLI; use -Only $($extra -join ',') instead" }
    if ($App -and ($extra -contains 'cua-driver' -or $extra -contains 'host')) { Stop-Install '-AppOnly skips the CLI, which cua-driver and host need' }
    $sel = [ordered]@{ cli = -not $App; spaces = $false; 'cua-driver' = $false; host = $false }
    $list = if ($OnlyList -or $Cli) { $OnlyList } else { $SelectList }
    # The app is a default, as on macOS and Linux (not with -Only, -CliOnly,
    # -Select naming items, or a pairing code, which adds a host machine).
    if (-not ($OnlyList -or $Cli -or $Pair -or "$SelectList".Trim(' ', ',', "`t"))) { $sel.spaces = $true }
    foreach ($item in @(ConvertTo-CuaItems $list)) { $sel[$item] = $true }
    # A pairing code adds this machine: the CLI and host setup.
    if ($Pair) {
        if ($App) { Stop-Install '-Pair needs the CLI; drop -AppOnly' }
        $sel.host = $true
    }
    if ($NoHost) {
        if ($Pair) { Stop-Install '-NoHost and -Pair contradict each other: -Pair adds this computer' }
        if ($sel.host) { Stop-Install '-NoHost and -Select host contradict each other' }
        if ($NoProvideSpaces) { Stop-Install '-NoProvideSpaces goes with adding this computer; drop -NoHost' }
    }
    # Legacy: -AppOnly and -Mode mean the app, as they always did.
    if ($App -or ($InstallMode -and -not $Cli)) { $sel.spaces = $true }
    return $sel
}

function Test-WantsChecklist {
    return (-not $Pair -and -not $Yes -and -not $Only -and -not $CliOnly -and -not $AppOnly -and
        $env:CUA_INSTALL_NONINTERACTIVE -ne '1' -and (Test-Interactive))
}

# Numbered list: what Cua Spaces is, what is always installed, then the
# optional rows. Toggle numbers, Enter to install. `host` is not a row (the
# app's first run asks how to use this computer; -Select host is for scripts).
function Read-CuaSelection($Sel, [scriptblock]$Reader = { Read-Host 'Type a number to switch an item on or off. Press Enter to install' }) {
    $rows = @()
    if ($script:SpacesSupported) { $rows += 'spaces' }
    $rows += 'cua-driver'
    $labels = @{ spaces = 'Cua Spaces app: lets your AI agents use computers'; 'cua-driver' = 'Cua Driver: lets AI agents use your apps while you keep working' }
    $help = @{
        spaces = 'Open the app to sign in, connect your AI agents and watch them work.'
        'cua-driver' = 'For advanced users. Adds it to Claude Code, Codex and other coding agents.'
    }
    Write-Host ''
    Write-Host 'Cua Spaces lets your AI agents use computers, and lets you watch them work.'
    Write-Host ''
    Write-Host 'Needed, so always installed:'
    Write-Host '  Command-line tools: the "cua" program that the app and your AI agents use.'
    if ($Sel.host) { Write-Host 'Also: your other devices will be able to use this computer (you asked for this with -Select host).' }
    Write-Host ''
    Write-Host 'Choose what else to add:'
    Write-Host ''
    while ($true) {
        for ($i = 0; $i -lt $rows.Count; $i++) {
            $box = if ($Sel[$rows[$i]]) { '[x]' } else { '[ ]' }
            Write-Host "  $($i + 1) $box $($labels[$rows[$i]])"
            Write-Host "        $($help[$rows[$i]])"
        }
        $line = & $Reader
        if (-not $line) { break }
        foreach ($tok in @($line -split '[,\s]+')) {
            $n = 0
            if ([int]::TryParse($tok, [ref]$n) -and $n -ge 1 -and $n -le $rows.Count) {
                $id = $rows[$n - 1]
                $Sel[$id] = -not $Sel[$id]
            }
        }
    }
    $script:Picked = $true
    return $Sel
}

function Get-ManifestUrl {
    if ($env:CUA_INSTALL_MANIFEST_URL) { return $env:CUA_INSTALL_MANIFEST_URL }
    if ($Version) { return "$BaseUrl/cua-sdk-v$($Version.TrimStart('v'))/release-artifacts.json" }
    return "$BaseUrl/$LatestTag/release-artifacts.json"
}

# HTTPS only. Plain HTTP is allowed only to a loopback host, and only when the
# manifest itself is unset or local (tests, local mirrors); file:// only when
# the manifest itself is a local file.
function Assert-DownloadUrl([string]$Url, [string]$ManifestUrl = '') {
    $uri = $null
    if (-not [Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$uri) -or $Url -match '\s') {
        Stop-Install "refusing a malformed download URL: $Url"
    }
    if ($uri.Scheme -eq 'https') { return }
    $from = $null
    if ($ManifestUrl) { [void][Uri]::TryCreate($ManifestUrl, [UriKind]::Absolute, [ref]$from) }
    if ($uri.Scheme -eq 'http' -and $uri.IsLoopback -and -not $uri.UserInfo) {
        if ($ManifestUrl -and -not ($from -and ($from.Scheme -eq 'file' -or ($from.Scheme -eq 'http' -and $from.IsLoopback)))) {
            Stop-Install "refusing a loopback http:// URL from a remote manifest: $Url"
        }
        return
    }
    if ($uri.Scheme -eq 'file') {
        if ($ManifestUrl -and -not ($from -and $from.Scheme -eq 'file')) { Stop-Install "refusing a file:// URL from a remote manifest: $Url" }
        return
    }
    Stop-Install "refusing a non-HTTPS download: $Url"
}

# TLS 1.2 or newer. Windows PowerShell 5.1 may default to TLS 1.0/1.1. TLS 1.3
# is added where Windows supports it (Windows 11, Windows Server 2022).
function Get-DownloadTlsProtocol {
    $tls = [Net.SecurityProtocolType]::Tls12
    if ([Environment]::OSVersion.Platform -eq 'Win32NT' -and [Environment]::OSVersion.Version.Build -ge 20348 -and
        [Enum]::GetNames([Net.SecurityProtocolType]) -contains 'Tls13') {
        $tls = $tls -bor [Net.SecurityProtocolType]'Tls13'
    }
    return $tls
}

# Downloads Url to Dest, a new file. Redirects are followed here, one at a
# time, so that every hop is checked before it is requested: from an https URL
# only https, never plain HTTP, loopback or file.
function Get-Remote([string]$Url, [string]$Dest, [string]$ManifestUrl = '') {
    Assert-DownloadUrl $Url $ManifestUrl
    if (([Uri]$Url).Scheme -eq 'file') {
        # Never overwrites: an existing file (or link) at Dest is an error.
        [IO.File]::Copy(([Uri]$Url).LocalPath, $Dest, $false)
        return
    }
    try {
        [Net.ServicePointManager]::SecurityProtocol = Get-DownloadTlsProtocol
        $at = [Uri]$Url
        $resp = $null
        for ($hop = 0; -not $resp; $hop++) {
            if ($hop -gt 10) { throw 'too many redirects' }
            $req = [Net.WebRequest]::Create($at)
            $req.AllowAutoRedirect = $false
            $req.UserAgent = 'cua-install'
            $resp = $req.GetResponse()
            if (@(301, 302, 303, 307, 308) -contains [int]$resp.StatusCode) {
                $location = $resp.Headers['Location']
                $resp.Close()
                $resp = $null
                if (-not $location) { throw 'a redirect without a location' }
                $next = [Uri]::new($at, $location)
                try { Assert-DownloadUrl $next.AbsoluteUri $at.AbsoluteUri }
                catch { throw "refusing a redirect to a non-HTTPS URL: $($next.AbsoluteUri)" }
                $at = $next
            }
        }
        try {
            if ([int]$resp.StatusCode -ne 200) { throw "HTTP status $([int]$resp.StatusCode)" }
            $in = $resp.GetResponseStream()
            # CreateNew: an existing file (or link) at Dest is an error.
            $out = [IO.FileStream]::new($Dest, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
            try { $in.CopyTo($out) } finally { $out.Dispose(); $in.Dispose() }
            if ($resp.ContentLength -ge 0 -and (Get-Item -LiteralPath $Dest).Length -ne $resp.ContentLength) { throw 'the download is incomplete' }
        } finally { $resp.Close() }
    } catch {
        Stop-Install "download failed: $Url ($($_.Exception.Message))"
    }
}

# A new directory with an unpredictable name for the downloads. On Windows only
# this user, administrators and SYSTEM can write to it: the shared temporary
# directory of an elevated or SYSTEM shell lets other users add files.
function New-StagingDir {
    $path = Join-Path ([IO.Path]::GetTempPath()) ('cua-install-' + [Guid]::NewGuid().ToString('N'))
    if (Test-Path -LiteralPath $path) { Stop-Install "cannot create ${path}: it already exists" }
    if ([Environment]::OSVersion.Platform -ne 'Win32NT') {
        New-Item -ItemType Directory -Path $path | Out-Null
        return $path
    }
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetAccessRuleProtection($true, $false)
    $me = [Security.Principal.WindowsIdentity]::GetCurrent().User
    foreach ($sid in @($me, [Security.Principal.SecurityIdentifier]'S-1-5-18', [Security.Principal.SecurityIdentifier]'S-1-5-32-544')) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'FullControl', 'ContainerInherit, ObjectInherit', 'None', 'Allow'))
    }
    # The directory gets its permissions as it is created, not afterwards.
    if ($PSVersionTable.PSEdition -eq 'Desktop') { [void][IO.Directory]::CreateDirectory($path, $acl) }
    else { [IO.FileSystemAclExtensions]::Create([IO.DirectoryInfo]::new($path), $acl) }
    return $path
}

function Resolve-ArtifactUrl([string]$Value, [string]$ManifestUrl) {
    if ($Value -match '://') { return $Value }
    $dir = $ManifestUrl.Substring(0, $ManifestUrl.LastIndexOf('/'))
    return "$dir/$Value"
}

function Find-Artifact($Manifest, [string]$Component, [string]$Platform, [string]$Kind) {
    $hit = @($Manifest.artifacts | Where-Object { $_.component -eq $Component -and $_.platform -eq $Platform -and $_.kind -eq $Kind })
    if ($hit.Count -eq 0) { return $null }
    return $hit[0]
}

# A string field of a manifest entry, or '' when it is missing.
function Get-EntryField($Entry, [string]$Name) {
    $field = $Entry.PSObject.Properties[$Name]
    if ($field -and $field.Value -is [string]) { return $field.Value }
    return ''
}

# Refuses a manifest entry that is incomplete, whose name is not a plain file
# name of the expected type (no path, drive letter, alternate stream, leading
# dash or dot, or device name), or, with -Version, whose CLI is another version.
function Assert-ManifestEntry($Entry, [string]$Component, [string]$Kind) {
    $name = Get-EntryField $Entry 'name'
    $extension = switch ($Kind) { 'zip' { '.zip' } 'msi' { '.msi' } 'nsis' { '.exe' } default { Stop-Install "unknown artifact kind: $Kind" } }
    if ($name -cnotmatch '^[A-Za-z0-9][A-Za-z0-9._+-]*\z' -or $name.Contains('..') -or
        $name -match '^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\.|\z)' -or
        -not $name.EndsWith($extension, [StringComparison]::OrdinalIgnoreCase)) {
        Stop-Install "bad artifact name in manifest: $name"
    }
    if (-not (Get-EntryField $Entry 'url')) { Stop-Install "no download URL for $name in the release manifest" }
    if ((Get-EntryField $Entry 'sha256') -notmatch '^[0-9a-f]{64}\z') { Stop-Install "no valid sha256 for $name in the release manifest" }
    if ($Version -and $Component -eq 'cli') {
        $have = Get-EntryField $Entry 'version'
        if ($have -cne $Version.TrimStart('v')) { Stop-Install "the release manifest has cua '$have', not the requested -Version $Version; refusing to install it" }
    }
}

# The exact Sigstore identity that must have signed a manifest entry: the CLI
# by cd-cua-sdk.yml at refs/tags/cua-sdk-v<version>, the app by
# cd-cua-spaces.yml at refs/tags/cua-spaces-v<version>.
function Get-CosignIdentity($Entry) {
    $v = [string]$Entry.version
    if ($v -notmatch '^[0-9A-Za-z.+-]+\z') { return $null }
    switch ([string]$Entry.component) {
        'cli' { return "https://github.com/$Repo/.github/workflows/cd-cua-sdk.yml@refs/tags/cua-sdk-v$v" }
        'app' { return "https://github.com/$Repo/.github/workflows/cd-cua-spaces.yml@refs/tags/cua-spaces-v$v" }
        default { return $null }
    }
}

# The app's identity for a release rebuilt from an existing tag (rebuild_tag):
# cd-cua-spaces.yml at refs/heads/main. That ref says nothing about which tag
# was built, so it is only accepted with a signed claim for this tag and file
# (Test-RebuildClaim) and the workflow_dispatch trigger.
function Get-RebuiltIdentity { return "https://github.com/$Repo/.github/workflows/cd-cua-spaces.yml@refs/heads/main" }

# The full path of an installed signature tool, or '' (never an alias or function).
function Find-Verifier([string]$Name) {
    $tool = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($tool) { return $tool.Source }
    return ''
}

# Runs a signature tool without its output; true only when it exits with 0.
function Test-VerifierExit([string]$Tool, [string[]]$ToolArgs) {
    # cosign reports success on stderr, which Windows PowerShell 5.1 turns
    # into an error when redirected under 'Stop'.
    $ErrorActionPreference = 'Continue'
    try { & $Tool @ToolArgs *> $null } catch { return $false }
    return ($LASTEXITCODE -eq 0)
}

function Test-CosignBundle([string]$Cosign, [string]$File, [string]$Bundle, [string]$Identity, [bool]$Rebuilt) {
    $cosignArgs = @('verify-blob', '--bundle', $Bundle, '--certificate-identity', $Identity,
        '--certificate-oidc-issuer', 'https://token.actions.githubusercontent.com')
    if ($Rebuilt) {
        # A push, schedule or pull_request run of the same workflow never passes.
        $cosignArgs += @('--certificate-github-workflow-repository', $Repo,
            '--certificate-github-workflow-ref', 'refs/heads/main',
            '--certificate-github-workflow-trigger', 'workflow_dispatch')
    }
    return (Test-VerifierExit $Cosign ($cosignArgs + $File))
}

# rebuild-claim.txt, next to the artifact and signed by the same run, ties a
# main-branch signature to a tag: a "tag cua-spaces-v<version>" line and
# "<sha256>  <name>" for every asset. It must verify under the rebuilt
# identity, name this tag and list this file's sha256 under its name.
function Test-RebuildClaim([string]$Cosign, [string]$File, [string]$BundleUrl, [string]$Version, [string]$ManifestUrl) {
    $claim = "$File.rebuild-claim.txt"
    $dir = $BundleUrl.Substring(0, $BundleUrl.LastIndexOf('/'))
    Get-Remote "$dir/rebuild-claim.txt" $claim $ManifestUrl
    Get-Remote "$dir/rebuild-claim.txt.sigstore.json" "$claim.sigstore.json" $ManifestUrl
    if (-not (Test-CosignBundle $Cosign $claim "$claim.sigstore.json" (Get-RebuiltIdentity) $true)) { return $false }
    $lines = @(Get-Content -LiteralPath $claim)
    if ($lines -cnotcontains "tag cua-spaces-v$Version") { return $false }
    $sha = Get-Sha256Hex $File
    return ($lines -ccontains "$sha  $(Split-Path -Leaf $File)")
}

# True when a cosign or minisign signature verified. A computer that can check
# signatures (cosign, or a minisign key) must see one verify: a manifest that
# lists none is refused, not trusted. Only a computer with neither goes on with
# the sha256 alone, and the summary says so.
function Test-Signature([string]$File, $Entry, [string]$ManifestUrl) {
    $name = Split-Path -Leaf $File
    $minisig = Get-EntryField $Entry 'minisig'
    $minisign = Find-Verifier 'minisign'
    if ($minisig -and $MinisignPubkey -and $minisign) {
        Get-Remote (Resolve-ArtifactUrl $minisig $ManifestUrl) "$File.minisig" $ManifestUrl
        if (-not (Test-VerifierExit $minisign @('-Vqm', $File, '-x', "$File.minisig", '-P', $MinisignPubkey))) {
            Stop-Install "minisign signature check failed for $name"
        }
        return $true
    }
    $cosign = Find-Verifier 'cosign'
    if ($cosign) {
        $bundle = Get-EntryField $Entry 'cosign_bundle'
        if (-not $bundle) { Stop-Install "the release manifest lists no cosign signature for $name; refusing to install it" }
        $bundleUrl = Resolve-ArtifactUrl $bundle $ManifestUrl
        $bundlePath = "$File.sigstore.json"
        Get-Remote $bundleUrl $bundlePath $ManifestUrl
        $identity = Get-CosignIdentity $Entry
        if (-not $identity) { Stop-Install "no release identity for $name in the manifest" }
        $verified = Test-CosignBundle $cosign $File $bundlePath $identity $false
        if (-not $verified -and [string]$Entry.component -eq 'app' -and
            (Test-CosignBundle $cosign $File $bundlePath (Get-RebuiltIdentity) $true)) {
            $verified = Test-RebuildClaim $cosign $File $bundleUrl ([string]$Entry.version) $ManifestUrl
        }
        if (-not $verified) { Stop-Install "cosign signature check failed for $name" }
        return $true
    }
    if ($MinisignPubkey) {
        if (-not $minisig) { Stop-Install "a minisign key is set, but the release manifest lists no minisign signature for $name; refusing to install it" }
        Stop-Install "a minisign key is set, but minisign is not installed; cannot check the signature of $name"
    }
    if ($minisig -and $minisign) {
        Stop-Install "no minisign key to check the signature of $name (set CUA_INSTALL_MINISIGN_PUBKEY, or install cosign)"
    }
    if ($RequireSignature) { Stop-Install "no verifiable signature for $name (install cosign)" }
    # The closing summary says signatures were not checked; the detail is for
    # -Verbose.
    if (-not $script:SigNoted) {
        $script:SigNoted = $true
        Write-Info 'release signatures were not checked, only sha256: cosign is not installed (-RequireSignature makes that an error)'
    }
    return $false
}

# Refuses a program or installer that is not signed by Cua AI, Inc.: Windows
# must find the Authenticode signature valid (intact, from a trusted authority),
# and the certificate must name exactly Cua as its common name and organization.
function Assert-Authenticode([string]$File, [string]$What) {
    try {
        $sig = Get-AuthenticodeSignature -LiteralPath $File -ErrorAction Stop
    } catch {
        Stop-Install "$What Authenticode signature verification failed: $($_.Exception.Message); refusing to install it."
    }
    if (-not $sig -or $sig.Status -ne 'Valid') {
        $why = if ($sig) { "$($sig.Status): $($sig.StatusMessage)" } else { 'no result' }
        Stop-Install "$What Authenticode signature is not valid ($why); refusing to install it."
    }
    # One "CN=..." or "O=..." line per name, without quotes.
    $names = @()
    if ($sig.SignerCertificate) {
        $names = @($sig.SignerCertificate.SubjectName.Decode(
                [Security.Cryptography.X509Certificates.X500DistinguishedNameFlags]'UseNewLines, DoNotUseQuotes') -split '\r?\n')
    }
    foreach ($attribute in 'CN', 'O') {
        $values = @($names | Where-Object { $_ -clike "$attribute=*" })
        if ($values.Count -ne 1 -or $values[0] -cne "$attribute=$AuthenticodePublisher") {
            Stop-Install "$What Authenticode signature signer is not $AuthenticodePublisher; refusing to install it."
        }
    }
    Write-Info "verified the Authenticode signature of $(Split-Path -Leaf $File) ($AuthenticodePublisher)"
}

# Whether the CLI's programs must carry Cua's Authenticode signature, which
# every trycua/cua release has. Staging builds may be unsigned
# (cd-cua-sdk.yml), and a manifest on this computer lists the user's own build.
function Test-CliAuthenticodeRequired([string]$ManifestUrl) {
    return ($Repo -eq 'trycua/cua' -and ([Uri]$ManifestUrl).Scheme -ne 'file')
}

# Downloads an artifact and checks its sha256 and signature. Returns its Path
# and whether a signature verified (Signed).
function Get-Artifact($Manifest, [string]$ManifestUrl, [string]$Component, [string]$Platform, [string]$Kind, [string]$Tmp) {
    $entry = Find-Artifact $Manifest $Component $Platform $Kind
    if (-not $entry) { Stop-Install "no $Component $Kind artifact for $Platform in the release manifest" }
    Assert-ManifestEntry $entry $Component $Kind
    $url = Resolve-ArtifactUrl $entry.url $ManifestUrl
    $dest = Join-Path $Tmp $entry.name
    if ($DryRun) {
        Write-Host "[dry-run] download $url (sha256 $($entry.sha256))"
        return @{ Path = $dest; Signed = $false }
    }
    Write-Info "downloading $($entry.name)"
    Get-Remote $url $dest $ManifestUrl
    $actual = Get-Sha256Hex $dest
    if ($actual -ne $entry.sha256.ToLowerInvariant()) {
        Stop-Install "checksum mismatch for $($entry.name) (the download is damaged or was changed; expected $($entry.sha256), got $actual); nothing was installed"
    }
    return @{ Path = $dest; Signed = (Test-Signature $dest $entry $ManifestUrl) }
}

function Get-CliBinDir {
    if ($Prefix) { return (Join-Path $Prefix 'bin') }
    $base = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData\Local' }
    return (Join-Path $base 'Programs\cua\bin')
}

function Add-UserPath([string]$Dir) {
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $parts = @(if ($current) { $current -split ';' | Where-Object { $_ } })
    if ($DryRun) { Write-Host "[dry-run] add $Dir to the user PATH"; return }
    # This terminal too, so `cua` works right away.
    if (@($env:Path -split ';') -notcontains $Dir) { $env:Path = "$env:Path;$Dir" }
    if ($parts -contains $Dir) { return }
    [Environment]::SetEnvironmentVariable('Path', (($parts + $Dir) -join ';'), 'User')
    Write-Step "Added $Dir to your user PATH (open a new terminal window to use cua)"
}

# True when cua version $A is strictly newer than $B (semver: a pre-release
# sorts before its release; a dev build, 0.0.0 or one naming "dev", counts
# as older than any release of the same or a later version). False when
# either does not parse. Mirrors cua-home's version.rs and install.sh.
function Read-CuaVersion([string]$V) {
    $V = $V.TrimStart('v')
    $dev = $V -match 'dev'
    $V = ($V -split '\+')[0]
    $pre = ''
    $i = $V.IndexOf('-')
    if ($i -ge 0) { $pre = $V.Substring($i + 1); $V = $V.Substring(0, $i) }
    if ($V -notmatch '^\d+\.\d+\.\d+$') { return $null }
    $core = [version]$V
    if ($core -eq [version]'0.0.0') { $dev = $true }
    return @{ Core = $core; Pre = $pre; Dev = $dev }
}

function Test-CuaVersionNewer([string]$A, [string]$B) {
    $x = Read-CuaVersion $A; $y = Read-CuaVersion $B
    if ($null -eq $x -or $null -eq $y) { return $false }
    if ($x.Dev -and -not $y.Dev) { return $x.Core -gt $y.Core }
    if (-not $x.Dev -and $y.Dev) { return $x.Core -ge $y.Core }
    if ($x.Core -ne $y.Core) { return $x.Core -gt $y.Core }
    if ($x.Pre -eq $y.Pre) { return $false }
    if ($x.Pre -eq '') { return $true }
    if ($y.Pre -eq '') { return $false }
    $xs = $x.Pre -split '\.'; $ys = $y.Pre -split '\.'
    for ($k = 0; $k -lt [Math]::Min($xs.Count, $ys.Count); $k++) {
        if ($xs[$k] -eq $ys[$k]) { continue }
        $xn = $xs[$k] -match '^\d+$'; $yn = $ys[$k] -match '^\d+$'
        if ($xn -and $yn) { return [int64]$xs[$k] -gt [int64]$ys[$k] }
        if ($xn) { return $false }
        if ($yn) { return $true }
        return [string]::CompareOrdinal($xs[$k], $ys[$k]) -gt 0
    }
    return $xs.Count -gt $ys.Count
}

# What a cua command prints, stderr included, one string per line; nothing when
# it cannot run. Windows PowerShell 5.1 turns redirected stderr into an error
# under 'Stop', so one warning from cua would end the install.
function Get-CuaOutput([string]$Cua, [string[]]$CuaArgs) {
    $ErrorActionPreference = 'Continue'
    try { return @($null | & $Cua @CuaArgs 2>&1 | ForEach-Object { "$_" }) } catch { return @() }
}

# The version a cua says it is, or ''.
function Get-CuaVersion([string]$Cua) {
    foreach ($line in @(Get-CuaOutput $Cua @('--version'))) { if ($line -match '^cua\s+(\S+)') { return $Matches[1] } }
    return ''
}

# The version of the daemon this cua finds running, or ''. `cua daemon status`
# prints "cua daemon X.Y.Z (pid N) ..." only when one is up.
function Get-RunningDaemonVersion([string]$Cua) {
    foreach ($line in @(Get-CuaOutput $Cua @('daemon', 'status'))) { if ($line -match '^cua daemon (\S+) \(pid ') { return $Matches[1] } }
    return ''
}

# After cua.exe was replaced: stops a daemon of the older version with the new
# cua and starts the new one, as install.sh does. Local Spaces run on.
function Restart-OldDaemon([string]$Cua, [string]$OldVersion) {
    $new = Get-CuaVersion $Cua
    if (-not $OldVersion -or -not $new -or $new -eq $OldVersion) { return }
    $null = Get-CuaOutput $Cua @('daemon', 'stop')
    if ($LASTEXITCODE -ne 0) { Write-Warning "the cua daemon $OldVersion is still running; run 'cua daemon stop' to finish updating to $new"; return }
    # Not Get-CuaOutput: a daemon that keeps its output open would hold the install.
    $started = $false
    try {
        $start = Start-Process -FilePath $Cua -ArgumentList 'daemon', 'start' -NoNewWindow -PassThru
        $null = $start.Handle
        $started = $start.WaitForExit(30000) -and $start.ExitCode -eq 0
    } catch { Write-Info "cua daemon start: $_" }
    if ($started) { Write-Step "Restarted the cua daemon ($OldVersion -> $new); your Spaces keep running" }
    else { Write-Warning "stopped the old cua daemon ($OldVersion); it starts again with the next cua command" }
}

# Puts Source at Target whole or not at all. Windows refuses to write to a
# program that is running but lets it be renamed, so the old file moves aside
# first; if it cannot be deleted yet, the next install or uninstall does it.
function Install-CuaFile([string]$Source, [string]$Target) {
    if (Test-Path -LiteralPath $Target -PathType Container) { Stop-Install "$Target is a directory; cannot install over it" }
    $id = [Guid]::NewGuid().ToString('N')
    $new = "$Target.new-$id"
    $old = "$Target.old-$id"
    try {
        Copy-Item -LiteralPath $Source -Destination $new -Force
        if (Test-Path -LiteralPath $Target) { Move-Item -LiteralPath $Target -Destination $old -Force }
        try { Move-Item -LiteralPath $new -Destination $Target -Force }
        catch {
            if (Test-Path -LiteralPath $old) { Move-Item -LiteralPath $old -Destination $Target -Force }
            throw
        }
    } finally {
        if (Test-Path -LiteralPath $new) { Remove-Item -LiteralPath $new -Force -ErrorAction SilentlyContinue }
    }
    $name = [regex]::Escape((Split-Path -Leaf $Target))
    Get-ChildItem -LiteralPath (Split-Path -Parent $Target) -File | Where-Object { $_.Name -match "^$name\.old-[0-9a-f]{32}$" } |
        ForEach-Object { Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue }
}

function Install-Cli($Manifest, [string]$ManifestUrl, [string]$Platform, [string]$Tmp) {
    $bin = Get-CliBinDir
    $target = Join-Path $bin 'cua.exe'
    # -CliOnly / -Only already said what to install.
    if (-not ($CliOnly -or $Only) -and -not (Confirm-Step "Install the command-line tools to ${target}?")) { Stop-Install 'cancelled; rerun with -Prefix DIR to choose another location' }
    # Never a downgrade: a newer cua already there stays, unless a version
    # was asked for (-Version rolls back on purpose).
    if (-not $Version -and (Test-Path -LiteralPath $target)) {
        $have = Get-CuaVersion $target
        $entry = Find-Artifact $Manifest 'cli' $Platform 'zip'
        if ($have -and $entry -and (Test-CuaVersionNewer $have ([string]$entry.version))) {
            Write-Step "Kept $target (cua $have is newer than the release's $($entry.version); use -Version $($entry.version) to go back)"
            return $target
        }
    }
    Write-Step "Installing the command-line tools to $target"
    $download = Get-Artifact $Manifest $ManifestUrl 'cli' $Platform 'zip' $Tmp
    $zip = $download.Path
    if ($DryRun) {
        Write-Host "[dry-run] install cua.exe -> $target"
    } else {
        $out = Join-Path $Tmp 'cli'
        Expand-Archive -LiteralPath $zip -DestinationPath $out -Force
        $exe = Get-ChildItem -LiteralPath $out -Recurse -Filter 'cua.exe' | Select-Object -First 1
        if (-not $exe) { Stop-Install "no cua.exe inside $(Split-Path -Leaf $zip)" }
        $script:CliSigned = $download.Signed
        if (Test-CliAuthenticodeRequired $ManifestUrl) {
            foreach ($program in @(Get-ChildItem -LiteralPath $out -Recurse -Filter '*.exe')) { Assert-Authenticode $program.FullName "cua $($program.Name)" }
            $script:CliSigned = $true
        }
        New-Item -ItemType Directory -Force -Path $bin | Out-Null
        $oldDaemon = if (Test-Path -LiteralPath $target -PathType Leaf) { Get-RunningDaemonVersion $target } else { '' }
        Install-CuaFile $exe.FullName $target
        # QEMU VMs' network gateway, and the static cua-spacesd injected into
        # OCI images that carry none, are found next to the CLI.
        foreach ($filter in 'cua-netgw.exe', 'cua-spacesd-linux-*') {
            Get-ChildItem -LiteralPath $out -Recurse -Filter $filter | ForEach-Object { Install-CuaFile $_.FullName (Join-Path $bin $_.Name) }
        }
        Restart-OldDaemon $target $oldDaemon
        Write-Info "installed $target"
        $script:DidCli = $target
    }
    $onPath = @($env:Path -split ';') -contains $bin
    if (-not $onPath) {
        if (-not $NoModifyPath) { Add-UserPath $bin }
        else {
            # Said at the end, after what was installed.
            $script:PathHint = @(
                "$bin is not on your PATH, the list of places your terminal looks for programs.",
                "To use cua, run this, then open a new terminal window:",
                "  [Environment]::SetEnvironmentVariable('Path', `"`$([Environment]::GetEnvironmentVariable('Path','User'));$bin`", 'User')"
            )
        }
    }
    return $target
}

function Get-AppInstallCommand([string]$File, [string]$Kind, [string]$InstallMode) {
    if ($Kind -eq 'msi') {
        $msiArgs = @('/i', "`"$File`"", '/qn', '/norestart')
        if ($InstallMode) { $msiArgs += "CUA_SPACES_MODE=$InstallMode" }
        return @{ FilePath = 'msiexec.exe'; ArgumentList = $msiArgs }
    }
    $nsisArgs = @('/S')
    if ($InstallMode) { $nsisArgs += "/MODE=$InstallMode" }
    return @{ FilePath = $File; ArgumentList = $nsisArgs }
}

function Install-App($Manifest, [string]$ManifestUrl, [string]$Platform, [string]$Tmp) {
    if (-not (Confirm-Step 'Install the Cua Spaces app?')) { Write-Step 'Skipping the Cua Spaces app'; return }
    Write-Step 'Installing the Cua Spaces app'

    $kind = $Installer
    if (-not (Find-Artifact $Manifest 'app' $Platform $kind)) {
        $kind = if ($kind -eq 'msi') { 'nsis' } else { 'msi' }
    }
    $file = (Get-Artifact $Manifest $ManifestUrl 'app' $Platform $kind $Tmp).Path
    $cmd = Get-AppInstallCommand $file $kind $Mode
    if ($DryRun) {
        Write-Host "[dry-run] $($cmd.FilePath) $($cmd.ArgumentList -join ' ')"
        return
    }
    # Setup.exe and .msi alike, right before it runs.
    Assert-Authenticode $file 'Cua Spaces'
    $script:AppSigned = $true
    Write-Info "installing Cua Spaces ($kind, silent)"
    $proc = Start-Process -FilePath $cmd.FilePath -ArgumentList $cmd.ArgumentList -Wait -PassThru
    if ($proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) { Stop-Install "Cua Spaces installer exited with $($proc.ExitCode)" }
    $script:DidApp = $true
}

function Get-DriverBinDir {
    if ($Prefix) { return (Join-Path $Prefix 'bin') }
    if ($env:CUA_DRIVER_RS_INSTALL_DIR) { return $env:CUA_DRIVER_RS_INSTALL_DIR }
    $base = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData\Local' }
    return (Join-Path $base 'Programs\Cua\cua-driver\bin')
}

function Get-DriverInstallArgs {
    $a = @()
    if ($RequireSignature) { $a += '-RequireSignature' }
    if ($NoModifyPath) { $a += '-NoPathUpdate' }
    return $a
}

function Get-PowerShellExe {
    $p = (Get-Process -Id $PID).Path
    if ($p -and (Split-Path -Leaf $p) -match '^(pwsh|powershell)(\.exe)?$') { return $p }
    if (Get-Command pwsh -ErrorAction SilentlyContinue) { return 'pwsh' }
    return 'powershell'
}

# cua-driver's own release installer (it checks each zip against the release's
# SHA256SUMS, its Sigstore bundle and the Authenticode signature), then the
# cua-driver skill and MCP server for your agents.
function Install-CuaDriver([string]$Cua, [string]$Tmp, [string]$ManifestUrl) {
    $url = if ($env:CUA_INSTALL_DRIVER_URL) { $env:CUA_INSTALL_DRIVER_URL } else { 'https://cua.ai/driver/install.ps1' }
    $script = Join-Path $Tmp 'cua-driver-install.ps1'
    $driverArgs = @(Get-DriverInstallArgs)
    $binDir = Get-DriverBinDir
    $exe = Get-PowerShellExe
    if ($DryRun) {
        Write-Host "[dry-run] download $url"
        Write-Host "[dry-run] $exe -NoProfile -ExecutionPolicy Bypass -File cua-driver-install.ps1 $($driverArgs -join ' ')"
    } else {
        Write-Step 'Installing Cua Driver and adding it to your AI agents'
        Get-Remote $url $script $ManifestUrl
        $saved = $env:CUA_DRIVER_RS_INSTALL_DIR
        if ($Prefix) { $env:CUA_DRIVER_RS_INSTALL_DIR = $binDir }
        try { & $exe -NoProfile -ExecutionPolicy Bypass -File $script @driverArgs } finally { $env:CUA_DRIVER_RS_INSTALL_DIR = $saved }
        if ($LASTEXITCODE -ne 0) { Stop-Install "the cua-driver installer failed (exit $LASTEXITCODE)" }
    }
    if ($NoSkills) { Write-Info 'adding the cua-driver MCP server to your agents (no skill: -NoSkills)' }
    else { Write-Info 'adding the cua-driver skill and MCP server to your agents' }
    $setup = @('agents', 'setup', '--cua-driver', '--agents', 'all', '--yes')
    if ($NoSkills) { $setup += '--no-skills' }
    $driver = Join-Path $binDir 'cua-driver.exe'
    if ($DryRun -or (Test-Path -LiteralPath $driver)) { $setup += @('--mcp-command', $driver) }
    if ($DryRun) { Write-Host "[dry-run] $Cua $($setup -join ' ')"; return }
    & $Cua @setup
    if ($LASTEXITCODE -ne 0) { Write-Warning 'agent setup for cua-driver did not finish; rerun: cua agents setup --cua-driver' }
    $script:DidDriver = $true
}

# Checks -Pair / -Relay: they end up on a command line.
function Test-PairArgs {
    if ($Pair -and $Pair -notmatch '^[A-Za-z0-9-]+$') { Stop-Install "-Pair: '$Pair' is not a pairing code (like K7QM-4XPB-2RHD)" }
    if ($Relay) {
        if (-not $Pair) { Stop-Install '-Relay goes with -Pair' }
        if ($Relay -notmatch '^(https://[A-Za-z0-9.-]+(:[0-9]+)?|http://(localhost|127\.0\.0\.1)(:[0-9]+)?)(/[A-Za-z0-9._%/-]*)?$') { Stop-Install '-Relay must be a plain https:// URL (plain http only for localhost)' }
    }
}

# Add this machine with a pairing code: joins the account (or team) that
# made it, with no sign-in here.
function Invoke-HostPair([string]$Cua) {
    $pairArgs = @('host', 'setup', '--pair', $Pair)
    if ($Relay) { $pairArgs += @('--relay', $Relay) }
    if ($DryRun) { Write-Host "[dry-run] $Cua $($pairArgs -join ' ')"; return }
    # A CLI released before pairing exists would fail with a bare
    # "unexpected argument '--pair'"; say what to do instead.
    $setupHelp = (Get-CuaOutput $Cua @('host', 'setup', '--help')) -join "`n"
    if ($setupHelp -notmatch '--pair') {
        $have = Get-CuaVersion $Cua
        Stop-Install "the installed cua CLI ($(if ($have) { "cua $have" } else { 'unknown' })) cannot add a machine with a code (no 'cua host setup --pair'); install a newer release (-Version) or sign in instead: cua auth login; cua host setup"
    }
    # It provides Spaces and keeps its screen private, as a computer added
    # by signing in does; sharing its desktop is a choice on its page.
    if ($setupHelp -match '--no-desktop') { $pairArgs += @('--no-desktop', '--provide-spaces') }
    Write-Step 'Adding this computer to your account (cua host setup --pair)'
    $null | & $Cua @pairArgs
    if ($LASTEXITCODE -ne 0) { Stop-Install 'adding this machine did not finish; if the code expired or was used, make a new one in Cua Spaces (Add a computer) and run: cua host setup --pair <code>' }
    Write-Host ''
    Write-Host 'This machine is added. It shows up in Cua Spaces on your other devices in a few seconds.'
}

# Host this machine: joins the relay as the signed-in account.
function Invoke-HostSetup([string]$Cua, $Sel) {
    if ($Pair) { Invoke-HostPair $Cua; return }
    $setupArgs = @('host', 'setup')
    if (-not $Sel.host) {
        # Added by signing in: a computer already set up keeps its settings,
        # and a new one provides Spaces with its screen kept private (sharing
        # its desktop is a choice on its page in Cua Spaces).
        if (-not $DryRun) {
            $status = (Get-CuaOutput $Cua @('host', 'status', '--json')) -join "`n"
            if ($status -match '"configured"\s*:\s*true') { $script:DidHost = $true; return }
        }
        if (-not $NoProvideSpaces) { $setupArgs += @('--no-desktop', '--provide-spaces') }
    }
    if ($NoProvideSpaces) { $setupArgs += '--no-provide-spaces' }
    if ($DryRun) { Write-Host "[dry-run] $Cua $($setupArgs -join ' ')"; return }
    Write-Step 'Adding this computer to your account (cua host setup)'
    if (Test-Interactive) { & $Cua @setupArgs } else { $null | & $Cua @setupArgs }
    if ($LASTEXITCODE -ne 0) { Write-Warning "adding this computer did not finish; run 'cua host setup' to try again (sign in first with 'cua auth login')" }
    else { $script:DidHost = $true }
}

# -Pair on a computer that already has Cua: the `cua` that is there (it must
# know `host setup --pair`), or $null. -Prefix, -Version and
# CUA_INSTALL_REINSTALL=1 install anyway.
function Find-ExistingCua {
    if (-not $Pair -or $Prefix -or $Version -or $env:CUA_INSTALL_REINSTALL -eq '1') { return $null }
    $candidates = @()
    $onPath = Get-Command cua -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($onPath) { $candidates += $onPath.Source }
    if ($env:LOCALAPPDATA) { $candidates += (Join-Path $env:LOCALAPPDATA 'Programs\cua\bin\cua.exe') }
    foreach ($candidate in $candidates) {
        if (-not (Test-Path -LiteralPath $candidate)) { continue }
        $help = (Get-CuaOutput $candidate @('host', 'setup', '--help')) -join "`n"
        if ($help -match '--pair') { return $candidate }
    }
    return $null
}

# "a, b and c" from a list of phrases.
function Join-And([string[]]$Items) {
    if ($Items.Count -le 1) { return ($Items -join '') }
    if ($Items.Count -eq 2) { return "$($Items[0]) and $($Items[1])" }
    return (($Items[0..($Items.Count - 2)] -join ', ') + " and $($Items[-1])")
}

# How the CLI and app downloads were checked, for the summary. Their sha256
# always was; a signature counts only when one verified.
function Get-CheckedNote {
    $signed = @()
    $unsigned = @()
    if ($script:DidCli) { if ($script:CliSigned) { $signed += 'the command-line tools' } else { $unsigned += 'the command-line tools' } }
    if ($script:DidApp) { if ($script:AppSigned) { $signed += 'the app' } else { $unsigned += 'the app' } }
    if (-not ($signed.Count + $unsigned.Count)) { return '' }
    if (-not $unsigned.Count) { return ' (signatures verified)' }
    if (-not $signed.Count) { return ' (checksums verified, signatures not checked)' }
    return " (checksums verified, signature verified only for $($signed -join ' and '))"
}

# The closing lines: what was installed, then what to do next, in plain words.
function Write-CuaSummary($Sel) {
    if ($DryRun -or $Pair) { return }
    $did = @()
    if ($script:DidCli) { $did += 'the command-line tools' }
    if ($script:DidApp) { $did += 'the Cua Spaces app' }
    if ($script:DidDriver) { $did += 'Cua Driver' }
    Write-Host ''
    if ($did.Count -gt 0) {
        Write-Host "Installed $(Join-And $did)$(Get-CheckedNote)."
    }
    if ($script:DidHost) { Write-Host 'This computer is added to your account. It shows up in Cua Spaces on your other devices.' }
    if ($script:DidApp) {
        if ($script:SignedIn) { Write-Host 'Next: open Cua Spaces from the Start menu.' }
        else { Write-Host 'Next: open Cua Spaces from the Start menu. It guides you through signing in and connecting your AI agents. Signing in adds this computer to your account.' }
        if ($Sel.cli) {
            if ($script:SignedIn) { Write-Host 'To connect more AI agents later, run "cua agents setup" in a terminal.' }
            else { Write-Host 'Prefer a terminal? Run "cua auth login" to sign in, then "cua agents setup" to connect your AI agents.' }
        }
    } elseif ($Sel.cli) {
        if ($script:SignedIn) { Write-Host 'Next: run "cua agents setup" to connect your AI agents.' }
        else {
            Write-Host 'Next: run "cua auth login" to sign in, then "cua agents setup" to connect your AI agents.'
            Write-Host '(No web browser on this computer? Run "cua auth login --remote" instead.)'
        }
        if (-not $script:DidHost -and -not $NoHost) { Write-Host 'To add this computer to your account, run "cua host setup" after signing in.' }
    }
}

function Invoke-CuaInstall {
    # Function scope: `irm | iex` runs in the caller's session, so keep these local.
    Set-StrictMode -Version 3
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    # A relative folder would end up in the user PATH as it is.
    if ($Prefix) { $Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix) }
    Test-PairArgs
    $sel = Get-CuaSelection
    Initialize-CuaTelemetry
    $script:TelStage = 'platform'
    $savedTls = [Net.ServicePointManager]::SecurityProtocol
    try {
        Invoke-CuaInstallSteps $sel
        $script:TelStage = 'other'
        Send-CuaInstallerStep $sel 'installer_completed'
    } catch {
        Send-CuaInstallerStep $sel 'installer_failed' $script:TelStage (Get-CuaInstallErrorKind "$_")
        throw
    } finally {
        # Stopped without an error (Ctrl+C): cancelled.
        Send-CuaInstallerStep $sel 'installer_failed' $script:TelStage 'cancelled'
        [Net.ServicePointManager]::SecurityProtocol = $savedTls
    }
}

function Invoke-CuaInstallSteps($sel) {
    if ($sel.spaces -and -not $script:SpacesSupported) {
        Write-Step 'Cua Spaces is not available on this platform; skipping the app'
        $sel.spaces = $false
    }
    if ($Version -and $Version.TrimStart('v') -notmatch '^\d+\.\d+\.\d+([-+][0-9A-Za-z.+-]+)?\z') { Stop-Install "-Version must look like 1.2.3, not '$Version'" }
    $platform = Get-CuaPlatform
    Send-CuaInstallerStep $sel 'installer_started'
    if (Test-WantsChecklist) {
        $picked = Read-CuaSelection $sel
        foreach ($k in @($picked.Keys)) { $sel[$k] = $picked[$k] }
    }
    if ($DryRun) { Write-Step 'Dry run: nothing will be changed' }
    $tmp = New-StagingDir
    try {
        $cua = $null
        $existing = Find-ExistingCua
        if ($existing) {
            Write-Step "cua is already installed at $existing; using it (CUA_INSTALL_REINSTALL=1 installs it again)"
            $sel.cli = $false
            $cua = $existing
        }
        $manifestUrl = $null
        # Nothing to download (-Pair on a computer that has Cua): no manifest to read.
        if ($sel.cli -or $sel.spaces -or $sel['cua-driver']) {
            $script:TelStage = 'manifest'
            $manifestUrl = Get-ManifestUrl
            $manifestFile = Join-Path $tmp 'release-artifacts.json'
            Get-Remote $manifestUrl $manifestFile
            $manifest = Get-Content -Raw -LiteralPath $manifestFile | ConvertFrom-Json
            if ($manifest.schema -ne 1) { Stop-Install "unsupported release manifest at $manifestUrl" }
            Write-Info "platform $platform, manifest $manifestUrl"
            # A per-platform release may carry no cli artifact; StrictMode rejects .version on $null.
            $cliArtifact = $manifest.artifacts | Where-Object { $_.component -eq 'cli' } | Select-Object -First 1
            $script:TelVersion = if ($cliArtifact) { "$($cliArtifact.version)" } else { '' }
        }
        $script:TelStage = 'cli'
        if ($sel.cli) { $cua = Install-Cli $manifest $manifestUrl $platform $tmp }
        if ($sel.spaces) {
            $script:TelStage = 'app'
            if ($Mode) {
                $cuaHome = if ($env:CUA_HOME) { $env:CUA_HOME } else { Join-Path $HOME '.cua' }
                $modeFile = Join-Path $cuaHome 'spaces-install-mode'
                if ($DryRun) { Write-Host "[dry-run] write $modeFile ($Mode)" }
                else {
                    New-Item -ItemType Directory -Force -Path $cuaHome | Out-Null
                    Set-Content -LiteralPath $modeFile -Value $Mode -NoNewline
                }
            }
            Install-App $manifest $manifestUrl $platform $tmp
        }
        # How Cua was installed, for the one-time first-run telemetry event
        # (a fixed enum value; no identifiers). Kept when already recorded.
        $telemetryDir = Join-Path $(if ($env:CUA_HOME) { $env:CUA_HOME } else { Join-Path $HOME '.cua' }) 'telemetry'
        $channelFile = Join-Path $telemetryDir 'install_channel'
        if ($DryRun) { Write-Host "[dry-run] record the install channel in $channelFile" }
        elseif (-not (Test-Path -LiteralPath $channelFile)) {
            try {
                New-Item -ItemType Directory -Force -Path $telemetryDir | Out-Null
                Set-Content -LiteralPath $channelFile -Value 'install_script'
            } catch { Write-Verbose "could not record the install channel: $_" }
        }
        $env:CUA_INSTALL_CHANNEL = 'install_script'
        $script:TelStage = 'driver'
        if ($sel['cua-driver']) { Install-CuaDriver $cua $tmp $manifestUrl }
        $script:TelStage = 'sign_in'
        # Cua Driver on its own: sign-in would run the Cua Spaces agent onboarding, which was not picked.
        $driverOnly = $sel['cua-driver'] -and -not $sel.spaces -and -not $sel.host
        if ($cua -and -not $Pair -and -not $CliOnly -and -not $NoOnboarding -and -not $DryRun -and -not $driverOnly -and (Test-Interactive)) {
            Write-Host ''
            Write-Step 'Signing in to Cua'
            & $cua auth login
            if ($LASTEXITCODE -ne 0) { Write-Warning 'Sign-in did not finish. Run "cua auth login" later (add --remote if this computer has no web browser).' } else { $script:SignedIn = $true }
        }
        $script:TelStage = 'host'
        # Signing in adds this computer (unless -NoHost); -Select host adds it
        # even without a sign-in here.
        if ($sel.host -or ($script:SignedIn -and -not $NoHost)) { Invoke-HostSetup $cua $sel }
        Write-CuaSummary $sel
        if ($script:PathHint) {
            Write-Host ''
            $script:PathHint | ForEach-Object { Write-Host $_ }
        }
    } finally {
        Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
    }
}

# Dot-sourcing with CUA_INSTALL_NO_RUN=1 loads the functions for tests.
if ($env:CUA_INSTALL_NO_RUN -ne '1') {
    Invoke-CuaInstall
}
