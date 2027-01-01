"""Hyper-V runtime — Windows VMs built from ISO via unattended install.

Builds a Windows image from scratch using Hyper-V Gen2 VMs (hardware-accelerated),
with the same Autounattend.xml + CUA server install as the QEMU builder.

Layer chain (all VHDX, cached):
  Layer 0 (base):    base-windows-{ver}-v2.vhdx  - Windows + cua-spacesd (built from ISO)
  Layer 1 (user):    user-{key}.vhdx             - env, files and layers of the image
  Layer 2 (session): sessions/{name}-{random}.vhdx  - ephemeral per-sandbox run

Hyper-V VM names are not unique, so a sandbox is its VM's Id (a GUID). The
ownership record of each sandbox, ``$CUA_HOME/cua-sandbox/hyperv-vms/{name}.json``,
holds that Id and the session disk. Only what a record names is ever deleted.

Requires Windows Pro/Enterprise/Education with Hyper-V enabled.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import subprocess
import uuid
from contextlib import asynccontextmanager
from pathlib import Path
from typing import AsyncIterator, Optional

from cua_sandbox._atomic import publish, staging_dir
from cua_sandbox._build_lock import build_lock
from cua_sandbox._names import validate_image_version, validate_sandbox_name
from cua_sandbox._paths import cua_home, guard_write, patched_or
from cua_sandbox.builder import build_guest, cache
from cua_sandbox.builder.build import (
    _require_success,
    apply_build_steps,
    has_build_work,
)
from cua_sandbox.builder.overlay import BASE_REVISION
from cua_sandbox.builder.windows_unattend import (
    create_unattend_iso,
    download_windows_iso,
)
from cua_sandbox.image import Image
from cua_sandbox.runtime.base import Runtime, RuntimeInfo
from cua_sandbox.runtime.images import DEFAULT_API_PORT

logger = logging.getLogger(__name__)

#: Import-time default; tests may patch it. Use :func:`_cache_dir`.
CACHE_DIR = cua_home() / "cua-sandbox" / "hyperv"
_CACHE_DIR_DEFAULT = CACHE_DIR


def _cache_dir() -> Path:
    """``$CUA_HOME/cua-sandbox/hyperv`` now (or the patched ``CACHE_DIR``)."""
    return patched_or(CACHE_DIR, _CACHE_DIR_DEFAULT, "cua-sandbox", "hyperv")


#: Seconds a PowerShell script may take, and one that only asks something.
_PS_TIMEOUT = 600.0
_PROBE_TIMEOUT = 30.0


def _has_hyperv() -> bool:
    try:
        result = subprocess.run(
            ["powershell", "-Command", "Get-Command New-VM -ErrorAction Stop"],
            capture_output=True,
            text=True,
            timeout=_PROBE_TIMEOUT,
        )
        return result.returncode == 0
    except (subprocess.SubprocessError, FileNotFoundError):
        return False


#: Errors fail the script; warnings and progress would mix into its output.
_PS_PREAMBLE = (
    "$ErrorActionPreference = 'Stop'; "
    "$WarningPreference = $ProgressPreference = 'SilentlyContinue'; "
)


def _ps(script: str, *, timeout: float = _PS_TIMEOUT, **values: str | int | Path) -> str:
    """Run a PowerShell script and return stdout. Raises on failure.

    ``script`` is a constant. Each value reaches it as the environment variable
    ``CUA_PS_<KEY>``: PowerShell parses the script only, never what a variable
    holds, so no value can add code.
    """
    try:
        result = subprocess.run(
            [
                "powershell",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                _PS_PREAMBLE + script,
            ],
            capture_output=True,
            text=True,
            timeout=timeout,
            env={**os.environ, **{f"CUA_PS_{key.upper()}": str(v) for key, v in values.items()}},
        )
    except subprocess.TimeoutExpired:
        raise RuntimeError(f"PowerShell did not finish within {timeout:g}s") from None
    if result.returncode != 0:
        raise RuntimeError(f"PowerShell error: {result.stderr.strip()}")
    return result.stdout.strip()


def _create_diff_vhdx(parent: Path, child: Path) -> Path:
    """Create a differencing VHDX with the given parent."""
    guard_write(child)
    child.parent.mkdir(parents=True, exist_ok=True)
    _ps(
        "New-VHD -ParentPath $env:CUA_PS_PARENT -Path $env:CUA_PS_CHILD -Differencing",
        parent=parent,
        child=child,
    )
    logger.info(f"Created differencing VHDX: {child} (parent: {parent})")
    return child


def _record_path(name: str) -> Path:
    return cua_home() / "cua-sandbox" / "hyperv-vms" / f"{validate_sandbox_name(name)}.json"


def owner_record(name: str) -> Optional[dict]:
    """The ownership record of the sandbox ``name``, or None."""
    path = _record_path(name)
    try:
        record = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return None
    except (json.JSONDecodeError, UnicodeDecodeError) as exc:
        raise RuntimeError(
            f"Corrupt Hyper-V ownership record for {name!r} at {path}: {exc}"
        ) from exc
    if not isinstance(record, dict) or not isinstance(record.get("name"), str):
        raise RuntimeError(
            f"Invalid Hyper-V ownership record for {name!r} at {path}: "
            "expected a JSON object with a string 'name'"
        )
    return record if record["name"] == name else None


def _claim(name: str, disk: Path) -> dict:
    """Write the ownership record of a new sandbox; fails when there is one."""
    path = _record_path(name)
    guard_write(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    record = {"name": name, "vm_id": None, "disk": str(disk)}
    try:
        with path.open("x") as f:
            json.dump(record, f)
    except FileExistsError:
        raise _taken(name) from None
    return record


def _record_vm_id(record: dict, vm_id: str) -> None:
    record["vm_id"] = vm_id
    path = _record_path(record["name"])
    temp = path.with_suffix(".tmp")
    guard_write(path)
    guard_write(temp)
    temp.write_text(json.dumps(record))
    os.replace(temp, path)


def _taken(name: str) -> RuntimeError:
    return RuntimeError(
        f"A Hyper-V sandbox named {name!r} already exists; delete it first with "
        f"Sandbox.delete({name!r}), or use another name"
    )


def _vm_exists(name: str) -> bool:
    count = _ps("@(Get-VM | Where-Object { $_.Name -eq $env:CUA_PS_NAME }).Count", name=name)
    return int(count) > 0


def _remove_vm(vm_id: str) -> None:
    """Stop and remove the VM with this Id, if it still exists."""
    _ps(
        "$vm = Get-VM | Where-Object { $_.Id -eq [guid]$env:CUA_PS_VM_ID }; "
        "if ($vm) { "
        "Stop-VM -VM $vm -Force -ErrorAction SilentlyContinue; "
        "Remove-VM -VM $vm -Force }",
        vm_id=uuid.UUID(vm_id),
    )


def _remove_sandbox(record: dict) -> None:
    """Remove the VM and session disk that an ownership record names."""
    name = record["name"]
    if record["vm_id"]:
        _remove_vm(record["vm_id"])
    elif _vm_exists(name):
        # Creation was cut short, or somebody else made this VM.
        raise RuntimeError(
            f"Refusing to delete Hyper-V VM {name!r}: cua has no record of its Id. "
            "Remove it in Hyper-V Manager, then try again"
        )
    Path(record["disk"]).unlink(missing_ok=True)
    _record_path(name).unlink(missing_ok=True)


def _cache_inputs(image: Image, base: Path) -> dict:
    return cache.cache_inputs(image, base, disk_format="vhdx", arch="x86_64")


class HyperVRuntime(Runtime):
    """Runs Windows VMs via Hyper-V with layered VHDX caching.

    On first use, builds a base Windows image from ISO using unattended
    install (same Autounattend.xml as the QEMU builder). The base image
    includes CUA computer-server pre-installed. This is cached and reused.

    Each sandbox session gets its own ephemeral differencing disk on top.
    """

    def __init__(
        self,
        *,
        api_port: int = DEFAULT_API_PORT,
        switch_name: str = "Default Switch",
        memory_mb: int = 4096,
        cpu_count: int = 4,
        disk_size_gb: int = 64,
        cache_dir: Optional[Path] = None,
        windows_iso: Optional[str] = None,
        product_key: Optional[str] = None,
    ):
        self.api_port = api_port
        self.switch_name = switch_name
        self.memory_mb = memory_mb
        self.cpu_count = cpu_count
        self.disk_size_gb = disk_size_gb
        self._cache_dir = cache_dir
        self.windows_iso = windows_iso
        self.product_key = product_key

    @property
    def cache_dir(self) -> Path:
        return self._cache_dir if self._cache_dir is not None else _cache_dir()

    @cache_dir.setter
    def cache_dir(self, value: Optional[Path]) -> None:
        self._cache_dir = value

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        validate_sandbox_name(name)
        if not _has_hyperv():
            raise RuntimeError(
                "Hyper-V is not available. Enable it via: "
                "Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V -All"
            )

        memory = opts.get("memory_mb", self.memory_mb)
        cpus = opts.get("cpu_count", self.cpu_count)
        switch = opts.get("switch_name", self.switch_name)

        self._refuse_existing(name)
        backing = await self._resolve_backing_disk(image)
        # Building the base image can take an hour.
        self._refuse_existing(name)

        # A disk name of its own, so it is never somebody else's file.
        session_disk = (
            self.cache_dir / "sessions" / f"{name}-{uuid.uuid4().hex[:12]}.vhdx"
        ).absolute()
        guard_write(session_disk)
        record = _claim(name, session_disk)
        try:
            _create_diff_vhdx(backing, session_disk)
            logger.info(f"Creating Hyper-V VM {name} from {session_disk}")
            vm_id = self._create_vm(name, session_disk, memory_mb=memory, switch_name=switch)
            _record_vm_id(record, vm_id)
            self._configure_vm(vm_id, cpu_count=cpus)
            _ps("Start-VM -VM (Get-VM -Id $env:CUA_PS_VM_ID)", vm_id=vm_id)

            ip = await self._wait_for_ip(vm_id)
            info = RuntimeInfo(host=ip, api_port=self.api_port, name=name)
            await self.is_ready(info)
            return info
        except BaseException:
            try:
                _remove_sandbox(record)
            except Exception as error:  # noqa: BLE001 - keep the start error
                logger.warning(f"Failed to remove Hyper-V VM {name} after a failed start: {error}")
            raise

    def _refuse_existing(self, name: str) -> None:
        if owner_record(name):
            raise _taken(name)
        if _vm_exists(name):
            raise RuntimeError(
                f"A Hyper-V VM named {name!r} already exists and cua has no record of creating "
                "it; use another name"
            )

    def _create_vm(self, name: str, disk: Path, *, memory_mb: int, switch_name: str) -> str:
        """Create a Gen2 VM and return its Id."""
        vm_id = _ps(
            "(New-VM -Name $env:CUA_PS_NAME "
            "-MemoryStartupBytes ([int64]$env:CUA_PS_MEMORY) "
            "-VHDPath $env:CUA_PS_DISK "
            "-SwitchName $env:CUA_PS_SWITCH "
            "-Generation 2).Id.ToString()",
            name=name,
            memory=memory_mb * 1024 * 1024,
            disk=disk,
            switch=switch_name,
        )
        return str(uuid.UUID(vm_id))

    def _configure_vm(self, vm_id: str, *, cpu_count: int) -> None:
        _ps(
            "$vm = Get-VM -Id $env:CUA_PS_VM_ID; "
            "Set-VM -VM $vm -ProcessorCount ([int64]$env:CUA_PS_CPUS); "
            "Set-VMFirmware -VM $vm -EnableSecureBoot Off",
            vm_id=vm_id,
            cpus=cpu_count,
        )

    @asynccontextmanager
    async def _build_vm(self, name: str, disk: Path) -> AsyncIterator[str]:
        """The Id of a temporary VM on ``disk``, shut down and removed at the
        end. The disk stays, unless the build failed."""
        vm_id = None
        try:
            vm_id = self._create_vm(
                name, disk, memory_mb=self.memory_mb, switch_name=self.switch_name
            )
            self._configure_vm(vm_id, cpu_count=self.cpu_count)
            yield vm_id
            _ps("Stop-VM -VM (Get-VM -Id $env:CUA_PS_VM_ID) -Force", vm_id=vm_id)
            await asyncio.sleep(5)
            _remove_vm(vm_id)
        except BaseException:
            try:
                if vm_id:
                    _remove_vm(vm_id)
                disk.unlink(missing_ok=True)
            except Exception as error:  # noqa: BLE001 - keep the build error
                logger.warning(f"Failed to clean up build VM {name}: {error}")
            raise

    async def _resolve_backing_disk(self, image: Image) -> Path:
        """Build the cached VHDX layers and return the session disk's parent.

        Layer 0: base-windows-{ver}-v2.vhdx (Windows + cua-spacesd, cached)
        Layer 1: user-{key}.vhdx (cached), only if the image has env, files or layers
        """
        directory = self.cache_dir
        guard_write(directory)
        directory.mkdir(parents=True, exist_ok=True)

        version = image.version or "11"

        # Layer 0: Base image (Windows + CUA server installed from ISO)
        base = await self._ensure_base_image(version)

        # Layer 1: what the image adds (cached, if anything)
        if not has_build_work(image):
            return base
        inputs = await asyncio.to_thread(_cache_inputs, image, base)
        user_layer = directory / f"user-{cache.cache_key(inputs)}.vhdx"
        if await asyncio.to_thread(cache.is_cached, user_layer, inputs):
            logger.info(f"Using cached user layer: {user_layer}")
            return user_layer
        async with build_lock(user_layer):
            if await asyncio.to_thread(cache.is_cached, user_layer, inputs):
                logger.info(f"Using the user layer another build made: {user_layer}")
                return user_layer
            return await self._build_user_layer(image, base, user_layer, inputs)

    async def _ensure_base_image(self, version: str = "11") -> Path:
        """Build or return cached base Windows image with CUA server installed."""
        validate_image_version(version)
        base_vhdx = self.cache_dir / f"base-windows-{version}-{BASE_REVISION}.vhdx"
        if base_vhdx.exists():
            logger.info(f"Using cached base image: {base_vhdx}")
            return base_vhdx
        async with build_lock(base_vhdx):
            if base_vhdx.exists():
                logger.info(f"Using the base image another build made: {base_vhdx}")
                return base_vhdx
            return await self._build_base_image(version, base_vhdx)

    async def _build_base_image(self, version: str, base_vhdx: Path) -> Path:
        logger.info(
            "Building base Windows image (first-time setup, ~15-30 min with Hyper-V acceleration)..."
        )

        work_dir = self.cache_dir / "build"
        guard_write(work_dir)
        guard_write(base_vhdx)
        work_dir.mkdir(parents=True, exist_ok=True)

        # Get Windows ISO
        win_iso = download_windows_iso(version, work_dir, self.windows_iso)

        vm_name = f"cua-hyperv-build-{uuid.uuid4().hex[:12]}"
        build_vhdx = work_dir / f"{vm_name}.vhdx"
        guard_write(build_vhdx)
        # The unattend ISO is made anew: one left by another version of cua has
        # another setup script on it.
        with staging_dir(work_dir, "unattend-") as unattend_dir:
            # No virtio drivers needed, no startup.nsh needed
            unattend_iso = create_unattend_iso(
                unattend_dir,
                self.product_key,
                include_virtio_drivers=False,
                include_startup_nsh=False,
                version=version,
            )
            _ps(
                "New-VHD -Path $env:CUA_PS_DISK -SizeBytes ([uint64]$env:CUA_PS_SIZE) -Dynamic",
                disk=build_vhdx,
                size=self.disk_size_gb * 1024**3,
            )
            await self._install_base(vm_name, build_vhdx, win_iso, unattend_iso)

        # Move build disk to final cached location
        guard_write(base_vhdx)
        build_vhdx.rename(base_vhdx)
        logger.info(f"Base image cached: {base_vhdx}")
        return base_vhdx

    async def _install_base(
        self, vm_name: str, build_vhdx: Path, win_iso: Path, unattend_iso: Path
    ) -> None:
        async with self._build_vm(vm_name, build_vhdx) as vm_id:
            # Both ISOs as DVDs; the Windows installer boots first.
            _ps(
                "$vm = Get-VM -Id $env:CUA_PS_VM_ID; "
                "$installer = Add-VMDvdDrive -VM $vm -Path $env:CUA_PS_WIN_ISO -Passthru; "
                "Add-VMDvdDrive -VM $vm -Path $env:CUA_PS_UNATTEND_ISO; "
                "Set-VMFirmware -VM $vm -FirstBootDevice $installer",
                vm_id=vm_id,
                win_iso=win_iso,
                unattend_iso=unattend_iso,
            )

            # Start the VM — Windows Setup finds Autounattend.xml automatically
            logger.info("Starting Windows unattended install via Hyper-V...")
            _ps("Start-VM -VM (Get-VM -Id $env:CUA_PS_VM_ID)", vm_id=vm_id)

            # Wait for CUA server to come up (Windows install + first login + setup script)
            ip = await self._wait_for_ip(vm_id, timeout=600)
            logger.info(f"Build VM got IP: {ip}")

            info = RuntimeInfo(host=ip, api_port=self.api_port, name=vm_name)
            await self.is_ready(info, timeout=2700)  # 45 min max
            logger.info("cua-spacesd installed and listening")

    async def _build_user_layer(
        self, image: Image, parent: Path, user_layer: Path, inputs: dict
    ) -> Path:
        """Bake the env, files and layers of ``image`` in, on top of the base."""
        logger.info(f"Building user layer ({len(image._layers)} layers)...")

        vm_name = f"cua-hyperv-build-user-{uuid.uuid4().hex[:12]}"
        build_disk = user_layer.with_name(f"{vm_name}.vhdx")
        guard_write(user_layer)

        with build_guest.build_access("windows", user_layer.parent) as access:
            _create_diff_vhdx(parent, build_disk)
            async with self._build_vm(vm_name, build_disk) as vm_id:
                _ps(
                    "$vm = Get-VM -Id $env:CUA_PS_VM_ID; "
                    "Add-VMDvdDrive -VM $vm -Path $env:CUA_PS_DISC; "
                    "Start-VM -VM $vm",
                    vm_id=vm_id,
                    disc=access.disc.absolute(),
                )
                ip = await self._wait_for_ip(vm_id, timeout=300)
                info = RuntimeInfo(host=ip, api_port=self.api_port, name=vm_name)
                await self.is_ready(info, timeout=300)

                from cua_sandbox.builder.executor import LayerExecutor

                client = await build_guest.connect(
                    f"http://{ip}:{self.api_port}", access, ready_timeout=300
                )
                executor = LayerExecutor(client, os_type="windows")
                await apply_build_steps(executor, image)
                _require_success(
                    await executor.run_command(build_guest.removal_command(access)),
                    "Removing the build token",
                )
                cache.require_unchanged(
                    inputs, await asyncio.to_thread(_cache_inputs, image, parent)
                )
                logger.info("User layer applied, shutting down build VM...")

        publish(build_disk, user_layer)
        await asyncio.to_thread(cache.write_metadata, user_layer, inputs)
        logger.info(f"User layer cached: {user_layer}")
        return user_layer

    async def _wait_for_ip(self, vm_id: str, timeout: float = 180) -> str:
        deadline = asyncio.get_event_loop().time() + timeout
        while asyncio.get_event_loop().time() < deadline:
            try:
                ip = await asyncio.to_thread(
                    _ps,
                    "(Get-VM -Id $env:CUA_PS_VM_ID | Get-VMNetworkAdapter).IPAddresses "
                    r"| Where-Object { $_ -match '\d+\.\d+\.\d+\.\d+' } "
                    "| Select-Object -First 1",
                    timeout=_PROBE_TIMEOUT,
                    vm_id=vm_id,
                )
                if ip and not ip.startswith("0.0.0.0"):
                    return ip
            except RuntimeError:
                pass
            await asyncio.sleep(3)
        raise TimeoutError(f"Hyper-V VM {vm_id} did not get an IP within {timeout}s")

    async def stop(self, name: str) -> None:
        """Stop the VM, remove it, and delete the ephemeral session disk.

        Raises ``RuntimeError`` for a VM that Cua did not create.
        """
        record = owner_record(name)
        if record:
            _remove_sandbox(record)
        elif _vm_exists(name):
            raise RuntimeError(
                f"Refusing to delete Hyper-V VM {name!r}: cua has no record of creating it. "
                "If you do want it gone, remove it in Hyper-V Manager"
            )

    async def is_ready(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        """Daemon-agnostic readiness: the VM is running and has an address.

        ``start()`` already waited for the guest IP; the guest agent port is
        a real TCP endpoint on the Hyper-V switch, so wait until it accepts a
        connection (any daemon listening there), bounded by *timeout*.
        """
        deadline = asyncio.get_event_loop().time() + timeout
        while asyncio.get_event_loop().time() < deadline:
            try:
                _reader, writer = await asyncio.wait_for(
                    asyncio.open_connection(info.host, info.api_port), timeout=5
                )
                writer.close()
                logger.info(f"Hyper-V VM {info.name} is ready")
                return True
            except (OSError, asyncio.TimeoutError):
                await asyncio.sleep(3)
        raise TimeoutError(f"Hyper-V VM {info.name} not reachable after {timeout}s")
