<#
.SYNOPSIS
Cua Cloud CLI preview installer for Windows.

.DESCRIPTION
    irm https://cua.ai/cloud/install.ps1 | iex
    & ([scriptblock]::Create((irm https://cua.ai/cloud/install.ps1))) -As cua-preview
    & ([scriptblock]::Create((irm https://cua.ai/cloud/install.ps1))) -Version 1.0.0-preview.1

Installs the standalone Cua Cloud CLI binary (`cua.exe`) for Dedicated macOS
environments from the rolling `cua-cloud-preview-latest` release manifest
(`cloud-cli-manifest.json`) or a specific `cua-cloud-v<version>` release.
Always verifies SHA-256 against both the manifest and `SHA256SUMS`, and
verifies the keyless Sigstore (cosign) bundle whenever `cosign` is installed.

.PARAMETER Prefix
Install directory for the binary (default: %LOCALAPPDATA%\Cua\bin).
.PARAMETER As
Installed binary filename (default: cua; `.exe` is appended if omitted).
.PARAMETER Version
Install this preview release (e.g. 1.0.0-preview.1).
.PARAMETER NoModifyPath
Do not add the install directory to the user PATH.
.PARAMETER RequireSignature
Fail unless a cosign signature verifies.
.PARAMETER DryRun
Print planned actions without changing files or PATH.
#>
[CmdletBinding()]
param(
    [string]$Prefix = '',
    [string]$As = 'cua',
    [string]$Version = '',
    [switch]$NoModifyPath,
    [switch]$RequireSignature,
    [switch]$DryRun
)

# Windows PowerShell 5.1 started from PowerShell 7 can inherit pwsh's
# PSModulePath and fail to autoload Desktop-edition modules. Put this edition's
# own Modules directory first before calling any module cmdlets.
if ($PSVersionTable.PSEdition -eq 'Desktop') {
    $desktopModules = Join-Path $PSHOME 'Modules'
    $modulePaths = @($desktopModules) + @(($env:PSModulePath -split ';') | Where-Object {
            $_ -and ($_ -notmatch '\\PowerShell\\') -and ($_.TrimEnd('\') -ne $desktopModules.TrimEnd('\'))
        })
    $env:PSModulePath = $modulePaths -join ';'
}

$Repo = if ($env:CUA_CLOUD_INSTALL_REPO) { $env:CUA_CLOUD_INSTALL_REPO } else { 'trycua/cua' }
$LatestTag = 'cua-cloud-preview-latest'
$CosignIssuer = 'https://token.actions.githubusercontent.com'

function Write-Info([string]$Message) { Write-Verbose "cua-cloud-install: $Message" }
function Stop-CloudInstall([string]$Message) { throw "cua-cloud-install: error: $Message" }

function Get-CloudPlatform {
    param([string]$Arch = $env:CUA_CLOUD_INSTALL_ARCH)
    if (-not $Arch) {
        $Arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
        if (-not $Arch) {
            $Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
        }
    }
    switch -Regex ($Arch) {
        '^(AMD64|x64|x86_64)$' { return 'windows-x64' }
        '^(ARM64|Arm64|aarch64)$' { return 'windows-arm64' }
        default { Stop-CloudInstall "unsupported CPU architecture: $Arch" }
    }
}

function Resolve-BinaryName([string]$Name) {
    if (-not $Name -or $Name -match '^\.' -or $Name -match '^-' -or $Name -match '[\\/]' -or $Name -match '\.\.' -or $Name -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$') {
        Stop-CloudInstall "-As must be a plain filename using letters, digits, dots, underscores, or hyphens, not '$Name'"
    }
    if ($Name.ToLowerInvariant().EndsWith('.exe')) {
        return $Name
    }
    return "$Name.exe"
}

function Resolve-RequestedVersion([string]$Raw) {
    if (-not $Raw) { return '' }
    $v = $Raw
    if ($v.StartsWith('cua-cloud-v')) { $v = $v.Substring('cua-cloud-v'.Length) }
    if ($v.StartsWith('v')) { $v = $v.Substring(1) }
    if ($v -notmatch '^\d+\.\d+\.\d+([-+][0-9A-Za-z.-]+)?$') {
        Stop-CloudInstall "-Version must look like 1.0.0-preview.1, not '$Raw'"
    }
    return $v
}

function Get-CloudBinDir {
    if ($Prefix) {
        return $Prefix.TrimEnd('\', '/')
    }
    $localAppData = if ($env:LOCALAPPDATA) { $env:LOCALAPPDATA } else { Join-Path $HOME 'AppData\Local' }
    return (Join-Path $localAppData 'Cua\bin')
}

function Assert-CloudDownloadUrl([string]$Url, [string]$ManifestUrl = '') {
    $uri = $null
    if (-not [Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$uri) -or $Url -match '\s') {
        Stop-CloudInstall "refusing a malformed download URL: $Url"
    }
    if (($uri.Scheme -eq 'https' -or $uri.Scheme -eq 'http') -and $uri.UserInfo) {
        Stop-CloudInstall "refusing a malformed download URL: $Url"
    }
    if ($uri.Scheme -eq 'https') { return }
    if ($uri.Scheme -eq 'http' -and $uri.IsLoopback) { return }
    if ($uri.Scheme -eq 'file') {
        if (-not $ManifestUrl -or $ManifestUrl -notlike 'file://*') {
            Stop-CloudInstall "refusing a file:// URL from a remote manifest: $Url"
        }
        return
    }
    Stop-CloudInstall "refusing a non-HTTPS download: $Url"
}

function Get-CloudRemoteFile([string]$Url, [string]$Dest, [string]$ManifestUrl = '') {
    Assert-CloudDownloadUrl $Url $ManifestUrl
    if ($Url -like 'file://*') {
        Copy-Item -LiteralPath ([Uri]$Url).LocalPath -Destination $Dest
        return
    }
    $final = $null
    try {
        $tls = [Net.SecurityProtocolType]::Tls12
        if ([Enum]::GetNames([Net.SecurityProtocolType]) -contains 'Tls13') {
            $tls = $tls -bor [Net.SecurityProtocolType]::Tls13
        }
        [Net.ServicePointManager]::SecurityProtocol = $tls
        $resp = Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -PassThru
        $br = $resp.BaseResponse
        if ($br.PSObject.Properties['ResponseUri']) { $final = $br.ResponseUri }
        elseif ($br.PSObject.Properties['RequestMessage'] -and $br.RequestMessage) { $final = $br.RequestMessage.RequestUri }
    } catch {
        Stop-CloudInstall "download failed: $Url ($($_.Exception.Message))"
    }
    if ($final -and $final.Scheme -ne 'https' -and -not ($final.Scheme -eq 'http' -and $final.IsLoopback)) {
        Remove-Item -Force -LiteralPath $Dest -ErrorAction SilentlyContinue
        Stop-CloudInstall "refusing a redirect to a non-HTTPS URL: $Url"
    }
}

function Resolve-CloudUrl([string]$Value, [string]$BaseFileUrl) {
    if ($Value -match '://') { return $Value }
    $dir = $BaseFileUrl.Substring(0, $BaseFileUrl.LastIndexOf('/'))
    return "$dir/$Value"
}

function Get-CloudSha256Hex([string]$Path) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try {
        return ([System.BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant()
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

function Find-Sha256SumsEntry([string]$SumsPath, [string]$FileName) {
    foreach ($line in @(Get-Content -LiteralPath $SumsPath)) {
        if ($null -ne $line -and $line -match '^\s*([0-9A-Fa-f]{64})[ \t]+\*?(.+?)\s*$') {
            if ($Matches[2] -ceq $FileName) {
                return $Matches[1].ToLowerInvariant()
            }
        }
    }
    return $null
}

function Test-CloudCosign([string]$File, $Entry, [string]$EntryVersion, [string]$ManifestUrl) {
    $bundleProp = $Entry.PSObject.Properties['cosign_bundle']
    $bundleVal = if ($bundleProp) { [string]$bundleProp.Value } else { '' }
    $cosign = Get-Command cosign -ErrorAction SilentlyContinue
    if ($bundleVal -and $cosign) {
        $bundleUrl = Resolve-CloudUrl $bundleVal $ManifestUrl
        $bundlePath = "$File.sigstore.json"
        Write-Info "downloading signature bundle $bundleUrl"
        Get-CloudRemoteFile $bundleUrl $bundlePath $ManifestUrl
        $identity = "https://github.com/$Repo/.github/workflows/cd-cua-cloud-cli.yml@refs/tags/cua-cloud-v$EntryVersion"
        & $cosign.Source verify-blob --bundle $bundlePath `
            --certificate-identity $identity `
            --certificate-oidc-issuer $CosignIssuer `
            $File *> $null
        if ($LASTEXITCODE -ne 0) {
            Stop-CloudInstall "cosign signature check failed for $(Split-Path -Leaf $File)"
        }
        Write-Info "verified cosign signature for $(Split-Path -Leaf $File)"
        return
    }
    if ($RequireSignature) {
        Stop-CloudInstall "no verifiable cosign signature for $(Split-Path -Leaf $File) (install cosign and ensure the release includes a cosign bundle)"
    }
    if ($bundleVal) {
        Write-Info 'cosign is not installed; skipping signature verification (SHA-256 verified; pass -RequireSignature to require cosign)'
    } else {
        Write-Info "manifest lists no cosign bundle for $(Split-Path -Leaf $File); SHA-256 verified"
    }
}

function Expand-CloudZipSafely([string]$ZipPath, [string]$DestDir) {
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
    try {
        $fullDest = [System.IO.Path]::GetFullPath($DestDir)
        if (-not $fullDest.EndsWith([System.IO.Path]::DirectorySeparatorChar)) {
            $fullDest += [System.IO.Path]::DirectorySeparatorChar
        }
        foreach ($item in $archive.Entries) {
            $entryName = $item.FullName
            if ([System.IO.Path]::IsPathRooted($entryName) -or $entryName -match '(^|[\\/])\.\.([\\/]|$)') {
                Stop-CloudInstall "refusing archive with unsafe path entry: $entryName"
            }
            $outPath = [System.IO.Path]::GetFullPath((Join-Path $DestDir $entryName))
            if (-not $outPath.StartsWith($fullDest, [System.StringComparison]::OrdinalIgnoreCase)) {
                Stop-CloudInstall "refusing archive with unsafe path entry: $entryName"
            }
        }
    } finally {
        $archive.Dispose()
    }
    Expand-Archive -LiteralPath $ZipPath -DestinationPath $DestDir -Force
}

function Get-InstalledCuaVersion([string]$BinaryPath) {
    if (-not (Test-Path -LiteralPath $BinaryPath)) { return '' }
    try {
        $first = (& $BinaryPath --version 2>$null | Select-Object -First 1)
        if ($first -and ($first -match '^cua\s+(\S+)')) {
            return $Matches[1]
        }
    } catch { }
    return ''
}

function Move-LegacyCuaIfNeeded([string]$BinDir, [string]$BinName, [string]$TargetPath) {
    if ($BinName.ToLowerInvariant() -ne 'cua.exe') { return }
    if (-not (Test-Path -LiteralPath $TargetPath)) { return }
    $existingVer = Get-InstalledCuaVersion $TargetPath
    if ($existingVer -match '^0\.') {
        $spacesTarget = Join-Path $BinDir 'cua-spaces.exe'
        if (Test-Path -LiteralPath $spacesTarget) {
            Write-Warning "cua-cloud-install: found legacy cua $existingVer at $TargetPath, but $spacesTarget already exists; replacing $TargetPath without moving it"
        } elseif ($DryRun) {
            Write-Host "[dry-run] move $TargetPath -> $spacesTarget (legacy cua $existingVer)"
        } else {
            Move-Item -LiteralPath $TargetPath -Destination $spacesTarget
            Write-Host "Moved legacy cua $existingVer to $spacesTarget"
        }
    } elseif ($existingVer -match '^[1-9]\d*\.') {
        Write-Info "existing $TargetPath is cua $existingVer; replacing in place"
    }
}

function Add-CloudUserPath([string]$Dir) {
    $norm = $Dir.TrimEnd('\', '/')
    $sessionParts = @($env:Path -split ';' | Where-Object { $_ })
    $inSession = $false
    foreach ($p in $sessionParts) {
        if ($p.TrimEnd('\', '/') -ieq $norm) { $inSession = $true; break }
    }
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $userParts = @(if ($current) { $current -split ';' | Where-Object { $_ } })
    $inUser = $false
    foreach ($p in $userParts) {
        if ($p.TrimEnd('\', '/') -ieq $norm) { $inUser = $true; break }
    }
    if ($inUser) {
        if (-not $inSession -and -not $DryRun) {
            $env:Path = if ($env:Path) { "$($env:Path.TrimEnd(';'));$norm" } else { $norm }
        }
        return
    }
    if ($NoModifyPath) {
        Write-Host "$norm is not on your user PATH. Add it with:"
        Write-Host "  [Environment]::SetEnvironmentVariable('Path', `"`$([Environment]::GetEnvironmentVariable('Path','User'));$norm`", 'User')"
        return
    }
    if ($DryRun) {
        Write-Host "[dry-run] add $norm to the user PATH"
        return
    }
    [Environment]::SetEnvironmentVariable('Path', (($userParts + $norm) -join ';'), 'User')
    if (-not $inSession) {
        $env:Path = if ($env:Path) { "$($env:Path.TrimEnd(';'));$norm" } else { $norm }
    }
    Write-Host "Added $norm to your user PATH (open a new terminal window to use the updated PATH)"
}

function Invoke-CloudInstall {
    Set-StrictMode -Version 3
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'

    if ($Repo -notmatch '^[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})/[A-Za-z0-9._-]{1,100}$') {
        Stop-CloudInstall "invalid CUA_CLOUD_INSTALL_REPO: $Repo"
    }

    $binName = Resolve-BinaryName $As
    $reqVersion = Resolve-RequestedVersion $Version
    $platform = Get-CloudPlatform
    $binDir = Get-CloudBinDir
    $target = Join-Path $binDir $binName

    $baseUrl = if ($env:CUA_CLOUD_INSTALL_BASE_URL) { $env:CUA_CLOUD_INSTALL_BASE_URL.TrimEnd('/') } else { "https://github.com/$Repo/releases/download" }
    $manifestUrl = if ($env:CUA_CLOUD_INSTALL_MANIFEST_URL) {
        $env:CUA_CLOUD_INSTALL_MANIFEST_URL
    } elseif ($reqVersion) {
        "$baseUrl/cua-cloud-v$reqVersion/cloud-cli-manifest.json"
    } else {
        "$baseUrl/$LatestTag/cloud-cli-manifest.json"
    }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('cua-cloud-install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $tmp | Out-Null
    $stage = $null
    try {
        Write-Info "platform $platform, manifest $manifestUrl"
        $manifestFile = Join-Path $tmp 'cloud-cli-manifest.json'
        Get-CloudRemoteFile $manifestUrl $manifestFile $manifestUrl
        $manifest = Get-Content -Raw -LiteralPath $manifestFile | ConvertFrom-Json
        if ($manifest.schema -ne 1) {
            Stop-CloudInstall "unsupported release manifest at $manifestUrl"
        }

        $entry = @($manifest.artifacts | Where-Object {
                $_.component -eq 'cloud-cli' -and $_.platform -eq $platform -and $_.kind -eq 'zip'
            }) | Select-Object -First 1
        if (-not $entry) {
            Stop-CloudInstall "no cloud-cli zip artifact for $platform in $manifestUrl"
        }

        $name = [string]$entry.name
        $entryVersion = [string]$entry.version
        $manifestSum = ([string]$entry.sha256).ToLowerInvariant()
        if (-not $name -or -not $entry.url -or -not $entryVersion -or $manifestSum -notmatch '^[0-9a-f]{64}$') {
            Stop-CloudInstall "incomplete manifest entry for $platform"
        }
        if ($name -match '[\\/]' -or $name.StartsWith('.') -or $name -match '\.\.') {
            Stop-CloudInstall "bad artifact name in manifest: $name"
        }
        if ($entryVersion -notmatch '^[0-9A-Za-z.+-]+$') {
            Stop-CloudInstall "bad version in manifest: $entryVersion"
        }
        if ($reqVersion -and $entryVersion -cne $reqVersion) {
            Stop-CloudInstall "manifest lists version $entryVersion, expected $reqVersion"
        }

        $url = Resolve-CloudUrl ([string]$entry.url) $manifestUrl
        if ($DryRun) {
            Write-Host "[dry-run] download $url (sha256 $manifestSum)"
            Move-LegacyCuaIfNeeded $binDir $binName $target
            Write-Host "[dry-run] install $binName $entryVersion -> $target"
            Add-CloudUserPath $binDir
            return
        }

        $zipPath = Join-Path $tmp $name
        Write-Info "downloading $name"
        Get-CloudRemoteFile $url $zipPath $manifestUrl

        $sumsUrl = Resolve-CloudUrl 'SHA256SUMS' $url
        $sumsPath = Join-Path $tmp 'SHA256SUMS'
        Write-Info 'downloading SHA256SUMS'
        Get-CloudRemoteFile $sumsUrl $sumsPath $manifestUrl

        $sumsSum = Find-Sha256SumsEntry $sumsPath $name
        if (-not $sumsSum) {
            Stop-CloudInstall "SHA256SUMS does not list $name; nothing was installed"
        }
        if ($sumsSum -cne $manifestSum) {
            Stop-CloudInstall "checksum mismatch for $name between manifest and SHA256SUMS; nothing was installed"
        }

        $actual = Get-CloudSha256Hex $zipPath
        if ($actual -cne $sumsSum) {
            Stop-CloudInstall "checksum mismatch for $name (expected $sumsSum, got $actual); nothing was installed"
        }
        Write-Info "verified sha256 for $name"

        Test-CloudCosign $zipPath $entry $entryVersion $manifestUrl

        $extractDir = Join-Path $tmp 'cli'
        New-Item -ItemType Directory -Force -Path $extractDir | Out-Null
        Expand-CloudZipSafely $zipPath $extractDir

        $exe = Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'cua.exe' | Select-Object -First 1
        if (-not $exe) {
            Stop-CloudInstall "no cua.exe inside $name"
        }

        New-Item -ItemType Directory -Force -Path $binDir | Out-Null
        $stage = Join-Path $binDir (".$binName.tmp." + $PID)
        Copy-Item -LiteralPath $exe.FullName -Destination $stage -Force

        Move-LegacyCuaIfNeeded $binDir $binName $target
        Move-Item -LiteralPath $stage -Destination $target -Force
        $stage = $null

        Write-Host "Installed $binName $entryVersion to $target"
        Add-CloudUserPath $binDir
        Write-Host "Next: run `"$($binName -replace '\.exe$', '') login`" to sign in to Cua Cloud."
    } finally {
        if ($stage -and (Test-Path -LiteralPath $stage)) {
            Remove-Item -Force -LiteralPath $stage -ErrorAction SilentlyContinue
        }
        if ($tmp -and (Split-Path -Leaf $tmp).StartsWith('cua-cloud-install-') -and (Test-Path -LiteralPath $tmp)) {
            Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
        }
    }
}

if ($env:CUA_CLOUD_INSTALL_NO_RUN -ne '1') {
    Invoke-CloudInstall
}
