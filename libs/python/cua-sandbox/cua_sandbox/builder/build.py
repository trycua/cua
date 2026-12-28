"""Build orchestrator — resolve or build base images, apply user layers, create session overlays.

Implements the 3-layer qcow2 chain:

  base (OS + cua-spacesd)  →  user overlay (layers)  →  session overlay (ephemeral)

Usage::

    from cua_sandbox.builder.build import resolve_image_disk

    # Returns the disk path to boot — handles base building, layer caching, overlays
    disk_path = await resolve_image_disk(image, name="my-sandbox")
"""

from __future__ import annotations

import asyncio
import logging
import re
import shlex
import time
import uuid
from pathlib import Path
from typing import Optional

from cua_sandbox._atomic import publish, staging_dir
from cua_sandbox.builder import build_guest, cache
from cua_sandbox.builder._downloads import FETCH_VERIFIED_SH
from cua_sandbox.builder.overlay import (
    backing_file,
    base_image_path,
    check_overlay,
    create_overlay,
    session_overlay_path,
    user_image_path,
)
from cua_sandbox.image import Image

logger = logging.getLogger(__name__)

# cua-spacesd release artifacts, installed only when their SHA-256 is the one
# pinned here. The digests are those of the release's SHA256SUMS, whose Sigstore
# bundle names cd-cua-spacesd.yml at the release tag; update them with the version.
SPACESD_VERSION = "0.1.0"
SPACESD_SHA256 = {
    "x86_64-unknown-linux-gnu": "d149f36cbc8a453794700d4ba4377eacfe2e9275cdced63719de3a7818dfb820",
    "aarch64-unknown-linux-gnu": "a00431c866ded68c0add722a05a630a2b74a2423ddd36197d2a7a055c8d917e1",
    "x86_64-pc-windows-msvc": "fe2d1df18d5b5e9d7fdeedb7dbce5968c37214e1f4a90c8e42c13c254d8122b7",
}
SPACESD_PORT = 3211
SPACESD_RELEASE_URL = (
    "https://github.com/trycua/cua/releases/download/"
    "cua-spacesd-v{version}/cua-spacesd-{target}.{ext}"
)

# Base-layer setup for Windows: runs inside the VM at first logon to install
# cua-spacesd and a hidden logon task serving 0.0.0.0:3211. The token lives
# in C:\ProgramData\cua\env-token (generated) and reaches the driver through
# the environment, never the command line. While an image is built, the token on
# the disc the host attaches is used instead (builder/build_guest.py). After a
# change here, bump overlay.BASE_REVISION.
SETUP_SPACESD_PS1 = (
    r'''
$ErrorActionPreference = 'Continue'

$Version = '__VERSION__'
$Port = '__PORT__'
$InstallDir = 'C:\Program Files\cua-spacesd'
$DataDir = 'C:\ProgramData\cua'
$TokenFile = Join-Path $DataDir 'env-token'
$Url = '__WINDOWS_URL__'
$Sha256 = '__WINDOWS_SHA256__'

if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    throw "no cua-spacesd is pinned for Windows on $env:PROCESSOR_ARCHITECTURE"
}
New-Item -ItemType Directory -Force -Path $InstallDir, $DataDir | Out-Null
$work = Join-Path $env:TEMP "cua-spacesd-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory -Path $work -ErrorAction Stop | Out-Null
$zip = Join-Path $work 'cua-spacesd.zip'
$installed = $false
for ($i = 1; $i -le 5 -and -not $installed; $i++) {
    try {
        Invoke-WebRequest -Uri $Url -OutFile $zip -UseBasicParsing -ErrorAction Stop
        $actual = (Get-FileHash -LiteralPath $zip -Algorithm SHA256 -ErrorAction Stop).Hash
        if ($actual -ne $Sha256) { throw "${Url}: SHA-256 $actual is not the pinned $Sha256" }
        Expand-Archive -LiteralPath $zip -DestinationPath $InstallDir -Force -ErrorAction Stop
        $installed = $true
    } catch {
        Write-Warning "cua-spacesd attempt ${i}: $_"
        Start-Sleep -Seconds ($i * 5)
    }
}
Remove-Item -LiteralPath $work -Recurse -Force
if (-not $installed) { throw "cua-spacesd $Version was not installed" }
$Exe = Join-Path $InstallDir 'cua-spacesd.exe'

if (!(Test-Path $TokenFile)) {
    $bytes = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    Set-Content -Path $TokenFile -Value (($bytes | ForEach-Object { $_.ToString('x2') }) -join '') -NoNewline -Encoding ASCII
}

netsh advfirewall firewall add rule name="cua-spacesd $Port" dir=in action=allow protocol=TCP localport=$Port
# A program rule too: a port rule alone still raises the "allow public and private networks" prompt, which
# blocks the daemon until someone clicks it (nobody does in an unattended build).
netsh advfirewall firewall add rule name="cua-spacesd program" dir=in action=allow program="$Exe" enable=yes profile=any

$StartScript = Join-Path $InstallDir 'start-spacesd.ps1'
@"
function Get-SpacesdToken {
    foreach (`$drive in [System.IO.DriveInfo]::GetDrives()) {
        if (`$drive.DriveType -eq 'CDRom' -and `$drive.IsReady -and `$drive.VolumeLabel -eq 'CUABUILD') {
            `$file = Join-Path `$drive.Name '__BUILD_TOKEN_FILE__'
            if (Test-Path -LiteralPath `$file) {
                `$token = "`$(Get-Content -Raw -LiteralPath `$file)".Trim()
                if (`$token) { return `$token }
            }
        }
    }
    return (Get-Content -Raw '$TokenFile').Trim()
}
while (`$true) {
    `$env:CUA_ENV_TOKEN = Get-SpacesdToken
    & '$Exe' --listen '0.0.0.0:$Port'
    Start-Sleep -Seconds 5
}
"@ | Set-Content -Path $StartScript -Encoding UTF8

$VbsWrapper = Join-Path $InstallDir 'start-spacesd-hidden.vbs'
@"
Set objShell = CreateObject("WScript.Shell")
objShell.Run "powershell.exe -NoProfile -ExecutionPolicy Bypass -File ""$StartScript""", 0, False
"@ | Set-Content -Path $VbsWrapper -Encoding ASCII

$TaskName = "Cua-Spacesd"
$Username = $env:USERNAME
$existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($existing) { Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false }

$Action = New-ScheduledTaskAction -Execute "wscript.exe" -Argument "`"$VbsWrapper`""
$UserId = "$env:COMPUTERNAME\$Username"
$Trigger = New-ScheduledTaskTrigger -AtLogOn -User $UserId
$Principal = New-ScheduledTaskPrincipal -UserId $UserId -LogonType Interactive -RunLevel Highest
$Settings = New-ScheduledTaskSettingsSet `
    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable `
    -RestartCount 999 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit (New-TimeSpan -Days 365) -Hidden

Register-ScheduledTask -TaskName $TaskName -Action $Action -Trigger $Trigger `
    -Principal $Principal -Settings $Settings -Force | Out-Null

# Start the driver now too
Start-Process wscript.exe -ArgumentList "`"$VbsWrapper`""

Write-Host "cua-spacesd setup complete"
'''.replace("__VERSION__", SPACESD_VERSION)
    .replace("__PORT__", str(SPACESD_PORT))
    .replace("__BUILD_TOKEN_FILE__", build_guest.BUILD_TOKEN_FILE)
    .replace(
        "__WINDOWS_URL__",
        SPACESD_RELEASE_URL.format(
            version=SPACESD_VERSION, target="x86_64-pc-windows-msvc", ext="zip"
        ),
    )
    .replace("__WINDOWS_SHA256__", SPACESD_SHA256["x86_64-pc-windows-msvc"])
)

# Linux equivalent: install the release tarball and a systemd unit on :3211.
# Another version than the pinned one needs its digest in CUA_SPACESD_SHA256.
SETUP_SPACESD_SH = (
    r"""#!/bin/bash
set -e

"""
    + FETCH_VERIFIED_SH
    + r"""
VERSION="${CUA_SPACESD_VERSION:-${CUA_GUESTD_VERSION:-${CUA_ENV_DRIVER_VERSION:-__VERSION__}}}"
PORT="${CUA_ENV_PORT:-__PORT__}"
case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64 SHA256=__SHA256_X86_64__ ;;
    aarch64|arm64) ARCH=aarch64 SHA256=__SHA256_AARCH64__ ;;
    *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;;
esac
if [ "$VERSION" != "__VERSION__" ]; then
    SHA256="${CUA_SPACESD_SHA256:?set it to the SHA-256 of the cua-spacesd $VERSION tarball for $ARCH}"
fi
URL="https://github.com/trycua/cua/releases/download/cua-spacesd-v${VERSION}/cua-spacesd-${ARCH}-unknown-linux-gnu.tar.gz"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/cua-spacesd.XXXXXX")"
trap 'rm -rf "${WORK:?}"' EXIT
fetch_verified "$URL" "$SHA256" "$WORK/cua-spacesd.tar.gz"
tar -xzf "$WORK/cua-spacesd.tar.gz" -C "$WORK" cua-spacesd
sudo install -o root -g root -m 0755 "$WORK/cua-spacesd" /usr/local/bin/cua-spacesd
sudo ln -sfn cua-spacesd /usr/local/bin/cua-guestd  # older names, one release
sudo ln -sfn cua-spacesd /usr/local/bin/cua-env-driver

sudo install -d -m 0755 /etc/cua
if [ ! -s /etc/cua/env-token ]; then
    head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' | sudo tee /etc/cua/env-token >/dev/null
fi
sudo chown root:"$USER" /etc/cua/env-token
sudo chmod 0640 /etc/cua/env-token

sudo tee /etc/systemd/system/cua-spacesd.service > /dev/null <<UNIT
[Unit]
Description=cua-spacesd (in-sandbox daemon, :$PORT)
After=network.target

[Service]
Type=simple
User=$USER
ExecStart=/bin/sh -c 'CUA_ENV_TOKEN="\$(cat /etc/cua/env-token)" exec /usr/local/bin/cua-spacesd --listen 0.0.0.0:$PORT'
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
Alias=cua-env-driver.service
Alias=cua-guestd.service
UNIT

sudo systemctl daemon-reload
sudo systemctl enable --now cua-spacesd

echo "cua-spacesd setup complete"
""".replace("__VERSION__", SPACESD_VERSION)
    .replace("__PORT__", str(SPACESD_PORT))
    .replace("__SHA256_X86_64__", SPACESD_SHA256["x86_64-unknown-linux-gnu"])
    .replace("__SHA256_AARCH64__", SPACESD_SHA256["aarch64-unknown-linux-gnu"])
)


async def ensure_base_image(
    os_type: str,
    version: str,
    *,
    windows_iso: Optional[str] = None,
    product_key: Optional[str] = None,
    force: bool = False,
) -> Path:
    """Ensure the base image (OS + cua-spacesd) exists. Build if needed.

    Returns the path to the base qcow2.
    """
    base_path = base_image_path(os_type, version)

    _MIN_BASE_SIZE = {
        "windows": 1 * 1024 * 1024 * 1024,  # 1 GB — incomplete install guard
        "linux": 100 * 1024 * 1024,  # 100 MB
    }
    if base_path.exists() and not force:
        min_size = _MIN_BASE_SIZE.get(os_type, 0)
        if base_path.stat().st_size >= min_size:
            logger.info(f"Using cached base image: {base_path}")
            return base_path
        logger.warning(
            f"Cached base image {base_path} is too small "
            f"({base_path.stat().st_size} bytes < {min_size}), rebuilding."
        )

    logger.info(f"Building base image for {os_type} {version}...")

    if os_type == "windows":
        return await _build_windows_base(version, base_path, windows_iso, product_key)
    elif os_type == "linux":
        return await _build_linux_base(version, base_path)
    else:
        raise ValueError(f"Cannot build base image for os_type={os_type}")


async def _build_windows_base(
    version: str,
    base_path: Path,
    windows_iso: Optional[str],
    product_key: Optional[str],
) -> Path:
    """Build Windows base: unattend install + cua-spacesd."""
    from cua_sandbox.registry.qemu_builder import (
        QEMUImageConfig,
        build_image,
    )

    config = QEMUImageConfig(guest_os="windows", version=version)
    work_dir = base_path.parent / "build"

    # Phase 1: Unattended Windows install
    raw_disk = build_image(
        config, windows_iso=windows_iso, work_dir=work_dir, product_key=product_key
    )

    # Phase 2: cua-spacesd is installed by the Autounattend FirstLogonCommand
    # (SETUP_SPACESD_PS1 on the unattend ISO) during the install above.
    # The build directory is inside the base's own, so this is one atomic rename.
    publish(raw_disk, base_path)
    logger.info("Base image built at %s (cua-spacesd via FirstLogonCommand).", base_path)
    return base_path


async def _build_linux_base(version: str, base_path: Path) -> Path:
    """Build Linux base: install from cloud image + cua-spacesd."""
    raise NotImplementedError("Linux base image building not yet implemented")


_ENV_NAME_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")


def has_build_work(image: Image) -> bool:
    """Whether anything on this image has to be baked into a user disk.

    ``.env()`` and ``.copy()`` count: they are as much a part of the built image
    as ``.apt_install()`` is, and a layers-only check silently drops them.
    """
    return bool(image._layers or image._env or image._files)


def _require_success(result: dict, what: str) -> None:
    """Raise when a guest command failed. ``what`` must not hold a secret."""
    code = result.get("return_code", result.get("returncode", -1))
    if code != 0 or not result.get("success", True):
        detail = result.get("stderr") or result.get("error") or "no error output"
        raise RuntimeError(f"{what} in the image failed with exit code {code}: {detail}")


async def _apply_env(executor, image: Image) -> None:
    """Bake ``.env()`` variables into the image being built.

    Linux/macOS get a sourceable ``/etc/profile.d/cua-env.sh`` (the same file the
    Docker and Lume runtimes write, and the one ``LayerExecutor`` sources before
    each ``run`` layer). Windows gets machine-scoped ``setx`` variables.
    """
    if not image._env:
        return

    for key, _ in image._env:
        if not _ENV_NAME_RE.fullmatch(key):
            raise ValueError(f"Unsafe env var name: {key!r}")

    if image.os_type == "windows":
        for key, value in image._env:
            _require_success(
                await executor.run_command(f'setx {key} "{value}" /M'), f"Setting {key}"
            )
        return

    sudo = "echo lume | sudo -S" if image.os_type == "macos" else "sudo"
    _require_success(
        await executor.run_command(
            f"printf '#!/bin/sh\\n' | {sudo} tee /etc/profile.d/cua-env.sh > /dev/null"
        ),
        "Creating /etc/profile.d/cua-env.sh",
    )
    for key, value in image._env:
        _require_success(
            await executor.run_command(
                f"printf 'export {key}=%s\\n' {shlex.quote(value)} "
                f"| {sudo} tee -a /etc/profile.d/cua-env.sh > /dev/null"
            ),
            f"Setting {key}",
        )


async def apply_build_steps(executor, image: Image) -> None:
    """Run every build step of ``image``: its variables, files and layers. Raises
    on the first one that fails."""
    # Env first, so copied files and run layers can reference the variables.
    await _apply_env(executor, image)
    # Files before layers, so later run layers can reference copied files.
    for src, dst in image._files:
        await executor.execute_layers([{"type": "copy", "src": src, "dst": dst}])
    if image._layers:
        await executor.execute_layers(list(image._layers))


# The build VM's: the legacy launcher's default.
_BUILD_ARCH = "x86_64"


def _cache_inputs(image: Image, base_path: Path) -> dict:
    return cache.cache_inputs(image, base_path, disk_format="qcow2", arch=_BUILD_ARCH)


def _is_built(user_path: Path, inputs: dict) -> bool:
    """Whether ``user_path`` is the finished user image of ``inputs``, on a base
    that still has the content it was built on."""
    if not cache.is_cached(user_path, inputs):
        return False
    backing = backing_file(user_path)
    if backing is None or cache.content_digest(backing) == inputs["base"]["sha256"]:
        return True
    logger.warning(f"Not using the cached image {user_path}: its base changed after it was built")
    return False


async def build_user_image(
    image: Image,
    base_path: Path,
    *,
    force: bool = False,
) -> Path:
    """Build a user image by applying Image layers on top of the base.

    Creates a qcow2 overlay backed by base_path, boots it, runs all layers
    through cua-spacesd, then shuts down. The overlay is the user image. It is
    built in a directory of its own and only then moved into the cache, so a
    failed or interrupted build leaves the cache as it was.

    Returns the path to the user image qcow2.
    """
    if not has_build_work(image):
        # Nothing to bake in — just use the base
        return base_path

    inputs = await asyncio.to_thread(_cache_inputs, image, base_path)
    key = cache.cache_key(inputs)
    user_path = user_image_path(image.os_type, image.version, key)

    if not force and await asyncio.to_thread(_is_built, user_path, inputs):
        logger.info(f"Using cached user image: {user_path}")
        return user_path

    logger.info(f"Building user image {key} ({len(image._layers)} layers)...")

    # A sibling of the image's directory: overlays are only allowed at that depth.
    with staging_dir(user_path.parent.parent, f"{user_path.parent.name}-") as staging:
        disk = staging / user_path.name
        await _apply_user_layers(image, base_path, disk, f"cua-build-{key}")
        await asyncio.to_thread(check_overlay, disk)
        cache.require_unchanged(inputs, await asyncio.to_thread(_cache_inputs, image, base_path))
        user_path.parent.mkdir(parents=True, exist_ok=True)
        publish(disk, user_path)

    await asyncio.to_thread(cache.write_metadata, user_path, inputs)
    logger.info(f"User image built: {user_path}")
    return user_path


_BUILD_SHUTDOWN_TIMEOUT = 120.0
_BUILD_SHUTDOWN_POLL = 2.0


def _vm_is_alive(runtime, name: str) -> bool:
    """Whether the legacy QEMU process for ``name`` is still running."""
    proc = runtime._processes.get(name)
    if proc is not None:
        if proc.poll() is None:
            return True
        if proc.returncode != 0:
            raise RuntimeError(
                f"Build VM '{name}' exited with code {proc.returncode} during shutdown"
            )
    return runtime._qemu_processes().alive(name)


async def _wait_for_shutdown(
    runtime,
    name: str,
    *,
    timeout: float = _BUILD_SHUTDOWN_TIMEOUT,
    poll_interval: float = _BUILD_SHUTDOWN_POLL,
) -> None:
    """Wait until the build VM exits on its own; raise if it stays running."""
    deadline = time.monotonic() + timeout
    while True:
        if not await asyncio.to_thread(_vm_is_alive, runtime, name):
            return
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise RuntimeError(f"Build VM '{name}' did not shut down cleanly within {timeout}s")
        await asyncio.sleep(min(poll_interval, remaining))


async def _apply_user_layers(image: Image, base_path: Path, disk: Path, vm_name: str) -> None:
    """Create ``disk`` as an overlay on the base, and boot it to bake the image in."""
    create_overlay(base_path, disk)

    # Boot the overlay and execute layers
    from cua_sandbox._qemu_args import opt_value
    from cua_sandbox.builder.executor import LayerExecutor
    from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime

    build_image = Image.from_file(str(disk), os_type=image.os_type)
    with build_guest.build_access(image.os_type, disk.parent) as access:
        # The legacy launcher boots the disk in place, so the layers land in it
        # (the SDK backend would put a throwaway instance overlay on top).
        runtime = QEMUBaremetalRuntime(
            api_port=18098,
            memory_mb=8192,
            cpu_count=4,
            arch=_BUILD_ARCH,
            use_sdk=False,
            extra_args=[
                "-drive",
                f"file={opt_value(access.disc)},if=ide,index=3,media=cdrom,format=raw,readonly=on",
            ],
        )
        try:
            info = await runtime.start(build_image, vm_name)

            # Execute layers through cua-spacesd (baked into the base image), which
            # starts late on a fresh boot. os_type matters: the executor wraps `run`
            # commands per-OS (sudo bash on Linux, plain cmd on Windows).
            client = await build_guest.connect(
                f"http://{info.host}:{info.api_port}", access, ready_timeout=900
            )
            executor = LayerExecutor(client, os_type=image.os_type)
            await apply_build_steps(executor, image)

            _require_success(
                await executor.run_command(build_guest.removal_command(access)),
                "Removing the build token",
            )

            # Shut down cleanly and confirm the VM exited before publishing the overlay.
            logger.info("Layers applied, shutting down build VM...")
            shutdown = "shutdown /s /t 5" if image.os_type == "windows" else "sudo shutdown -h now"
            try:
                await executor.run_command(shutdown)
            except Exception as exc:
                logger.debug(f"Shutdown command ended with error (guest may be halting): {exc}")
            await _wait_for_shutdown(runtime, vm_name, timeout=_BUILD_SHUTDOWN_TIMEOUT)
        finally:
            await runtime.stop(vm_name)


async def resolve_backing_disk(image: Image) -> Path:
    """Resolve the disk a local session overlays, preferring the registry containerDisk.

    Built-in images (and explicit ``Image.from_registry(...)`` refs) map to a
    KubeVirt containerDisk in the registry. Pulling it keeps local QEMU runs on
    the published disk instead of a separately built base. Images with no
    registry counterpart fall back to the local base build.
    """
    from cua_sandbox.image import registry_image

    ref = registry_image(image)
    if ref is not None:
        from cua_sandbox._sdk import local_runtime, native

        logger.info(f"Resolving containerDisk {ref} for local session...")
        n = native()
        try:
            # The SDK resolves the VM variant (a canonical image's -disk
            # sibling), pulls it into its image cache and returns the disk.
            pulled = await local_runtime().local().pull_image(f"vm:{ref}")
            return Path(pulled.location)
        except (n.CuaError.Unsupported, n.CuaError.NotFound) as exc:
            # Not a containerDisk (e.g. a lume/tart/qemu-format VM image) — fall back.
            logger.info(f"{ref} is not a containerDisk ({exc}); falling back to base image")

    return await ensure_base_image(image.os_type, image.version)


async def create_session_disk(
    image: Image,
    name: str,
    *,
    base_disk: Optional[Path] = None,
) -> Path:
    """Create a session overlay for a sandbox run.

    If the image has layers and a cached user image exists, overlay on that.
    Otherwise overlay on the registry containerDisk or on a locally built base
    image. If the image carries a direct disk
    path and no layers, that disk is returned as-is (no overlay).

    An existing file or symlink is never overwritten: if ``name`` already has
    an overlay entry, the new one gets a unique suffix.

    Returns the disk path to boot.
    """
    # If image has a direct disk path and nothing to bake in, use it directly
    if image._disk_path and not has_build_work(image):
        return Path(image._disk_path)

    # Determine the backing disk
    if base_disk:
        backing = base_disk
    elif image._disk_path:
        backing = Path(image._disk_path)
    else:
        backing = await resolve_backing_disk(image)

    # If anything has to be baked in, use the cached user image or build it
    if has_build_work(image):
        backing = await build_user_image(image, backing)

    # Create ephemeral session overlay
    session_disk = session_overlay_path(name)
    base_stem = session_disk.stem
    while session_disk.exists() or session_disk.is_symlink():
        session_disk = session_disk.with_stem(f"{base_stem}-{uuid.uuid4().hex[:8]}")
    create_overlay(backing, session_disk)

    return session_disk
