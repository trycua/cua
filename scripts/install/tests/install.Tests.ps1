# Pester 5 tests for install.ps1. Hermetic: temp dirs, file:// release, no
# real installs (the app step is exercised with -DryRun only).
#   pwsh -c "Invoke-Pester scripts/install/tests -Output Detailed"

BeforeAll {
    function global:ConvertTo-FileUrl([string]$Path) {
        $p = $Path -replace '\\', '/'
        if (-not $p.StartsWith('/')) { $p = "/$p" }
        return "file://$p"
    }
    $script:Installer = Join-Path $PSScriptRoot '..' 'install.ps1'
    $script:Tool = Join-Path $PSScriptRoot '..' 'release_manifest.py'
    $script:Python = (Get-Command python3 -ErrorAction SilentlyContinue) ?? (Get-Command python)

    $script:Root = Join-Path ([IO.Path]::GetTempPath()) ("cua-ps-tests-" + [Guid]::NewGuid().ToString('N'))
    $script:Rel = Join-Path $Root 'release'
    New-Item -ItemType Directory -Force -Path $Rel, (Join-Path $Root 'stage') | Out-Null
    Set-Content -LiteralPath (Join-Path $Root 'stage/cua.exe') -Value 'fake cua'
    foreach ($arch in 'x64', 'arm64') {
        Compress-Archive -Path (Join-Path $Root 'stage/cua.exe') -DestinationPath (Join-Path $Rel "cua-cli-1.2.3-windows-$arch.zip")
        Set-Content -LiteralPath (Join-Path $Rel "cua-spaces-1.2.3-windows-$arch.msi") -Value 'msi'
        Set-Content -LiteralPath (Join-Path $Rel "cua-spaces-1.2.3-windows-$arch-setup.exe") -Value 'nsis'
    }
    $cli = Join-Path $Root 'cli.json'
    & $Python.Source $Tool --component cli --version 1.2.3 --dir $Rel --out $cli
    & $Python.Source $Tool --component app --version 1.2.3 --dir $Rel --merge $cli --out (Join-Path $Rel 'release-artifacts.json')
    $env:CUA_TEST_MANIFEST_URL = ConvertTo-FileUrl (Join-Path $Rel 'release-artifacts.json')
    $env:CUA_TEST_ROOT = $Root
    $env:CUA_TEST_INSTALLER = $Installer

    # The fake release is unsigned, which a computer with cosign refuses: a test
    # that wants a signature tool puts a fake one on PATH.
    $env:CUA_TEST_PATH = @($env:PATH -split [IO.Path]::PathSeparator | Where-Object {
            $_ -and -not (Get-ChildItem -LiteralPath $_ -Filter 'cosign*' -ErrorAction SilentlyContinue) -and
            -not (Get-ChildItem -LiteralPath $_ -Filter 'minisign*' -ErrorAction SilentlyContinue) }) -join [IO.Path]::PathSeparator

    function script:Invoke-Installer([hashtable]$Params, [hashtable]$Vars = @{}) {
        $saved = @{}
        # Install telemetry may only reach a loopback endpoint here.
        $all = @{ CUA_INSTALL_MANIFEST_URL = $env:CUA_TEST_MANIFEST_URL; CUA_INSTALL_ARCH = 'AMD64'; CUA_HOME = (Join-Path $env:CUA_TEST_ROOT 'cuahome'); CUA_TELEMETRY_FORBID_NETWORK = '1'; PATH = $env:CUA_TEST_PATH; CUA_INSTALL_MINISIGN_PUBKEY = $null }
        foreach ($k in $Vars.Keys) { $all[$k] = $Vars[$k] }
        foreach ($k in $all.Keys) { $saved[$k] = [Environment]::GetEnvironmentVariable($k); [Environment]::SetEnvironmentVariable($k, $all[$k]) }
        try {
            return (& $env:CUA_TEST_INSTALLER @Params *>&1 | Out-String)
        } finally {
            foreach ($k in $saved.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k]) }
        }
    }
}

AfterAll {
    Remove-Item -Recurse -Force -LiteralPath $env:CUA_TEST_ROOT -ErrorAction SilentlyContinue
}

Describe 'functions' {
    BeforeAll {
        $env:CUA_INSTALL_NO_RUN = '1'
        . $env:CUA_TEST_INSTALLER
        $env:CUA_INSTALL_NO_RUN = $null
    }

    It 'only downloads over HTTPS (loopback HTTP for tests)' {
        { Assert-DownloadUrl 'https://github.com/trycua/cua/a.zip' } | Should -Not -Throw
        { Assert-DownloadUrl 'http://127.0.0.1:8080/a.zip' } | Should -Not -Throw
        { Assert-DownloadUrl 'http://localhost/a.zip' } | Should -Not -Throw
        { Assert-DownloadUrl 'http://example.com/a.zip' } | Should -Throw '*non-HTTPS*'
        { Assert-DownloadUrl 'ftp://example.com/a.zip' } | Should -Throw '*non-HTTPS*'
        { Assert-DownloadUrl 'http://127.0.0.1:1@example.com/a.zip' } | Should -Throw '*non-HTTPS*'
        { Assert-DownloadUrl 'file:///tmp/a.zip' 'https://github.com/r.json' } | Should -Throw '*remote manifest*'
        { Assert-DownloadUrl 'file:///tmp/a.zip' 'file:///tmp/r.json' } | Should -Not -Throw
        { Assert-DownloadUrl 'http://127.0.0.1:1/a.zip' 'https://github.com/r.json' } | Should -Throw '*loopback*remote manifest*'
        { Assert-DownloadUrl 'http://127.0.0.1:1/a.zip' 'http://127.0.0.1:1/r.json' } | Should -Not -Throw
        { Assert-DownloadUrl 'http://127.0.0.1:1/a.zip' 'file:///tmp/r.json' } | Should -Not -Throw
    }

    It 'accepts a main-branch app signature only with the tag identity or a signed claim for the tag' {
        Get-CosignIdentity ([pscustomobject]@{ component = 'app'; version = '1.2.3' }) |
            Should -Be 'https://github.com/trycua/cua/.github/workflows/cd-cua-spaces.yml@refs/tags/cua-spaces-v1.2.3'
        Get-RebuiltIdentity | Should -Be 'https://github.com/trycua/cua/.github/workflows/cd-cua-spaces.yml@refs/heads/main'
    }

    # A POSIX shell script stands in for cosign: it passes only the main
    # identity pinned to the repository, the main ref and workflow_dispatch.
    It 'a rebuild claim must name this tag and list the artifact sha256' -Skip:($IsWindows) {
        $dir = Join-Path $env:CUA_TEST_ROOT 'claim'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $cosign = Join-Path $dir 'cosign'
        $main = Get-RebuiltIdentity
        Set-Content -LiteralPath $cosign -Value "#!/bin/sh`nid=; repo=; ref=; trig=; prev=`nfor a in `"`$@`"; do case `"`$prev`" in --certificate-identity) id=`$a;; --certificate-github-workflow-repository) repo=`$a;; --certificate-github-workflow-ref) ref=`$a;; --certificate-github-workflow-trigger) trig=`$a;; esac; prev=`$a; done`n[ `"`$id`" = '$main' ] && [ `"`$repo`" = trycua/cua ] && [ `"`$ref`" = refs/heads/main ] && [ `"`$trig`" = workflow_dispatch ] && exit 0`nexit 1"
        chmod +x $cosign
        $file = Join-Path $dir 'cua-spaces-1.2.3-windows-x64-setup.exe'
        Set-Content -LiteralPath $file -Value 'nsis'
        # Downloads never overwrite a file, so each check gets its own copy.
        function New-Copy([string]$To) {
            $to = Join-Path $dir $To
            New-Item -ItemType Directory -Path $to | Out-Null
            Copy-Item -LiteralPath $file -Destination $to -PassThru
        }
        $sha = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        Set-Content -LiteralPath (Join-Path $dir 'rebuild-claim.txt.sigstore.json') -Value '{}'
        $bundleUrl = (ConvertTo-FileUrl $dir) + '/cua-spaces-1.2.3-windows-x64-setup.exe.sigstore.json'
        $manifestUrl = (ConvertTo-FileUrl $dir) + '/release-artifacts.json'
        $name = Split-Path -Leaf $file

        Set-Content -LiteralPath (Join-Path $dir 'rebuild-claim.txt') -Value @('tag cua-spaces-v1.2.3', "$sha  $name")
        Test-RebuildClaim $cosign (New-Copy 'c1') $bundleUrl '1.2.3' $manifestUrl | Should -BeTrue

        Set-Content -LiteralPath (Join-Path $dir 'rebuild-claim.txt') -Value @('tag cua-spaces-v0.0.1', "$sha  $name")
        Test-RebuildClaim $cosign (New-Copy 'c2') $bundleUrl '1.2.3' $manifestUrl | Should -BeFalse

        Set-Content -LiteralPath (Join-Path $dir 'rebuild-claim.txt') -Value @('tag cua-spaces-v1.2.3', ('0' * 64) + "  $name")
        Test-RebuildClaim $cosign (New-Copy 'c3') $bundleUrl '1.2.3' $manifestUrl | Should -BeFalse
    }

    It 'orders cua versions as semver, a dev build older than its release' {
        Test-CuaVersionNewer '0.7.99' '0.7.0' | Should -BeTrue
        Test-CuaVersionNewer '0.10.0' '0.9.9' | Should -BeTrue
        Test-CuaVersionNewer '0.7.0' '0.7.0' | Should -BeFalse
        Test-CuaVersionNewer '0.6.0' '0.7.0' | Should -BeFalse
        Test-CuaVersionNewer '0.7.0' '0.7.0-rc.1' | Should -BeTrue
        Test-CuaVersionNewer '0.7.0-rc.1' '0.7.0' | Should -BeFalse
        Test-CuaVersionNewer '0.7.0-rc.10' '0.7.0-rc.9' | Should -BeTrue
        Test-CuaVersionNewer '0.7.0-dev' '0.7.0' | Should -BeFalse
        Test-CuaVersionNewer '0.7.0' '0.7.0-dev' | Should -BeTrue
        Test-CuaVersionNewer '0.8.0-dev' '0.7.0' | Should -BeTrue
        Test-CuaVersionNewer '0.0.0' '0.6.0' | Should -BeFalse
        Test-CuaVersionNewer 'junk' '0.7.0' | Should -BeFalse
    }

    It 'maps architectures' {
        Get-CuaPlatform -Arch 'AMD64' | Should -Be 'windows-x64'
        Get-CuaPlatform -Arch 'ARM64' | Should -Be 'windows-arm64'
        { Get-CuaPlatform -Arch 'x86' } | Should -Throw '*unsupported CPU architecture*'
    }

    It 'builds silent MSI and NSIS commands with the install mode' {
        $msi = Get-AppInstallCommand 'C:\t\a.msi' 'msi' 'host'
        $msi.FilePath | Should -Be 'msiexec.exe'
        $msi.ArgumentList | Should -Contain '/qn'
        $msi.ArgumentList | Should -Contain 'CUA_SPACES_MODE=host'
        $nsis = Get-AppInstallCommand 'C:\t\a.exe' 'nsis' 'client'
        $nsis.ArgumentList | Should -Be @('/S', '/MODE=client')
        (Get-AppInstallCommand 'C:\t\a.msi' 'msi' '').ArgumentList | Should -Not -Contain 'CUA_SPACES_MODE='
    }

    It 'parses item lists' {
        ConvertTo-CuaItems 'cli,cua-driver, host,cua-driver' | Should -Be @('cua-driver', 'host')
        @(ConvertTo-CuaItems '') | Should -HaveCount 0
        { ConvertTo-CuaItems 'bogus' } | Should -Throw "*unknown item 'bogus' (valid: cli, spaces, cua-driver, host)*"
    }

    It 'selects defaults, -Select, -Only and the legacy switches' {
        $d = Get-CuaSelection -SelectList '' -OnlyList '' -Cli $false -App $false -InstallMode ''
        @($d.cli, $d.spaces, $d['cua-driver'], $d.host) | Should -Be @($true, $true, $false, $false)
        (Get-CuaSelection -SelectList '' -OnlyList '' -Cli $true -App $false -InstallMode '').spaces | Should -BeFalse
        (Get-CuaSelection -SelectList 'cua-driver' -OnlyList '' -Cli $false -App $false -InstallMode '')['cua-driver'] | Should -BeTrue
        $o = Get-CuaSelection -SelectList '' -OnlyList 'host' -Cli $false -App $false -InstallMode ''
        @($o.cli, $o.spaces, $o.host) | Should -Be @($true, $false, $true)
        $a = Get-CuaSelection -SelectList '' -OnlyList '' -Cli $false -App $true -InstallMode ''
        @($a.cli, $a.spaces) | Should -Be @($false, $true)
        (Get-CuaSelection -SelectList '' -OnlyList '' -Cli $false -App $false -InstallMode 'host').spaces | Should -BeTrue
        (Get-CuaSelection -SelectList '' -OnlyList '' -Cli $true -App $false -InstallMode 'host').spaces | Should -BeFalse
        (Get-CuaSelection -SelectList 'spaces' -OnlyList '' -Cli $false -App $false -InstallMode '').spaces | Should -BeTrue
    }

    It 'rejects conflicting selections' {
        { Get-CuaSelection -SelectList 'host' -OnlyList 'host' -Cli $false -App $false -InstallMode '' } | Should -Throw '*mutually exclusive*'
        { Get-CuaSelection -SelectList 'spaces' -OnlyList '' -Cli $true -App $false -InstallMode '' } | Should -Throw '*use -Only spaces*'
        { Get-CuaSelection -SelectList '' -OnlyList 'cua-driver' -Cli $false -App $true -InstallMode '' } | Should -Throw '*cua-driver and host need*'
        { Get-CuaSelection -SelectList '' -OnlyList '' -Cli $true -App $true -InstallMode '' } | Should -Throw '*mutually exclusive*'
    }

    It 'toggles the Cua Spaces and Cua Driver rows; there is no CLI row and no hosting row' {
        # 2 turns Cua Driver on, 3 is past the last row, 1 turns the app off.
        $script:answers = [Collections.Generic.Queue[string]]::new([string[]]@('2 3', '1', ''))
        $sel = Get-CuaSelection -SelectList '' -OnlyList '' -Cli $false -App $false -InstallMode ''
        $sel = Read-CuaSelection $sel { $script:answers.Dequeue() } 6>$null
        @($sel.cli, $sel.spaces, $sel['cua-driver'], $sel.host) | Should -Be @($true, $false, $true, $false)
        $script:Picked | Should -BeTrue
        $script:Picked = $false
    }

    It 'shows Spaces in the list, where it can be unticked' {
        $script:answers = [Collections.Generic.Queue[string]]::new([string[]]@('1', ''))
        $sel = Get-CuaSelection -SelectList 'spaces' -OnlyList '' -Cli $false -App $false -InstallMode ''
        $sel = Read-CuaSelection $sel { $script:answers.Dequeue() } 6>$null
        @($sel.spaces, $sel['cua-driver']) | Should -Be @($false, $false)
        $script:Picked = $false
    }

    It 'says a scripted -Select host is on, though the list has no hosting row' {
        $script:answers = [Collections.Generic.Queue[string]]::new([string[]]@(''))
        $sel = Get-CuaSelection -SelectList 'host' -OnlyList '' -Cli $false -App $false -InstallMode ''
        $shown = @(& { $null = Read-CuaSelection $sel { $script:answers.Dequeue() } } 6>&1 | ForEach-Object { "$($_.MessageData)" })
        ($shown -join "`n") | Should -Match 'Also: your other devices will be able to use this computer'
        $script:Picked = $false
    }

    It 'forwards -RequireSignature and -NoPathUpdate to the cua-driver installer' {
        $RequireSignature = $false; $NoModifyPath = $true
        Get-DriverInstallArgs | Should -Be @('-NoPathUpdate')
        $RequireSignature = $true; $NoModifyPath = $false
        Get-DriverInstallArgs | Should -Be @('-RequireSignature')
    }

    It 'runs the cua-driver installer, then registers the skill and MCP server' -Skip:($IsWindows) {
        $root = Join-Path $env:CUA_TEST_ROOT 'drv'
        $prefix = Join-Path $root 'prefix'
        New-Item -ItemType Directory -Force -Path $root | Out-Null
        $log = Join-Path $root 'driver.log'
        $cuaLog = Join-Path $root 'cua.log'
        $fakeDriver = Join-Path $root 'install.ps1'
        Set-Content -LiteralPath $fakeDriver -Value @"
param([switch]`$NoPathUpdate, [switch]`$RequireSignature)
"NoPathUpdate=`$NoPathUpdate RequireSignature=`$RequireSignature dir=`$env:CUA_DRIVER_RS_INSTALL_DIR" | Set-Content '$log'
New-Item -ItemType Directory -Force -Path `$env:CUA_DRIVER_RS_INSTALL_DIR | Out-Null
Set-Content (Join-Path `$env:CUA_DRIVER_RS_INSTALL_DIR 'cua-driver.exe') 'fake'
"@
        $fakeCua = Join-Path $root 'cua'
        Set-Content -LiteralPath $fakeCua -Value "#!/bin/sh`necho `"`$*`" >>'$cuaLog'"
        chmod +x $fakeCua
        $env:CUA_INSTALL_DRIVER_URL = ConvertTo-FileUrl $fakeDriver
        $Prefix = $prefix; $DryRun = $false; $RequireSignature = $true; $NoModifyPath = $true
        try {
            Install-CuaDriver $fakeCua (New-Item -ItemType Directory -Force -Path (Join-Path $root 'tmp')).FullName 'file:///r.json' 6>$null
        } finally { $env:CUA_INSTALL_DRIVER_URL = $null }
        $bin = Join-Path $prefix 'bin'
        Get-Content $log | Should -Be "NoPathUpdate=True RequireSignature=True dir=$bin"
        Get-Content $cuaLog | Should -Be "agents setup --cua-driver --agents all --yes --mcp-command $(Join-Path $bin 'cua-driver.exe')"
        $env:CUA_DRIVER_RS_INSTALL_DIR | Should -BeNullOrEmpty
    }

    It 'adds the MCP server without the skill with -NoSkills' -Skip:($IsWindows) {
        $root = Join-Path $env:CUA_TEST_ROOT 'noskills'
        $prefix = Join-Path $root 'prefix'
        New-Item -ItemType Directory -Force -Path $root | Out-Null
        $cuaLog = Join-Path $root 'cua.log'
        $fakeDriver = Join-Path $root 'install.ps1'
        Set-Content -LiteralPath $fakeDriver -Value @"
param([switch]`$NoPathUpdate, [switch]`$RequireSignature)
New-Item -ItemType Directory -Force -Path `$env:CUA_DRIVER_RS_INSTALL_DIR | Out-Null
Set-Content (Join-Path `$env:CUA_DRIVER_RS_INSTALL_DIR 'cua-driver.exe') 'fake'
"@
        $fakeCua = Join-Path $root 'cua'
        Set-Content -LiteralPath $fakeCua -Value "#!/bin/sh`necho `"`$*`" >>'$cuaLog'"
        chmod +x $fakeCua
        $env:CUA_INSTALL_DRIVER_URL = ConvertTo-FileUrl $fakeDriver
        $Prefix = $prefix; $DryRun = $false; $NoModifyPath = $true; $NoSkills = $true
        try {
            Install-CuaDriver $fakeCua (New-Item -ItemType Directory -Force -Path (Join-Path $root 'tmp')).FullName 'file:///r.json' 6>$null
        } finally { $env:CUA_INSTALL_DRIVER_URL = $null; $NoSkills = $false }
        Get-Content $cuaLog | Should -Be "agents setup --cua-driver --agents all --yes --no-skills --mcp-command $(Join-Path (Join-Path $prefix 'bin') 'cua-driver.exe')"
    }

    It 'refuses a plain-HTTP cua-driver installer URL' {
        $env:CUA_INSTALL_DRIVER_URL = 'http://example.invalid/install.ps1'
        $DryRun = $false
        try { { Install-CuaDriver 'cua' $env:CUA_TEST_ROOT 'https://x/r.json' 6>$null } | Should -Throw '*non-HTTPS*' }
        finally { $env:CUA_INSTALL_DRIVER_URL = $null }
    }

    # The rest of the signature, name, version and redirect cases run on every
    # OS in test_install_ps1_signatures.py; these need Windows.
    It 'creates a staging directory only this user, administrators and SYSTEM can write to' -Skip:(-not $IsWindows) {
        $dir = New-StagingDir
        try {
            $acl = Get-Acl -LiteralPath $dir
            $acl.AreAccessRulesProtected | Should -BeTrue
            $me = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
            $sids = @($acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]) | ForEach-Object { $_.IdentityReference.Value } | Sort-Object -Unique)
            $sids | Should -Be @(@($me, 'S-1-5-18', 'S-1-5-32-544') | Sort-Object -Unique)
            Set-Content -LiteralPath (Join-Path $dir 'a.txt') -Value 'a'
            Get-Content -LiteralPath (Join-Path $dir 'a.txt') | Should -Be 'a'
        } finally { Remove-Item -Recurse -Force -LiteralPath $dir }
    }

    It 'refuses real Windows files that are unsigned or signed by someone else' -Skip:(-not $IsWindows) {
        $unsigned = Join-Path $env:CUA_TEST_ROOT 'unsigned.exe'
        Set-Content -LiteralPath $unsigned -Value 'not signed'
        { Assert-Authenticode $unsigned 'test' } | Should -Throw '*signature is not valid*'
        $other = (Get-Process -Id $PID).Path
        (Get-AuthenticodeSignature -LiteralPath $other).Status | Should -Be 'Valid'
        { Assert-Authenticode $other 'test' } | Should -Throw '*signer is not Cua AI, Inc.*'
    }

    It 'installs under Windows PowerShell 5.1 with a cosign that reports on stderr' -Skip:(-not $IsWindows) {
        $dir = Join-Path $env:CUA_TEST_ROOT 'ps51'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Set-Content -LiteralPath (Join-Path $dir 'cosign.cmd') -Value "@echo off`r`necho Verified OK 1>&2`r`nexit /b 0"
        $check = Join-Path $dir 'check.ps1'
        Set-Content -LiteralPath $check -Value @"
`$env:CUA_INSTALL_NO_RUN = '1'
. '$env:CUA_TEST_INSTALLER'
Set-StrictMode -Version 3
`$ErrorActionPreference = 'Stop'
`$dir = New-StagingDir
Get-Remote '$env:CUA_TEST_MANIFEST_URL' (Join-Path `$dir 'm.json')
if (-not (Test-VerifierExit '$(Join-Path $dir 'cosign.cmd')' @('x'))) { throw 'the verifier failed' }
[Net.ServicePointManager]::SecurityProtocol = Get-DownloadTlsProtocol
Remove-Item -Recurse -Force -LiteralPath `$dir
'all good'
"@
        (& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $check 2>&1 | Out-String) | Should -Match 'all good'
    }

    It 'reads what cua says on stderr without stopping the install' {
        # Windows PowerShell 5.1 makes an error record of each redirected stderr
        # line, which 'Stop' turns into a failed install. This script does the same anywhere.
        $ErrorActionPreference = 'Stop'
        $cua = Join-Path $env:CUA_TEST_ROOT 'stderr-cua.ps1'
        Set-Content -LiteralPath $cua -Value @'
Write-Error 'warning: an old config'
if ("$args" -eq '--version') { 'cua 0.0.9 (test)' }
if ("$args" -eq 'host setup --help') { '  --no-desktop' }
if ("$args" -eq 'host status --json') { '{"configured": true}' }
exit 0
'@
        $DryRun = [switch]$false; $NoProvideSpaces = [switch]$false; $Relay = ''; $Pair = 'K7QM-4XPB-2RHD'
        { Invoke-HostPair $cua } | Should -Throw '*(cua 0.0.9) cannot add a machine with a code*'
        $Pair = ''; $script:DidHost = $false
        Invoke-HostSetup $cua @{ host = $false }
        $script:DidHost | Should -BeTrue
    }

    It 'replaces a program that is running, and puts it back when that fails' {
        $dir = Join-Path $env:CUA_TEST_ROOT 'in-use'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $target = Join-Path $dir 'cua.exe'; $source = Join-Path $env:CUA_TEST_ROOT 'in-use-new.exe'
        Set-Content -LiteralPath $target -Value 'old' -NoNewline
        Set-Content -LiteralPath $source -Value 'new' -NoNewline
        # Like a running program on Windows: it may be renamed, not written to.
        $held = [IO.File]::Open($target, 'Open', 'Read', 'Read, Delete')
        try { Install-CuaFile $source $target } finally { $held.Dispose() }
        Get-Content -Raw -LiteralPath $target | Should -Be 'new'

        $realMoveItem = Get-Command Move-Item -CommandType Cmdlet
        Mock Move-Item { & $realMoveItem @PesterBoundParameters }
        Mock Move-Item { throw 'disk full' } -ParameterFilter { $Destination -eq $target -and $LiteralPath -like '*.new-*' }
        Set-Content -LiteralPath $source -Value 'newer' -NoNewline
        { Install-CuaFile $source $target } | Should -Throw '*disk full*'
        Get-Content -Raw -LiteralPath $target | Should -Be 'new'
        @(Get-ChildItem -LiteralPath $dir).Name | Should -Be @('cua.exe')
    }

    It 'clears away the old copy that an earlier update could not delete' {
        $dir = Join-Path $env:CUA_TEST_ROOT 'left-over'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        foreach ($name in 'cua.exe', 'cua.exe.old-0123456789abcdef0123456789abcdef', 'cua.exe.old-mine') { Set-Content -LiteralPath (Join-Path $dir $name) -Value 'x' }
        Install-CuaFile (Join-Path $dir 'cua.exe.old-mine') (Join-Path $dir 'cua.exe')
        @(Get-ChildItem -LiteralPath $dir).Name | Sort-Object | Should -Be @('cua.exe', 'cua.exe.old-mine')
    }

    It 'restarts a daemon of another version, and only that' -Skip:($IsWindows) {
        $dir = Join-Path $env:CUA_TEST_ROOT 'daemon'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $cua = Join-Path $dir 'cua'; $log = Join-Path $dir 'calls.log'
        Set-Content -LiteralPath $cua -NoNewline -Value "#!/bin/sh`ncase `"`$*`" in --version) echo 'cua 1.2.3 (x)' ;; 'daemon status') echo 'cua daemon 0.1.0 (pid 42) socket=x' ;; *) echo `"`$*`" >>'$log' ;; esac"
        chmod +x $cua
        Get-RunningDaemonVersion $cua | Should -Be '0.1.0'
        Restart-OldDaemon $cua ''
        Restart-OldDaemon $cua '1.2.3'
        $log | Should -Not -Exist
        Restart-OldDaemon $cua '0.1.0' *>&1 | Out-String | Should -Match '0.1.0 -> 1.2.3'
        Get-Content -LiteralPath $log | Should -Be @('daemon stop', 'daemon start')
    }

    It 'asks for the running daemon before it replaces cua.exe, and restarts it after' {
        $CliOnly = [switch]$true; $Only = ''; $Version = ''; $DryRun = [switch]$false; $NoModifyPath = [switch]$true
        $Prefix = Join-Path $env:CUA_TEST_ROOT 'daemon-order'
        $target = Join-Path (Join-Path $Prefix 'bin') 'cua.exe'
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
        Set-Content -LiteralPath $target -Value 'old' -NoNewline
        $staging = Join-Path $env:CUA_TEST_ROOT 'daemon-order-tmp'
        $zip = Join-Path (Split-Path -Parent ([uri]$env:CUA_TEST_MANIFEST_URL).LocalPath) 'cua-cli-1.2.3-windows-x64.zip'
        Mock Find-Artifact { [pscustomobject]@{ version = '1.2.3' } }
        Mock Get-Artifact { @{ Path = $zip; Signed = $false } }
        Mock Test-CliAuthenticodeRequired { $false }
        Mock Get-CuaVersion { '0.1.0' }
        Mock Get-RunningDaemonVersion { if ((Get-Content -Raw -LiteralPath $target) -eq 'old') { '0.1.0' } else { 'asked too late' } }
        Mock Restart-OldDaemon { }
        Install-Cli $null 'https://example.com/m.json' 'windows-x64' $staging *>&1 | Out-Null
        Get-Content -Raw -LiteralPath $target | Should -Match 'fake cua'
        Should -Invoke Restart-OldDaemon -Times 1 -Exactly -ParameterFilter { $Cua -eq $target -and $OldVersion -eq '0.1.0' }
    }

    It 'resolves relative artifact URLs against the manifest' {
        Resolve-ArtifactUrl 'a.zip' 'https://x/rel/release-artifacts.json' | Should -Be 'https://x/rel/a.zip'
        Resolve-ArtifactUrl 'https://y/b.zip' 'https://x/r.json' | Should -Be 'https://y/b.zip'
    }
}

Describe 'install.ps1' {
    It 'installs the CLI into -Prefix\bin and verifies the checksum' {
        $prefix = Join-Path $env:CUA_TEST_ROOT 'p1'
        $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $prefix }
        Join-Path $prefix 'bin/cua.exe' | Should -Exist
        $out | Should -Match 'Installed the command-line tools \(checksums verified, signatures not checked\)\.'
        $out | Should -Match 'Next: run "cua auth login" to sign in, then "cua agents setup" to connect your AI agents\.'
        $out | Should -Match 'To add this computer to your account, run "cua host setup" after signing in\.'
        $out | Should -Match 'is not on your PATH'
    }

    It 'reads a relative -Prefix from the current folder' {
        $here = Join-Path $env:CUA_TEST_ROOT 'relative'
        New-Item -ItemType Directory -Force -Path $here | Out-Null
        Push-Location -LiteralPath $here
        try { $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = 'tools' } } finally { Pop-Location }
        $out | Should -Match ([regex]::Escape("$(Join-Path (Join-Path $here 'tools') 'bin') is not on your PATH"))
        Join-Path $here 'tools/bin/cua.exe' | Should -Exist
    }

    It 'prints one plain line per step by default, and the detail with -Verbose' {
        $prefix = Join-Path $env:CUA_TEST_ROOT 'p-quiet'
        $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $prefix }
        $out | Should -Match 'Installing the command-line tools to '
        $out | Should -Not -Match 'cua-install:'
        $out | Should -Not -Match 'manifest|sha256|cosign'
        $verbose = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-verbose'); Verbose = $true }
        $verbose | Should -Match 'cua-install: platform windows-x64, manifest '
    }

    # CUA-1704: `cua` must work in the next terminal without a manual step.
    It 'adds the CLI to the user PATH by default; -CliOnly neither asks nor signs in' {
        $out = Invoke-Installer @{ DryRun = $true; CliOnly = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p11') }
        $out | Should -Match '\[dry-run\] add .*p11.bin to the user PATH'
        $out | Should -Not -Match 'is not on your PATH'
        $out | Should -Not -Match 'Install the command-line tools to'
        $out | Should -Not -Match 'signing in'
        $out | Should -Not -Match 'setup.exe'
    }

    # Cua Spaces for Windows is the Electron app's NSIS setup.exe.
    It 'dry run: -Mode plans the CLI and the silent setup.exe, and changes nothing' {
        $prefix = Join-Path $env:CUA_TEST_ROOT 'p2'
        $out = Invoke-Installer @{ DryRun = $true; Yes = $true; Prefix = $prefix; Mode = 'host' } @{ CUA_INSTALL_ARCH = 'ARM64' }
        $out | Should -Match 'cua-cli-1.2.3-windows-arm64.zip'
        $out | Should -Match 'cua-spaces-1.2.3-windows-arm64-setup.exe'
        $out | Should -Match '/S'
        $out | Should -Not -Match 'msiexec'
        $prefix | Should -Not -Exist
    }

    It 'dry run: -AppOnly plans only the silent setup.exe' {
        $out = Invoke-Installer @{ DryRun = $true; Yes = $true; AppOnly = $true; Mode = 'client' }
        $out | Should -Match 'cua-spaces-1.2.3-windows-x64-setup.exe'
        $out | Should -Not -Match 'cua-cli-1.2.3'
    }

    # Clean machine: the manifest lists signatures but neither minisign nor
    # cosign is installed. The signature note reads $script:SigNoted,
    # which crashed under Set-StrictMode when it was never initialised.
    It 'installs under StrictMode when the manifest has signatures but no verifier is installed' {
        $sig = Join-Path $env:CUA_TEST_ROOT 'sig'
        New-Item -ItemType Directory -Force -Path $sig | Out-Null
        Copy-Item (Join-Path $env:CUA_TEST_ROOT 'release/*') $sig
        Get-ChildItem $sig -Filter 'cua-cli-*.zip' | ForEach-Object { Set-Content -LiteralPath "$($_.FullName).minisig" -Value 'sig' }
        $sigManifest = Join-Path $sig 'release-artifacts.json'
        & $Python.Source $Tool --component cli --version 1.2.3 --dir $sig --out $sigManifest
        (Get-Content -Raw $sigManifest) | Should -Match 'minisig'
        $prefix = Join-Path $env:CUA_TEST_ROOT 'p-sig'
        $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $prefix } @{
            CUA_INSTALL_MANIFEST_URL = (ConvertTo-FileUrl $sigManifest)
        }
        $out | Should -Not -Match 'has not been set'
        $out | Should -Match 'Installed the command-line tools \(checksums verified, signatures not checked\)\.'
        $out | Should -Not -Match 'cosign|minisign|signatures were not'
        Join-Path $prefix 'bin/cua.exe' | Should -Exist
        # The detail is for -Verbose.
        $verbose = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-sig-v'); Verbose = $true } @{
            CUA_INSTALL_MANIFEST_URL = (ConvertTo-FileUrl $sigManifest)
        }
        $verbose | Should -Match 'release signatures were not checked'
    }

    It 'aborts on a checksum mismatch' {
        $bad = Join-Path $env:CUA_TEST_ROOT 'bad'
        New-Item -ItemType Directory -Force -Path $bad | Out-Null
        Copy-Item (Join-Path (Join-Path $env:CUA_TEST_ROOT 'release') '*') $bad
        $json = Get-Content -Raw (Join-Path $bad 'release-artifacts.json')
        ($json -replace '"sha256":"[0-9a-f]{8}', '"sha256":"00000000') | Set-Content (Join-Path $bad 'release-artifacts.json')
        $prefix = Join-Path $env:CUA_TEST_ROOT 'p3'
        { Invoke-Installer @{ CliOnly = $true; Yes = $true; Prefix = $prefix } @{ CUA_INSTALL_MANIFEST_URL = ConvertTo-FileUrl (Join-Path $bad 'release-artifacts.json') } } |
            Should -Throw '*checksum mismatch*'
        Join-Path $prefix 'bin/cua.exe' | Should -Not -Exist
    }

    It 'dry run: -Pair installs the CLI and runs host setup with the code, no sign-in or checklist' {
        $out = Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD'; Relay = 'https://relay.example.com' } @{ CUA_INSTALL_REINSTALL = '1' }
        $out | Should -Match 'cua-cli-1.2.3-windows-x64.zip'
        $out | Should -Match 'host setup --pair K7QM-4XPB-2RHD --relay https://relay.example.com'
        $out | Should -Not -Match 'auth login'
        $out | Should -Not -Match 'Choose what to install'
    }

    It '-Pair on a computer that already has cua: uses it and downloads nothing' {
        $dir = Join-Path $env:CUA_TEST_ROOT 'existing-cua'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        $sep = [IO.Path]::PathSeparator
        if ($IsWindows) {
            Set-Content -LiteralPath (Join-Path $dir 'cua.cmd') -Value "@echo off`r`necho       --pair ^<CODE^>  add this machine with a code"
        } else {
            $fake = Join-Path $dir 'cua'
            Set-Content -LiteralPath $fake -Value "#!/bin/sh`necho '      --pair <CODE>  add this machine with a code'"
            chmod +x $fake
        }
        $vars = @{ PATH = "$dir$sep$env:PATH"; CUA_INSTALL_REINSTALL = $null }
        $out = Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD' } $vars
        $out | Should -Match 'already installed at'
        $out | Should -Match 'host setup --pair K7QM-4XPB-2RHD'
        $out | Should -Not -Match 'cua-cli-1.2.3'
        $out | Should -Not -Match 'manifest'
        # -Version and CUA_INSTALL_REINSTALL install anyway.
        (Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD'; Version = '1.2.3' } $vars) | Should -Match 'cua-cli-1.2.3'
        (Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD' } @{ PATH = $vars.PATH; CUA_INSTALL_REINSTALL = '1' }) | Should -Match 'cua-cli-1.2.3'
    }

    It '-Pair refuses codes and relays with shell characters' {
        { Invoke-Installer @{ DryRun = $true; Pair = 'K7QM;calc' } } | Should -Throw '*not a pairing code*'
        { Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD'; Relay = 'http://evil.example' } } | Should -Throw '*https*'
        { Invoke-Installer @{ DryRun = $true; Pair = 'K7QM-4XPB-2RHD'; Relay = 'http://localhost.evil.example' } } | Should -Throw '*https*'
        { Invoke-Installer @{ DryRun = $true; Relay = 'https://relay.example.com' } } | Should -Throw '*goes with -Pair*'
    }

    It 'rejects -CliOnly with -AppOnly' {
        { Invoke-Installer @{ CliOnly = $true; AppOnly = $true } } | Should -Throw '*mutually exclusive*'
    }

    It '-RequireSignature fails without a verifiable signature' {
        { Invoke-Installer @{ CliOnly = $true; Yes = $true; RequireSignature = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p4') } } |
            Should -Throw '*no verifiable signature*'
    }

    # UL2: a newer cua already installed is never replaced. A POSIX shell
    # script stands in for cua.exe, so these run where `& file.exe` can exec one.
    Context 'never downgrades the installed cua' -Skip:($IsWindows) {
        BeforeAll {
            function script:New-FakeCua([string]$Prefix, [string]$Ver) {
                $bin = Join-Path $Prefix 'bin'
                New-Item -ItemType Directory -Force -Path $bin | Out-Null
                $exe = Join-Path $bin 'cua.exe'
                Set-Content -LiteralPath $exe -Value "#!/bin/sh`necho 'cua $Ver'" -NoNewline
                chmod +x $exe
                return $exe
            }
        }
        It 'keeps a newer installed cua' {
            $p = Join-Path $env:CUA_TEST_ROOT 'nd1'; $exe = New-FakeCua $p '9.9.9'
            $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $p }
            $out | Should -Match 'kept .*cua 9.9.9 is newer than the release.s 1.2.3'
            (Get-Content -LiteralPath $exe -Raw) | Should -Match '9.9.9'
        }
        It 'upgrades an older installed cua' {
            $p = Join-Path $env:CUA_TEST_ROOT 'nd2'; $exe = New-FakeCua $p '0.1.0'
            Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $p } | Out-Null
            (Get-Content -LiteralPath $exe -Raw) | Should -Match 'fake cua'
        }
        It 'installs when none is there' {
            $p = Join-Path $env:CUA_TEST_ROOT 'nd3'
            Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $p } | Out-Null
            Join-Path $p 'bin/cua.exe' | Should -Exist
        }
        It 'treats a dev build installed as older, and a release as newer than a dev build' {
            $p = Join-Path $env:CUA_TEST_ROOT 'nd4'; $exe = New-FakeCua $p '1.2.3-dev'
            Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $p } | Out-Null
            (Get-Content -LiteralPath $exe -Raw) | Should -Match 'fake cua'
        }
        It '-Version rolls back a newer cua on purpose' {
            $p = Join-Path $env:CUA_TEST_ROOT 'nd5'; $exe = New-FakeCua $p '9.9.9'
            Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = $p; Version = '1.2.3' } | Out-Null
            (Get-Content -LiteralPath $exe -Raw) | Should -Match 'fake cua'
        }
    }

    It 'reads the versioned manifest for -Version' {
        $base = ConvertTo-FileUrl $env:CUA_TEST_ROOT
        { Invoke-Installer @{ DryRun = $true; Yes = $true; CliOnly = $true; Version = 'v9.9.9' } @{ CUA_INSTALL_MANIFEST_URL = $null; CUA_INSTALL_BASE_URL = $base } } |
            Should -Throw '*cua-sdk-v9.9.9*release-artifacts.json*'
    }

    It 'verifies a cosign bundle against the exact release workflow and tag' {
        $sig = Join-Path $env:CUA_TEST_ROOT 'csig'
        $bin = Join-Path $env:CUA_TEST_ROOT 'fakebin-cosign'
        New-Item -ItemType Directory -Force -Path $sig, $bin | Out-Null
        Copy-Item (Join-Path $env:CUA_TEST_ROOT 'release/cua-cli-1.2.3-windows-x64.zip') $sig
        Set-Content -LiteralPath (Join-Path $sig 'cua-cli-1.2.3-windows-x64.zip.sigstore.json') -Value '{}'
        & $Python.Source $Tool --component cli --version 1.2.3 --dir $sig --out (Join-Path $sig 'release-artifacts.json')
        $log = Join-Path $env:CUA_TEST_ROOT 'cosign.log'
        $want = 'https://github.com/trycua/cua/.github/workflows/cd-cua-sdk.yml@refs/tags/cua-sdk-v1.2.3'
        if ($IsWindows) {
            # A batch file stands in for cosign.exe on Windows.
            Set-Content -LiteralPath (Join-Path $bin 'cosign.cmd') -Value "@echo off`r`necho %*>>`"$log`"`r`necho %* | findstr /C:`"--certificate-identity $want`" >nul && exit /b 0`r`nexit /b 1"
        } else {
            $fake = Join-Path $bin 'cosign'
            Set-Content -LiteralPath $fake -Value "#!/bin/sh`nprintf '%s\n' `"`$*`" >>'$log'`nfor a in `"`$@`"; do [ `"`$a`" = '$want' ] && exit 0; done`nexit 1"
            chmod +x $fake
        }
        $vars = @{ CUA_INSTALL_MANIFEST_URL = (ConvertTo-FileUrl (Join-Path $sig 'release-artifacts.json')); PATH = "$bin$([IO.Path]::PathSeparator)$env:PATH" }
        Invoke-Installer @{ CliOnly = $true; Yes = $true; RequireSignature = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p9') } $vars | Out-Null
        Get-Content $log | Should -Match ([regex]::Escape("--certificate-identity $want"))
        Get-Content $log | Should -Not -Match 'identity-regexp'
    }

    It 'dry run: Spaces is on by default on Windows' {
        $out = Invoke-Installer @{ DryRun = $true; Yes = $true }
        $out | Should -Match 'cua-cli-1.2.3-windows-x64.zip'
        $out | Should -Match 'cua-spaces-1.2.3-windows-x64-setup.exe /S'
        $out | Should -Not -Match 'msiexec'
        $out | Should -Not -Match 'cua-driver'
    }

    It 'dry run: -Only spaces installs the CLI and the setup.exe' {
        $out = Invoke-Installer @{ DryRun = $true; Only = 'spaces' }
        $out | Should -Match 'cua-cli-1.2.3-windows-x64.zip'
        $out | Should -Match 'cua-spaces-1.2.3-windows-x64-setup.exe'
        $out | Should -Not -Match 'msiexec'
    }

    It 'dry run: -NoSkills leaves the skill out of the planned agent setup' {
        $out = Invoke-Installer @{ DryRun = $true; Select = 'cua-driver'; NoSkills = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p11') } @{ CUA_INSTALL_NONINTERACTIVE = '1'; CUA_INSTALL_DRIVER_URL = 'https://example.test/driver/install.ps1' }
        $out | Should -Match 'agents setup --cua-driver --agents all --yes --no-skills --mcp-command .*p11.bin.cua-driver.exe'
    }

    It 'dry run: -Select cua-driver,host prints the driver, agents and host steps' {
        $out = Invoke-Installer @{ DryRun = $true; Select = 'cua-driver,host'; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p10') } @{ CUA_INSTALL_NONINTERACTIVE = '1'; CUA_INSTALL_DRIVER_URL = 'https://example.test/driver/install.ps1' }
        $out | Should -Match '\[dry-run\] download https://example.test/driver/install.ps1'
        $out | Should -Match 'cua-driver-install.ps1'
        $out | Should -Not -Match 'NoPathUpdate'
        $out | Should -Match 'agents setup --cua-driver --agents all --yes --mcp-command .*p10.bin.cua-driver.exe'
        $out | Should -Match '\[dry-run\] .*cua.exe host setup'
        $out | Should -Not -Match 'msiexec'
    }

    It 'dry run: -Select host -NoProvideSpaces adds this computer without providing Spaces' {
        $out = Invoke-Installer @{ DryRun = $true; Select = 'host'; NoProvideSpaces = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-nps') } @{ CUA_INSTALL_NONINTERACTIVE = '1' }
        $out | Should -Match '\[dry-run\] .*cua.exe host setup --no-provide-spaces'
    }

    It '-NoHost refuses what adds this computer' {
        { Invoke-Installer @{ DryRun = $true; NoHost = $true; Pair = 'K7QM-4XPB-2RHD'; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-nh1') } @{ CUA_INSTALL_NONINTERACTIVE = '1' } } | Should -Throw '*-NoHost and -Pair contradict*'
        { Invoke-Installer @{ DryRun = $true; NoHost = $true; Select = 'host'; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-nh2') } @{ CUA_INSTALL_NONINTERACTIVE = '1' } } | Should -Throw '*-NoHost and -Select host contradict*'
        { Invoke-Installer @{ DryRun = $true; NoHost = $true; NoProvideSpaces = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-nh3') } @{ CUA_INSTALL_NONINTERACTIVE = '1' } } | Should -Throw '*-NoProvideSpaces goes with adding this computer*'
    }

    It 'rejects unknown items and conflicting selections' {
        { Invoke-Installer @{ DryRun = $true; Select = 'bogus' } } | Should -Throw '*unknown item*'
        { Invoke-Installer @{ DryRun = $true; Select = 'host'; Only = 'host' } } | Should -Throw '*mutually exclusive*'
        { Invoke-Installer @{ DryRun = $true; CliOnly = $true; Select = 'spaces' } } | Should -Throw '*use -Only spaces*'
    }

    It 'dry run: -Mode writes the install-mode file when the app is installed' {
        $out = Invoke-Installer @{ DryRun = $true; Yes = $true; AppOnly = $true; Mode = 'host' }
        $out | Should -Match 'spaces-install-mode'
    }
}

# Partial releases (CUA-2068): cua-install-latest can hold one version per
# platform. Built with the real release_manifest.py, as cd-cua-spaces.yml does:
# 1.2.3 ships every platform, 1.2.4 only macOS, then 1.2.5 only Windows.
Describe 'mixed versions' {
    BeforeAll {
        $mix = Join-Path $env:CUA_TEST_ROOT 'mixed'
        function Build-Release([string]$Version, [string[]]$Names, [string]$Merge) {
            $dir = Join-Path $mix "v$Version"
            New-Item -ItemType Directory -Force -Path $dir | Out-Null
            foreach ($n in $Names) { Set-Content -LiteralPath (Join-Path $dir ($n -creplace 'VER', $Version)) -Value $n }
            $out = Join-Path $mix "manifest-$Version.json"
            $toolArgs = @('--component', 'app', '--version', $Version, '--dir', $dir,
                '--base-url', "https://example.invalid/cua-spaces-v$Version", '--out', $out)
            if ($Merge) { $toolArgs += @('--merge', $Merge, '--carry-forward-platforms') }
            & $Python.Source $Tool @toolArgs
            return $out
        }
        $m123 = Build-Release '1.2.3' @('cua-spaces-VER-darwin-universal.dmg', 'cua-spaces-VER-windows-x64-setup.exe', 'cua-spaces-VER-windows-arm64-setup.exe', 'cua-spaces-VER-linux-x64.AppImage', 'cua-spaces-VER-linux-arm64.AppImage') ''
        $m124 = Build-Release '1.2.4' @('cua-spaces-VER-darwin-universal.dmg') $m123
        $m125 = Build-Release '1.2.5' @('cua-spaces-VER-windows-x64-setup.exe', 'cua-spaces-VER-windows-arm64-setup.exe') $m124
        $url124 = ConvertTo-FileUrl $m124
        $url125 = ConvertTo-FileUrl $m125
    }

    It 'a macOS-only release leaves Windows on its own build' {
        foreach ($arch in 'AMD64', 'ARM64') {
            $out = Invoke-Installer @{ DryRun = $true; Yes = $true; AppOnly = $true } @{ CUA_INSTALL_MANIFEST_URL = $url124; CUA_INSTALL_ARCH = $arch }
            $out | Should -Match 'cua-spaces-v1\.2\.3/cua-spaces-1\.2\.3-windows-'
            $out | Should -Not -Match '1\.2\.4'
        }
    }

    It 'a later Windows-only release installs the newest Windows build' {
        $arch = @{ AMD64 = 'x64'; ARM64 = 'arm64' }
        foreach ($a in 'AMD64', 'ARM64') {
            $out = Invoke-Installer @{ DryRun = $true; Yes = $true; AppOnly = $true } @{ CUA_INSTALL_MANIFEST_URL = $url125; CUA_INSTALL_ARCH = $a }
            $out | Should -Match "cua-spaces-v1\.2\.5/cua-spaces-1\.2\.5-windows-$($arch[$a])-setup\.exe"
            $out | Should -Not -Match '1\.2\.3'
        }
    }
}

Describe 'install telemetry' {
    BeforeAll {
        $env:CUA_INSTALL_NO_RUN = '1'
        . $script:Installer
        Remove-Item Env:CUA_INSTALL_NO_RUN
        $script:Fixture = Get-Content -Raw (Join-Path $PSScriptRoot 'fixtures/installer-step.json') | ConvertFrom-Json
        $script:Switches = @('DO_NOT_TRACK', 'CUA_TELEMETRY', 'CUA_TELEMETRY_ENABLED', 'CUA_TELEMETRY_DISABLED') + $script:TelCiVars
        function script:With-Env([hashtable]$Vars, [scriptblock]$Body) {
            $saved = @{}
            foreach ($k in $script:Switches + @($Vars.Keys)) { $saved[$k] = [Environment]::GetEnvironmentVariable($k); [Environment]::SetEnvironmentVariable($k, $null) }
            foreach ($k in $Vars.Keys) { [Environment]::SetEnvironmentVariable($k, $Vars[$k]) }
            try { return (& $Body) } finally { foreach ($k in $saved.Keys) { [Environment]::SetEnvironmentVariable($k, $saved[$k]) } }
        }
        function script:Get-Events([string]$Out) {
            return @(($Out -split "`r?`n") | Where-Object { $_ -like '`[cua telemetry`] *' } | ForEach-Object { ($_.Substring(16) | ConvertFrom-Json).batch[0] })
        }
    }

    It 'follows the same switches as every Cua program' {
        $h = Join-Path $env:CUA_TEST_ROOT 'tel-home'
        New-Item -ItemType Directory -Force -Path $h | Out-Null
        With-Env @{} { Test-TelemetryEnabled $h } | Should -BeTrue
        With-Env @{ DO_NOT_TRACK = '1'; CUA_TELEMETRY = '1' } { Test-TelemetryEnabled $h } | Should -BeFalse
        With-Env @{ CUA_TELEMETRY = '0' } { Test-TelemetryEnabled $h } | Should -BeFalse
        With-Env @{ CUA_TELEMETRY_ENABLED = 'false' } { Test-TelemetryEnabled $h } | Should -BeFalse
        With-Env @{ CUA_TELEMETRY_DISABLED = '1' } { Test-TelemetryEnabled $h } | Should -BeFalse
        With-Env @{ GITHUB_ACTIONS = 'true' } { Test-TelemetryEnabled $h } | Should -BeFalse
        With-Env @{ CI = 'true'; CUA_TELEMETRY = '1' } { Test-TelemetryEnabled $h } | Should -BeTrue
        Set-Content -LiteralPath (Join-Path $h 'config.toml') -Value "[other]`nenabled = `"on`"`n[telemetry]`nenabled = `"off`""
        With-Env @{} { Test-TelemetryEnabled $h } | Should -BeFalse
    }

    It 'follows every way to write the switch in config.toml; doubt means off' {
        $h = Join-Path $env:CUA_TEST_ROOT 'tel-config'
        New-Item -ItemType Directory -Force -Path $h | Out-Null
        $file = Join-Path $h 'config.toml'
        foreach ($text in "[telemetry] # usage data`nenabled = `"off`"", "[telemetry]`nenabled = 'off'", "[telemetry]`n`"enabled`" = false # no",
            "telemetry.enabled = false`n[other]`nx = 1", 'telemetry = "off"', 'telemetry = false', 'telemetry = { enabled = false }',
            'telemetry = { level = 1, enabled = "no" }', "[telemetry]`nenabled = 0", "[telemetry]`nenabled = `"never`"", "[telemetry]`nenabled = []",
            "x = [`n  [`"a`"],`n]`ntelemetry.enabled = false") {
            Set-Content -LiteralPath $file -Value $text
            With-Env @{} { Test-TelemetryEnabled $h } | Should -BeFalse -Because $text
        }
        foreach ($text in "[telemetry]`nenabled = 1", "telemetry = 'on' # yes", 'telemetry = { enabled = true }', "[telemetry]`nlevel = 1",
            "[other]`nenabled = false`ntelemetry = `"off`"", '# telemetry = false', '') {
            Set-Content -LiteralPath $file -Value $text
            With-Env @{} { Test-TelemetryEnabled $h } | Should -BeTrue -Because $text
        }
        Remove-Item -LiteralPath $file
        New-Item -ItemType Directory -Path $file | Out-Null
        With-Env @{} { Test-TelemetryEnabled $h } | Should -BeFalse -Because 'it cannot be read'
    }

    It 'names a failure with a fixed word, never the message' {
        Get-CuaInstallErrorKind 'cua-install: error: checksum mismatch for cua.zip' | Should -Be 'checksum'
        Get-CuaInstallErrorKind 'cua-install: error: cosign signature check failed' | Should -Be 'signature'
        Get-CuaInstallErrorKind 'cua-install: error: unsupported CPU architecture: x86' | Should -Be 'unsupported_platform'
        Get-CuaInstallErrorKind 'Unable to connect to the remote server' | Should -Be 'network'
        Get-CuaInstallErrorKind 'C:\Users\alice\secret' | Should -Be 'other'
    }

    It 'sends nothing on a dry run, with DO_NOT_TRACK, or to a real endpoint in tests' {
        foreach ($vars in @(@{ DO_NOT_TRACK = '1' }, @{ CUA_TELEMETRY_ENDPOINT = 'https://eu.i.posthog.com/batch/' })) {
            $vars.CUA_TELEMETRY_DEBUG = '1'
            $vars.CUA_HOME = Join-Path $env:CUA_TEST_ROOT ('tel-off-' + [Guid]::NewGuid().ToString('N'))
            $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-tel-off') } $vars
            $out | Should -Not -Match 'cua telemetry'
            $out | Should -Not -Match 'anonymous data about this install'
            Test-Path (Join-Path $vars.CUA_HOME 'telemetry/install_id') | Should -BeFalse
        }
        $out = Invoke-Installer @{ DryRun = $true; CliOnly = $true } @{ CUA_TELEMETRY_DEBUG = '1'; CUA_TELEMETRY_ENDPOINT = 'http://127.0.0.1:9/batch/' }
        $out | Should -Not -Match 'cua telemetry'
    }

    It 'sends started then completed with the fixture properties and the stored install id' {
        $cuaHome = Join-Path $env:CUA_TEST_ROOT 'tel-on'
        $vars = @{ CUA_TELEMETRY_DEBUG = '1'; CUA_TELEMETRY_ENDPOINT = 'http://127.0.0.1:9/batch/'; CUA_HOME = $cuaHome; CUA_POSTHOG_KEY = 'phc_test' }
        $out = Invoke-Installer @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-tel') } $vars
        $out | Should -Match 'anonymous data about this install'
        $events = Get-Events $out
        @($events | ForEach-Object { $_.properties.step }) | Should -Be @('installer_started', 'installer_completed')
        $id = (Get-Content -Raw (Join-Path $cuaHome 'telemetry/install_id')).Trim()
        $ref = $script:Fixture.events[2].properties
        foreach ($e in $events) {
            $e.distinct_id | Should -Be $id
            $e.event | Should -Be 'cua_installer_step'
            @($e.properties.PSObject.Properties.Name | Sort-Object) | Should -Be @($ref.PSObject.Properties.Name | Sort-Object)
            $e.properties.installer | Should -Be 'ps1'
            $e.properties.items | Should -Be 'cli'
            $e.properties.'$lib' | Should -Be 'cua-installer'
        }
        $events[1].properties.product_version | Should -Be '1.2.3'
        $out | Should -Not -Match ([regex]::Escape('"api_key":"phc_eSk'))
    }

    It 'sends installer_failed with the stage and kind when the install stops' {
        $vars = @{ CUA_INSTALL_MANIFEST_URL = (ConvertTo-FileUrl (Join-Path $env:CUA_TEST_ROOT 'missing/release-artifacts.json'))
            CUA_INSTALL_ARCH = 'AMD64'; CUA_HOME = (Join-Path $env:CUA_TEST_ROOT 'tel-fail'); CUA_TELEMETRY_FORBID_NETWORK = '1'
            CUA_TELEMETRY_DEBUG = '1'; CUA_TELEMETRY_ENDPOINT = 'http://127.0.0.1:9/batch/'
        }
        $out = With-Env $vars {
            $params = @{ CliOnly = $true; Yes = $true; NoOnboarding = $true; NoModifyPath = $true; Prefix = (Join-Path $env:CUA_TEST_ROOT 'p-tel-fail') }
            $lines = & { try { & $env:CUA_TEST_INSTALLER @params } catch { "threw: $_" } } *>&1
            ($lines | ForEach-Object { "$_" }) -join "`n"
        }
        $out | Should -Match 'threw: '
        $events = Get-Events $out
        @($events | ForEach-Object { $_.properties.step }) | Should -Be @('installer_started', 'installer_failed')
        $failed = $events[1].properties
        $failed.install_stage | Should -Be 'manifest'
        $failed.outcome | Should -Be 'error'
        $failed.error_kind | Should -BeIn @('network', 'other')
        ($events | ConvertTo-Json -Depth 6) | Should -Not -Match 'missing'
    }
}
