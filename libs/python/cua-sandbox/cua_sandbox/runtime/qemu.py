"""QEMU runtimes — VMs through the cua SDK's QEMU backend (cua-vmm).

Every mode boots Linux and Windows guests through the SDK: it finds or
provisions QEMU and UEFI firmware, picks the accelerator (KVM, HVF, WHPX,
TCG), forwards cua-spacesd (3211) plus ``Image.expose()`` ports, and keeps
a QMP socket for agentless control. Disks come from the pinned containerDisk
(``vm:<ref>``, pulled by the SDK) or from the local builder (``disk:<path>``:
``Image.from_file``, user layers, locally built Windows bases).

  QEMURuntime(mode="bare-metal") — QEMU on the host
  QEMURuntime(mode="docker")     — same SDK backend (the trycua/cua-qemu-*
                                   wrapper images ran computer-server and are gone)
  QEMURuntime(mode="wsl2")       — same SDK backend on Windows hosts

Kept on the legacy Python launcher (they need no spacesd): Android-x86
guests, OSWorld images, ISO installs, QMP-only transports and custom
``extra_args``. ``CUA_SANDBOX_LEGACY_QEMU=1`` forces the legacy launcher.
"""

from __future__ import annotations

import asyncio
import inspect
import json as _json
import logging
import os
import platform as _plat
import re
import shutil
import subprocess
from collections.abc import Callable
from contextvars import ContextVar
from pathlib import Path
from typing import TYPE_CHECKING, Any, Optional

from cua_sandbox import _qmp
from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._paths import cua_home, patched_or
from cua_sandbox._qemu_args import (
    NO_MONITOR,
    opt_value,
    vnc_args,
)
from cua_sandbox._qemu_args import win_to_wsl as _win_to_wsl
from cua_sandbox.disk_image import (
    QCOW2,
    AdmittedDisk,
    DiskImageRefused,
    admit,
    admit_iso,
)
from cua_sandbox.disk_image import read_header as _read_disk_header

if TYPE_CHECKING:
    from cua_sandbox.image import Image

import httpx
from cua_sandbox.image import Image
from cua_sandbox.runtime._qemu_process import (
    QemuProcesses,
    QemuProcessUnverified,
    WslQemuProcesses,
)
from cua_sandbox.runtime.base import Runtime, RuntimeInfo
from cua_sandbox.runtime.images import DEFAULT_API_PORT, SPACESD_PORT
from cua_sandbox.runtime.native import NativeRuntime, is_native_state
from cua_sandbox.runtime.qemu_installer import normalize_qemu_arch

QEMU_VNC_PORT = 8006

logger = logging.getLogger(__name__)

# ── Storage directory for QEMU disk images ──────────────────────────────────

#: Import-time default; use :func:`_qemu_storage_root`.
QEMU_STORAGE_ROOT = cua_home() / "cua-sandbox" / "qemu-storage"
_QEMU_STORAGE_ROOT_DEFAULT = QEMU_STORAGE_ROOT


def _qemu_storage_root() -> Path:
    return patched_or(QEMU_STORAGE_ROOT, _QEMU_STORAGE_ROOT_DEFAULT, "cua-sandbox", "qemu-storage")


async def _qmp_command(
    host: str, port: int, command: str, arguments: Optional[dict] = None
) -> dict:
    """Send a single QMP command and return the response."""
    reader, writer = await _qmp.open_port(host, port)
    try:
        await _qmp.read_greeting(reader, writer, timeout=5)
        # Negotiate capabilities
        writer.write(b'{"execute":"qmp_capabilities"}\n')
        await writer.drain()
        await asyncio.wait_for(reader.readline(), timeout=5)
        # Send command
        msg: dict = {"execute": command}
        if arguments:
            msg["arguments"] = arguments
        writer.write((_json.dumps(msg) + "\n").encode())
        await writer.drain()
        raw = await asyncio.wait_for(reader.readline(), timeout=30)
        return _json.loads(raw)
    finally:
        writer.close()
        try:
            await writer.wait_closed()
        except Exception:
            pass


def _legacy_forced() -> bool:
    return os.environ.get("CUA_SANDBOX_LEGACY_QEMU", "").lower() in ("1", "true", "yes")


_active_session_overlay: ContextVar[
    Optional[tuple[NativeQEMURuntime, str, list[Optional[Path]]]]
] = ContextVar("_active_session_overlay", default=None)


def _unlink_session_disk(session_disk: Path, *, label: str = "session disk") -> None:
    """Delete a single tracked session file, logging any OS error."""
    try:
        session_disk.unlink(missing_ok=True)
        logger.info(f"Removed {label}: {session_disk}")
    except OSError as exc:
        logger.warning(f"Could not remove {label} {session_disk}: {exc}")


def _remove_session_disk(
    session_disks: dict[str, Path],
    name: str,
    retired_disks: Optional[dict[str, set[Path]]] = None,
    session_sidecars: Optional[dict[Path, Path]] = None,
) -> None:
    """Delete the overlay(s) and owned sidecar(s) recorded for ``name``, if any."""
    paths: list[Path] = []
    session_disk = session_disks.pop(name, None)
    if session_disk is not None:
        paths.append(session_disk)
    if retired_disks is not None:
        paths.extend(retired_disks.pop(name, ()))
    for path in paths:
        sidecar = session_sidecars.pop(path, None) if session_sidecars is not None else None
        _unlink_session_disk(path)
        if sidecar is not None:
            _unlink_session_disk(sidecar, label="session sidecar")


def _commit_session_disk(
    session_disks: dict[str, Path],
    name: str,
    created_overlay: Optional[Path],
    retired_disks: Optional[dict[str, set[Path]]] = None,
    *,
    session_sidecars: Optional[dict[Path, Path]] = None,
    created_sidecar: Optional[Path] = None,
) -> None:
    """Record ``created_overlay`` (and optional sidecar) for ``name`` after start completes."""
    if created_overlay is None:
        previous = session_disks.pop(name, None)
        if session_sidecars is not None:
            if previous is not None:
                session_sidecars.pop(previous, None)
            if retired_disks is not None:
                for retired in retired_disks.get(name, ()):
                    session_sidecars.pop(retired, None)
        if retired_disks is not None:
            retired_disks.pop(name, None)
        return
    previous = session_disks.get(name)
    if previous is not None and previous != created_overlay and retired_disks is not None:
        retired_disks.setdefault(name, set()).add(previous)
    if retired_disks is not None and name in retired_disks:
        retired_disks[name].discard(created_overlay)
        if not retired_disks[name]:
            retired_disks.pop(name, None)
    session_disks[name] = created_overlay
    if session_sidecars is not None:
        if created_sidecar is not None:
            session_sidecars[created_overlay] = created_sidecar
        else:
            session_sidecars.pop(created_overlay, None)


def _release_session_disk(
    session_disks: dict[str, Path],
    name: str,
    created_overlay: Optional[Path],
    retired_disks: Optional[dict[str, set[Path]]] = None,
    *,
    session_sidecars: Optional[dict[Path, Path]] = None,
    created_sidecar: Optional[Path] = None,
) -> None:
    """Remove only the overlay (and optional sidecar) owned by a failed ``start()`` call."""
    if created_overlay is None:
        if created_sidecar is not None:
            _unlink_session_disk(created_sidecar, label="session sidecar")
        return
    removed = False
    if session_disks.get(name) == created_overlay:
        session_disks.pop(name, None)
        removed = True
    if retired_disks is not None and name in retired_disks:
        if created_overlay in retired_disks[name]:
            retired_disks[name].discard(created_overlay)
            removed = True
        if not retired_disks[name]:
            retired_disks.pop(name, None)
    if session_sidecars is not None and (
        removed
        or (
            created_sidecar is not None and session_sidecars.get(created_overlay) == created_sidecar
        )
    ):
        session_sidecars.pop(created_overlay, None)
    _unlink_session_disk(created_overlay)
    if created_sidecar is not None:
        _unlink_session_disk(created_sidecar, label="session sidecar")


def _owned_overlay_path(
    overlay: Optional[Path], caller_disk: Optional[str | Path] = None
) -> Optional[Path]:
    """Return the normalized overlay path when ``overlay`` is distinct from ``caller_disk``."""
    if overlay is None:
        return None
    overlay_path = Path(os.path.abspath(overlay))
    caller_path = Path(os.path.abspath(caller_disk)) if caller_disk else None
    if caller_path is not None:
        if overlay_path == caller_path:
            return None
        try:
            if not overlay_path.is_symlink() and os.path.samefile(overlay_path, caller_path):
                return None
        except OSError:
            pass
    return overlay_path


def _get_native_runtime(owner: Any) -> NativeQEMURuntime:
    """Return the cached ``NativeQEMURuntime`` for a QEMU wrapper runtime."""
    native = getattr(owner, "_native", None)
    if native is None:
        native = NativeQEMURuntime(
            cpus=owner.cpu_count,
            memory_mb=owner.memory_mb,
            server_port=getattr(owner, "server_port", None),
        )
        owner._native = native
    return native


def _is_native_vm(owner: Any, name: str) -> bool:
    """Return True when ``name`` is managed by the SDK-backed native QEMU runtime."""
    from cua_sandbox import sandbox_state

    if name in getattr(owner, "_native_names", set()):
        return True
    if (
        name in getattr(owner, "_legacy_names", set())
        or name in getattr(owner, "_session_disks", {})
        or name in getattr(owner, "_processes", {})
    ):
        return False
    return is_native_state(sandbox_state.load(name))


def _set_vm_backend(owner: Any, name: str, *, native: bool) -> None:
    """Record whether ``name`` was last started on the native or legacy backend."""
    native_names = getattr(owner, "_native_names", set())
    legacy_names = getattr(owner, "_legacy_names", set())
    if native:
        owner._native_names = native_names | {name}
        owner._legacy_names = legacy_names - {name}
    else:
        owner._native_names = native_names - {name}
        owner._legacy_names = legacy_names | {name}


def _remove_native_session_disk(owner: Any, name: str) -> None:
    """Delete any tracked overlay(s) and ephemeral flag for ``name`` on the cached native runtime."""
    native = getattr(owner, "_native", None)
    if native is not None:
        native._remove_session_disk(name)
        native._ephemeral_by_name.pop(name, None)


def _clear_legacy_tracking(owner: Any, name: str) -> None:
    """Remove tracked legacy overlays/sidecars and any stale native overlay for ``name``."""
    owner._remove_session_disk(name)
    _remove_native_session_disk(owner, name)
    owner._legacy_names = getattr(owner, "_legacy_names", set()) - {name}


def _close_process(proc: subprocess.Popen) -> None:
    """Terminate *proc* if still running and close its standard streams."""
    try:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    pass
    except OSError as exc:
        logger.warning(f"Failed to terminate QEMU process: {exc}")
    finally:
        for stream in (
            getattr(proc, "stdin", None),
            getattr(proc, "stdout", None),
            getattr(proc, "stderr", None),
        ):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def _stop_failed_launch(processes: QemuProcesses, name: str, pidfile: str) -> bool:
    """Stop a daemonized VM whose start failed. False when it may still run, and
    then its disks have to stay."""
    try:
        processes.stop_launch(name, pidfile)
        return True
    except QemuProcessUnverified as exc:
        logger.error(f"Could not stop QEMU VM {name}: {exc}")
        return False


class NativeQEMURuntime(NativeRuntime):
    """Linux/Windows VMs on the SDK's QEMU backend."""

    runtime_type = "qemu"
    env_ready_timeout = 600.0

    def __init__(self, **kwargs) -> None:
        super().__init__(**kwargs)
        self._session_disks: dict[str, Path] = {}
        self._retired_session_disks: dict[str, set[Path]] = {}

    async def start(self, image: Image, name: str, **opts: Any) -> RuntimeInfo:
        created: list[Optional[Path]] = [None]
        token = _active_session_overlay.set((self, name, created))
        try:
            info = await super().start(image, name, **opts)
        except BaseException:
            _release_session_disk(
                self._session_disks, name, created[0], self._retired_session_disks
            )
            raise
        finally:
            _active_session_overlay.reset(token)
        _commit_session_disk(self._session_disks, name, created[0], self._retired_session_disks)
        return info

    async def _image_ref(self, image: Image, name: str, **opts) -> str:
        from cua_sandbox.builder.build import create_session_disk, has_build_work
        from cua_sandbox.image import registry_image

        active = _active_session_overlay.get()
        active_slot = (
            active[2] if active is not None and active[0] is self and active[1] == name else None
        )

        def _record(created_overlay: Optional[Path]) -> None:
            if active_slot is not None:
                active_slot[0] = created_overlay
            else:
                _commit_session_disk(
                    self._session_disks, name, created_overlay, self._retired_session_disks
                )

        validate_sandbox_name(name)
        disk = opts.get("disk_path") or image._disk_path
        ref = registry_image(image)
        if disk and not has_build_work(image):
            admitted = _admit_boot_disk(disk)
            _record(None)
            return f"disk:{admitted.path}"
        if ref is not None and not disk:
            # The SDK pulls the pinned containerDisk.
            # NativeRuntime checks spacesd and applies VM layers after boot.
            _record(None)
            return f"vm:{ref}"
        session = await create_session_disk(image, name, base_disk=Path(disk) if disk else None)
        _record(_owned_overlay_path(Path(session), disk))
        return f"disk:{session}"

    def _remove_session_disk(self, name: str) -> None:
        """Delete the overlay this runtime created for ``name``, if any."""
        _remove_session_disk(self._session_disks, name, self._retired_session_disks)

    async def delete(self, name: str) -> None:
        try:
            await super().delete(name)
        finally:
            self._remove_session_disk(name)


def _admit_boot_disk(disk: str | Path) -> AdmittedDisk:
    from cua_sandbox.builder.overlay import admit_boot_disk

    return admit_boot_disk(disk)


def _native_eligible(
    image: Image, opts: dict, *, use_qmp: bool = False, extra: bool = False
) -> bool:
    disk = opts.get("disk_path") or image._disk_path
    return (
        not _legacy_forced()
        and image.os_type in ("linux", "windows")
        and image._agent_type != "osworld"
        and not use_qmp
        and not extra
        and not (disk and Path(disk).suffix.lower() == ".iso")
    )


class QEMUDockerRuntime(NativeQEMURuntime):
    """``QEMURuntime(mode="docker")``: kept for compatibility.

    The trycua/cua-qemu-* wrapper images drove their guest through
    computer-server, which is gone; Linux and Windows guests now boot on the
    SDK's QEMU backend (the SDK provisions QEMU itself). Android guests use
    :class:`~cua_sandbox.runtime.AndroidEmulatorRuntime` or bare-metal QEMU.
    """

    def __init__(
        self,
        *,
        api_port: int = DEFAULT_API_PORT,
        vnc_port: int = QEMU_VNC_PORT,
        ephemeral: bool = True,
        storage_dir: Optional[str | Path] = None,
        memory_mb: int = 8192,
        cpu_count: int = 4,
    ):
        super().__init__(ephemeral=ephemeral, cpus=cpu_count, memory_mb=memory_mb)
        self.api_port = api_port
        self.vnc_port = vnc_port
        self._storage_dir = Path(storage_dir) if storage_dir else None

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        if image.os_type == "android":
            raise NotImplementedError(
                "Docker-wrapped QEMU Android images ran computer-server and were removed; "
                "use AndroidEmulatorRuntime() or QEMURuntime(mode='bare-metal') with an "
                "Android-x86 disk"
            )
        opts.pop("boot_timeout", None)
        return await super().start(image, name, **opts)


# UEFI firmware for Windows guests, as (code, vars-template) pairs. The two halves
# are sized to match each other, so they are always taken from the same entry — a
# 4 MB OVMF build paired with a 2 MB varstore leaves the guest unable to boot.
# Paths are relative to the bundled QEMU directory, or absolute for system installs.
_UEFI_FIRMWARE_CANDIDATES: list[tuple[str, str]] = [
    ("share/edk2-x86_64-code.fd", "share/edk2-i386-vars.fd"),
    ("/usr/share/OVMF/OVMF_CODE_4M.fd", "/usr/share/OVMF/OVMF_VARS_4M.fd"),
    ("/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/OVMF/OVMF_VARS.fd"),
    ("/usr/share/qemu/edk2-x86_64-code.fd", "/usr/share/qemu/edk2-i386-vars.fd"),
]

# UEFI firmware for aarch64 guests, in the order cua-vmm searches (firmware.rs).
# Relative paths are tried against the QEMU prefix (<bin>/..) and then against the
# directory of the binary. No vars template means the firmware boots with -bios.
_AARCH64_UEFI_FIRMWARE_CANDIDATES: list[tuple[str, str]] = [
    ("share/qemu/edk2-aarch64-code.fd", "share/qemu/edk2-arm-vars.fd"),
    ("share/edk2-aarch64-code.fd", "share/edk2-arm-vars.fd"),
    ("/usr/share/AAVMF/AAVMF_CODE.fd", "/usr/share/AAVMF/AAVMF_VARS.fd"),
    ("/usr/share/qemu/edk2-aarch64-code.fd", "/usr/share/qemu/edk2-arm-vars.fd"),
    (
        "/usr/share/edk2/aarch64/QEMU_EFI-pflash.raw",
        "/usr/share/edk2/aarch64/vars-template-pflash.raw",
    ),
    ("/usr/share/qemu-efi-aarch64/QEMU_EFI.fd", ""),
]


def _netdev(forwards: str, *, restrict: bool = False) -> str:
    """The ``-netdev`` value: user-mode NAT with ``forwards`` (``hostfwd=...``).

    The guest has outbound network unless ``restrict`` (``network="none"``),
    which adds ``restrict=on``: slirp then drops guest-initiated traffic but
    still serves the host forwards the SDK talks to the guest through.
    """
    return f"user,id=net0,{'restrict=on,' if restrict else ''}{forwards}"


def _find_free_vnc_display(start: int = 0, span: int = 64) -> int:
    """Return a VNC display number whose TCP port (5900+N) is free.

    QEMU exits with "Failed to find an available port" when the display is taken,
    so a fixed default makes the second concurrent local sandbox on a host die.
    """
    import socket

    for display in range(start, start + span):
        # No SO_REUSEADDR here on purpose: it would let this probe bind a port a
        # running VM already listens on, which is exactly what we are testing for.
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            try:
                s.bind(("127.0.0.1", 5900 + display))
            except OSError:
                continue
            return display
    return start


def _accel_args(
    arch: str, *, enable: bool = True, allow_whpx: bool = True
) -> tuple[bool, list[str]]:
    """Return (hardware accelerated, QEMU accelerator flags) for a guest of *arch*.

    HVF, KVM and WHPX only virtualise the host's own architecture; every other
    guest runs under TCG.
    """
    from cua_sandbox.runtime.compat import _has_kvm

    host_machines = {"aarch64": ("arm64", "aarch64"), "x86_64": ("x86_64", "amd64")}
    if enable and _plat.machine().lower() in host_machines.get(arch, ()):
        system = _plat.system()
        if system == "Darwin":
            return True, ["-accel", "hvf"]
        if system == "Windows":
            if allow_whpx:
                return True, ["-accel", "whpx"]
        elif _has_kvm():
            return True, ["-enable-kvm"]
        else:
            logger.warning("/dev/kvm is missing or not accessible; using slow TCG emulation")
    return False, ["-accel", "tcg"]


def _machine_args(arch: str, hw_accel: bool) -> list[str]:
    """The ``-machine`` and ``-cpu`` flags for a guest of *arch* (as cua-vmm's args.rs)."""
    if arch == "aarch64":
        return ["-machine", "virt", "-cpu", "host" if hw_accel else "max"]
    return ["-machine", "q35,smm=off", "-cpu", "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt"]


def _aarch64_device_args(
    disk_path: str | Path, disk_fmt: str, *, os_type: str, iso_path: Optional[str] = None
) -> list[str]:
    """Disk, display, input and install ISO for the ``virt`` machine (as cua-vmm's args.rs).

    ``virt`` has no IDE, VGA or PS/2: without these devices VNC shows nothing and
    takes no input, and ``-cdrom`` has no bus. Windows has no inbox virtio drivers,
    so it gets NVMe, ramfb and a USB CD.
    """
    windows = os_type == "windows"
    args = ["-drive", f"file={opt_value(disk_path)},if=none,id=disk0,format={disk_fmt}"]
    if windows:
        args += ["-device", "nvme,drive=disk0,serial=cua-disk0,bootindex=1", "-device", "ramfb"]
    else:
        args += [
            "-device",
            "virtio-blk-pci,drive=disk0,bootindex=1",
            "-device",
            "virtio-gpu-pci",
            "-device",
            "virtio-rng-pci",
        ]
    args += ["-device", "qemu-xhci,id=xhci", "-device", "usb-kbd", "-device", "usb-tablet"]
    if iso_path:
        args += [
            "-drive",
            f"file={opt_value(iso_path)},if=none,id=cd0,format=raw,readonly=on,media=cdrom",
        ]
        if windows:
            args += ["-device", "usb-storage,drive=cd0,bus=xhci.0,bootindex=0"]
        else:
            args += [
                "-device",
                "virtio-scsi-pci,id=scsi0",
                "-device",
                "scsi-cd,drive=cd0,bootindex=0",
            ]
    return args


def _require_aarch64_firmware(qemu_dir: Path) -> tuple[Path, Optional[Path]]:
    """Locate aarch64 UEFI firmware; ``virt`` has no built-in BIOS to fall back to."""
    code, vars_template = _locate_uefi_firmware(qemu_dir, "aarch64")
    if code is None:
        raise RuntimeError(
            "No UEFI firmware for aarch64 guests was found, and they cannot boot without it. "
            "Install it:\n"
            "  Debian/Ubuntu:  sudo apt install qemu-efi-aarch64\n"
            "  Fedora/RHEL:    sudo dnf install edk2-aarch64\n"
            "  macOS:          brew install qemu"
        )
    return code, vars_template


def _aarch64_firmware_args(code: Path, efivars: Optional[Path]) -> list[str]:
    """Firmware flags: a pflash pair, or ``-bios`` when there is no variable store."""
    if efivars is None:
        return ["-bios", str(code)]
    return [
        "-drive",
        f"if=pflash,format=raw,unit=0,readonly=on,file={opt_value(code)}",
        "-drive",
        f"if=pflash,format=qcow2,unit=1,file={opt_value(efivars)}",
    ]


def _admit_qcow2_efivars(efivars: Path) -> Path:
    """The variable store is opened as qcow2, so its header is checked as well."""
    disk = admit(efivars)
    if disk.format != QCOW2:
        raise DiskImageRefused(disk.path, "it is a UEFI variable store but not a qcow2")
    return disk.path


def _create_qcow2_efivars(template: Path, efivars: Path) -> None:
    """Create an aarch64 variable store. qcow2, because savevm refuses writable raw pflash."""
    from cua_sandbox.builder.overlay import _qemu_img

    result = subprocess.run(
        [_qemu_img(), "convert", "-f", "raw", "-O", "qcow2", str(template), str(efivars)],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        efivars.unlink(missing_ok=True)
        raise RuntimeError(f"Could not create the UEFI variable store: {result.stderr}")


def _locate_uefi_firmware(
    qemu_dir: Path, arch: str = "x86_64"
) -> tuple[Optional[Path], Optional[Path]]:
    """Return the first (UEFI code, matching vars template) pair present on this host."""
    if arch == "aarch64":
        for code_name, vars_name in _AARCH64_UEFI_FIRMWARE_CANDIDATES:
            # Joining an absolute candidate onto a prefix yields the candidate itself.
            for prefix in (qemu_dir.parent, qemu_dir):
                code = prefix / code_name
                if code.exists():
                    template = prefix / vars_name if vars_name else None
                    return code, template if template and template.exists() else None
        return None, None
    for code_name, vars_name in _UEFI_FIRMWARE_CANDIDATES:
        code = Path(code_name) if code_name.startswith("/") else qemu_dir / code_name
        if not code.exists():
            continue
        template = Path(vars_name) if vars_name.startswith("/") else qemu_dir / vars_name
        return code, template if template.exists() else None
    return None, None


def _locate_uefi_firmware_in(exists: Callable[[str], bool]) -> tuple[Optional[str], Optional[str]]:
    """Same lookup as :func:`_locate_uefi_firmware`, for a guest filesystem like WSL.

    Only the absolute candidates apply — a WSL distro has its own /usr/share, and the
    Windows-side bundled QEMU directory is not on its path.
    """
    for code_name, vars_name in _UEFI_FIRMWARE_CANDIDATES:
        if not code_name.startswith("/") or not exists(code_name):
            continue
        return code_name, vars_name if exists(vars_name) else None
    return None, None


class QEMUBaremetalRuntime(Runtime):
    """Bare-metal QEMU — launches qemu-system-* directly on the host.

    Requires:
      - qemu-system-x86_64 (or qemu-system-aarch64) on PATH
      - A disk image (self-contained qcow2, or raw) with computer-server pre-installed,
        provided via Image.from_file('/path/to/disk.qcow2')
    """

    def __init__(
        self,
        *,
        api_port: int = DEFAULT_API_PORT,
        vnc_display: int = 0,
        memory_mb: int = 4096,
        cpu_count: int = 2,
        arch: str = "x86_64",
        qmp_port: int = 4444,
        use_qmp_transport: bool = False,
        extra_args: Optional[list[str]] = None,
        use_sdk: Optional[bool] = None,
    ):
        """``use_sdk=False`` keeps the legacy in-process launcher, which boots
        the given disk in place (the image builder needs that: the SDK always
        puts an instance overlay on top of the disk).

        ``qmp_port`` is unused and kept for compatibility: QMP listens on a
        private UNIX socket, never on TCP, where the guest could reach it."""
        self.api_port = api_port
        self.vnc_display = vnc_display
        self.memory_mb = memory_mb
        self.cpu_count = cpu_count
        self.arch: str = normalize_qemu_arch(arch)
        self.qmp_port = qmp_port
        self.use_qmp_transport = use_qmp_transport
        self.extra_args = extra_args or []
        self.use_sdk = use_sdk
        self._processes: dict[str, subprocess.Popen] = {}
        # Overlays this runtime created for ephemeral VMs, the only disks it may delete.
        self._session_disks: dict[str, Path] = {}
        self._retired_session_disks: dict[str, set[Path]] = {}
        self._session_sidecars: dict[Path, Path] = {}
        self._native: Optional[NativeQEMURuntime] = None
        self._native_names: set[str] = set()
        self._legacy_names: set[str] = set()

    def _qemu_processes(self) -> QemuProcesses:
        """The QEMU processes launched on this host, also by other runtimes."""
        return QemuProcesses(_qemu_storage_root())

    def _qemu_bin(self) -> str:
        from cua_sandbox.runtime.qemu_installer import qemu_bin

        return qemu_bin(self.arch)

    @staticmethod
    def _create_disk_for_iso(name: str, size_gb: int = 32) -> Path:
        """Create a qcow2 disk image for ISO-based installations.

        The disk is stored alongside other QEMU storage and reused across sessions.
        """
        disk_dir = _qemu_storage_root() / validate_sandbox_name(name)
        disk_dir.mkdir(parents=True, exist_ok=True)
        disk_path = disk_dir / "disk.qcow2"
        if not disk_path.exists():
            result = subprocess.run(
                ["qemu-img", "create", "-f", "qcow2", str(disk_path.absolute()), f"{size_gb}G"],
                capture_output=True,
                text=True,
            )
            if result.returncode != 0:
                raise RuntimeError(f"qemu-img create failed: {result.stderr}")
        return disk_path

    def _check_arch(self, image: Image) -> None:
        """Refuse guests this launcher has no machine definition for."""
        supported = ("x86_64",) if image.os_type == "android" else ("x86_64", "aarch64")
        if self.arch not in supported:
            raise ValueError(
                f"Bare-metal QEMU cannot boot {image.os_type} guests with arch={self.arch!r}; "
                f"supported: {', '.join(supported)}"
            )

    def _native_runtime(self) -> NativeQEMURuntime:
        return _get_native_runtime(self)

    def _is_native(self, name: str) -> bool:
        return _is_native_vm(self, name)

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        ephemeral = opts.pop("ephemeral", True)
        validate_sandbox_name(name)

        if self.use_sdk is not False and _native_eligible(
            image, opts, use_qmp=self.use_qmp_transport, extra=bool(self.extra_args)
        ):
            native = self._native_runtime()
            info = await native.start(image, name, ephemeral=ephemeral, **opts)
            _set_vm_backend(self, name, native=True)
            return info

        self._check_arch(image)

        # The SDK-backed path above takes the readiness budget; this one waits
        # on its own timeouts.
        opts.pop("ready_timeout", None)

        # Guest egress is on by default (slirp NAT, like a Docker container);
        # network="none" adds restrict=on, which keeps the loopback forwards.
        restrict = opts.pop("network", None) == "none"

        from cua_sandbox.builder.build import create_session_disk, has_build_work

        # If image has build work or no direct disk path, use the builder to resolve
        overlay: Optional[Path] = None
        caller_disk: Optional[Path] = None
        if not opts.get("disk_path") and not image._disk_path and image.kind == "vm":
            overlay = await create_session_disk(image, name)
            disk_path = str(overlay)
        elif has_build_work(image) and (image._disk_path or opts.get("disk_path")):
            # Has a base disk AND user layers/env/files — build user image + session overlay
            caller_disk = Path(opts.get("disk_path") or image._disk_path)
            overlay = await create_session_disk(image, name, base_disk=caller_disk)
            disk_path = str(overlay)
        else:
            disk_path = opts.get("disk_path") or image._disk_path

        created_overlay = _owned_overlay_path(overlay, caller_disk) if ephemeral else None
        created_efivars: Optional[Path] = None

        proc: Optional[subprocess.Popen] = None
        daemonized = False
        processes = self._qemu_processes()
        pidfile = ""
        qmp_port: Optional[int] = None
        try:
            if not disk_path:
                raise ValueError(
                    "Bare-metal QEMU requires a disk image path. "
                    "Use Image.from_file('/path/to/disk.qcow2') or pass disk_path='...'"
                )

            # Handle ISO files - create a qcow2 disk and boot from ISO as CD-ROM
            self._iso_path: Optional[str] = None
            if Path(disk_path).suffix.lower() == ".iso":
                self._iso_path = str(admit_iso(disk_path).path)
                disk_path = str(self._create_disk_for_iso(name, opts.get("disk_size_gb", 32)))
                logger.info(f"Created qcow2 disk for ISO install: {disk_path}")

            from cua_sandbox.runtime.docker import _find_free_port

            memory = opts.get("memory_mb", self.memory_mb)
            cpus = opts.get("cpu_count", self.cpu_count)
            # VNC needs a free port, the same way the API port does - the class
            # default is only a starting point. Two concurrent local sandboxes
            # would otherwise both claim :0 and the second dies.
            vnc_display = _find_free_vnc_display(opts.get("vnc_display", self.vnc_display))
            hostfwd_port = int(opts.get("api_port") or _find_free_port(self.api_port))
            enable_kvm = opts.get("enable_kvm", True)

            # Guest agent port: the OSWorld Flask server, else cua-spacesd.
            guest_port = 5000 if image._agent_type == "osworld" else SPACESD_PORT

            # Image.expose() ports. Without these the port is silently unreachable
            # from the host: the guest listens, nothing forwards, and nothing errors.
            exposed_ports: dict = {}
            extra_hostfwd = ""
            for exposed in dict.fromkeys(int(port) for port in image._ports):
                if exposed == guest_port:
                    # already forwarded as the guest agent port
                    exposed_ports[exposed] = hostfwd_port
                    continue
                host_port = _find_free_port(exposed)
                while host_port in exposed_ports.values() or host_port == hostfwd_port:
                    host_port = _find_free_port(host_port + 1)
                exposed_ports[exposed] = host_port
                extra_hostfwd += f",hostfwd=tcp:127.0.0.1:{host_port}-:{exposed}"
            if exposed_ports:
                logger.info(f"Forwarding exposed ports (guest -> host): {exposed_ports}")

            # The header decides the format; QEMU opens exactly the file checked.
            disk = _admit_boot_disk(disk_path)

            # Locate UEFI firmware: every aarch64 guest needs it, and x86_64 Windows
            qemu_dir = Path(self._qemu_bin()).parent
            is_aarch64 = self.arch == "aarch64"
            if is_aarch64:
                ovmf_code, vars_template = _require_aarch64_firmware(qemu_dir)
            elif image.os_type == "windows":
                ovmf_code, vars_template = _locate_uefi_firmware(qemu_dir)
            else:
                ovmf_code, vars_template = None, None
            # aarch64 firmware without a vars template boots with -bios
            needs_efivars = ovmf_code and not (is_aarch64 and vars_template is None)

            # EFI vars - one pflash file per VM, named after its disk. A single shared
            # sessions/efivars.fd would be mapped writable into every concurrent UEFI
            # guest at once, so they would clobber each other's boot variables.
            efivars = Path(disk_path).with_suffix(".efivars.fd")
            if needs_efivars and not efivars.exists() and not efivars.is_symlink():
                if (
                    created_overlay is not None
                    and Path(os.path.abspath(disk_path)) == created_overlay
                ):
                    created_efivars = Path(os.path.abspath(efivars))
                if is_aarch64 and vars_template is not None:
                    _create_qcow2_efivars(vars_template, efivars)
                elif vars_template is not None:
                    shutil.copy2(vars_template, efivars)
                else:
                    efivars.write_bytes(b"\x00" * (256 * 1024))
            if is_aarch64 and needs_efivars:
                efivars = _admit_qcow2_efivars(efivars)

            # QMP - always enabled for VM management (suspend/resume)
            qmp_port, qmp_socket = _qmp.allocate(name, _find_free_port)

            # Build QEMU command - Android gets different machine/device config
            is_android = image.os_type == "android"

            if is_android:
                cmd = self._build_android_cmd(
                    name,
                    str(disk.path),
                    disk.format,
                    memory,
                    cpus,
                    hostfwd_port,
                    vnc_display,
                    enable_kvm,
                    qmp_socket,
                    restrict=restrict,
                )
            else:
                # WHPX has MMIO bugs with OVMF pflash - use TCG for UEFI VMs
                hw_accel, accel_args = _accel_args(
                    self.arch, enable=enable_kvm, allow_whpx=not ovmf_code
                )
                cmd = [
                    self._qemu_bin(),
                    "-name",
                    name,
                    *_machine_args(self.arch, hw_accel),
                    "-m",
                    str(memory),
                    "-smp",
                    str(cpus),
                ]

                if is_aarch64:
                    cmd += _aarch64_firmware_args(ovmf_code, efivars if needs_efivars else None)
                    cmd += _aarch64_device_args(
                        disk.path, disk.format, os_type=image.os_type, iso_path=self._iso_path
                    )
                elif ovmf_code:
                    cmd += [
                        "-drive",
                        f"if=pflash,format=raw,readonly=on,file={opt_value(ovmf_code)}",
                        "-drive",
                        f"if=pflash,format=raw,file={opt_value(efivars.absolute())}",
                    ]

                if not is_aarch64:
                    cmd += [
                        "-drive",
                        f"file={opt_value(disk.path)},format={disk.format},if=virtio",
                    ]

                cmd += [
                    "-netdev",
                    _netdev(
                        f"hostfwd=tcp:127.0.0.1:{hostfwd_port}-:{guest_port}{extra_hostfwd}",
                        restrict=restrict,
                    ),
                    "-device",
                    "virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01",
                    *vnc_args(vnc_display),
                    *NO_MONITOR,
                ]

                # -daemonize not supported on Windows
                if _plat.system() != "Windows":
                    cmd.append("-daemonize")

                cmd += accel_args

                cmd += _qmp.qmp_args(qmp_socket)

            # Attach ISO as CD-ROM if booting from an ISO file (aarch64 attached it above)
            if self._iso_path and not is_aarch64:
                # What -cdrom does, but without letting QEMU guess the format.
                cmd += [
                    "-drive",
                    f"file={opt_value(self._iso_path)},if=ide,index=2,media=cdrom,"
                    "format=raw,readonly=on",
                    "-boot",
                    "d",
                ]

            pidfile = processes.new_pidfile(name)
            cmd += ["-pidfile", pidfile]
            cmd.extend(self.extra_args)

            logger.info(f"Starting bare-metal QEMU: {' '.join(cmd)}")
            if "-daemonize" in cmd:
                # daemonize mode: QEMU forks to background and parent exits immediately
                result = subprocess.run(cmd, capture_output=True, text=True)
                if result.returncode != 0:
                    raise RuntimeError(f"QEMU launch failed: {result.stderr}")
                daemonized = True
            else:
                # Popen mode: keep reference to the process (Windows, or when -daemonize removed)
                proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                import time

                time.sleep(2)
                if proc.poll() is not None:
                    stderr = proc.stderr.read().decode() if proc.stderr else ""
                    raise RuntimeError(f"QEMU launch failed (exit {proc.returncode}): {stderr}")

            use_qmp = is_android or self.use_qmp_transport
            info = RuntimeInfo(
                host="localhost",
                api_port=hostfwd_port,
                exposed_ports=exposed_ports or None,
                vnc_port=5900 + vnc_display,
                name=name,
                qmp_port=qmp_port if use_qmp else None,
                environment=image.os_type if use_qmp else None,
                agent_type=image._agent_type,
                guest_server_port=guest_port if not is_android else 8000,
            )

            # For ISO boots, send Enter key via QMP to skip GRUB countdown
            if self._iso_path and use_qmp:
                await self._send_boot_key(info)

            # Windows and Android need much longer to boot (3-10 min)
            boot_timeout = 600 if image.os_type in ("windows", "android") else 120
            await self.is_ready(info, timeout=boot_timeout)

            if not ephemeral:
                from cua_sandbox import sandbox_state

                sandbox_state.save(
                    name,
                    runtime_type="qemu-baremetal",
                    image=image.to_dict(),
                    host="localhost",
                    api_port=hostfwd_port,
                    exposed_ports=exposed_ports or None,
                    vnc_port=5900 + vnc_display,
                    qmp_port=qmp_port,
                    disk_path=str(disk_path) if disk_path else None,
                    iso_path=str(self._iso_path) if self._iso_path else None,
                    os_type=image.os_type,
                    vnc_display=vnc_display,
                    memory_mb=memory,
                    cpu_count=cpus,
                    arch=self.arch,
                    network="none" if restrict else "default",
                    status="running",
                )

        except BaseException:
            if proc is not None:
                _close_process(proc)
            if not daemonized or _stop_failed_launch(processes, name, pidfile):
                if qmp_port is not None:
                    _qmp.release(qmp_port)
                _release_session_disk(
                    self._session_disks,
                    name,
                    created_overlay,
                    self._retired_session_disks,
                    session_sidecars=self._session_sidecars,
                    created_sidecar=created_efivars,
                )
            raise

        if proc is not None:
            self._processes[name] = proc
        _commit_session_disk(
            self._session_disks,
            name,
            created_overlay,
            self._retired_session_disks,
            session_sidecars=self._session_sidecars,
            created_sidecar=created_efivars,
        )
        _set_vm_backend(self, name, native=False)
        return info

    async def _send_boot_key(self, info: RuntimeInfo) -> None:
        """Send Enter key via QMP repeatedly to skip GRUB/bootloader countdown.

        GRUB may not be ready immediately after QEMU starts (especially with TCG),
        so we send Enter multiple times over several seconds to ensure it lands.
        """

        for attempt in range(15):
            try:
                reader, writer = await _qmp.open_port(info.host, info.qmp_port)
                try:
                    await _qmp.read_greeting(reader, writer, timeout=3)
                    writer.write(b'{"execute":"qmp_capabilities"}\n')
                    await writer.drain()
                    await asyncio.wait_for(reader.readline(), timeout=3)
                    # Send Enter key several times with delays to catch GRUB at the right moment
                    for i in range(5):
                        writer.write(
                            b'{"execute":"send-key","arguments":{"keys":[{"type":"qcode","data":"ret"}]}}\n'
                        )
                        await writer.drain()
                        await asyncio.wait_for(reader.readline(), timeout=3)
                        await asyncio.sleep(2)
                finally:
                    writer.close()
                await writer.wait_closed()
                logger.info(f"Sent boot Enter keys to {info.name}")
                return
            except (ConnectionRefusedError, OSError, asyncio.TimeoutError):
                await asyncio.sleep(2)
        logger.warning(f"Could not send boot keys to {info.name}")

    def _build_android_cmd(
        self,
        name: str,
        disk_path: str,
        disk_fmt: str,
        memory: int,
        cpus: int,
        hostfwd_port: int,
        vnc_display: int,
        enable_kvm: bool,
        qmp_socket: str | Path,
        *,
        restrict: bool = False,
    ) -> list[str]:
        """Build QEMU command for Android x86_64 VM.

        Android-x86 boots from a disk image with GRUB, uses virtio for
        disk/net, and needs a GPU (virtio-gpu or std) for the display.
        Port-forwards host:hostfwd_port -> guest:8000 for the computer-server
        API, and host:5555 -> guest:5555 for ADB.
        """
        cmd = [
            self._qemu_bin(),
            "-name",
            name,
            "-machine",
            "q35,smm=off",
            "-m",
            str(memory),
            "-smp",
            str(cpus),
        ]

        # Android-x86 needs a newer CPU model under TCG on macOS
        hw_accel, accel_args = _accel_args(self.arch, enable=enable_kvm, allow_whpx=False)
        if hw_accel:
            cmd += ["-cpu", "host"]
        elif _plat.system() == "Darwin":
            cmd += ["-cpu", "max"]
        else:
            cmd += ["-cpu", "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt"]
        cmd += accel_args

        # Disk — Android-x86 image
        cmd += ["-drive", f"file={opt_value(disk_path)},format={disk_fmt},if=virtio"]

        # Networking — forward API (8000); ADB forwarded on api_port+1
        adb_port = hostfwd_port + 1
        cmd += [
            "-netdev",
            _netdev(
                f"hostfwd=tcp:127.0.0.1:{hostfwd_port}-:8000,"
                f"hostfwd=tcp:127.0.0.1:{adb_port}-:5555",
                restrict=restrict,
            ),
            "-device",
            "virtio-net-pci,netdev=net0",
        ]

        # Display — std VGA for broad compatibility (virtio-gpu hangs on Apple Silicon TCG)
        cmd += [
            "-vga",
            "std",
            *vnc_args(vnc_display),
            *NO_MONITOR,
            "-display",
            "none",
        ]

        # USB tablet for absolute pointer (touch input)
        cmd += ["-usb", "-device", "usb-tablet"]

        # QMP for direct VM control (mouse/keyboard/screenshot without guest agent)
        cmd += _qmp.qmp_args(qmp_socket)

        # Daemonize on Unix
        if _plat.system() != "Windows":
            cmd.append("-daemonize")

        return cmd

    def _remove_session_disk(self, name: str) -> None:
        """Delete the overlay and sidecar this runtime created for ``name``, if any."""
        _remove_session_disk(
            self._session_disks, name, self._retired_session_disks, self._session_sidecars
        )

    def _stop_daemonized(self, name: str) -> None:
        """Stop the QEMU processes launched for ``name``, whoever launched them.

        Raises :class:`QemuProcessUnverified` when one may still run."""
        self._qemu_processes().stop(name)

    async def stop(self, name: str) -> None:
        if self._is_native(name):
            try:
                await self._native_runtime().stop(name)
            finally:
                if name not in getattr(self, "_legacy_names", set()):
                    self._remove_session_disk(name)
            return
        proc = self._processes.get(name)

        def _cleanup_legacy() -> None:
            if proc is not None and self._processes.get(name) is proc:
                self._processes.pop(name, None)
            _clear_legacy_tracking(self, name)

        try:
            if proc is not None:
                _close_process(proc)
            # By pidfile: a daemonized VM, or one another process started.
            self._stop_daemonized(name)
            _qmp.release_sandbox(name)
        except QemuProcessUnverified:
            # QEMU may still use the disks; keep them, and stop() can be retried.
            raise
        except Exception:
            _cleanup_legacy()
            raise
        # Let non-Exception BaseException (e.g. KeyboardInterrupt) propagate without
        # unlinking files or dropping tracking while QEMU may still run, so a
        # subsequent stop() call can safely retry cleanup.

        _cleanup_legacy()

        from cua_sandbox import sandbox_state

        sandbox_state.delete(name)

    async def is_ready(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        if info.native is not None:
            return await self._native_runtime().is_ready(info, timeout)
        if info.qmp_port and not info.agent_type:
            return await self._is_ready_qmp(info, timeout)
        if info.agent_type != "osworld":
            # Daemon-agnostic: the QEMU process is up; the interfaces wait for
            # cua-spacesd themselves (and fall back to QMP/VNC without it).
            return True
        # OSWorld images serve their Flask agent; wait for its screenshot route.
        url = f"http://{info.host}:{info.api_port}/screenshot"
        deadline = asyncio.get_event_loop().time() + timeout
        async with httpx.AsyncClient(timeout=10) as client:
            while asyncio.get_event_loop().time() < deadline:
                try:
                    resp = await client.get(url)
                    if resp.status_code == 200:
                        logger.info(f"Bare-metal QEMU VM {info.name} is ready")
                        return True
                except (
                    httpx.ConnectError,
                    httpx.ReadTimeout,
                    httpx.ReadError,
                    httpx.RemoteProtocolError,
                    httpx.ConnectTimeout,
                ):
                    pass
                await asyncio.sleep(3)
        raise TimeoutError(f"Bare-metal QEMU VM {info.name} not ready after {timeout}s")

    async def suspend(self, name: str) -> None:
        """Save VM state via QMP savevm then quit QEMU."""
        from cua_sandbox import sandbox_state

        if self._is_native(name):
            await self._native_runtime().suspend(name)
            return
        qmp_port = _qmp.port_of_sandbox(name)
        if qmp_port is None:
            # Without a socket of ours, an older release started the VM, with QMP on
            # TCP. Only the state of a running VM names that port: any other number
            # may be someone else's port by now.
            state = sandbox_state.load(name) or {}
            qmp_port = state.get("qmp_port") if state.get("status") == "running" else None
        if not qmp_port:
            raise RuntimeError(f"Cannot suspend '{name}': no running QEMU to control")
        try:
            await _qmp_command("localhost", qmp_port, "stop")
            await _qmp_command("localhost", qmp_port, "savevm", {"name": "cua-snapshot"})
            await _qmp_command("localhost", qmp_port, "quit")
        except Exception as e:
            logger.warning(f"QMP savevm failed for {name}: {e}")
            raise
        # First the state: a released number is just a free TCP port.
        sandbox_state.update(name, qmp_port=None, status="suspended")
        _qmp.release_sandbox(name)

    async def resume(self, image: "Image", name: str, **opts) -> RuntimeInfo:
        """Relaunch QEMU with -loadvm to restore saved state."""
        from cua_sandbox import sandbox_state

        validate_sandbox_name(name)
        if self._is_native(name):
            return await self._native_runtime().resume(image, name, **opts)
        self._check_arch(image)
        state = sandbox_state.load(name)
        if state is None:
            raise ValueError(f"No state file found for sandbox '{name}'. Cannot resume.")

        # Reconstruct runtime params from state
        disk_path = state.get("disk_path")
        if not disk_path:
            raise ValueError(
                f"State for '{name}' has no disk_path — cannot resume bare-metal QEMU."
            )

        disk = _admit_boot_disk(disk_path)

        api_port = int(state.get("api_port", self.api_port))
        vnc_display = int(state.get("vnc_display", self.vnc_display))
        memory = state.get("memory_mb", self.memory_mb)
        cpus = state.get("cpu_count", self.cpu_count)

        # Rebuild minimal QEMU command with -loadvm
        qemu_binary = self._qemu_bin()
        hw_accel, accel_args = _accel_args(self.arch, allow_whpx=False)
        cmd = [
            qemu_binary,
            "-name",
            name,
            *_machine_args(self.arch, hw_accel),
            "-m",
            str(memory),
            "-smp",
            str(cpus),
        ]

        guest_port = SPACESD_PORT

        if self.arch == "aarch64":
            # The snapshot only loads into the machine start() built.
            code, vars_template = _require_aarch64_firmware(Path(qemu_binary).parent)
            efivars = Path(disk_path).with_suffix(".efivars.fd") if vars_template else None
            if efivars is not None and not efivars.exists():
                raise RuntimeError(
                    f"Cannot resume '{name}': its UEFI variable store {efivars} is missing."
                )
            if efivars is not None:
                efivars = _admit_qcow2_efivars(efivars)
            iso_path = state.get("iso_path")
            if iso_path:
                iso_path = str(admit_iso(iso_path).path)
            cmd += _aarch64_firmware_args(code, efivars)
            cmd += _aarch64_device_args(
                disk.path, disk.format, os_type=image.os_type, iso_path=iso_path
            )
        else:
            cmd += ["-drive", f"file={opt_value(disk.path)},format={disk.format},if=virtio"]

        cmd += [
            "-netdev",
            _netdev(
                f"hostfwd=tcp:127.0.0.1:{api_port}-:{guest_port}",
                restrict=state.get("network") == "none",
            ),
            "-device",
            "virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01",
            *vnc_args(vnc_display),
            *NO_MONITOR,
            "-pidfile",
            self._qemu_processes().new_pidfile(name),
            "-loadvm",
            "cua-snapshot",
        ]

        if _plat.system() != "Windows":
            cmd.append("-daemonize")

        cmd += accel_args

        from cua_sandbox.runtime.docker import _find_free_port

        qmp_port, qmp_socket = _qmp.allocate(name, _find_free_port)
        cmd += _qmp.qmp_args(qmp_socket)

        logger.info(f"Resuming bare-metal QEMU from snapshot: {' '.join(cmd)}")
        try:
            if "-daemonize" in cmd:
                result = subprocess.run(cmd, capture_output=True, text=True)
                if result.returncode != 0:
                    raise RuntimeError(f"QEMU resume failed: {result.stderr}")
            else:
                proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
                self._processes[name] = proc
                import time

                time.sleep(2)
                if proc.poll() is not None:
                    stderr = proc.stderr.read().decode() if proc.stderr else ""
                    raise RuntimeError(f"QEMU resume failed (exit {proc.returncode}): {stderr}")
        except Exception:
            # QEMU did not start. (An interrupt says nothing about it: stop() cleans up.)
            _qmp.release(qmp_port)
            raise

        info = RuntimeInfo(
            host="localhost",
            api_port=api_port,
            vnc_port=5900 + vnc_display,
            name=name,
        )
        await self.is_ready(info)
        sandbox_state.update(name, qmp_port=qmp_port, status="running")
        return info

    async def list(self) -> list[dict]:
        """List known bare-metal QEMU sandboxes from state files, checking if alive."""
        from cua_sandbox import sandbox_state

        states = [s for s in sandbox_state.list_all() if s.get("runtime_type") == "qemu-baremetal"]
        result = []
        for s in states:
            name = s["name"]
            status = s.get("status", "unknown")
            if status == "running":
                try:
                    alive = self._qemu_processes().alive(name)
                except (QemuProcessUnverified, ValueError) as exc:
                    logger.warning(f"Could not check QEMU VM {name}: {exc}")
                else:
                    if not alive:
                        status = "stopped"
                        sandbox_state.update(name, status="stopped")
            result.append(
                {
                    "name": name,
                    "status": status,
                    "runtime_type": "qemu-baremetal",
                    "os_type": s.get("os_type"),
                    "host": s.get("host"),
                    "api_port": s.get("api_port"),
                }
            )
        return result

    async def _is_ready_qmp(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        """Wait until QMP socket is responsive (for VMs without computer-server)."""
        deadline = asyncio.get_event_loop().time() + timeout
        while asyncio.get_event_loop().time() < deadline:
            try:
                reader, writer = await _qmp.open_port(info.host, info.qmp_port)
                await _qmp.read_greeting(reader, writer, timeout=3)
                writer.close()
                await writer.wait_closed()
                logger.info(f"Bare-metal QEMU VM {info.name} QMP ready")
                return True
            except (ConnectionRefusedError, OSError, asyncio.TimeoutError):
                pass
            await asyncio.sleep(2)
        raise TimeoutError(f"Bare-metal QEMU VM {info.name} QMP not ready after {timeout}s")


# A drive-letter path such as C:\\Users\\... or C:/Users/..., which QEMU running
# inside WSL would otherwise parse as a URI with scheme "C".
_WINDOWS_DRIVE_PATH = re.compile(r"^[A-Za-z]:[\\/]")


class QEMUWSL2Runtime(Runtime):
    """QEMU via WSL2 with KVM hardware acceleration.

    Runs qemu-system-x86_64 inside WSL2 where /dev/kvm is available,
    while keeping disk images on the Windows filesystem. Windows paths
    are automatically converted to /mnt/c/... paths for WSL access.

    This is the fastest way to run QEMU on Windows — native KVM speeds
    vs TCG software emulation (bare-metal Windows) or Hyper-V (needs admin).
    """

    def __init__(
        self,
        *,
        api_port: int = DEFAULT_API_PORT,
        vnc_display: int = 0,
        memory_mb: int = 4096,
        cpu_count: int = 4,
        arch: str = "x86_64",
        extra_args: Optional[list[str]] = None,
    ):
        self.api_port = api_port
        self.vnc_display = vnc_display
        self.memory_mb = memory_mb
        self.cpu_count = cpu_count
        self.arch: str = normalize_qemu_arch(arch)
        self.extra_args = extra_args or []
        self._processes: dict[str, subprocess.Popen] = {}
        # Overlays this runtime created for ephemeral VMs, the only disks it may delete.
        self._session_disks: dict[str, Path] = {}
        self._retired_session_disks: dict[str, set[Path]] = {}
        self._session_sidecars: dict[Path, Path] = {}
        self._native: Optional[NativeQEMURuntime] = None
        self._native_names: set[str] = set()
        self._legacy_names: set[str] = set()

    @staticmethod
    def _wsl(args: list[str], timeout: float = 30) -> str:
        """Run a program inside WSL2, without a shell, and return its stdout."""
        r = subprocess.run(
            ["wsl", "--exec", *args],
            capture_output=True,
            text=True,
            timeout=timeout,
        )
        if r.returncode != 0:
            raise RuntimeError(f"WSL command failed: {r.stderr.strip()}")
        return r.stdout.strip()

    def _qemu_processes(self) -> QemuProcesses:
        """The QEMU processes launched inside WSL."""
        return WslQemuProcesses(self._wsl)

    def _wsl_file_exists(self, path: str) -> bool:
        """True when `path` is a regular file inside the WSL distribution."""
        try:
            self._wsl(["test", "-f", path])
            return True
        except (RuntimeError, subprocess.SubprocessError, OSError):
            return False

    def _rebase_backing_file(self, disk: str | Path) -> None:
        """Rewrite a session overlay's backing path into WSL's view of the filesystem.

        The overlay is created by the Windows-side builder, so its recorded backing
        file is a Windows path. QEMU inside WSL reads the drive letter as a URI scheme
        and refuses the drive with ``Could not open backing file: Unknown protocol 'C'``.
        The rebase is metadata-only (``-u``): it repoints the overlay without touching
        a byte of either image. The disk has been admitted before.
        """
        header = _read_disk_header(Path(disk))
        backing = header.backing
        if not backing or not _WINDOWS_DRIVE_PATH.match(backing):
            return

        wsl_disk = _win_to_wsl(disk)
        wsl_backing = _win_to_wsl(backing)
        logger.info("Rebasing %s onto its WSL backing path %s", wsl_disk, wsl_backing)
        rebase = ["qemu-img", "rebase", "-u", "-f", header.format, "-F", str(header.backing_format)]
        self._wsl([*rebase, "-b", wsl_backing, wsl_disk], timeout=120)

    @staticmethod
    def available() -> bool:
        """Check if WSL2 + QEMU + KVM are available."""
        try:
            return all(
                subprocess.run(
                    ["wsl", "--exec", *check], capture_output=True, timeout=10
                ).returncode
                == 0
                for check in (["test", "-e", "/dev/kvm"], ["qemu-system-x86_64", "--version"])
            )
        except (subprocess.SubprocessError, FileNotFoundError):
            return False

    def _native_runtime(self) -> NativeQEMURuntime:
        return _get_native_runtime(self)

    def _is_native(self, name: str) -> bool:
        return _is_native_vm(self, name)

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        ephemeral = opts.pop("ephemeral", True)
        validate_sandbox_name(name)

        if _native_eligible(image, opts, extra=bool(self.extra_args)):
            # The SDK's QEMU backend runs natively on Windows (WHPX).
            native = self._native_runtime()
            info = await native.start(image, name, ephemeral=ephemeral, **opts)
            _set_vm_backend(self, name, native=True)
            return info

        if self.arch != "x86_64":
            raise ValueError(
                f"QEMURuntime(mode='wsl2') boots x86_64 guests only, got arch={self.arch!r}; "
                "use mode='bare-metal'"
            )

        from cua_sandbox.builder.build import create_session_disk, has_build_work

        # Resolve disk path
        overlay: Optional[Path] = None
        caller_disk: Optional[Path] = None
        if not opts.get("disk_path") and not image._disk_path and image.kind == "vm":
            overlay = await create_session_disk(image, name)
            disk_path = str(overlay)
        elif has_build_work(image) and (image._disk_path or opts.get("disk_path")):
            caller_disk = Path(opts.get("disk_path") or image._disk_path)
            overlay = await create_session_disk(image, name, base_disk=caller_disk)
            disk_path = str(overlay)
        else:
            disk_path = opts.get("disk_path") or image._disk_path

        created_overlay = _owned_overlay_path(overlay, caller_disk) if ephemeral else None
        created_efivars: Optional[Path] = None

        daemonized = False
        processes = self._qemu_processes()
        pidfile = ""
        try:
            if not disk_path:
                raise ValueError(
                    "WSL2 QEMU requires a disk image path. "
                    "Use Image.from_file('/path/to/disk.qcow2') or pass disk_path='...'"
                )

            memory = opts.get("memory_mb", self.memory_mb)
            cpus = opts.get("cpu_count", self.cpu_count)
            vnc_display = int(opts.get("vnc_display", self.vnc_display))
            hostfwd_port = int(opts.get("api_port", self.api_port))

            # Convert Windows paths to WSL paths
            disk = _admit_boot_disk(disk_path)
            self._rebase_backing_file(disk.path)
            wsl_disk = _win_to_wsl(disk.path)

            # Locate OVMF inside WSL - code and vars must come from the same entry, or a
            # 4 MB firmware ends up backed by a 2 MB varstore and the guest cannot boot.
            ovmf_code, vars_template = (
                _locate_uefi_firmware_in(self._wsl_file_exists)
                if image.os_type == "windows"
                else (None, None)
            )

            # EFI vars - one pflash file per VM, named after its disk. A single shared
            # sessions/efivars.fd would be mapped writable into every concurrent UEFI
            # guest at once, so they would clobber each other's boot variables.
            efivars_win = Path(disk_path).with_suffix(".efivars.fd")
            wsl_efivars = _win_to_wsl(efivars_win.absolute())
            if ovmf_code and not efivars_win.exists() and not efivars_win.is_symlink():
                if vars_template is None:
                    raise RuntimeError(
                        f"WSL has UEFI firmware at {ovmf_code} but no matching variable store. "
                        "Install the OVMF package inside the WSL distribution "
                        "(apt install ovmf) so the two halves match."
                    )
                if (
                    created_overlay is not None
                    and Path(os.path.abspath(disk_path)) == created_overlay
                ):
                    created_efivars = Path(os.path.abspath(efivars_win))
                self._wsl(["cp", "--", vars_template, wsl_efivars])

            # Build QEMU command (runs inside WSL, without a shell)
            pidfile = processes.new_pidfile(name)
            cmd = [
                f"qemu-system-{self.arch}",
                "-name",
                name,
                "-machine",
                "q35,smm=off",
                "-m",
                str(memory),
                "-smp",
                str(cpus),
                "-cpu",
                "host",
                "-enable-kvm",
            ]

            if ovmf_code:
                cmd += [
                    "-drive",
                    f"if=pflash,format=raw,readonly=on,file={opt_value(ovmf_code)}",
                    "-drive",
                    f"if=pflash,format=raw,file={opt_value(wsl_efivars)}",
                ]

            # Windows reaches the loopback listeners through WSL's localhost forwarding.
            cmd += [
                "-drive",
                f"file={opt_value(wsl_disk)},format={disk.format},if=virtio",
                "-netdev",
                _netdev(
                    f"hostfwd=tcp:127.0.0.1:{hostfwd_port}-:{SPACESD_PORT}",
                    restrict=opts.pop("network", None) == "none",
                ),
                "-device",
                "virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01",
                *vnc_args(vnc_display),
                *NO_MONITOR,
                "-pidfile",
                pidfile,
                "-daemonize",
                *self.extra_args,
            ]
            logger.info(f"Starting QEMU in WSL2: {' '.join(cmd)}")

            # Launch QEMU inside WSL2 (daemonize means it returns immediately)
            result = subprocess.run(
                ["wsl", "--exec", *cmd],
                capture_output=True,
                text=True,
                timeout=30,
            )
            if result.returncode != 0:
                raise RuntimeError(f"QEMU WSL2 launch failed: {result.stderr}")
            daemonized = True

            info = RuntimeInfo(
                host="localhost",
                api_port=hostfwd_port,
                vnc_port=5900 + vnc_display,
                name=name,
            )
            await self.is_ready(info)
        except BaseException:
            if not daemonized or _stop_failed_launch(processes, name, pidfile):
                _release_session_disk(
                    self._session_disks,
                    name,
                    created_overlay,
                    self._retired_session_disks,
                    session_sidecars=self._session_sidecars,
                    created_sidecar=created_efivars,
                )
            raise

        _commit_session_disk(
            self._session_disks,
            name,
            created_overlay,
            self._retired_session_disks,
            session_sidecars=self._session_sidecars,
            created_sidecar=created_efivars,
        )
        _set_vm_backend(self, name, native=False)
        return info

    def _remove_session_disk(self, name: str) -> None:
        """Delete the overlay and sidecar this runtime created for ``name``, if any."""
        _remove_session_disk(
            self._session_disks, name, self._retired_session_disks, self._session_sidecars
        )

    def _stop_daemonized(self, name: str) -> None:
        """Stop the QEMU processes launched for ``name``, whoever launched them.

        Raises :class:`QemuProcessUnverified` when one may still run."""
        self._qemu_processes().stop(name)

    async def stop(self, name: str) -> None:
        if self._is_native(name):
            try:
                await self._native_runtime().stop(name)
            finally:
                if name not in getattr(self, "_legacy_names", set()):
                    self._remove_session_disk(name)
            return
        try:
            self._stop_daemonized(name)
        except QemuProcessUnverified:
            # QEMU may still use the disks; keep them, and stop() can be retried.
            raise
        except Exception:
            _clear_legacy_tracking(self, name)
            raise
        # Let non-Exception BaseException (e.g. KeyboardInterrupt) propagate without
        # unlinking files or dropping tracking while QEMU may still run, so a
        # subsequent stop() call can safely retry cleanup.

        _clear_legacy_tracking(self, name)

    async def is_ready(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        # Daemon-agnostic: the VM process is up; the interfaces wait for
        # cua-spacesd themselves.
        return True


def _accepted_kwargs(target: Callable[..., Any]) -> Optional[frozenset[str]]:
    """Return accepted keyword argument names for *target*, or None if it takes ``**kwargs``."""
    params = inspect.signature(target).parameters.values()
    if any(p.kind is inspect.Parameter.VAR_KEYWORD for p in params):
        return None
    return frozenset(
        p.name
        for p in params
        if p.kind in (inspect.Parameter.POSITIONAL_OR_KEYWORD, inspect.Parameter.KEYWORD_ONLY)
    )


def _format_modes(names: list[str]) -> str:
    if len(names) == 1:
        return f"mode={names[0]!r}"
    if len(names) == 2:
        return f"mode={names[0]!r} or mode={names[1]!r}"
    return ", ".join(f"mode={m!r}" for m in names[:-1]) + f", or mode={names[-1]!r}"


def QEMURuntime(mode: str = "docker", **kwargs) -> Runtime:
    """Factory that returns the appropriate QEMU runtime.

    Args:
        mode: "docker" (default), "bare-metal", or "wsl2"
    """
    # Validate mode and mode-specific kwargs at the factory boundary so callers
    # never receive a raw TypeError naming an internal backend class (such as
    # QEMUDockerRuntime when passing extra_args with the default mode).
    # QEMUDockerRuntime boots through the native SDK (SandboxCreateOptions),
    # which does not expose arbitrary QEMU flags; extra_args is only supported
    # by the bare-metal and wsl2 legacy launchers.
    modes: dict[str, type[Runtime]] = {
        "docker": QEMUDockerRuntime,
        "bare-metal": QEMUBaremetalRuntime,
        "wsl2": QEMUWSL2Runtime,
    }
    cls = modes.get(mode) if isinstance(mode, str) else None
    if cls is None:
        valid = ", ".join(repr(m) for m in modes)
        raise ValueError(f"QEMURuntime() mode must be one of {valid}, got {mode!r}")

    accepted = _accepted_kwargs(cls)
    if accepted is not None:
        rejected = sorted(key for key in kwargs if key not in accepted)
        if rejected:
            other_params = {
                m: p
                for m, c in modes.items()
                if m != mode and (p := _accepted_kwargs(c)) is not None
            }
            unknown: list[str] = []
            mismatched: dict[str, list[str]] = {}
            for key in rejected:
                owners = [m for m, p in other_params.items() if key in p]
                if owners:
                    mismatched[key] = owners
                else:
                    unknown.append(key)

            if unknown:
                names = ", ".join(repr(k) for k in unknown)
                noun = (
                    "an unexpected keyword argument"
                    if len(unknown) == 1
                    else "unexpected keyword arguments"
                )
                allowed = ", ".join(sorted(accepted))
                raise TypeError(
                    f"QEMURuntime(mode={mode!r}) got {noun} {names}. "
                    f"Accepted options for mode={mode!r}: {allowed}."
                )

            default_note = " (the default)" if mode == "docker" else ""
            common_for_rejected = [
                m for m in modes if m != mode and all(m in mismatched[k] for k in rejected)
            ]
            common = [m for m in common_for_rejected if all(k in other_params[m] for k in kwargs)]
            if common:
                names = ", ".join(repr(k) for k in rejected)
                example_args = ", ".join(f"{k}=..." for k in rejected)
                raise ValueError(
                    f"QEMURuntime(mode={mode!r}){default_note} does not support {names}. "
                    f"Use {_format_modes(common)}, for example "
                    f"QEMURuntime(mode={common[0]!r}, {example_args})."
                )

            details = "; ".join(
                f"{k!r} (supported by {_format_modes(mismatched[k])})" for k in rejected
            )
            if common_for_rejected:
                conflicts = sorted(
                    k
                    for k in kwargs
                    if k in accepted and not any(k in other_params[m] for m in common_for_rejected)
                )
                if conflicts:
                    conflict_names = ", ".join(repr(k) for k in conflicts)
                    raise ValueError(
                        f"QEMURuntime(mode={mode!r}){default_note} does not support {details}. "
                        f"No single mode accepts those together with {conflict_names}."
                    )
            raise ValueError(
                f"QEMURuntime(mode={mode!r}){default_note} does not support {details}. "
                "No single mode accepts all of those options together."
            )

    return cls(**kwargs)
