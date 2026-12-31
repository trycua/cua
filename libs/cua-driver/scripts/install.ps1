# Cua Driver installer (Windows) — download the latest release zip
# from GitHub Releases and wire it up via a chain of
# directory junctions, so future upgrades / rollbacks retarget a
# junction instead of overwriting files. Sudo-free, no Developer Mode
# required, no admin elevation.
#
# Usage (one-liner — recommended):
#   irm https://cua.ai/driver/install.ps1 | iex
#
# Pin a version:
#   $env:CUA_DRIVER_RS_VERSION = "0.2.0"
#   irm https://cua.ai/driver/install.ps1 | iex
#
# Layout on disk (three tiers, two directory junctions):
#
#   <visibleBinDir>            [directory junction → currentDir]
#     = %LOCALAPPDATA%\Programs\Cua\cua-driver\bin
#   <currentDir>               [directory junction → release dir]
#     = %USERPROFILE%\.cua-driver\packages\current
#   <release dir>              [real directory, immutable per version]
#     = %USERPROFILE%\.cua-driver\packages\releases\<version>-<target>
#         cua-driver.exe
#
# Path layout renamed v0.2.14: `Programs\trycua\cua-driver-rs\` →
# `Programs\Cua\cua-driver\` and `.cua-driver-rs\` → `.cua-driver\`. The
# Rust port IS the canonical Windows driver now (no `-rs` suffix needed),
# and `trycua` is the GitHub org prefix that doesn't belong in
# %LOCALAPPDATA%\Programs. Legacy installs are auto-migrated at the next
# `irm install.ps1 | iex` run.
#
# PATH consumers see <visibleBinDir>; the contents are transparently
# served from whichever release the inner junction currently points at.
# Atomic upgrade  = retarget <currentDir> at a newer release dir.
# Rollback        = retarget <currentDir> at an older release dir already on disk.
#
# Directory junctions (NTFS reparse points, IO_REPARSE_TAG_MOUNT_POINT)
# are creatable by any user without admin rights and without Developer
# Mode — unlike file/dir *symlinks*, which require either elevated
# privileges or Developer Mode. So the whole installer stays sudo-free.
#
# Env overrides:
#   $env:CUA_DRIVER_RS_VERSION       pin an exact stable version or nightly tag
#   $env:CUA_DRIVER_RS_INSTALL_DIR   override the visible PATH-entry dir
#                                    (default %LOCALAPPDATA%\Programs\Cua\cua-driver\bin)
#   $env:CUA_DRIVER_RS_HOME          override the package home
#                                    (default %USERPROFILE%\.cua-driver)
#   $env:CUA_DRIVER_RS_REQUIRE_SIGNATURE=1  same as -RequireSignature
#   $env:CUA_DRIVER_RS_DOWNLOAD_BASE_URL download release assets from
#                                    <url>/<tag>/<asset> instead of
#                                    https://github.com/trycua/cua/releases/download,
#                                    for a mirror closer to you when GitHub
#                                    is slow or unreachable. The mirror must
#                                    serve SHA256SUMS and the Sigstore bundles
#                                    too; the usual checksum, Sigstore and
#                                    Authenticode checks still apply.
#   $env:CUA_DRIVER_RS_KEEP_VERSIONS keep the N most recent per-version
#                                    release dirs after install; older ones
#                                    are deleted (default 5; set 0 to
#                                    disable GC entirely). Per-target —
#                                    multi-arch dirs are pruned
#                                    independently of each other.
#
# Params:
#   -Release    release to install ("latest", a bare stable version, or a
#               canonical nightly-cua-driver-rs-v* tag).
#               Overridden by $env:CUA_DRIVER_RS_VERSION when set.
#   -Channel    persist and install the latest "stable" or "nightly" release.
#               Cannot be combined with an exact release pin.
#   -AutoStart  register a Scheduled Task that runs `cua-driver serve` at
#               every logon (Windows-native equivalent of macOS LaunchAgent).
#               The task runs with LogonType=Interactive so it lands in
#               Session 1+ with an attached desktop — required for the
#               GUI tools (click, type_text, get_window_state, get_desktop_state)
#               to function. Default off; the post-install message prints
#               the registration command so you can opt in later. Safe to
#               re-run: existing task is replaced.
#   -RequireSignature
#               fail unless the release zip's Sigstore bundle verifies with
#               cosign (needs cosign on PATH). Every zip is always checked
#               against the release's SHA256SUMS, and every staged .exe
#               must carry a valid Cua AI, Inc. Authenticode signature.
#   -NoPathUpdate
#               skip the auto-append of $VisibleBinDir to the User PATH.
#               Default off — the installer auto-adds the bin dir so
#               `cua-driver --version` works in new shells without manual
#               `[Environment]::SetEnvironmentVariable` gymnastics. Pass
#               this when you manage PATH out-of-band (chezmoi, a dotfiles
#               repo, group policy). Idempotent either way: if the dir is
#               already on PATH, nothing changes.
#   -NoConnect  do not connect Claude Code, Codex and Cursor to Cua Driver.
#               Same as $env:CUA_DRIVER_NO_CONNECT=1 (use the env var with
#               `irm | iex`, which cannot take switches).
#   -NoSkills   do not refresh an agent skill pack that is already installed.
#               Same as $env:CUA_DRIVER_NO_SKILLS=1.
#   -NoTest     do not run `cua-driver test` at the end. Same as
#               $env:CUA_DRIVER_NO_TEST=1.
#
# After installing, this script runs `cua-driver skills update` when the agent
# skill pack is already installed, then `cua-driver connect` and
# `cua-driver test`. Each is skipped when the installed binary does not have
# it yet, and a failing step never fails the install. There is no permission
# step on Windows.
#
# Windows installer for the cross-platform cua-driver Rust implementation.

[CmdletBinding()]
param(
    [string]$Release = "latest",
    # No [ValidateSet] here. This script is documented to be run as
    # `irm ... | iex`, where param() becomes a set of attributed *variable*
    # declarations rather than a parameter block: [string]$Channel is then
    # initialised to '' and the set rejects its own default before the body
    # ever runs. Validated in Resolve-SelectedChannel instead.
    [string]$Channel,
    # Default-on: cua-driver-serve is what makes the agent flow work
    # across logon / reboot. Without the scheduled task the user has
    # to remember to run `cua-driver autostart kick` every time, and
    # CLI and MCP tool calls fail when no daemon is available. Opt out with
    # `-AutoStart:$false` or `-NoAutoStart` for CI / sandbox installs
    # that specifically don't want a scheduled task registered.
    [switch]$AutoStart = $true,
    [switch]$NoAutoStart,
    [switch]$NoPathUpdate,
    [switch]$RequireSignature,
    [switch]$NoConnect,
    [switch]$NoSkills,
    [switch]$NoTest
)
if ($env:CUA_DRIVER_NO_CONNECT -eq '1') { $NoConnect = $true }
if ($env:CUA_DRIVER_NO_SKILLS -eq '1') { $NoSkills = $true }
if ($env:CUA_DRIVER_NO_TEST -eq '1') { $NoTest = $true }
# `-NoAutoStart` is the explicit opt-out and takes precedence over
# the default-true `-AutoStart`.
if ($NoAutoStart) { $AutoStart = $false }
# Whether the caller passed `-AutoStart` itself rather than relying on the
# default. `irm | iex` runs have no bound parameters.
$AutoStartRequested = [bool]$AutoStart -and
    (Test-Path variable:PSBoundParameters) -and
    $PSBoundParameters.ContainsKey('AutoStart')

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
# Invoke-WebRequest's progress bar is ~10x slower than the actual download
# over PowerShell ISE and Windows PowerShell 5 — silence it. Restored
# nowhere on purpose: this script is a one-shot, the user can re-set it.
$ProgressPreference = "SilentlyContinue"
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

$Repo       = "trycua/cua"
$ReleaseDownloadBase = if ($env:CUA_DRIVER_RS_DOWNLOAD_BASE_URL) {
    $env:CUA_DRIVER_RS_DOWNLOAD_BASE_URL.TrimEnd('/')
} else {
    "https://github.com/$Repo/releases/download"
}
$TagPrefix  = "cua-driver-rs-v"
$NightlyTagPrefix = "nightly-cua-driver-rs-v"
$BinaryName = "cua-driver.exe"

# Baked-version constant — advanced by the Cua Driver CD workflow only after
# the matching GitHub release and all staged assets are public. The sentinel
# markers identify this line for the post-publication updater.
#
# Precedence at resolve time: $env:CUA_DRIVER_RS_VERSION > -Release arg >
# this baked value > GitHub Releases API. Baked means the `irm | iex`
# one-liner against `main` is API-free in the common case; the API is
# only consulted as a fallback when this script is run from a branch
# where the baked line hasn't been updated yet.
#
# ~~~ BAKED_VERSION: auto-updated after release publication — do not edit ~~~
$Script:CuaDriverRsBakedVersion = "0.91.1" # published-installer-version
# ~~~ END_BAKED_VERSION ~~~
#
# Withdrawn releases (for example, a release published without valid
# signatures) are never selected: an explicit pin is refused, and API
# resolution skips them. This must mirror
# .github/release-state/cua-driver-rs-withdrawn-versions, which records the
# reasons; validate_release_versions.py enforces the match.
# ~~~ WITHDRAWN_VERSIONS: mirrors the release-state list — do not edit alone ~~~
$Script:CuaDriverRsWithdrawnVersions = @('0.28.3') # withdrawn-installer-versions
# ~~~ END_WITHDRAWN_VERSIONS ~~~

# Release integrity. Stable releases from $ChecksumsRequiredFrom on publish a
# checksum file: SHA256SUMS, or (0.31.0, from the older release workflow)
# checksums.txt, the same "<sha256>  <asset>" lines inside a Markdown fence.
# The release workflow that publishes SHA256SUMS also publishes a keyless
# Sigstore bundle (<asset>.sigstore.json) per asset, issued to
# cd-rust-cua-driver.yml at that exact tag, so a stable release with SHA256SUMS
# must have one. A release cut by the older workflow (checksums.txt only) needs
# none until $SigstoreRequiredFrom, the first version that can only come from
# the signing workflow; keying the requirement on the next patch instead would
# refuse a patch release cut before the signing workflow landed on main. A
# missing one fails the install. Older releases and nightlies are checked when
# the files exist and otherwise install with a warning. Windows binaries are
# Authenticode-signed from $AuthenticodeRequiredFrom on (stable and nightly),
# as CD verifies.
$ChecksumsRequiredFrom = [version]"0.31.0"
$SigstoreRequiredFrom = [version]"0.32.0"
$AuthenticodeRequiredFrom = [version]"0.22.0"
$CosignOidcIssuer = "https://token.actions.githubusercontent.com"
if ($env:CUA_DRIVER_RS_REQUIRE_SIGNATURE -eq '1') { $RequireSignature = $true }

# ---------- Path resolution ------------------------------------------------

if ($env:CUA_DRIVER_RS_INSTALL_DIR) {
    $VisibleBinDir = $env:CUA_DRIVER_RS_INSTALL_DIR
} else {
    # Path layout renamed v0.2.14: `Programs\trycua\cua-driver-rs\` →
    # `Programs\Cua\cua-driver\`. The Rust port IS the canonical Windows
    # driver now (no more `-rs` suffix needed in user-facing paths), and
    # `trycua` is the GitHub org prefix that doesn't belong in
    # %LOCALAPPDATA% — vendor folders there are conventionally PascalCase
    # company names. The env var name keeps the `_RS_` infix so existing
    # automation pinning a custom install dir doesn't break silently.
    $VisibleBinDir = Join-Path $env:LOCALAPPDATA "Programs\Cua\cua-driver\bin"
}

# Legacy install paths from v0.2.13 and earlier. The uninstall path checks
# both; the install path nukes any legacy install before laying down the
# new one, so v0.2.13 → v0.2.14+ is a transparent upgrade.
$LegacyVisibleBinDir = Join-Path $env:LOCALAPPDATA "Programs\trycua\cua-driver-rs\bin"
$LegacyVendorDir     = Join-Path $env:LOCALAPPDATA "Programs\trycua"

if ($env:CUA_DRIVER_RS_HOME) {
    $HomeDir = $env:CUA_DRIVER_RS_HOME
} else {
    # Same rename: `.cua-driver-rs/` → `.cua-driver/`. The `-rs` suffix
    # was the Rust-port-vs-Swift-driver disambiguator while the Swift one
    # still existed for Windows; it doesn't anymore.
    $HomeDir = Join-Path $env:USERPROFILE ".cua-driver"
}

$LegacyHomeDir = Join-Path $env:USERPROFILE ".cua-driver-rs"

$PackagesDir = Join-Path $HomeDir   "packages"
$ReleasesDir = Join-Path $PackagesDir "releases"
$CurrentDir  = Join-Path $PackagesDir "current"
$ReleaseChannelPath = Join-Path $HomeDir "release-channel"
$ChannelWasExplicit = $PSBoundParameters.ContainsKey('Channel')

# Post-install GC: how many per-version release dirs to retain. Validated
# in Resolve-KeepVersions below; 0 means "never GC".
$Script:KeepVersionsDefault = 5

function Get-Sha256Hex([string]$Path) {
    # .NET directly: Get-FileHash is missing when the Utility module is not
    # loaded (e.g. under `cua-driver update --apply` on older drivers).
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $stream = [System.IO.File]::OpenRead($Path)
    try { return ([System.BitConverter]::ToString($sha.ComputeHash($stream)) -replace '-', '').ToLowerInvariant() }
    finally { $stream.Dispose(); $sha.Dispose() }
}

function Resolve-KeepVersions {
    $raw = $env:CUA_DRIVER_RS_KEEP_VERSIONS
    if (-not $raw) { return $Script:KeepVersionsDefault }
    $n = 0
    if ([int]::TryParse($raw, [ref]$n) -and $n -ge 0) { return $n }
    Write-WarningStep "CUA_DRIVER_RS_KEEP_VERSIONS=$raw is not a non-negative integer; falling back to $($Script:KeepVersionsDefault)"
    return $Script:KeepVersionsDefault
}

# ---------- Log helpers ----------------------------------------------------

function Write-Step($message) {
    Write-Host "==> $message"
}

function Write-WarningStep($message) {
    Write-Host "WARNING: $message" -ForegroundColor Yellow
}

function Write-ErrorStep($message) {
    Write-Host "error: $message" -ForegroundColor Red
}

# ---------- Architecture detection -----------------------------------------
#
# RuntimeInformation.OSArchitecture reports the *OS* architecture (not the
# process architecture), so an x64 PowerShell running on an arm64 Windows
# host still reports Arm64. That's exactly what we want — we always pick
# the native target for the host so the binary is fastest, even if the
# shell happens to be running under WOW64.

function Get-TargetTriple {
    # Primary source: $env:PROCESSOR_ARCHITECTURE — always set on Windows,
    # never trips StrictMode property introspection, no .NET version dependency.
    # Fallback: [RuntimeInformation]::OSArchitecture — present since .NET 4.7.1
    # but raises 'property cannot be found on this object' under StrictMode
    # Latest on some PowerShell 5.1 setups (observed on Windows 11 24H2 with a
    # fresh user account, see issue tracker).
    $arch = $env:PROCESSOR_ARCHITECTURE
    if (-not $arch) {
        try {
            $arch = ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture).ToString()
        } catch {
            $arch = "unknown"
        }
    }
    switch ($arch) {
        # $env:PROCESSOR_ARCHITECTURE values
        "AMD64" { return "x86_64-pc-windows-msvc" }
        "ARM64" { return "aarch64-pc-windows-msvc" }
        # RuntimeInformation.OSArchitecture .ToString() values (fallback path)
        "X64"   { return "x86_64-pc-windows-msvc" }
        "Arm64" { return "aarch64-pc-windows-msvc" }
        default {
            Write-ErrorStep "unsupported Windows architecture: $arch"
            Write-ErrorStep "  Cua Driver ships prebuilts for: x86_64 (AMD64) and arm64 (ARM64)."
            Write-ErrorStep "  Please file an issue at https://github.com/trycua/cua/issues with the output of"
            Write-ErrorStep "  'echo `$env:PROCESSOR_ARCHITECTURE'."
            exit 1
        }
    }
}

function Get-AssetArchLabel($targetTriple) {
    # Asset filenames use the short label (windows-arm64 / windows-x86_64)
    # to match the CD workflow's $stage variable and the macOS / Linux
    # asset naming convention.
    switch ($targetTriple) {
        "x86_64-pc-windows-msvc"   { return "windows-x86_64" }
        "aarch64-pc-windows-msvc"  { return "windows-arm64"  }
    }
}

# ---------- Directory junction support (P/Invoke) --------------------------
#
# Directory junctions are NTFS reparse points with tag
# IO_REPARSE_TAG_MOUNT_POINT (0xA0000003). Creating one is a single
# DeviceIoControl call with FSCTL_SET_REPARSE_POINT (0x900A4) and a
# REPARSE_DATA_BUFFER payload describing the substitute / print names.
# Reading one back is FSCTL_GET_REPARSE_POINT (0x900A8).
#
# Doing this through P/Invoke (versus shelling out to `cmd /c mklink /J`)
# avoids the cmd dependency, dodges a console window flash, and lets the
# installer report a structured error if the junction can't be created
# (e.g. the path is on a non-NTFS volume).
#
# Junctions vs symlinks (why we picked junctions):
#   - Directory symlinks (CreateSymbolicLink with SYMBOLIC_LINK_FLAG_DIRECTORY)
#     need either elevation or the per-user "Create symbolic links"
#     privilege, which on consumer Windows is gated behind Developer Mode.
#   - Directory junctions need none of that — any unprivileged user can
#     create one as long as the source path is a real directory on a
#     local NTFS volume.

$script:JunctionTypeUnavailable = $false

function Add-JunctionSupportType {
    if ("CuaDriverInstaller.Junction" -as [type]) { return }
    if ($script:JunctionTypeUnavailable) { return }

    $source = @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;

namespace CuaDriverInstaller
{
    public static class Junction
    {
        private const uint FILE_FLAG_OPEN_REPARSE_POINT = 0x00200000;
        private const uint FILE_FLAG_BACKUP_SEMANTICS   = 0x02000000;
        private const uint GENERIC_READ                 = 0x80000000;
        private const uint GENERIC_WRITE                = 0x40000000;
        private const uint OPEN_EXISTING                = 3;
        private const uint FSCTL_SET_REPARSE_POINT      = 0x000900A4;
        private const uint FSCTL_GET_REPARSE_POINT      = 0x000900A8;
        private const uint IO_REPARSE_TAG_MOUNT_POINT   = 0xA0000003;
        private const int  MAXIMUM_REPARSE_DATA_BUFFER_SIZE = 16 * 1024;

        [StructLayout(LayoutKind.Sequential)]
        private struct REPARSE_DATA_BUFFER
        {
            public uint ReparseTag;
            public ushort ReparseDataLength;
            public ushort Reserved;
            public ushort SubstituteNameOffset;
            public ushort SubstituteNameLength;
            public ushort PrintNameOffset;
            public ushort PrintNameLength;
            // 16 KB minus the fixed-size header — large enough for any
            // sane junction target including UNC paths.
            [MarshalAs(UnmanagedType.ByValArray, SizeConst = MAXIMUM_REPARSE_DATA_BUFFER_SIZE - 16)]
            public byte[] PathBuffer;
        }

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
        private static extern SafeFileHandle CreateFile(
            string lpFileName,
            uint dwDesiredAccess,
            uint dwShareMode,
            IntPtr lpSecurityAttributes,
            uint dwCreationDisposition,
            uint dwFlagsAndAttributes,
            IntPtr hTemplateFile);

        [DllImport("kernel32.dll", SetLastError = true)]
        [return: MarshalAs(UnmanagedType.Bool)]
        private static extern bool DeviceIoControl(
            SafeFileHandle hDevice,
            uint dwIoControlCode,
            IntPtr InBuffer,
            uint nInBufferSize,
            IntPtr OutBuffer,
            uint nOutBufferSize,
            out uint pBytesReturned,
            IntPtr lpOverlapped);

        public static void SetTarget(string linkPath, string targetPath)
        {
            // Junction target must be an absolute, NT-namespace path
            // ("\??\C:\foo"). Normalize to a full path first so callers
            // can hand us a relative-looking string.
            string fullTarget = Path.GetFullPath(targetPath);
            string ntTarget   = @"\??\" + fullTarget;

            byte[] substituteBytes = System.Text.Encoding.Unicode.GetBytes(ntTarget);
            byte[] printBytes      = System.Text.Encoding.Unicode.GetBytes(fullTarget);

            // Layout in PathBuffer: <substitute name>\0<print name>\0
            int substituteLen = substituteBytes.Length;
            int printLen      = printBytes.Length;
            int totalBytes    = substituteLen + 2 + printLen + 2;

            REPARSE_DATA_BUFFER buf = new REPARSE_DATA_BUFFER();
            buf.ReparseTag           = IO_REPARSE_TAG_MOUNT_POINT;
            // ReparseDataLength = size of the variable-length payload
            // (the four offset/length fields + the buffer itself).
            buf.ReparseDataLength    = (ushort)(8 + totalBytes);
            buf.Reserved             = 0;
            buf.SubstituteNameOffset = 0;
            buf.SubstituteNameLength = (ushort)substituteLen;
            buf.PrintNameOffset      = (ushort)(substituteLen + 2);
            buf.PrintNameLength      = (ushort)printLen;
            buf.PathBuffer           = new byte[MAXIMUM_REPARSE_DATA_BUFFER_SIZE - 16];

            Array.Copy(substituteBytes, 0, buf.PathBuffer, 0, substituteLen);
            Array.Copy(printBytes,      0, buf.PathBuffer, substituteLen + 2, printLen);

            if (!Directory.Exists(linkPath))
            {
                Directory.CreateDirectory(linkPath);
            }

            using (SafeFileHandle handle = CreateFile(
                linkPath,
                GENERIC_READ | GENERIC_WRITE,
                0,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                IntPtr.Zero))
            {
                if (handle.IsInvalid)
                {
                    throw new System.ComponentModel.Win32Exception(
                        Marshal.GetLastWin32Error(),
                        "CreateFile(" + linkPath + ") failed");
                }

                int bufferSize = Marshal.SizeOf(buf);
                IntPtr inBuffer = Marshal.AllocHGlobal(bufferSize);
                try
                {
                    Marshal.StructureToPtr(buf, inBuffer, false);
                    uint bytesReturned;
                    // ReparseDataLength + 8-byte header = total bytes to send.
                    uint inSize = (uint)(buf.ReparseDataLength + 8);
                    if (!DeviceIoControl(
                        handle,
                        FSCTL_SET_REPARSE_POINT,
                        inBuffer,
                        inSize,
                        IntPtr.Zero,
                        0,
                        out bytesReturned,
                        IntPtr.Zero))
                    {
                        throw new System.ComponentModel.Win32Exception(
                            Marshal.GetLastWin32Error(),
                            "DeviceIoControl(FSCTL_SET_REPARSE_POINT) failed for " + linkPath);
                    }
                }
                finally
                {
                    Marshal.FreeHGlobal(inBuffer);
                }
            }
        }

        public static string GetTarget(string linkPath)
        {
            using (SafeFileHandle handle = CreateFile(
                linkPath,
                GENERIC_READ,
                0,
                IntPtr.Zero,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                IntPtr.Zero))
            {
                if (handle.IsInvalid)
                {
                    return null;
                }

                int bufferSize = MAXIMUM_REPARSE_DATA_BUFFER_SIZE;
                IntPtr outBuffer = Marshal.AllocHGlobal(bufferSize);
                try
                {
                    uint bytesReturned;
                    if (!DeviceIoControl(
                        handle,
                        FSCTL_GET_REPARSE_POINT,
                        IntPtr.Zero,
                        0,
                        outBuffer,
                        (uint)bufferSize,
                        out bytesReturned,
                        IntPtr.Zero))
                    {
                        return null;
                    }

                    REPARSE_DATA_BUFFER buf = (REPARSE_DATA_BUFFER)Marshal.PtrToStructure(
                        outBuffer, typeof(REPARSE_DATA_BUFFER));

                    if (buf.ReparseTag != IO_REPARSE_TAG_MOUNT_POINT)
                    {
                        return null;
                    }

                    string substitute = System.Text.Encoding.Unicode.GetString(
                        buf.PathBuffer,
                        buf.SubstituteNameOffset,
                        buf.SubstituteNameLength);

                    // Strip the "\??\" NT-namespace prefix that the kernel
                    // stores in the substitute name so callers see a normal
                    // Win32 path.
                    if (substitute.StartsWith(@"\??\"))
                    {
                        substitute = substitute.Substring(4);
                    }
                    return substitute;
                }
                finally
                {
                    Marshal.FreeHGlobal(outBuffer);
                }
            }
        }
    }
}
'@

    try {
        Add-Type -TypeDefinition $source -Language CSharp -ErrorAction Stop
    } catch {
        $script:JunctionTypeUnavailable = $true
        Write-WarningStep "P/Invoke junction support unavailable; using mklink fallback (PowerShell 5.1 Add-Type can fail on non-ASCII code pages)."
    }
}

function Test-IsJunction([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return $false }
    $item = Get-Item -LiteralPath $path -Force
    # ReparsePoint flag (1024) on a directory == junction or symlink.
    # We narrow to junctions by re-reading the reparse tag below; this
    # cheap check is good enough to short-circuit common cases.
    return (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0)
}

function Invoke-MklinkJunction([string]$linkPath, [string]$targetPath) {
    $cmd = "mklink /J `"$linkPath`" `"$targetPath`""
    $prevEAP = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = & $env:ComSpec /d /c $cmd 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEAP
    }
    if ($exitCode -ne 0) {
        throw "mklink /J failed for $linkPath -> $targetPath (exit $exitCode): $($output -join ' ')"
    }
}

function Set-JunctionTarget([string]$linkPath, [string]$targetPath) {
    Add-JunctionSupportType
    if (-not $script:JunctionTypeUnavailable) {
        [CuaDriverInstaller.Junction]::SetTarget($linkPath, $targetPath)
        return
    }

    $parent = Split-Path -Parent $linkPath
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    if (-not (Test-Path -LiteralPath $linkPath)) {
        Invoke-MklinkJunction $linkPath $targetPath
        return
    }
    if (-not (Test-IsJunction $linkPath)) {
        throw "found existing non-junction directory at $linkPath; refusing to replace"
    }

    $suffix = [guid]::NewGuid().ToString("N")
    $stagePath = Join-Path $parent ".cua-junction-stage-$suffix"
    $backupPath = Join-Path $parent ".cua-junction-backup-$suffix"
    try {
        Invoke-MklinkJunction $stagePath $targetPath
        [System.IO.Directory]::Move($linkPath, $backupPath)
        try {
            [System.IO.Directory]::Move($stagePath, $linkPath)
        } catch {
            $replaceError = $_.Exception.Message
            try {
                [System.IO.Directory]::Move($backupPath, $linkPath)
            } catch {
                throw "junction swap failed: $replaceError; previous junction remains at '$backupPath' because restoring '$linkPath' also failed: $($_.Exception.Message)"
            }
            throw "junction swap failed: $replaceError; restored previous junction at '$linkPath'"
        }
        [System.IO.Directory]::Delete($backupPath, $false)
    } finally {
        if (Test-Path -LiteralPath $stagePath) {
            [System.IO.Directory]::Delete($stagePath, $false)
        }
    }
}

function Get-JunctionTarget([string]$linkPath) {
    Add-JunctionSupportType
    if (-not $script:JunctionTypeUnavailable) {
        return [CuaDriverInstaller.Junction]::GetTarget($linkPath)
    }

    try {
        $item = Get-Item -LiteralPath $linkPath -Force -ErrorAction Stop
        $targetProperty = $item.PSObject.Properties["Target"]
        if ($targetProperty) {
            $targets = @(@($targetProperty.Value) | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
            if ($targets.Count -gt 0) { return [string]$targets[0] }
        }

        $prevEAP = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $output = & $env:ComSpec /d /c "fsutil reparsepoint query `"$linkPath`"" 2>&1
            $exitCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $prevEAP
        }
        if ($exitCode -ne 0) { return $null }
        foreach ($line in @($output)) {
            $text = [string]$line
            $driveSeparator = $text.IndexOf(':\', [System.StringComparison]::Ordinal)
            if ($driveSeparator -gt 0 -and [char]::IsLetter($text[$driveSeparator - 1])) {
                return $text.Substring($driveSeparator - 1).Trim()
            }
        }
        return $null
    } catch {
        return $null
    }
}

# Ensure a junction at $linkPath points at $targetPath. An empty directory
# there (for example one made by hand before setting
# CUA_DRIVER_RS_INSTALL_DIR) is replaced. Refuses to clobber anything else
# at $linkPath — the user may have legitimate files there and we don't want
# to surprise them.
#
# Retarget is in-place and atomic: DeviceIoControl(FSCTL_SET_REPARSE_POINT)
# on an existing reparse point overwrites the reparse-data buffer in a
# single kernel call. The junction is never absent during the swap. This
# is the only race-free retarget primitive NTFS exposes for directory
# reparse points (CreateSymbolicLink + MoveFileEx-replace-existing only
# works for files, not directories). For the initial-create case the path
# is the same: Directory.CreateDirectory followed by SET_REPARSE_POINT.
function Test-IsEmptyDirectory([string]$path) {
    if (-not (Test-Path -LiteralPath $path -PathType Container)) { return $false }
    try {
        $entries = [System.IO.Directory]::EnumerateFileSystemEntries($path).GetEnumerator()
        try { return -not $entries.MoveNext() } finally { $entries.Dispose() }
    } catch {
        return $false
    }
}

function Ensure-Junction([string]$linkPath, [string]$targetPath) {
    # PowerShell's location and .NET's working directory can differ, so make
    # both absolute before the Test-Path checks and the .NET calls below.
    $linkPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($linkPath)
    $targetPath = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($targetPath)
    if (Test-Path -LiteralPath $linkPath) {
        if (Test-IsJunction $linkPath) {
            $existingTarget = Get-JunctionTarget $linkPath
            if ($existingTarget -and ($existingTarget.TrimEnd('\') -ieq $targetPath.TrimEnd('\'))) {
                Write-Step "junction $linkPath already points at $targetPath (no change)"
                return
            }
            # Fall through to in-place retarget via SetTarget. No
            # Remove-Item first — that would open a window where PATH
            # consumers see the junction as missing.
        }
        elseif (Test-IsEmptyDirectory $linkPath) {
            # Only an empty directory: Delete($path, $false) refuses one
            # that gained an entry since the check.
            [System.IO.Directory]::Delete($linkPath, $false)
            Write-Step "replaced empty directory $linkPath with a junction"
        }
        else {
            $kind = if (Test-Path -LiteralPath $linkPath -PathType Container) { "a directory that is not empty" } else { "a file" }
            Write-ErrorStep "cannot create the junction ${linkPath}: $kind is already there; refusing to replace it"
            Write-ErrorStep "  Move or remove $linkPath manually, then re-run the installer."
            Write-ErrorStep "  (The installer needs to put a directory junction there so future"
            Write-ErrorStep "   upgrades retarget the junction instead of overwriting your files.)"
            exit 1
        }
    }
    # Make sure the parent dir exists — CreateFile won't auto-mkdir.
    $parent = Split-Path -Parent $linkPath
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    Set-JunctionTarget $linkPath $targetPath
    Write-Step "junction $linkPath -> $targetPath"
}

# ---------- Auto-start Scheduled Task (Windows LaunchAgent equivalent) ---

# Thin wrapper that delegates to `cua-driver autostart enable`. The binary
# itself owns the platform-specific registration logic so the install
# scripts and the runtime stay in lock-step — when the verb's behavior
# changes, this script picks it up automatically with no edit needed.
function Test-IsElevated {
    # Returns $true if the current process is running at High IL (admin token).
    $id = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object System.Security.Principal.WindowsPrincipal($id)
    return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
}

# Stop-CuaDriverDaemons + Show-CuaDriverDaemonSurvivors live in the
# sibling _install-common.psm1 module so install-local.ps1 and this
# script share the daemon-cleanup logic. Two load paths:
#   * checked-out tree: the .psm1 sits next to install.ps1 on disk;
#     Import-Module from $PSScriptRoot works directly.
#   * `irm | iex` install: no file on disk, $PSScriptRoot is empty.
#     Fetch the .psm1 from GitHub raw and Import-Module from a temp
#     file. See Import-CuaDriverInstallModule below (defined inline so
#     it's available before the module load itself).
# Resolve a temp directory that actually exists. $env:TEMP / $env:TMP can point
# at a missing or unresolvable short 8.3 profile path (e.g. C:\Users\SHORTN~1.DOM),
# which makes Set-Content / Remove-Item fail. Pick the first candidate that
# exists, expand 8.3 short components to the long form, and fall back to
# %SystemRoot%\Temp (always present). See issue #1911.
function Get-CuaDriverTempDir {
    foreach ($cand in @($env:TEMP, $env:TMP, (Join-Path $env:LOCALAPPDATA 'Temp'), (Join-Path $env:SystemRoot 'Temp'))) {
        if ([string]::IsNullOrWhiteSpace($cand)) { continue }
        try {
            if (Test-Path -LiteralPath $cand) {
                return (Get-Item -LiteralPath $cand -ErrorAction Stop).FullName
            }
        } catch { }
    }
    $fallback = Join-Path $env:SystemRoot 'Temp'
    if (-not (Test-Path -LiteralPath $fallback)) {
        New-Item -ItemType Directory -Path $fallback -Force | Out-Null
    }
    return $fallback
}

function Import-CuaDriverInstallModuleBootstrap {
    [CmdletBinding()]
    param(
        [string]$LocalDir,
        [Parameter(Mandatory = $true)][string]$Url
    )
    if ($LocalDir) {
        $localPsm = Join-Path $LocalDir "_install-common.psm1"
        if (Test-Path -LiteralPath $localPsm) {
            Import-Module -Name $localPsm -Force -ErrorAction Stop
            return
        }
    }
    $body = Invoke-RestMethod -Uri $Url -UseBasicParsing
    $tmp = Join-Path (Get-CuaDriverTempDir) ("CuaDriverInstall-" + [Guid]::NewGuid().ToString('N') + ".psm1")
    Set-Content -LiteralPath $tmp -Value $body -Encoding UTF8
    try {
        Import-Module -Name $tmp -Force -ErrorAction Stop
    } finally {
        Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
    }
}
Import-CuaDriverInstallModuleBootstrap `
    -LocalDir $PSScriptRoot `
    -Url "https://cua.ai/driver/_install-common.psm1"

function Register-CuaDriverAutostart {
    param([Parameter(Mandatory = $true)][string]$InstalledBinary)

    if (-not (Test-Path -LiteralPath $InstalledBinary)) {
        throw "binary not found at $InstalledBinary"
    }

    # The autostart task is registered with RunLevel=Highest so the daemon runs
    # at the user's elevated/admin token. This is what lets cua-driver drive
    # UWP / AppContainer apps (Calculator, modern Settings, Photos) — at the
    # default Medium IL token, the cross-AppContainer UIA RPC truncates the
    # tree to ~1 element (see issue 1602 / 1601). Registering a RunLevel=Highest
    # task itself requires admin, so we self-elevate if needed and run only
    # the registration step in an elevated PowerShell window. The rest of the
    # install (file extraction, junction creation, User PATH update) stays
    # unelevated as before.
    if (Test-IsElevated) {
        & $InstalledBinary autostart enable
        if ($LASTEXITCODE -ne 0) {
            throw "cua-driver autostart enable failed (exit $LASTEXITCODE)"
        }
        return
    }

    Write-Host ""
    Write-Host "Auto-start at logon needs admin one time to register the" -ForegroundColor Yellow
    Write-Host "Scheduled Task with RunLevel=Highest. A UAC prompt will appear." -ForegroundColor Yellow
    Write-Host "The task itself runs silently at every logon afterwards." -ForegroundColor Yellow
    Write-Host ""

    try {
        # Elevate the installed executable directly. Passing a quoted command
        # string through Start-Process -ArgumentList loses the executable's
        # outer quotes when PowerShell joins the arguments, so profile paths
        # containing spaces are split before the elevated shell can invoke
        # the binary.
        $proc = Start-Process -FilePath $InstalledBinary `
            -ArgumentList @("autostart", "enable") `
            -Verb RunAs -Wait -PassThru -ErrorAction Stop
        if ($proc.ExitCode -ne 0) {
            throw "cua-driver autostart enable failed in elevated session (exit $($proc.ExitCode))"
        }
    } catch {
        throw "elevation cancelled or failed: $($_.Exception.Message). Re-run install.ps1 -AutoStart from an elevated PowerShell to retry."
    }
}

# ---------- Concurrent-install lockfile -----------------------------------
#
# A second install kicked off while a first is still running can race
# on the junction retarget and leave a half-installed state. Serialize
# installs per $HomeDir with a process-level mutex.
#
# Primitive: System.IO.FileStream opened with FileShare::None. Windows
# kernel rejects a second open of the same file with sharing=None until
# the first handle is closed, so the open call itself is the mutex
# acquisition (no separate ACL trick or named-mutex registration needed,
# no admin rights, no per-process cleanup gymnastics — close = release).
#
# Stale-lock recovery: if the holder dies without closing the handle
# (process kill, host reboot mid-install), Windows reclaims the file
# handle automatically — but only when the *kernel* notices the process
# has exited. From another process's perspective the file is no longer
# locked once that happens, so a fresh FileStream open succeeds without
# any timeout dance.
#
# However if the prior process is somehow still alive but stuck (e.g.
# wedged on a network call), we still want to recover after a bounded
# wait. After $Script:LockStaleAfterSeconds the polling loop probes
# the lockfile by attempting an exclusive open against the same
# FileShare::None primitive: success means the previous holder really
# is gone (its FileStream handle was reclaimed) and the leftover file
# is safe to delete; IOException means the holder is alive but slow,
# and we keep waiting rather than corrupting an in-flight install.
# This is the Windows equivalent of the Linux mkdir-mutex's "force
# release" path, but guarded by a liveness check instead of a blind
# Remove-Item.

$Script:LockPollIntervalSeconds = 1
$Script:LockStaleAfterSeconds   = 600
$Script:StandaloneRoot          = $HomeDir
$Script:LockFilePath            = Join-Path $Script:StandaloneRoot "install.lock"
$Script:LockStream              = $null

function Release-InstallLock {
    if ($Script:LockStream) {
        try { $Script:LockStream.Close() } catch {}
        try { $Script:LockStream.Dispose() } catch {}
        $Script:LockStream = $null
    }
    # Best-effort delete of the lockfile so subsequent installs don't
    # see a stale-but-unlocked file (cosmetic — the FileShare::None
    # primitive doesn't care if the file exists).
    if (Test-Path -LiteralPath $Script:LockFilePath) {
        try { Remove-Item -LiteralPath $Script:LockFilePath -Force -ErrorAction SilentlyContinue } catch {}
    }
}

function Acquire-InstallLock {
    # Ensure parent dir exists before we try to open the file in it.
    if (-not (Test-Path -LiteralPath $Script:StandaloneRoot)) {
        New-Item -ItemType Directory -Force -Path $Script:StandaloneRoot | Out-Null
    }
    $waited = 0
    $announced = $false
    while ($true) {
        try {
            # Mode=OpenOrCreate so the first install creates the file
            # and subsequent installs reuse it. Access=ReadWrite so we
            # can stamp pid/timestamp info after acquiring. Share=None
            # is the actual mutex — second open returns IOException.
            $Script:LockStream = [System.IO.FileStream]::new(
                $Script:LockFilePath,
                [System.IO.FileMode]::OpenOrCreate,
                [System.IO.FileAccess]::ReadWrite,
                [System.IO.FileShare]::None)
            break
        }
        catch [System.IO.IOException] {
            if (-not $announced) {
                Write-Step "another Cua Driver install is already in progress (lock at $($Script:LockFilePath)); waiting..."
                $announced = $true
            }
            Start-Sleep -Seconds $Script:LockPollIntervalSeconds
            $waited += $Script:LockPollIntervalSeconds
            if ($waited -ge $Script:LockStaleAfterSeconds) {
                # Don't yank the lock from a live install. Probe the
                # file with the same Share=None primitive — if the open
                # succeeds, the previous holder's FileStream is really
                # gone (process exited, kernel reclaimed the handle)
                # and the lockfile is just a stale leftover safe to
                # delete. If it still throws IOException, the holder is
                # alive but slow (big download, wedged network); keep
                # waiting rather than corrupting an in-flight install.
                $probeStream = $null
                try {
                    $probeStream = [System.IO.FileStream]::new(
                        $Script:LockFilePath,
                        [System.IO.FileMode]::Open,
                        [System.IO.FileAccess]::ReadWrite,
                        [System.IO.FileShare]::None)
                    # Acquisition succeeded → previous holder is gone.
                    # Close the probe so we can Remove-Item cleanly,
                    # then fall through to the next loop iteration
                    # which will reopen via the normal OpenOrCreate path
                    # (and re-stamp the info blob).
                    $probeStream.Close()
                    $probeStream.Dispose()
                    $probeStream = $null
                    try { Remove-Item -LiteralPath $Script:LockFilePath -Force -ErrorAction SilentlyContinue } catch {}
                    Write-WarningStep "previous install lock at $($Script:LockFilePath) appeared stale and was released"
                    $waited = 0
                }
                catch [System.IO.IOException] {
                    # Still locked by a live process. Reset waited so we
                    # re-check after another full window rather than
                    # spamming this branch every poll interval.
                    Write-Step "lock at $($Script:LockFilePath) still held by a live process; continuing to wait"
                    $waited = 0
                }
                finally {
                    if ($probeStream) {
                        try { $probeStream.Close() } catch {}
                        try { $probeStream.Dispose() } catch {}
                    }
                }
            }
        }
    }
    # Stamp pid + ISO timestamp + argv into the lockfile so a user
    # investigating a stuck install can see who holds it (Get-Content
    # $env:USERPROFILE\.cua-driver-rs\install.lock).
    try {
        $info = "pid=$PID`nstarted=$([DateTime]::UtcNow.ToString('o'))`ninvocation=install.ps1 -Release $Release`n"
        $bytes = [System.Text.Encoding]::UTF8.GetBytes($info)
        $Script:LockStream.SetLength(0)
        $Script:LockStream.Write($bytes, 0, $bytes.Length)
        $Script:LockStream.Flush()
    }
    catch {
        # Non-fatal — failing to stamp info doesn't affect the lock.
    }
}

# ---------- Per-version release dir GC ------------------------------------
#
# Prune per-version release dirs under $ReleasesDir for the current
# $target, keeping the N most recent (by LastWriteTime). The dir that
# the `current` junction resolves to is always preserved on top of the
# keep budget — so the worst-case post-GC count is keep + 1 (active
# fell outside the keep window, e.g. after a rollback), common case
# is exactly keep. Per-target filtering keeps a multi-arch dev's
# x86_64 and arm64 histories independent of each other.

function Invoke-OldReleasesGc {
    param(
        [string]$releasesDir,
        [string]$currentDir,
        [string]$target,
        [int]$keep
    )

    if ($keep -eq 0) {
        Write-Step "version GC disabled (`$env:CUA_DRIVER_RS_KEEP_VERSIONS=0)"
        return
    }
    if (-not (Test-Path -LiteralPath $releasesDir)) { return }

    # Resolve $currentDir's junction target so we can exempt it from the
    # prune list. Get-JunctionTarget returns $null on non-junction paths,
    # in which case nothing is exempted (still safe — we only prune the
    # excess past $keep newest).
    $currentTarget = $null
    if (Test-Path -LiteralPath $currentDir) {
        if (Test-IsJunction $currentDir) {
            $currentTarget = Get-JunctionTarget $currentDir
            if ($currentTarget) { $currentTarget = $currentTarget.TrimEnd('\') }
        }
    }

    # Filter to dirs whose name ends in "-$target". Sort newest-first.
    # Wrap in @(...) so a single-result match doesn't get unwrapped to a
    # bare object (PowerShell's classic foot-gun).
    $candidates = @(Get-ChildItem -LiteralPath $releasesDir -Directory -ErrorAction SilentlyContinue |
                    Where-Object { $_.Name -like "*-$target" } |
                    Sort-Object LastWriteTime -Descending)

    if ($candidates.Count -eq 0) { return }

    $toPrune = @()
    $kept = 0
    foreach ($cand in $candidates) {
        $isCurrent = ($currentTarget -and ($cand.FullName.TrimEnd('\') -ieq $currentTarget))
        if ($kept -lt $keep) {
            $kept += 1
            continue
        }
        if ($isCurrent) {
            # Active install fell outside the keep window — preserve
            # anyway (never delete the dir backing the active junction).
            continue
        }
        $toPrune += $cand
    }

    if ($toPrune.Count -eq 0) { return }

    Write-Step "pruning $($toPrune.Count) old release dir(s) (keeping $keep most recent for $target):"
    foreach ($d in $toPrune) {
        Write-Step "  - $($d.Name)"
        Remove-Item -LiteralPath $d.FullName -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# ---------- Release resolution --------------------------------------------

# Version-resolution provenance for this run, set by Resolve-Version and read
# by the download path. The distinction matters when an asset is missing:
#
#   'env' / 'release-arg' — the user named an exact version. Installing some
#       other version would silently defy an explicit instruction, so a
#       missing asset must stay fatal.
#   'baked'               — normally the newest fully published release. A
#       confirmed missing asset can still happen after manual edits, release
#       asset removal, or an interrupted legacy release flow. Falling back to
#       the newest published component release keeps the default installer
#       recoverable without weakening explicit version pins.
#   'api'                 — already the API's answer; nothing left to fall
#       back to.
$Script:CuaDriverRsVersionSource = $null
$Script:CuaDriverRsReleaseTag = $null

function Get-GitHubApiHeaders {
    # GH_TOKEN matches the GitHub CLI's precedence. Keep the token in a header
    # object only; never include it in installer diagnostics.
    $token = $env:GH_TOKEN
    if (-not $token) { $token = $env:GITHUB_TOKEN }

    $headers = @{
        Accept = "application/vnd.github+json"
        "User-Agent" = "cua-driver-installer"
    }
    if ($token) {
        $headers["Authorization"] = "Bearer $token"
    }
    return $headers
}

function Assert-StableVersion([string]$version, [string]$source) {
    if ($version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+$') {
        Write-ErrorStep "$source must be an exact stable x.y.z version (got '$version')"
        exit 1
    }
}

function Resolve-ExplicitRelease([string]$value, [string]$source) {
    if ($value -match '^(?:cua-driver-rs-v|v)?([0-9]+\.[0-9]+\.[0-9]+)$') {
        $version = $Matches[1]
        return @{ Version = $version; Tag = "$TagPrefix$version" }
    }
    if ($value -match '^nightly-cua-driver-rs-v([0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*)$') {
        return @{ Version = $Matches[1]; Tag = $value }
    }
    if ($value -match '^([0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*)$') {
        return @{ Version = $Matches[1]; Tag = "$NightlyTagPrefix$($Matches[1])" }
    }
    Write-ErrorStep "$source must be an exact x.y.z stable version or canonical nightly tag (got '$value')"
    exit 1
}

function Test-WithdrawnVersion([string]$version) {
    return [bool]($Script:CuaDriverRsWithdrawnVersions -contains $version)
}

function Assert-NotWithdrawnPin([hashtable]$release) {
    if (Test-WithdrawnVersion $release.Version) {
        Write-ErrorStep "$($release.Tag) was withdrawn and must not be installed; pin a different release"
        Write-ErrorStep "  or remove the pin to install the current release."
        exit 1
    }
}

function Get-LatestVersionFromApi {
    # Highest SemVer $TagPrefix* version published on the repo, or $null when
    # the API is unreachable or has no matching tag. Never exits: callers
    # decide whether a miss is fatal, because this runs both as the primary
    # resolver (fatal) and as a recovery step (advisory).
    $selectedPrefix = if ($Script:CuaDriverRsSelectedChannel -eq 'nightly') { $NightlyTagPrefix } else { $TagPrefix }
    Write-Step "resolving latest $($Script:CuaDriverRsSelectedChannel) release via GitHub API"
    # Paginate the /releases endpoint until we've seen every release or
    # collected enough $TagPrefix* matches to be confident the latest is
    # in hand. A single page (even at per_page=100) is not guaranteed to
    # include any cua-driver-rs-v* tag — the repo also ships Swift
    # cua-driver-v* releases plus other unrelated tags, which can push
    # our matches off the first page once the release cadence grows.
    #
    # Loop guards:
    #   - max 10 pages = 1000 releases — way more than the repo will
    #     ever hold, but cheap insurance against an unbounded loop.
    #   - stop early when a page comes back empty (we've exhausted the
    #     list).
    #
    # $releaseMatches, not $matches: the latter is a PowerShell automatic
    # variable clobbered by every `-match` evaluation.
    $releaseMatches = @()
    try {
        for ($page = 1; $page -le 10; $page++) {
            $uri = "https://api.github.com/repos/$Repo/releases?per_page=100&page=$page"
            $batch = Invoke-RestMethod -Uri $uri -Headers (Get-GitHubApiHeaders) -UseBasicParsing
            if (-not $batch -or $batch.Count -eq 0) { break }
            $releaseMatches += @($batch | Where-Object {
                if ($_.draft) { return $false }
                if ($Script:CuaDriverRsSelectedChannel -eq 'nightly') {
                    return $_.tag_name -match "^$([regex]::Escape($selectedPrefix))([0-9]+\.[0-9]+\.[0-9]+-nightly\.[0-9]{8}\.[1-9][0-9]*)$"
                }
                if ($_.tag_name -notmatch "^$([regex]::Escape($selectedPrefix))([0-9]+\.[0-9]+\.[0-9]+)$") {
                    return $false
                }
                # Withdrawn releases stay published for audit, but must never be chosen.
                if (Test-WithdrawnVersion $_.tag_name.Substring($selectedPrefix.Length)) {
                    Write-WarningStep "skipping withdrawn release $($_.tag_name)"
                    return $false
                }
                return $true
            })
            if ($batch.Count -lt 100) { break }
        }
    }
    catch {
        Write-WarningStep "GitHub Releases API query failed: $($_.Exception.Message)"
        return $null
    }
    if (-not $releaseMatches -or $releaseMatches.Count -eq 0) {
        return $null
    }
    if ($Script:CuaDriverRsSelectedChannel -eq 'nightly') {
        $latest = $releaseMatches | Sort-Object {
            $v = $_.tag_name.Substring($selectedPrefix.Length)
            if ($v -match '^([0-9]+\.[0-9]+\.[0-9]+)-nightly\.([0-9]{8})\.([1-9][0-9]*)$') {
                $base = [version]$Matches[1]
                return '{0:D10}.{1:D10}.{2:D10}.{3:D10}.{4:D20}' -f $base.Major, $base.Minor, $base.Build, [long]$Matches[2], [long]$Matches[3]
            }
            return '0'
        } -Descending | Select-Object -First 1
    }
    else {
        $latest = $releaseMatches | Sort-Object {
            $v = $_.tag_name.Substring($selectedPrefix.Length)
            try { [version]$v } catch { [version]'0.0.0' }
        } -Descending | Select-Object -First 1
    }
    Write-Step "latest release: $($latest.tag_name)"
    return $latest.tag_name.Substring($selectedPrefix.Length)
}

function Resolve-SelectedChannel {
    if ($ChannelWasExplicit -and ($env:CUA_DRIVER_RS_VERSION -or $Release -ne 'latest')) {
        Write-ErrorStep "-Channel cannot be combined with an exact release pin; pins do not change saved channel state"
        exit 2
    }
    if ($ChannelWasExplicit) {
        # Validated here rather than with [ValidateSet] on the parameter;
        # see the note in param(). Same accepted values and same wording as
        # the saved-channel check below.
        if ($Channel -notin @('stable', 'nightly')) {
            Write-ErrorStep "invalid -Channel '$Channel'; expected stable or nightly"
            exit 2
        }
        return $Channel
    }
    if ($env:CUA_DRIVER_RS_VERSION -or $Release -ne 'latest') {
        # Exact pins are one-shot and outrank persisted preference. This also
        # preserves a recovery path when the preference file is malformed.
        return 'stable'
    }
    if (Test-Path -LiteralPath $ReleaseChannelPath) {
        try { $saved = (Get-Content -LiteralPath $ReleaseChannelPath -Raw).Trim() }
        catch {
            Write-ErrorStep "cannot read release channel at ${ReleaseChannelPath}: $($_.Exception.Message)"
            exit 1
        }
        if ($saved -notin @('stable', 'nightly')) {
            Write-ErrorStep "invalid release channel '$saved' in $ReleaseChannelPath; expected stable or nightly"
            Write-ErrorStep "  repair with: cua-driver channel set stable"
            exit 1
        }
        return $saved
    }
    return 'stable'
}

function Resolve-Version {
    if ($env:CUA_DRIVER_RS_VERSION) {
        $release = Resolve-ExplicitRelease $env:CUA_DRIVER_RS_VERSION 'CUA_DRIVER_RS_VERSION'
        $v = $release.Version
        $Script:CuaDriverRsReleaseTag = $release.Tag
        Write-Step "using version from `$env:CUA_DRIVER_RS_VERSION: $($release.Tag)"
        Assert-NotWithdrawnPin $release
        $Script:CuaDriverRsVersionSource = 'env'
        return $v
    }
    if ($Release -ne "latest") {
        $release = Resolve-ExplicitRelease $Release '-Release'
        $v = $release.Version
        $Script:CuaDriverRsReleaseTag = $release.Tag
        Write-Step "using -Release $($release.Tag)"
        Assert-NotWithdrawnPin $release
        $Script:CuaDriverRsVersionSource = 'release-arg'
        return $v
    }
    # Baked-version fallback — set by the CD workflow after each release
    # so the default `irm | iex` install path doesn't hit the GitHub API.
    # See the BAKED_VERSION sentinel-block near the top of this file.
    if ($Script:CuaDriverRsSelectedChannel -eq 'stable' -and $Script:CuaDriverRsBakedVersion) {
        $v = $Script:CuaDriverRsBakedVersion -replace '^v', ''
        Assert-StableVersion $v 'baked release'
        if (Test-WithdrawnVersion $v) {
            # Release validation never lets a withdrawn version be baked; an old
            # or hand-edited installer copy that still names one resolves through
            # the API, which skips every withdrawn release.
            Write-WarningStep "baked release $TagPrefix$v was withdrawn; resolving the newest eligible release instead"
        }
        else {
            Write-Step "using baked release: $TagPrefix$v"
            $Script:CuaDriverRsReleaseTag = "$TagPrefix$v"
            $Script:CuaDriverRsVersionSource = 'baked'
            return $v
        }
    }
    $v = Get-LatestVersionFromApi
    if (-not $v) {
        $selectedPrefix = if ($Script:CuaDriverRsSelectedChannel -eq 'nightly') { $NightlyTagPrefix } else { $TagPrefix }
        Write-ErrorStep "no release matching $selectedPrefix* found on $Repo"
        exit 1
    }
    $Script:CuaDriverRsVersionSource = 'api'
    $selectedPrefix = if ($Script:CuaDriverRsSelectedChannel -eq 'nightly') { $NightlyTagPrefix } else { $TagPrefix }
    $Script:CuaDriverRsReleaseTag = "$selectedPrefix$v"
    return $v
}

# The stable pin can trail the newest release, or be rolled back on purpose, so
# an unpinned install may replace a newer driver. Allow it, but say so.
function Write-DowngradeNotice([string]$installedBinary, [string]$version) {
    if ($Script:CuaDriverRsSelectedChannel -ne 'stable' -or
        $Script:CuaDriverRsVersionSource -notin @('baked', 'api') -or
        -not (Test-Path -LiteralPath $installedBinary)) { return }
    try { $reported = (& $installedBinary --version 2>$null | Out-String).Trim() } catch { return }
    if ($reported -notmatch '^cua-driver (\d+\.\d+\.\d+)$') { return }
    $installed = $Matches[1]
    if ([version]$installed -le [version]$version -or (Test-WithdrawnVersion $installed)) { return }
    Write-WarningStep "replacing cua-driver $installed with $version, the current stable release, which is older"
    Write-WarningStep "  to go back to ${installed}: `$env:CUA_DRIVER_RS_VERSION='$installed'; irm https://cua.ai/driver/install.ps1 | iex"
}

# ---------- Download + extract --------------------------------------------

function Get-HttpStatusCode($exception) {
    if ($null -eq $exception) {
        return $null
    }
    try {
        $response = $exception.Response
        if ($null -eq $response) { return $null }
        return [int]$response.StatusCode
    }
    catch {
        return $null
    }
}

# Seconds to wait before each retry of a release download. GitHub's release
# CDN has answered 504 for minutes at a time, so the schedule spans about two
# minutes (seven attempts) rather than a few seconds.
$Script:ReleaseRetryDelays = @(5, 10, 15, 30, 30, 30)

function Test-TransientDownloadFailure($statusCode) {
    # A missing status means the request failed below HTTP (DNS, connect,
    # timeout, TLS, etc.). Retry those plus standard transient HTTP statuses.
    if ($null -eq $statusCode) { return $true }
    # Definite client errors (400, 401, 403, 410, ...) are final. Everything
    # else is retried: 408, 425, 429, 5xx and non-standard codes (618 seen).
    if ($statusCode -ge 400 -and $statusCode -lt 500) {
        return ($statusCode -eq 408 -or $statusCode -eq 425 -or $statusCode -eq 429)
    }
    return $true
}

function Get-ReleaseZip([string]$version, [string]$archLabel, [string]$destDir, [string]$zipName = "") {
    # Returns a structured result so a confirmed missing asset (HTTP 404) is
    # never confused with a transient network, server, or authentication
    # failure. Only the former may activate fallback.
    if ([string]::IsNullOrWhiteSpace($zipName)) {
        $zipName = "cua-driver-rs-$version-$archLabel.zip"
    }
    $url     = "$ReleaseDownloadBase/$Script:CuaDriverRsReleaseTag/$zipName"
    $zipPath = Join-Path $destDir $zipName
    $maxAttempts = $Script:ReleaseRetryDelays.Count + 1

    Write-Step "downloading $url"
    for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
        try {
            Invoke-WebRequest -Uri $url -OutFile $zipPath -UseBasicParsing
            return @{
                ZipPath = $zipPath
                Missing = $false
                ErrorMessage = $null
                StatusCode = $null
                Attempts = $attempt
            }
        }
        catch {
            Remove-Item -LiteralPath $zipPath -Force -ErrorAction SilentlyContinue
            $statusCode = Get-HttpStatusCode $_.Exception
            if ($statusCode -eq 404) {
                return @{
                    ZipPath = $null
                    Missing = $true
                    ErrorMessage = $null
                    StatusCode = 404
                    Attempts = $attempt
                }
            }
            $isTransient = Test-TransientDownloadFailure $statusCode
            if ($isTransient -and $attempt -lt $maxAttempts) {
                $delaySeconds = $Script:ReleaseRetryDelays[$attempt - 1]
                Write-WarningStep "download attempt $attempt of $maxAttempts failed; retrying the same release in $delaySeconds second(s): $($_.Exception.Message)"
                Start-Sleep -Seconds $delaySeconds
                continue
            }
            return @{
                ZipPath = $null
                Missing = $false
                ErrorMessage = $_.Exception.Message
                StatusCode = $statusCode
                Attempts = $attempt
            }
        }
    }
}

function Get-BaseVersion([string]$version) {
    # 0.31.0-nightly.20260928.1 -> 0.31.0
    return [version]($version -split '-', 2)[0]
}

function Get-ReleaseFile([string]$name, [string]$destPath) {
    # Returns $true when fetched, $false on HTTP 404; exits on anything else.
    $url = "$ReleaseDownloadBase/$Script:CuaDriverRsReleaseTag/$name"
    $maxAttempts = $Script:ReleaseRetryDelays.Count + 1
    for ($attempt = 1; $attempt -le $maxAttempts; $attempt++) {
        try {
            Invoke-WebRequest -Uri $url -OutFile $destPath -UseBasicParsing
            return $true
        }
        catch {
            Remove-Item -LiteralPath $destPath -Force -ErrorAction SilentlyContinue
            $statusCode = Get-HttpStatusCode $_.Exception
            if ($statusCode -eq 404) { return $false }
            if ((Test-TransientDownloadFailure $statusCode) -and $attempt -lt $maxAttempts) {
                $delaySeconds = $Script:ReleaseRetryDelays[$attempt - 1]
                Write-WarningStep "download attempt $attempt of $maxAttempts failed; retrying $url in $delaySeconds second(s): $($_.Exception.Message)"
                Start-Sleep -Seconds $delaySeconds
                continue
            }
            Write-ErrorStep "could not download ${url} after $attempt attempt(s): $($_.Exception.Message)"
            exit 1
        }
    }
}

function Assert-ReleaseZipIntegrity([string]$zipPath, [string]$version) {
    $zipName = Split-Path -Leaf $zipPath
    $tag = $Script:CuaDriverRsReleaseTag
    $required = $tag.StartsWith($TagPrefix) -and ((Get-BaseVersion $version) -ge $ChecksumsRequiredFrom)
    $signedRequired = $tag.StartsWith($TagPrefix) -and ((Get-BaseVersion $version) -ge $SigstoreRequiredFrom)
    $destDir = Split-Path -Parent $zipPath

    # SHA256SUMS, else the older release workflow's checksums.txt.
    $sumsName = $null
    foreach ($candidate in @("SHA256SUMS", "checksums.txt")) {
        if (Get-ReleaseFile $candidate (Join-Path $destDir $candidate)) {
            $sumsName = $candidate
            break
        }
    }
    if ($sumsName -eq "SHA256SUMS" -and $tag.StartsWith($TagPrefix)) {
        $signedRequired = $true
    }
    if ($sumsName) {
        $expected = $null
        foreach ($line in Get-Content -LiteralPath (Join-Path $destDir $sumsName)) {
            $parts = $line.Trim() -split '\s+', 2
            if ($parts.Count -eq 2 -and ($parts[1] -eq $zipName -or $parts[1] -eq "*$zipName")) {
                $expected = $parts[0].ToLowerInvariant()
                break
            }
        }
        if (-not $expected -and $sumsName -eq "checksums.txt" -and -not $required) {
            Write-WarningStep "$zipName is not listed in $tag's checksums.txt; installing it without a checksum check"
        }
        elseif (-not $expected) {
            Write-ErrorStep "$zipName is not listed in $tag's $sumsName; refusing to install it."
            exit 1
        }
        else {
            $actual = Get-Sha256Hex $zipPath
            if ($actual -ne $expected) {
                Write-ErrorStep "$zipName does not match $tag's $sumsName (expected $expected, got $actual); refusing to install it."
                exit 1
            }
            Write-Step "verified $zipName against $sumsName"
        }
    }
    elseif ($required) {
        Write-ErrorStep "$tag has no SHA256SUMS; releases from $ChecksumsRequiredFrom on must publish one. Refusing to install."
        exit 1
    }
    else {
        Write-WarningStep "$tag predates published SHA256SUMS; installing $zipName without a checksum check"
    }

    $bundlePath = "$zipPath.sigstore.json"
    if (Get-ReleaseFile "$zipName.sigstore.json" $bundlePath) {
        $cosign = Get-Command cosign -ErrorAction SilentlyContinue
        if ($cosign) {
            $identity = "https://github.com/$Repo/.github/workflows/cd-rust-cua-driver.yml@refs/tags/$tag"
            $prevEAP = $ErrorActionPreference
            $ErrorActionPreference = 'Continue'
            $verified = $false
            $why = ''
            try {
                & $cosign verify-blob --bundle $bundlePath `
                    --certificate-identity $identity `
                    --certificate-oidc-issuer $CosignOidcIssuer $zipPath 2>&1 | Out-Null
                $verified = $LASTEXITCODE -eq 0
            } catch {
                # A cosign that cannot start throws instead of setting $LASTEXITCODE.
                $why = ' (cosign could not start)'
            } finally {
                $ErrorActionPreference = $prevEAP
            }
            if (-not $verified) {
                Write-ErrorStep "the Sigstore signature of $zipName did not verify for $tag$why; refusing to install it."
                exit 1
            }
            Write-Step "verified the Sigstore signature of $zipName"
        }
        elseif ($RequireSignature) {
            Write-ErrorStep "-RequireSignature needs cosign on PATH to verify $zipName."
            exit 1
        }
        else {
            Write-WarningStep "$zipName is signed, but cosign is not installed; verified its sha256 only (install cosign, or pass -RequireSignature to insist)"
        }
    }
    elseif ($RequireSignature) {
        Write-ErrorStep "$tag publishes no Sigstore bundle for $zipName; -RequireSignature cannot be met."
        exit 1
    }
    elseif ($signedRequired) {
        Write-ErrorStep "$tag has no Sigstore bundle for $zipName; releases that publish SHA256SUMS, and every release from $SigstoreRequiredFrom on, must publish one. Refusing to install."
        exit 1
    }
}

function Assert-StagedAuthenticode([string]$stageDir, [string]$version) {
    if ((Get-BaseVersion $version) -lt $AuthenticodeRequiredFrom) {
        Write-WarningStep "$Script:CuaDriverRsReleaseTag predates signed Windows binaries; skipping the Authenticode check"
        return
    }
    foreach ($file in Get-ChildItem -LiteralPath $stageDir -Recurse -File -Filter *.exe) {
        $signature = Get-AuthenticodeSignature -FilePath $file.FullName
        if ($signature.Status -ne 'Valid') {
            Write-ErrorStep "invalid Authenticode signature on $($file.Name): $($signature.StatusMessage); refusing to install it."
            exit 1
        }
        if ($signature.SignerCertificate.Subject -notmatch 'CN="?Cua AI, Inc\."?') {
            Write-ErrorStep "unexpected Authenticode signer on $($file.Name): $($signature.SignerCertificate.Subject); refusing to install it."
            exit 1
        }
    }
    Write-Step "verified the Authenticode signatures of the staged executables"
}

function Get-PreferredReleaseZip([string]$version, [string]$archLabel, [string]$destDir) {
    # Prefer the slim CLI zip (omits SDK DLL/Node addon/ABI header). Fall back
    # to the legacy zip ONLY on confirmed HTTP 404 (historical releases).
    $cliZip = "cua-driver-rs-$version-$archLabel-cli.zip"
    $download = Get-ReleaseZip $version $archLabel $destDir $cliZip
    if (-not $download.Missing -or $download.ErrorMessage) {
        return $download
    }
    $legacyZip = "cua-driver-rs-$version-$archLabel.zip"
    Write-Step "slim archive unavailable (HTTP 404); falling back to $legacyZip"
    return Get-ReleaseZip $version $archLabel $destDir $legacyZip
}

function Get-ReleaseAsset([string]$version, [string]$archLabel, [string]$destDir) {
    # Returns @{ StageDir; Version }. Version can differ from the requested one
    # when a baked version had no downloadable asset and the API named a
    # different published release — so callers must re-read it rather than
    # assuming the version they passed in is what landed on disk.
    $resolvedVersion = $version
    $download = Get-PreferredReleaseZip $resolvedVersion $archLabel $destDir
    $missingDetail = $null

    if ($download.ErrorMessage) {
        if (Test-TransientDownloadFailure $download.StatusCode) {
            Write-ErrorStep "download failed after $($download.Attempts) attempts for $Script:CuaDriverRsReleaseTag ($archLabel): $($download.ErrorMessage)"
        }
        else {
            Write-ErrorStep "download failed for $Script:CuaDriverRsReleaseTag ($archLabel) with HTTP $($download.StatusCode): $($download.ErrorMessage)"
        }
        Write-ErrorStep "  The requested version was not changed. Check network access and GitHub credentials, then retry."
        exit 1
    }

    if ($download.Missing -and $Script:CuaDriverRsVersionSource -eq 'baked') {
        # Defense in depth for a manually advanced constant, removed asset, or
        # interrupted legacy release flow. The normal CD path updates this
        # constant only after every staged asset is publicly visible.
        $apiVersion = Get-LatestVersionFromApi
        if (-not $apiVersion) {
            $missingDetail = "no published fallback could be resolved"
        }
        elseif ($apiVersion -eq $resolvedVersion) {
            # The API agrees this is the newest tag, so the tag exists but its
            # assets do not. Retrying the identical URL would just 404 again.
            $missingDetail = "the API reports it as the latest published release, so there is no older version to select automatically"
        }
        else {
            Write-WarningStep "temporary fallback: baked release $TagPrefix$resolvedVersion is missing its $archLabel asset (HTTP 404); installing latest published release $TagPrefix$apiVersion instead"
            $resolvedVersion = $apiVersion
            $Script:CuaDriverRsReleaseTag = "$TagPrefix$resolvedVersion"
            $download = Get-PreferredReleaseZip $resolvedVersion $archLabel $destDir
            if ($download.ErrorMessage) {
                if (Test-TransientDownloadFailure $download.StatusCode) {
                    Write-ErrorStep "fallback download failed after $($download.Attempts) attempts for $TagPrefix$resolvedVersion ($archLabel): $($download.ErrorMessage)"
                }
                else {
                    Write-ErrorStep "fallback download failed for $TagPrefix$resolvedVersion ($archLabel) with HTTP $($download.StatusCode): $($download.ErrorMessage)"
                }
                Write-ErrorStep "  No further fallback was attempted. Check network access and GitHub credentials, then retry."
                exit 1
            }
        }
    }

    if ($download.Missing) {
        $message = "release asset for $Script:CuaDriverRsReleaseTag ($archLabel) was not found (HTTP 404)"
        if ($missingDetail) { $message += "; $missingDetail" }
        Write-ErrorStep "$message."
        if ($Script:CuaDriverRsVersionSource -in @('env', 'release-arg')) {
            Write-ErrorStep "  Explicit version pins are not eligible for fallback."
        }
        Write-ErrorStep "  Try pinning a known-good version via `$env:CUA_DRIVER_RS_VERSION = '<x.y.z>'`."
        exit 1
    }

    $version = $resolvedVersion
    $zipPath = $download.ZipPath
    $zipName = Split-Path -Leaf $zipPath
    Assert-ReleaseZipIntegrity $zipPath $version

    Write-Step "extracting $zipName"
    $extractDir = Join-Path $destDir "extracted"
    if (Test-Path -LiteralPath $extractDir) {
        Remove-Item -LiteralPath $extractDir -Force -Recurse
    }
    Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force

    # Directory zip from the CD workflow expands to either
    # cua-driver-rs-<v>-<arch>-cli\ (slim CLI zip) or
    # cua-driver-rs-<v>-<arch>\ (legacy zip).
    $stage = [System.IO.Path]::GetFileNameWithoutExtension($zipName)
    $stageDir = Join-Path $extractDir $stage
    if (-not (Test-Path -LiteralPath (Join-Path $stageDir $BinaryName))) {
        Write-ErrorStep "expected $BinaryName inside $zipName but didn't find it"
        Get-ChildItem $extractDir -Recurse | ForEach-Object { Write-Host "  $($_.FullName)" }
        exit 1
    }
    Assert-StagedAuthenticode $stageDir $version
    return @{ StageDir = $stageDir; Version = $version }
}

# ---------- Main -----------------------------------------------------------

Write-Step "Cua Driver installer (Windows)"
Write-Step "  install dir : $VisibleBinDir"
Write-Step "  package home: $HomeDir"

function Remove-LegacyInstall {
    # Best-effort cleanup of v0.2.13-and-earlier install paths. Runs before
    # any new install when default paths are in use (so users who override
    # CUA_DRIVER_RS_INSTALL_DIR / CUA_DRIVER_RS_HOME aren't surprised by us
    # touching legacy locations). Mirrors uninstall.ps1's logic so the
    # transition is symmetric: a single `irm install.ps1 | iex` upgrades
    # from v0.2.13 → v0.2.14+ without orphan files at the old layout.
    if ($env:CUA_DRIVER_RS_INSTALL_DIR -or $env:CUA_DRIVER_RS_HOME) {
        return
    }
    # A bare `~/.cua-driver-rs` is NOT evidence of a legacy install: the current
    # version still writes its update-check cache and telemetry ids there
    # (see crates/cua-driver/src/version_check.rs, HOME_SUBDIRECTORY). Requiring
    # an actual legacy artifact keeps `update --apply` from walking into this
    # branch on every single run once the update banner has been checked once.
    $hasLegacyHome = (Test-Path -LiteralPath (Join-Path $LegacyHomeDir 'packages')) -or `
                     (Test-Path -LiteralPath (Join-Path $LegacyHomeDir 'bin'))
    $hasLegacy = (Test-Path -LiteralPath $LegacyVisibleBinDir) -or $hasLegacyHome
    if (-not $hasLegacy) { return }

    Write-Step "detected legacy install layout (v0.2.13 or earlier); migrating to Cua\cua-driver"

    # 1. End the running daemon through the shared cleanup in
    #    _install-common.psm1. Its `schtasks /End` terminates elevated
    #    (RunLevel=Highest, High IL) daemons that a Medium-IL kill cannot.
    #    Without this, Step 4 below fails with "Access to the path
    #    'cua-driver.exe' is denied" because the legacy binary is held open
    #    by an unkillable elevated process (found in the cuademo v0.2.13 ->
    #    v0.2.14 migration dogfood). It never stops this installer's own
    #    process tree: `cua-driver update --apply` launches the installer
    #    from a cua-driver.exe and waits for it (#2803).
    $null = Stop-CuaDriverDaemons
    Start-Sleep -Milliseconds 500

    # 2. Unregister the autostart Scheduled Task if present. Idempotent —
    #    schtasks /Delete returns non-zero when the task is absent, which
    #    we swallow.
    $prevEAP = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & schtasks.exe /Delete /TN "cua-driver-serve" /F 2>$null | Out-Null
    } finally {
        $ErrorActionPreference = $prevEAP
    }

    # 3. Remove the visible bin junction (only when it's actually a reparse
    #    point — refuse to clobber a real directory). Then walk up and
    #    remove the empty `trycua` vendor dir if nothing else lives there.
    if (Test-Path -LiteralPath $LegacyVisibleBinDir) {
        try {
            $item = Get-Item -LiteralPath $LegacyVisibleBinDir -Force -ErrorAction Stop
            $isReparse = ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0
            if ($isReparse) {
                # NTFS junction — delete the link, not the target.
                [System.IO.Directory]::Delete($LegacyVisibleBinDir, $false)
            } else {
                Remove-Item -LiteralPath $LegacyVisibleBinDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        } catch {
            Write-Host "  (could not remove $LegacyVisibleBinDir : $($_.Exception.Message))" -ForegroundColor Yellow
        }
    }
    # Remove the parent `cua-driver-rs` dir (now empty) and the vendor
    # `trycua` dir if no other apps live under it.
    $legacyParent = Split-Path -Parent $LegacyVisibleBinDir
    if ((Test-Path -LiteralPath $legacyParent) -and -not (Get-ChildItem -LiteralPath $legacyParent -Force -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $legacyParent -Force -ErrorAction SilentlyContinue
    }
    if ((Test-Path -LiteralPath $LegacyVendorDir) -and -not (Get-ChildItem -LiteralPath $LegacyVendorDir -Force -ErrorAction SilentlyContinue)) {
        Remove-Item -LiteralPath $LegacyVendorDir -Force -ErrorAction SilentlyContinue
    }

    # 4. Remove the legacy package home tree.
    if (Test-Path -LiteralPath $LegacyHomeDir) {
        try {
            New-Item -ItemType Directory -Force -Path $HomeDir | Out-Null
            foreach ($telemetryFile in @('.telemetry_id', '.installation_recorded')) {
                $legacyTelemetryPath = Join-Path $LegacyHomeDir $telemetryFile
                $currentTelemetryPath = Join-Path $HomeDir $telemetryFile
                if ((Test-Path -LiteralPath $legacyTelemetryPath) -and -not (Test-Path -LiteralPath $currentTelemetryPath)) {
                    Copy-Item -LiteralPath $legacyTelemetryPath -Destination $currentTelemetryPath -Force -ErrorAction Stop
                }
            }
            Remove-Item -LiteralPath $LegacyHomeDir -Recurse -Force -ErrorAction Stop
        } catch {
            Write-Host "  (could not remove $LegacyHomeDir : $($_.Exception.Message))" -ForegroundColor Yellow
        }
    }

    # 5. Prune the legacy bin dir from User PATH. The new install will add
    #    the new path right after this; without removing the old we'd
    #    accumulate stale PATH entries on every upgrade.
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ($userPath) {
        $legacyNorm = $LegacyVisibleBinDir.TrimEnd('\').ToLowerInvariant()
        $cleaned = ($userPath -split ';' |
            Where-Object { $_ -and $_.TrimEnd('\').ToLowerInvariant() -ne $legacyNorm }) -join ';'
        if ($cleaned -ne $userPath) {
            [Environment]::SetEnvironmentVariable('Path', $cleaned, 'User')
            Write-Step "  pruned legacy $LegacyVisibleBinDir from User PATH"
        }
    }

    Write-Step "legacy install removed"
}

Remove-LegacyInstall

# Serialize concurrent installs per $HomeDir. The lock is released in
# the finally below — covers normal exit, errors, and Ctrl-C (which
# triggers PowerShell's pipeline-stop = finally still runs).
Acquire-InstallLock

try {

$target    = Get-TargetTriple
$archLabel = Get-AssetArchLabel $target
Write-Step "  target      : $target"

$Script:CuaDriverRsSelectedChannel = Resolve-SelectedChannel
$version = Resolve-Version
$versionedDir = Join-Path $ReleasesDir "$version-$target"

# If the per-version dir is already populated, skip the download — the
# binary is immutable per version, so a repeat install is a no-op apart
# from retargeting the `current` junction (cheap rollback path).
$skipDownload = $false
if (Test-Path -LiteralPath (Join-Path $versionedDir $BinaryName)) {
    Write-Step "release $version is already on disk at $versionedDir (skipping download)"
    $skipDownload = $true
}

if (-not $skipDownload) {
    $tmpRoot = Join-Path (Get-CuaDriverTempDir) ("cua-driver-rs-install-" + [Guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpRoot | Out-Null
    try {
        $asset = Get-ReleaseAsset $version $archLabel $tmpRoot
        # Get-ReleaseAsset may have recovered from a baked version with no
        # published assets by downloading a different one. Adopt what actually
        # landed before anything downstream derives a path or a capability
        # check from $version.
        if ($asset.Version -ne $version) {
            $version = $asset.Version
            $versionedDir = Join-Path $ReleasesDir "$version-$target"
        }
        $stageDir = $asset.StageDir
        # A fallback can retarget us to a version that was already installed.
        # Re-check after adopting that version so we do not overwrite a
        # potentially running (and therefore locked) executable.
        if (Test-Path -LiteralPath (Join-Path $versionedDir $BinaryName)) {
            Write-Step "fallback release $version is already on disk at $versionedDir (skipping install copy)"
        }
        else {
            New-Item -ItemType Directory -Force -Path $versionedDir | Out-Null
            Copy-Item -LiteralPath (Join-Path $stageDir $BinaryName) -Destination (Join-Path $versionedDir $BinaryName) -Force
            Write-Step "installed $versionedDir\$BinaryName (version $version, target $target)"
            # Optional sibling: the reserved uiAccess worker
            # (cua-driver-uia.exe). It started shipping with
            # cua-driver-rs-v0.2.8 and is absent in earlier releases. Copy it when
            # present for a future authenticated daemon-internal forwarding path;
            # current autostart does not launch it. See #1602.
            $uiaStage = Join-Path $stageDir 'cua-driver-uia.exe'
            if (Test-Path -LiteralPath $uiaStage) {
                Copy-Item -LiteralPath $uiaStage -Destination (Join-Path $versionedDir 'cua-driver-uia.exe') -Force
                Write-Step "installed $versionedDir\cua-driver-uia.exe (uiAccess worker)"
            }
        }
    }
    finally {
        Remove-Item -LiteralPath $tmpRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Write-DowngradeNotice (Join-Path $VisibleBinDir $BinaryName) $version

# Persist the bounded installer channel before the new junction target becomes
# visible. If a user command wins the lifecycle lock before the detached hook,
# the runtime reads this hint and preserves installer attribution. It removes
# the hint after lifecycle delivery succeeds.
$allowedChannels = @("install_script", "update_apply", "python_package", "first_run")
$installChannel = $env:CUA_DRIVER_INSTALL_CHANNEL
if (-not $installChannel -or $installChannel -notin $allowedChannels) {
    $installChannel = "install_script"
}

# Mirror the runtime's consent precedence before writing the attribution hint:
# environment override, compatibility override, persisted preference, default-on.
$telemetryHintEnabled = $true
$telemetryHintFromEnvironment = $false
foreach ($telemetryEnvironmentName in @('CUA_DRIVER_RS_TELEMETRY_ENABLED', 'CUA_TELEMETRY_ENABLED')) {
    $telemetryEnvironmentValue = [Environment]::GetEnvironmentVariable($telemetryEnvironmentName)
    if ($null -eq $telemetryEnvironmentValue) {
        continue
    }
    $telemetryEnvironmentValue = $telemetryEnvironmentValue.Trim().ToLowerInvariant()
    if ($telemetryEnvironmentValue -in @('1', 'true', 'yes', 'on')) {
        $telemetryHintEnabled = $true
        $telemetryHintFromEnvironment = $true
        break
    }
    if ($telemetryEnvironmentValue -in @('0', 'false', 'no', 'off')) {
        $telemetryHintEnabled = $false
        $telemetryHintFromEnvironment = $true
        break
    }
}
if (-not $telemetryHintFromEnvironment) {
    $telemetryConfigPath = Join-Path $HomeDir 'config.json'
    if (Test-Path -LiteralPath $telemetryConfigPath) {
        try {
            $telemetryConfig = Get-Content -LiteralPath $telemetryConfigPath -Raw | ConvertFrom-Json
            $telemetryPreference = $telemetryConfig.PSObject.Properties['telemetry_enabled']
            if ($null -ne $telemetryPreference -and $telemetryPreference.Value -is [bool]) {
                $telemetryHintEnabled = $telemetryPreference.Value
            }
        }
        catch {
            # Match the runtime: malformed config falls through to default-on.
        }
    }
}
$telemetryHintPath = Join-Path $HomeDir '.telemetry_install_channel'
if ($telemetryHintEnabled) {
    New-Item -ItemType Directory -Force -Path $HomeDir | Out-Null
    Set-Content -LiteralPath $telemetryHintPath -Value $installChannel -Encoding Ascii -NoNewline
}
else {
    Remove-Item -LiteralPath $telemetryHintPath -Force -ErrorAction SilentlyContinue
}

# Wire up the junction chain. The inner junction (current → releases\<v>)
# is what makes the upgrade atomic; the outer junction (bin → current)
# is what gives users a stable PATH entry.
if ($ChannelWasExplicit) {
    New-Item -ItemType Directory -Force -Path $HomeDir | Out-Null
    $channelTempPath = Join-Path $HomeDir (".release-channel." + $PID)
    Set-Content -LiteralPath $channelTempPath -Value $Script:CuaDriverRsSelectedChannel -Encoding Ascii -NoNewline
    Move-Item -LiteralPath $channelTempPath -Destination $ReleaseChannelPath -Force
    Write-Step "saved release channel: $($Script:CuaDriverRsSelectedChannel)"
}
Ensure-Junction $CurrentDir    $versionedDir
Ensure-Junction $VisibleBinDir $CurrentDir

# Post-install GC of old per-version release dirs. Runs AFTER the junction
# retarget above so the about-to-be-active version is never a deletion
# candidate (it's both the newest by mtime and exempted via the
# current-junction check inside Invoke-OldReleasesGc).
$keepVersions = Resolve-KeepVersions
Invoke-OldReleasesGc -releasesDir $ReleasesDir -currentDir $CurrentDir -target $target -keep $keepVersions

# ---------- Record consent-aware install telemetry ------------------------
#
# Same shape as the Unix installer. The binary applies the normal effective
# consent policy, preserves the v1 registration marker, and records this
# release once per version. Keep the channel bounded before allowing it into
# analytics.
$installedBinary = Join-Path $VisibleBinDir $BinaryName
if (Test-Path -LiteralPath $installedBinary) {
    Write-Host "Telemetry defaults to enabled for new installations; saved preferences and environment overrides are honored." -ForegroundColor Cyan
    Write-Host "When enabled, Cua collects a pseudonymous installation ID and bounded, content-free usage metadata." -ForegroundColor Cyan
    Write-Host "  No prompts, tool arguments, screen contents, or file paths are collected."
    Write-Host "  Disable persistently at any time: $installedBinary telemetry disable"
    try {
        # install.ps1 commonly runs via `irm | iex` in the caller's shell.
        # Restore both variables after Start-Process snapshots the environment
        # so the install does not leak transient attribution into that shell.
        $savedChannel = $env:CUA_DRIVER_INSTALL_CHANNEL
        $savedReleaseVersion = $env:CUA_DRIVER_RELEASE_VERSION
        try {
            $env:CUA_DRIVER_INSTALL_CHANNEL = $installChannel
            $env:CUA_DRIVER_RELEASE_VERSION = $version
            Start-Process -FilePath $installedBinary -ArgumentList "telemetry","install-event" `
                          -WindowStyle Hidden -ErrorAction SilentlyContinue | Out-Null
        }
        finally {
            if ($null -eq $savedChannel) {
                Remove-Item Env:CUA_DRIVER_INSTALL_CHANNEL -ErrorAction SilentlyContinue
            } else {
                $env:CUA_DRIVER_INSTALL_CHANNEL = $savedChannel
            }
            if ($null -eq $savedReleaseVersion) {
                Remove-Item Env:CUA_DRIVER_RELEASE_VERSION -ErrorAction SilentlyContinue
            } else {
                $env:CUA_DRIVER_RELEASE_VERSION = $savedReleaseVersion
            }
        }
    }
    catch {
        # Ignore — telemetry must never block install.
    }
}

# ---------- PATH update (User scope, idempotent, fallback to manual) ------
#
# We append $VisibleBinDir to the User-scope PATH so `cua-driver` resolves
# in any newly-spawned shell. User scope (not Machine) keeps the installer
# non-admin — Machine scope would require elevation. The write doesn't
# affect the calling shell's $env:Path; the post-install message tells the
# user to open a new shell (or stitch $env:Path manually for this session).
#
# Failure modes we tolerate gracefully:
#   - Locked-down accounts where SetEnvironmentVariable throws (group
#     policy, OneDrive-redirected HKCU, etc.). We catch, print the
#     manual command, and exit success.
#   - User passed -NoPathUpdate. Same fallback message, no write attempt.
#
# Idempotency: if $VisibleBinDir is already on the User PATH we no-op
# silently (same shape as the existing "already added" branch).
function Get-UserPathEntries {
    $raw = [Environment]::GetEnvironmentVariable("Path", "User")
    if (-not $raw) { return @() }
    return @($raw.Split(';') | Where-Object { $_ })
}

function Test-OnUserPath([string]$dir) {
    $needle = $dir.TrimEnd('\')
    foreach ($entry in (Get-UserPathEntries)) {
        if ($entry.TrimEnd('\') -ieq $needle) { return $true }
    }
    return $false
}

function Add-UserPathEntry([string]$dir) {
    $existing = [Environment]::GetEnvironmentVariable("Path", "User")
    if ($existing) {
        $newValue = ($existing.TrimEnd(';')) + ';' + $dir
    } else {
        $newValue = $dir
    }
    [Environment]::SetEnvironmentVariable("Path", $newValue, "User")

    # Also update the CURRENT process's $env:Path so `cua-driver` resolves
    # immediately in the same shell — the SetEnvironmentVariable('User') call
    # above only writes to the registry; existing processes have their
    # $env:Path cached at launch time and don't see the update otherwise.
    # The install.ps1 body runs in the caller's shell via iex (per the
    # `irm install.ps1 | iex` one-liner), so writing $env:Path here mutates
    # exactly the shell the user is typing into. See #1651.
    if (-not (($env:Path -split ';') -contains $dir)) {
        $env:Path = "$dir;$env:Path"
    }
}

# The cua-driver that a shell finds before the one in $dir, such as a Python
# package's copy in an active conda environment. Call before editing PATH: the
# installer appends to the User PATH, so whatever resolves now still wins later.
function Get-ShadowingDriver([string]$dir) {
    $first = Get-Command cua-driver -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if (-not $first) { return $null }
    if ((Split-Path -Parent $first.Source).TrimEnd('\') -ieq $dir.TrimEnd('\')) { return $null }
    return $first.Source
}

function Write-ManualPathInstructions([string]$dir) {
    Write-Host "$dir is not on your user PATH yet." -ForegroundColor Yellow
    Write-Host "Add it for future shells with:" -ForegroundColor Yellow
    Write-Host ""
    Write-Host "  [Environment]::SetEnvironmentVariable('Path', `"`$([Environment]::GetEnvironmentVariable('Path','User'));$dir`", 'User')"
    Write-Host ""
    Write-Host "To use it in the current session immediately:"
    Write-Host ""
    Write-Host "  `$env:Path += `";$dir`""
    Write-Host ""
}

Write-Host ""
Write-Host "Cua Driver $version installed."
Write-Host ""
$shadowingDriver = Get-ShadowingDriver $VisibleBinDir
$onPath = Test-OnUserPath $VisibleBinDir
if ($onPath) {
    if (-not $shadowingDriver) {
        Write-Host "$VisibleBinDir is on your user PATH -- cua-driver should resolve in any new shell."
        Write-Host ""
    }
}
elseif ($NoPathUpdate) {
    Write-Host "Skipping PATH update (-NoPathUpdate set)." -ForegroundColor Yellow
    Write-ManualPathInstructions $VisibleBinDir
}
else {
    try {
        Add-UserPathEntry $VisibleBinDir
        Write-Host "Added $VisibleBinDir to your User PATH." -ForegroundColor Green
        Write-Host '  cua-driver resolves immediately in THIS shell and in any new shell.'
        Write-Host '  Opt out next time with: install.ps1 -NoPathUpdate'
        Write-Host ""
    }
    catch {
        Write-WarningStep "could not auto-update User PATH: $($_.Exception.Message)"
        Write-ManualPathInstructions $VisibleBinDir
    }
}
if ($shadowingDriver) {
    Write-WarningStep "another cua-driver comes first on your PATH: $shadowingDriver"
    Write-WarningStep "  'cua-driver' still runs that copy, which this install did not change. Update or remove it"
    Write-WarningStep "  (a Python package: python -m pip uninstall cua-driver), or run $(Join-Path $VisibleBinDir $BinaryName)"
    Write-Host ""
}

# Kill any cua-driver / cua-driver-uia process still running off the
# OLD binary, so the next time the daemon is invoked (autostart kick,
# manual `cua-driver mcp`, MCP client startup) it picks up the freshly-
# installed code. Without this, in-memory daemons keep serving old
# behaviour - which surfaces as "the bug I just patched is still
# there" because the user's in-memory code is pre-fix. Best-effort:
# High-IL daemons from the RunLevel=Highest autostart task survive a
# Medium-IL kill and get reported via Show-CuaDriverDaemonSurvivors.
Write-Host ""
Write-Host "Stopping any previous cua-driver processes (best-effort; High-IL needs admin)..." -ForegroundColor Cyan
# Repair- handles the wedged-daemon case: detect stale (process alive
# but pipe dead), prompt the user, and on consent self-elevate via
# UAC to kill the High-IL pids + restart the scheduled task. On UAC
# cancel / failure it falls back to printing the manual recovery
# instructions, same as the previous behavior.
$null = Repair-CuaDriverStaleDaemon

# Tracks whether registration actually happened, so the closing summary
# reports the outcome instead of merely restating that -AutoStart was
# requested. A declined UAC prompt used to leave the summary claiming the
# task was registered (trycua/cua#3179).
$AutoStartRegistered = $false

# An isolated install (CUA_DRIVER_RS_HOME or CUA_DRIVER_RS_INSTALL_DIR set)
# must not register, re-register, or remove the machine's single autostart
# task unless the caller explicitly passed -AutoStart (#4090). The legacy
# cleanup above skips these installs for the same reason.
$IsolatedInstall = [bool]($env:CUA_DRIVER_RS_INSTALL_DIR -or $env:CUA_DRIVER_RS_HOME)
$SkipIsolatedAutostart = $IsolatedInstall -and -not $AutoStartRequested

if ($SkipIsolatedAutostart) {
    if ($AutoStart) {
        Write-Host ""
        Write-Host "Isolated install (CUA_DRIVER_RS_HOME/CUA_DRIVER_RS_INSTALL_DIR set) - leaving the autostart task unchanged." -ForegroundColor Yellow
        Write-Host "  The autostart task is shared by the whole machine. Pass -AutoStart explicitly to point it"
        Write-Host "  at this isolated binary, or pass -NoAutoStart to suppress this notice."
    }
}
elseif ($AutoStart) {
    Write-Host ""
    Write-Host "Registering auto-start (cua-driver autostart enable)..." -ForegroundColor Cyan
    try {
        Register-CuaDriverAutostart -InstalledBinary $installedBinary
        $AutoStartRegistered = $true
        Write-Host "  cua-driver serve will auto-start at every interactive logon (RunLevel=Highest)." -ForegroundColor Green
    }
    catch {
        Write-Host "  Failed: $($_.Exception.Message)" -ForegroundColor Red
        Write-Host '  Install otherwise succeeded; from an elevated shell run: cua-driver autostart enable'
        Write-Host "  In THIS shell (if already elevated), use: $installedBinary autostart enable"
        Write-Host ""
    }
} else {
    # No -AutoStart, but if a `cua-driver-serve` task is already
    # registered, re-register it against the fresh binary. Otherwise
    # the task <Command> still points at the previous release dir + an
    # older binary that may be missing the hidden-console wrapper (#1654)
    # or any later autostart-shape fix. Never reached by an isolated
    # install, which must not touch the task owned by the default install.
    $prevEAP = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & schtasks.exe /Query /TN "cua-driver-serve" 2>$null | Out-Null
        $hasTask = ($LASTEXITCODE -eq 0)
    } finally {
        $ErrorActionPreference = $prevEAP
    }
    if ($hasTask) {
        Write-Host ""
        Write-Host "Existing 'cua-driver-serve' autostart task detected - re-registering against the fresh binary..." -ForegroundColor Cyan
        try {
            Register-CuaDriverAutostart -InstalledBinary $installedBinary
            Write-Host "  Re-registered. Task action now uses this build's hidden-console wrapper." -ForegroundColor Green
        }
        catch {
            Write-Host "  Failed to re-register: $($_.Exception.Message)" -ForegroundColor Red
            Write-Host "  The existing task still points at the previous binary. Run 'cua-driver autostart enable' from an elevated shell to update."
        }
    }
}

# Connect the user's agents and run the self-test, so one paste leaves Cua
# Driver ready to use. Calls use the absolute path (the visible bin dir may not
# be on this session's PATH yet) and are guarded so an older binary without
# `connect` / `test` falls back to the hints below. A failing step never fails
# the install.
function Test-CuaDriverCommand {
    param([string]$Binary, [string]$Name)
    try {
        $helpText = (& $Binary --help 2>&1 | Out-String)
    } catch { return $false }
    # From 0.88, `--help` lists one command per line; before, on one line.
    $command = [regex]::Escape($Name)
    return [bool]($helpText -match "(?m)^Subcommands:.*(: |, )$command(,|\s*$)|^  $command\s")
}

# Keep an installed agent skill pack on the release just installed. Runs before
# `connect`, which may install the pack for the agents it connects: that is not
# a pack this user had. Offline, the installed pack stays as it is.
if (-not $NoSkills -and (Test-Path -LiteralPath (Join-Path $HomeDir 'skills\cua-driver') -PathType Container)) {
    Write-Host "Refreshing the installed agent skill pack..."
    $skillsRc = 1
    try {
        & $installedBinary skills update
        $skillsRc = $LASTEXITCODE
    } catch { }
    if ($skillsRc -ne 0) {
        Write-Host "Warning: the agent skill pack was not refreshed. Run it again later: $installedBinary skills update" -ForegroundColor Yellow
    }
    Write-Host ""
}

$ConnectedAgent = ''
if (-not $NoConnect -and (Test-CuaDriverCommand $installedBinary 'connect')) {
    $connectOut = @()
    $connectRc = 1
    try {
        $connectOut = @(& $installedBinary connect 2>$null)
        $connectRc = $LASTEXITCODE
    } catch { }
    $connectOut | ForEach-Object { Write-Host $_ }
    if ($connectRc -eq 0) {
        foreach ($agentName in @('Claude Code', 'Codex', 'Cursor')) {
            if ($connectOut -match "^$([regex]::Escape($agentName)): (already )?connected$") {
                $ConnectedAgent = $agentName
                break
            }
        }
    }
}

if (-not $NoTest -and (Test-CuaDriverCommand $installedBinary 'test')) {
    Write-Host ""
    $testRc = 1
    try {
        & $installedBinary test
        $testRc = $LASTEXITCODE
    } catch { }
    if ($testRc -ne 0) {
        Write-Host "The test did not pass. Run it again later: $installedBinary test" -ForegroundColor Yellow
    }
}

$SkipHints = $false
if ($ConnectedAgent) {
    Write-Host ""
    Write-Host "Done. Ask $ConnectedAgent (restart it first if it is open): `"Use Cua Driver to open Notepad and write a haiku.`""
    $SkipHints = $true
}

# Unified post-install hints come from a single shared text file so the
# 4 Rust installers (this script + _install-rust.sh + install-local.ps1 +
# install-local.sh) never drift. The .txt holds the OS-agnostic bulk
# (Try-it / skill pack / MCP setup / docs link) with {{BINARY}}
# placeholders; OS-specific bits (autostart) stay inline below.
$HintsUrl = "https://cua.ai/driver/post-install-hints.txt"
if (-not $SkipHints) { try {
    $hintsRaw = (Invoke-WebRequest -Uri $HintsUrl -UseBasicParsing -TimeoutSec 10).Content
    Write-Host ($hintsRaw -replace '\{\{BINARY\}\}', $installedBinary)
}
catch {
    # Network fetch failed — print one-line essentials so users always
    # get enough to recover.
    Write-Host "Next steps: $installedBinary --version  |  $installedBinary connect  |  $installedBinary skills install"
    Write-Host "Docs: https://github.com/trycua/cua/tree/main/libs/cua-driver/rust"
} }

# Windows-specific autostart hint (kept inline; OS-natural location).
Write-Host ""
if ($SkipIsolatedAutostart) {
    Write-Host "Auto-start: unchanged for this isolated install (the task is shared by the whole machine)." -ForegroundColor Cyan
    Write-Host "  install.ps1 -AutoStart         (point the task at this isolated binary)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart status    (inspect)" -ForegroundColor Cyan
}
elseif ($AutoStartRegistered) {
    Write-Host "Auto-start: 'cua-driver-serve' is registered at RunLevel=Highest." -ForegroundColor Cyan
    Write-Host "  cua-driver autostart status    (inspect)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart disable   (remove)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart kick      (start now without re-logging)" -ForegroundColor Cyan
} elseif ($AutoStart) {
    # Requested but not registered — the failure was already reported above.
    # Never claim the task exists here (trycua/cua#3179).
    Write-Host "Auto-start: 'cua-driver-serve' is NOT registered - registration failed above." -ForegroundColor Yellow
    Write-Host "  cua-driver autostart enable    (retry; accept the UAC prompt)" -ForegroundColor Yellow
    Write-Host "  cua-driver autostart status    (inspect)" -ForegroundColor Yellow
} else {
    Write-Host "Auto-start at logon (NOT enabled - re-run without -NoAutoStart to register, or:):" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart enable    (Scheduled Task at RunLevel=Highest)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart kick      (start now without re-logging)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart status    (inspect)" -ForegroundColor Cyan
    Write-Host "  cua-driver autostart disable   (remove)" -ForegroundColor Cyan
}
}
finally {
    # Always release the lock — success, error, Ctrl-C, or `exit` all
    # land here. A partial install + held lock would wedge every
    # subsequent install for the full $LockStaleAfterSeconds window.
    Release-InstallLock
}
