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
import tempfile
import time
import uuid
from collections.abc import Callable
from contextvars import ContextVar
from dataclasses import dataclass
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


class QmpError(RuntimeError):
    """QEMU answered a QMP command with an error."""


class _QmpSession:
    """One negotiated QMP connection. QEMU serves one client at a time."""

    def __init__(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        self._reader = reader
        self._writer = writer

    @classmethod
    async def open(cls, host: str, port: int, *, timeout: float = 5) -> _QmpSession:
        reader, writer = await _qmp.open_port(host, port)
        session = cls(reader, writer)
        try:
            await _qmp.read_greeting(reader, writer, timeout=timeout)
            await session.execute("qmp_capabilities", timeout=timeout)
        except BaseException:
            await session.close()
            raise
        return session

    async def __aenter__(self) -> _QmpSession:
        return self

    async def __aexit__(self, *_exc: object) -> None:
        await self.close()

    async def close(self) -> None:
        self._writer.close()
        try:
            await self._writer.wait_closed()
        except Exception:
            pass

    async def execute(
        self, command: str, arguments: Optional[dict] = None, *, timeout: float = 30
    ) -> dict:
        """Run ``command`` and return its reply. :class:`QmpError` when QEMU refuses it."""
        message: dict = {"execute": command}
        if arguments:
            message["arguments"] = arguments
        self._writer.write((_json.dumps(message) + "\n").encode())
        await self._writer.drain()
        reply = await asyncio.wait_for(self._reply(command), timeout=timeout)
        if "error" in reply:
            error = reply["error"]
            detail = error.get("desc", error) if isinstance(error, dict) else error
            raise QmpError(f"QEMU refused {command}: {detail}")
        return reply

    async def _reply(self, command: str) -> dict:
        while True:
            line = await self._reader.readline()
            if not line:
                raise ConnectionError(f"QEMU closed its control socket during {command}")
            message = _json.loads(line)
            # Events arrive at any time, also between a command and its reply.
            if "event" not in message:
                return message

    async def run_job(self, command: str, arguments: dict) -> None:
        """Run ``command`` as a QEMU job to its end. :class:`QmpError` when it fails.

        The reply to such a command only says that the job was created; whether
        it worked is in the concluded job.
        """
        job_id = f"cua-{uuid.uuid4().hex}"
        deadline = time.monotonic() + _SNAPSHOT_TIMEOUT
        await self.execute(command, {"job-id": job_id, **arguments}, timeout=_SNAPSHOT_TIMEOUT)
        while True:
            # QEMU answers nothing while it writes the guest's memory.
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"{command} did not finish in {_SNAPSHOT_TIMEOUT}s")
            jobs = (await self.execute("query-jobs", timeout=remaining)).get("return") or []
            job = next((job for job in jobs if job.get("id") == job_id), None)
            if job is None:
                raise QmpError(f"QEMU lost the {command} job")
            if job.get("status") == "concluded":
                break
            await asyncio.sleep(0.1)
        await self.execute("job-dismiss", {"id": job_id})
        if job.get("error"):
            raise QmpError(f"{command} failed: {job['error']}")


#: The snapshot suspend() saves in the VM's own disks and resume() consumes.
_SNAPSHOT_TAG = "cua-snapshot"
#: For one snapshot job: writing the guest's memory can take minutes. A QEMU that
#: dies meanwhile closes the connection, which is noticed at once.
_SNAPSHOT_TIMEOUT = 1800.0


async def _qmp_command(
    host: str, port: int, command: str, arguments: Optional[dict] = None
) -> dict:
    """Run a single QMP command and return the reply. :class:`QmpError` when QEMU refuses it."""
    async with await _QmpSession.open(host, port) as session:
        return await session.execute(command, arguments)


async def _query_block(qmp: _QmpSession) -> list[dict]:
    return (await qmp.execute("query-block")).get("return") or []


def _snapshot_nodes(blocks: list[dict]) -> list[str]:
    """The nodes of the VM's writable disks; the first one also holds its memory.

    ``RuntimeError`` when a writable disk cannot hold a snapshot.
    """
    disks: list[str] = []
    varstores: list[str] = []
    for block in blocks:
        inserted = block.get("inserted")
        if not inserted or inserted.get("ro"):
            continue
        is_pflash = str(block.get("device", "")).startswith("pflash")
        if inserted.get("drv") == QCOW2:
            (varstores if is_pflash else disks).append(inserted["node-name"])
        elif not is_pflash:
            raise RuntimeError(
                f"disk {inserted.get('file')} is {inserted.get('drv')}, "
                "and only qcow2 disks can hold a snapshot"
            )
        # A raw pflash is left out: QEMU keeps its content in guest memory, and
        # writes it back to the file when the snapshot is loaded.
    if not disks:
        raise RuntimeError("the VM has no writable qcow2 disk to hold a snapshot")
    return disks + varstores


def _has_snapshot(blocks: list[dict], nodes: list[str]) -> bool:
    """Whether every node has the snapshot, and the first one the memory with it."""
    sizes: dict[str, int] = {}
    for block in blocks:
        inserted = block.get("inserted") or {}
        for snapshot in (inserted.get("image") or {}).get("snapshots") or []:
            if snapshot.get("name") == _SNAPSHOT_TAG:
                sizes[inserted.get("node-name", "")] = snapshot.get("vm-state-size", 0)
    return all(node in sizes for node in nodes) and sizes[nodes[0]] > 0


async def _save_snapshot(qmp: _QmpSession, nodes: list[str]) -> None:
    """Save the paused VM, and check that the snapshot is there."""
    # One left by an earlier suspend is older than the disks are now.
    await qmp.run_job("snapshot-delete", {"tag": _SNAPSHOT_TAG, "devices": nodes})
    await qmp.run_job(
        "snapshot-save", {"tag": _SNAPSHOT_TAG, "vmstate": nodes[0], "devices": nodes}
    )
    if not _has_snapshot(await _query_block(qmp), nodes):
        raise RuntimeError("QEMU reported success, but the snapshot is not in the disks")


async def _load_snapshot(qmp: _QmpSession) -> None:
    """Load the snapshot into a VM that never ran, and let it run."""
    blocks = await _query_block(qmp)
    nodes = _snapshot_nodes(blocks)
    if not _has_snapshot(blocks, nodes):
        raise RuntimeError("its disks hold no saved snapshot")
    await qmp.run_job(
        "snapshot-load", {"tag": _SNAPSHOT_TAG, "vmstate": nodes[0], "devices": nodes}
    )
    await qmp.execute("cont")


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


def _file_names(*files: Optional[Path]) -> list[str]:
    """For ``owned_files`` in the record of a persistent VM."""
    return [str(file) for file in files if file is not None]


async def _remove_vm(runtime: Runtime, name: str) -> None:
    """Stop a persistent VM and delete its disk, which ``runtime.stop()`` keeps.

    Only the files its record says the launch made, never its ``disk_path``:
    that may be the caller's own disk."""
    from cua_sandbox import sandbox_state

    owned = (sandbox_state.load(name) or {}).get("owned_files") or []
    await runtime.stop(name)  # raises when QEMU may still use them
    for file in owned:
        _unlink_session_disk(Path(file))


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


async def _create_session_overlay(
    image: Image, name: str, disk_path: Optional[str | Path]
) -> tuple[Optional[Path], Optional[Path]]:
    """``(overlay, caller's disk)``: the new overlay a VM boots, and what it is put on.

    A disk the caller names is only ever a backing file. The guest writes to the
    overlay, never to that disk. ``(None, None)`` when there is no disk at all.
    """
    from cua_sandbox.builder import build

    disk = disk_path or image._disk_path
    if not disk:
        if image.kind != "vm":
            return None, None
        return await build.create_session_disk(image, name), None
    caller_disk = Path(disk)
    if build.has_build_work(image):
        return await build.create_session_disk(image, name, base_disk=caller_disk), caller_disk
    session = build.session_overlay_path(name)
    overlay = session.with_stem(f"{session.stem}-{uuid.uuid4().hex}")
    try:
        build.create_overlay(caller_disk, overlay)
    except BaseException:
        overlay.unlink(missing_ok=True)
        raise
    return overlay, caller_disk


def _is_build_disk(disk: Path, name: str) -> bool:
    """Whether ``disk`` is one the image builder made for its build VM ``name``.

    The builder works on an overlay in a private directory that exists only for
    that build: ``<images>/<os>-<version>-<hash>-<random>.partial/disk.qcow2``.
    A finished image, an imported base and any disk of a caller are elsewhere.
    """
    from cua_sandbox.builder.overlay import images_dir

    prefix = "cua-build-"
    build_hash = name.removeprefix(prefix)
    if not name.startswith(prefix) or not build_hash or disk.is_symlink():
        return False
    try:
        path = disk.resolve(strict=True)
        root = images_dir().resolve(strict=True)
    except OSError:
        return False
    staging = path.parent
    return (
        staging.parent == root
        and path.name == "disk.qcow2"
        and staging.name.endswith(".partial")
        and f"-{build_hash}-" in staging.name
        and _read_disk_header(path).backing is not None
    )


def _sidecar_varstore(caller_disk: Optional[Path]) -> Optional[Path]:
    """The UEFI variable store next to the caller's disk, to be copied for the overlay."""
    if caller_disk is None:
        return None
    sidecar = caller_disk.with_suffix(".efivars.fd")
    return sidecar if sidecar.is_file() else None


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


def _daemonizes() -> bool:
    """Whether QEMU is started with ``-daemonize`` here.

    Windows has none. On macOS it forks without exec, and Apple's hypervisor
    framework aborts such a process when it saves the interrupt controller, so
    suspend() would crash the VM.
    """
    return _plat.system() not in ("Windows", "Darwin")


def _spawn(cmd: list[str]) -> subprocess.Popen:
    """Start a QEMU that does not daemonize itself. It outlives this process."""
    # A file: QEMU would block on a full pipe that nobody reads.
    errors = tempfile.TemporaryFile()
    try:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=errors,
            start_new_session=True,
        )
    except BaseException:
        errors.close()
        raise
    proc.stderr = errors  # _launch_error() reads it, _close_process() closes it
    return proc


async def _wait_until_started(proc: subprocess.Popen, qmp_port: int, timeout: float = 30) -> None:
    """Wait until a spawned QEMU has exited or runs; the caller tells which."""
    if _plat.system() == "Windows":
        await asyncio.sleep(2)
        return
    # QEMU answers on QMP only once the whole machine is set up.
    deadline = time.monotonic() + timeout
    while proc.poll() is None:
        try:
            async with await _QmpSession.open("localhost", qmp_port):
                return
        except (OSError, asyncio.TimeoutError):
            if time.monotonic() > deadline:
                raise TimeoutError(f"QEMU did not start in {timeout}s") from None
        await asyncio.sleep(0.05)


def _launch_error(proc: subprocess.Popen) -> str:
    """What a spawned QEMU that exited wrote to stderr."""
    if proc.stderr is None:
        return ""
    if proc.stderr.seekable():
        proc.stderr.seek(0)
    return proc.stderr.read().decode(errors="replace")


class _DaemonLaunch:
    """One start of a QEMU that puts itself in the background."""

    def __init__(self, processes: QemuProcesses, name: str) -> None:
        self._processes = processes
        self._name = name
        self._pidfile = ""
        #: Whether QEMU came up; None when the launch was cut short.
        self._started: Optional[bool] = False

    def run(self, cmd: list[str], pidfile: str, **options: Any) -> None:
        """Run ``cmd``, which returns once QEMU is up. Raises when it is not."""
        self._pidfile = pidfile
        self._started = None
        try:
            result = subprocess.run(cmd, capture_output=True, text=True, **options)
        except OSError:
            self._started = False
            raise
        self._started = result.returncode == 0
        if not self._started:
            raise RuntimeError(f"QEMU launch failed: {result.stderr}")

    def undo(self) -> bool:
        """Stop the VM after a failed start. False when it may still run, and
        then its disks have to stay."""
        if self._started is False:
            return True
        try:
            self._processes.stop_launch(
                self._name, self._pidfile, finished=self._started is not None
            )
            return True
        except QemuProcessUnverified as exc:
            logger.error(f"Could not stop QEMU VM {self._name}: {exc}")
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
        if _built_into_disk(image, opts):
            # _image_ref() builds the steps into the disk. NativeRuntime gets an image
            # without them, or it would want to apply them again after boot.
            if image.os_type == "linux":
                # cua-spacesd does not read the variables on the disk. A Windows one
                # does, and the SDK cannot give a Windows VM any.
                opts["env"] = {**dict(image._env), **(opts.get("env") or {})}
            opts["build_image"] = image
            image = image._with(_layers=(), _files=(), _env=())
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

        image = opts.get("build_image") or image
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


def _built_into_disk(image: Image, opts: dict) -> bool:
    """Whether the steps of ``image`` are built into the disk its VM boots. Those of
    a containerDisk from a registry are applied after boot instead."""
    from cua_sandbox.builder.build import has_build_work
    from cua_sandbox.image import registry_image

    disk = opts.get("disk_path") or image._disk_path
    return has_build_work(image) and bool(disk or registry_image(image) is None)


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


#: The computer-server of an Android-x86 image.
_ANDROID_API_PORT = 8000


def _guest_agent_port(image: Image) -> int:
    """The guest port behind the API port: Android's computer-server, the OSWorld
    Flask server, else cua-spacesd."""
    if image.os_type == "android":
        return _ANDROID_API_PORT
    return 5000 if image._agent_type == "osworld" else SPACESD_PORT


def _host_ports(image: Image, guest_port: int, hostfwd_port: int) -> dict[int, int]:
    """Guest to host port for each ``Image.expose()`` port. Without a forward the
    port is silently unreachable from the host: the guest listens and nothing errors."""
    from cua_sandbox.runtime.docker import _find_free_port

    exposed_ports: dict[int, int] = {}
    for exposed in dict.fromkeys(int(port) for port in image._ports):
        if exposed == guest_port:
            # already forwarded as the guest agent port
            exposed_ports[exposed] = hostfwd_port
            continue
        host_port = _find_free_port(exposed)
        # Android also forwards the port after the API port, to adb.
        while host_port in exposed_ports.values() or host_port in (hostfwd_port, hostfwd_port + 1):
            host_port = _find_free_port(host_port + 1)
        exposed_ports[exposed] = host_port
    if exposed_ports:
        logger.info(f"Forwarding exposed ports (guest -> host): {exposed_ports}")
    return exposed_ports


def _exposed_forwards(ports: dict[int, int], agent_port: int) -> list[str]:
    """``-netdev`` forwards for ``ports`` (guest to host). The agent port has its own."""
    return [
        f"hostfwd=tcp:127.0.0.1:{host}-:{guest}"
        for guest, host in ports.items()
        if guest != agent_port
    ]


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


@dataclass(frozen=True)
class _Machine:
    """What a VM is built from. A snapshot only loads into the machine it was saved
    in, so start() and resume() both make their command line from this."""

    name: str
    os_type: str
    disk: AdmittedDisk
    memory_mb: int
    cpu_count: int
    vnc_display: int
    api_port: int
    guest_port: int
    #: guest port -> host port
    exposed_ports: dict[int, int]
    restrict: bool
    enable_kvm: bool
    firmware: Optional[Path]
    efivars: Optional[Path]
    iso_path: Optional[str]
    extra_args: tuple[str, ...]


class QEMUBaremetalRuntime(Runtime):
    """Bare-metal QEMU — launches qemu-system-* directly on the host.

    Requires:
      - qemu-system-x86_64 (or qemu-system-aarch64) on PATH
      - A disk image (self-contained qcow2, or raw) with computer-server pre-installed,
        provided via Image.from_file('/path/to/disk.qcow2')
    """

    #: start() writes the whole state file of a persistent VM, which resume() needs.
    _persists_state = True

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
        # "In place" holds for the builder's own disks only (_is_build_disk). Any other
        # disk is booted through an overlay by this launcher too.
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
        """Create a qcow2 disk image for one ISO-based installation.

        Every launch gets a disk of its own: a sandbox that reuses a name never
        boots, or overwrites, what an earlier one installed.
        """
        from cua_sandbox.builder.overlay import _qemu_img

        disk_dir = _qemu_storage_root() / validate_sandbox_name(name)
        disk_dir.mkdir(parents=True, exist_ok=True)
        disk_path = disk_dir / f"disk-{uuid.uuid4().hex}.qcow2"
        result = subprocess.run(
            [_qemu_img(), "create", "-f", "qcow2", str(disk_path.absolute()), f"{size_gb}G"],
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            disk_path.unlink(missing_ok=True)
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

        disk = opts.get("disk_path") or image._disk_path
        # The image builder starts its build VM through start().
        if self.use_sdk is False and disk and _is_build_disk(Path(disk), name):
            return await self._start_build_vm(image, name, **opts)
        return await self._launch(image, name, ephemeral=ephemeral, **opts)

    async def _start_build_vm(self, image: Image, name: str, **opts) -> RuntimeInfo:
        """Boot the image builder's own disk in place, so that it keeps what the VM writes.

        Refuses every other disk: those are booted through an overlay.
        """
        disk = Path(opts.get("disk_path") or image._disk_path or "")
        if not _is_build_disk(disk, name):
            raise ValueError(
                f"Refusing to boot {disk} in place: it is not a disk the image builder made for {name}"
            )
        return await self._launch(image, name, ephemeral=True, build_disk=disk, **opts)

    async def _launch(
        self,
        image: Image,
        name: str,
        *,
        ephemeral: bool,
        build_disk: Optional[Path] = None,
        **opts,
    ) -> RuntimeInfo:
        from cua_sandbox import sandbox_state

        self._check_arch(image)
        if build_disk is None and sandbox_state.load(name) is not None:
            # Its record is the only trace of its disk, and stop() works by name.
            raise sandbox_state.name_taken(name)

        # The SDK-backed path above takes the readiness budget; this one waits
        # on its own timeouts.
        opts.pop("ready_timeout", None)

        # Guest egress is on by default (slirp NAT, like a Docker container);
        # network="none" adds restrict=on, which keeps the loopback forwards.
        restrict = opts.pop("network", None) == "none"

        requested = opts.get("disk_path") or image._disk_path
        iso: Optional[str] = None
        overlay: Optional[Path] = None
        caller_disk: Optional[Path] = None
        if build_disk is not None:
            disk_path: Optional[str] = str(build_disk)
        elif requested and Path(requested).suffix.lower() == ".iso":
            # Attached as a CD-ROM; the install goes to a disk of its own.
            iso = str(admit_iso(requested).path)
            overlay = self._create_disk_for_iso(name, opts.get("disk_size_gb", 32))
            disk_path = str(overlay)
            logger.info(f"Created qcow2 disk for ISO install: {disk_path}")
        else:
            overlay, caller_disk = await _create_session_overlay(image, name, requested)
            disk_path = str(overlay) if overlay is not None else None

        # What this launch makes. A failed one deletes it, a persistent one too:
        # without a record nothing else ever would.
        new_overlay = _owned_overlay_path(overlay, caller_disk)
        new_efivars: Optional[Path] = None

        proc: Optional[subprocess.Popen] = None
        processes = self._qemu_processes()
        launch = _DaemonLaunch(processes, name)
        pidfile = ""
        qmp_port: Optional[int] = None
        recorded = False
        try:
            if not disk_path:
                raise ValueError(
                    "Bare-metal QEMU requires a disk image path. "
                    "Use Image.from_file('/path/to/disk.qcow2') or pass disk_path='...'"
                )

            from cua_sandbox.runtime.docker import _find_free_port

            memory = opts.get("memory_mb", self.memory_mb)
            cpus = opts.get("cpu_count", self.cpu_count)
            # VNC needs a free port, the same way the API port does - the class
            # default is only a starting point. Two concurrent local sandboxes
            # would otherwise both claim :0 and the second dies.
            vnc_display = _find_free_vnc_display(opts.get("vnc_display", self.vnc_display))
            hostfwd_port = int(opts.get("api_port") or _find_free_port(self.api_port))
            enable_kvm = opts.get("enable_kvm", True)

            guest_port = _guest_agent_port(image)

            exposed_ports = _host_ports(image, guest_port, hostfwd_port)

            # The header decides the format; QEMU opens exactly the file checked.
            disk = _admit_boot_disk(disk_path)

            is_aarch64 = self.arch == "aarch64"
            firmware, vars_template = self._uefi_firmware(image.os_type)
            # aarch64 firmware without a vars template boots with -bios
            needs_efivars = firmware is not None and not (is_aarch64 and vars_template is None)

            # EFI vars - one pflash file per VM, named after its disk. A single shared
            # sessions/efivars.fd would be mapped writable into every concurrent UEFI
            # guest at once, so they would clobber each other's boot variables.
            efivars = Path(disk_path).with_suffix(".efivars.fd")
            if needs_efivars and not efivars.exists() and not efivars.is_symlink():
                if new_overlay is not None and Path(os.path.abspath(disk_path)) == new_overlay:
                    new_efivars = Path(os.path.abspath(efivars))
                sidecar = _sidecar_varstore(caller_disk)
                if sidecar is not None:
                    # Boot entries that belong to the caller's disk: a copy, never the file.
                    if is_aarch64:
                        _admit_qcow2_efivars(sidecar)
                    shutil.copyfile(sidecar, efivars)
                elif is_aarch64 and vars_template is not None:
                    _create_qcow2_efivars(vars_template, efivars)
                elif vars_template is not None:
                    shutil.copy2(vars_template, efivars)
                else:
                    efivars.write_bytes(b"\x00" * (256 * 1024))
            if is_aarch64 and needs_efivars:
                efivars = _admit_qcow2_efivars(efivars)

            # QMP - always enabled for VM management (suspend/resume)
            qmp_port, qmp_socket = _qmp.allocate(name, _find_free_port)

            is_android = image.os_type == "android"
            machine = _Machine(
                name=name,
                os_type=image.os_type,
                disk=disk,
                memory_mb=memory,
                cpu_count=cpus,
                vnc_display=vnc_display,
                api_port=hostfwd_port,
                guest_port=guest_port,
                exposed_ports=exposed_ports,
                restrict=restrict,
                enable_kvm=enable_kvm,
                firmware=firmware,
                efivars=efivars if needs_efivars else None,
                iso_path=iso,
                extra_args=tuple(self.extra_args),
            )
            pidfile = processes.new_pidfile(name)
            cmd = self._machine_cmd(machine, qmp_socket, pidfile)

            logger.info(f"Starting bare-metal QEMU: {' '.join(cmd)}")
            if "-daemonize" in cmd:
                # QEMU forks to the background and the parent exits immediately
                launch.run(cmd, pidfile)
            else:
                # Popen mode: keep reference to the process
                proc = _spawn(cmd)
                await _wait_until_started(proc, qmp_port)
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"QEMU launch failed (exit {proc.returncode}): {_launch_error(proc)}"
                    )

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
                guest_server_port=guest_port,
            )

            # For ISO boots, send Enter key via QMP to skip GRUB countdown
            if iso and use_qmp:
                await self._send_boot_key(info)

            # Windows and Android need much longer to boot (3-10 min)
            boot_timeout = 600 if image.os_type in ("windows", "android") else 120
            await self.is_ready(info, timeout=boot_timeout)

            if not ephemeral:
                sandbox_state.save(
                    name,
                    runtime_type="qemu-baremetal",
                    image=image.to_dict(),
                    host="localhost",
                    api_port=hostfwd_port,
                    exposed_ports=exposed_ports or None,
                    vnc_port=5900 + vnc_display,
                    # Only what clients may fall back to; suspend() finds the socket itself.
                    qmp_port=info.qmp_port,
                    disk_path=str(disk_path),
                    iso_path=iso,
                    os_type=image.os_type,
                    vnc_display=vnc_display,
                    memory_mb=memory,
                    cpu_count=cpus,
                    arch=self.arch,
                    network="none" if restrict else "default",
                    owned_files=_file_names(new_overlay, new_efivars),
                    status="running",
                )
                recorded = True
                # The rest of the machine, for resume().
                sandbox_state.update(
                    name,
                    enable_kvm=enable_kvm,
                    use_qmp_transport=self.use_qmp_transport,
                    uefi_firmware=str(firmware) if firmware else None,
                    extra_args=list(self.extra_args),
                )

        except BaseException:
            if proc is not None:
                _close_process(proc)
            if launch.undo():
                if qmp_port is not None:
                    _qmp.release(qmp_port)
                if not recorded:  # a record that was written still names the disk
                    _release_session_disk(
                        self._session_disks,
                        name,
                        new_overlay,
                        self._retired_session_disks,
                        session_sidecars=self._session_sidecars,
                        created_sidecar=new_efivars,
                    )
            raise

        if proc is not None:
            self._processes[name] = proc
        _commit_session_disk(
            self._session_disks,
            name,
            new_overlay if ephemeral else None,
            self._retired_session_disks,
            session_sidecars=self._session_sidecars,
            created_sidecar=new_efivars if ephemeral else None,
        )
        _set_vm_backend(self, name, native=False)
        return info

    def _uefi_firmware(self, os_type: str) -> tuple[Optional[Path], Optional[Path]]:
        """``(code, vars template)``: every aarch64 guest needs UEFI, and x86_64 Windows."""
        qemu_dir = Path(self._qemu_bin()).parent
        if self.arch == "aarch64":
            return _require_aarch64_firmware(qemu_dir)
        if os_type == "windows":
            return _locate_uefi_firmware(qemu_dir)
        return None, None

    def _machine_cmd(self, machine: _Machine, qmp_socket: str | Path, pidfile: str) -> list[str]:
        """The QEMU command line of ``machine``."""
        disk = machine.disk
        is_aarch64 = self.arch == "aarch64"
        if machine.os_type == "android":
            cmd = self._build_android_cmd(
                machine.name,
                str(disk.path),
                disk.format,
                machine.memory_mb,
                machine.cpu_count,
                machine.api_port,
                machine.vnc_display,
                machine.enable_kvm,
                qmp_socket,
                exposed_ports=machine.exposed_ports,
                restrict=machine.restrict,
            )
        else:
            # WHPX has MMIO bugs with OVMF pflash - use TCG for UEFI VMs
            hw_accel, accel_args = _accel_args(
                self.arch, enable=machine.enable_kvm, allow_whpx=not machine.firmware
            )
            cmd = [
                self._qemu_bin(),
                "-name",
                machine.name,
                *_machine_args(self.arch, hw_accel),
                "-m",
                str(machine.memory_mb),
                "-smp",
                str(machine.cpu_count),
            ]

            if is_aarch64:
                assert machine.firmware is not None  # _require_aarch64_firmware
                cmd += _aarch64_firmware_args(machine.firmware, machine.efivars)
                cmd += _aarch64_device_args(
                    disk.path, disk.format, os_type=machine.os_type, iso_path=machine.iso_path
                )
            else:
                if machine.firmware and machine.efivars:
                    cmd += [
                        "-drive",
                        f"if=pflash,format=raw,readonly=on,file={opt_value(machine.firmware)}",
                        "-drive",
                        f"if=pflash,format=raw,file={opt_value(machine.efivars.absolute())}",
                    ]
                cmd += ["-drive", f"file={opt_value(disk.path)},format={disk.format},if=virtio"]

            forwards = [
                f"hostfwd=tcp:127.0.0.1:{machine.api_port}-:{machine.guest_port}",
                *_exposed_forwards(machine.exposed_ports, machine.guest_port),
            ]
            cmd += [
                "-netdev",
                _netdev(",".join(forwards), restrict=machine.restrict),
                "-device",
                "virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01",
                *vnc_args(machine.vnc_display),
                *NO_MONITOR,
            ]

            if _daemonizes():
                cmd.append("-daemonize")

            cmd += accel_args
            cmd += _qmp.qmp_args(qmp_socket)

        # Attach ISO as CD-ROM if booting from an ISO file (aarch64 attached it above)
        if machine.iso_path and not is_aarch64:
            # What -cdrom does, but without letting QEMU guess the format.
            cmd += [
                "-drive",
                f"file={opt_value(machine.iso_path)},if=ide,index=2,media=cdrom,"
                "format=raw,readonly=on",
                "-boot",
                "d",
            ]

        return [*cmd, "-pidfile", pidfile, *machine.extra_args]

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
        exposed_ports: Optional[dict[int, int]] = None,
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
        forwards = [
            f"hostfwd=tcp:127.0.0.1:{hostfwd_port}-:{_ANDROID_API_PORT}",
            f"hostfwd=tcp:127.0.0.1:{adb_port}-:5555",
            *_exposed_forwards(exposed_ports or {}, _ANDROID_API_PORT),
        ]
        cmd += [
            "-netdev",
            _netdev(",".join(forwards), restrict=restrict),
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

        if _daemonizes():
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
        # The VM is on this machine: a proxy from the environment cannot reach it.
        async with httpx.AsyncClient(timeout=10, trust_env=False) as client:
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
        if sandbox_state.load(name) is None:
            # Nothing would know how to resume it.
            raise RuntimeError(f"Cannot suspend '{name}': it is ephemeral and has no saved state")

        paused = False
        try:
            async with await _QmpSession.open("localhost", qmp_port) as qmp:
                nodes = _snapshot_nodes(await _query_block(qmp))
                status = (await qmp.execute("query-status")).get("return") or {}
                paused = bool(status.get("running", True))
                await qmp.execute("stop")
                await _save_snapshot(qmp, nodes)
                try:
                    await qmp.execute("quit")
                except ConnectionError:
                    pass  # QEMU may exit before it answers.
        except BaseException as exc:
            # Nothing was lost so far: the guest goes on, and its state stays "running".
            logger.warning(f"Could not suspend {name}: {exc}")
            if paused:
                await self._continue_guest(name, qmp_port, exc)
            raise
        # First the state: a released number is just a free TCP port.
        sandbox_state.update(name, qmp_port=None, status="suspended")
        await asyncio.to_thread(self._wait_for_exit, name)
        _qmp.release_sandbox(name)

    @staticmethod
    async def _continue_guest(name: str, qmp_port: int, cause: BaseException) -> None:
        """Let a guest run again that suspend() paused but could not save."""
        try:
            # QEMU does not even greet while it is still busy with the snapshot.
            busy = _SNAPSHOT_TIMEOUT
            async with await _QmpSession.open("localhost", qmp_port, timeout=busy) as qmp:
                await qmp.execute("cont", timeout=busy)
        except Exception as exc:
            logger.error(f"Could not continue {name} after a failed suspend: {exc}")
            cause.add_note(f"The VM was paused and could not be continued: {exc}")

    def _wait_for_exit(self, name: str, timeout: float = 30) -> None:
        """Wait until the QEMU of ``name`` is gone, and with it its lock on the disk and ports."""
        deadline = time.monotonic() + timeout
        proc = self._processes.get(name)
        while time.monotonic() < deadline:
            if (proc is None or proc.poll() is not None) and not self._qemu_processes().alive(name):
                break
            time.sleep(0.1)
        if proc is not None:
            _close_process(proc)
            self._processes.pop(name, None)
        # Removes the pidfile. Its snapshot is safe, so a QEMU that hangs is stopped.
        self._stop_daemonized(name)

    async def resume(self, image: "Image", name: str, **opts) -> RuntimeInfo:
        """Relaunch QEMU with -loadvm to restore saved state."""
        # Not literally: -loadvm refuses a VM with a raw UEFI variable store, so QEMU
        # starts paused and loads the snapshot over QMP.
        from cua_sandbox import sandbox_state

        validate_sandbox_name(name)
        if self._is_native(name):
            return await self._native_runtime().resume(image, name, **opts)
        self._check_arch(image)
        state = sandbox_state.load(name)
        if state is None:
            raise ValueError(f"No state file found for sandbox '{name}'. Cannot resume.")
        if state.get("status") != "suspended":
            raise RuntimeError(
                f"Cannot resume '{name}': it is {state.get('status')}, not suspended"
            )

        machine = self._saved_machine(image, name, state)
        use_qmp = image.os_type == "android" or bool(
            state.get("use_qmp_transport", self.use_qmp_transport)
        )

        from cua_sandbox.runtime.docker import _find_free_port

        processes = self._qemu_processes()
        pidfile = processes.new_pidfile(name)
        qmp_port, qmp_socket = _qmp.allocate(name, _find_free_port)
        # -S: the guest runs nothing before its snapshot is loaded.
        cmd = [*self._machine_cmd(machine, qmp_socket, pidfile), "-S"]

        logger.info(f"Resuming bare-metal QEMU from snapshot: {' '.join(cmd)}")
        proc: Optional[subprocess.Popen] = None
        launch = _DaemonLaunch(processes, name)
        try:
            if "-daemonize" in cmd:
                launch.run(cmd, pidfile)
            else:
                proc = _spawn(cmd)
                await _wait_until_started(proc, qmp_port)
                if proc.poll() is not None:
                    raise RuntimeError(
                        f"QEMU resume failed (exit {proc.returncode}): {_launch_error(proc)}"
                    )
            await self._restore_snapshot(name, qmp_port)
        except BaseException:
            # The state stays "suspended" and the snapshot in the disks: it can be retried.
            if proc is not None:
                _close_process(proc)
            if launch.undo():
                _qmp.release(qmp_port)
            raise

        if proc is not None:
            self._processes[name] = proc
        info = RuntimeInfo(
            host="localhost",
            api_port=machine.api_port,
            exposed_ports=machine.exposed_ports or None,
            vnc_port=5900 + machine.vnc_display,
            name=name,
            qmp_port=qmp_port if use_qmp else None,
            environment=image.os_type if use_qmp else None,
            agent_type=image._agent_type,
            guest_server_port=machine.guest_port,
        )
        sandbox_state.update(
            name,
            qmp_port=info.qmp_port,
            vnc_port=info.vnc_port,
            vnc_display=machine.vnc_display,
            status="running",
        )
        _set_vm_backend(self, name, native=False)
        await self._drop_snapshot(name, qmp_port)
        await self.is_ready(info)
        return info

    def _saved_machine(self, image: Image, name: str, state: dict) -> _Machine:
        """The machine start() built for ``name``, from its state file."""
        disk_path = state.get("disk_path")
        if not disk_path:
            raise ValueError(
                f"State for '{name}' has no disk_path - cannot resume bare-metal QEMU."
            )
        if "uefi_firmware" in state:
            saved = state["uefi_firmware"]
            firmware = Path(saved) if saved else None
            if firmware is not None and not firmware.exists():
                raise RuntimeError(f"Cannot resume '{name}': its UEFI firmware {saved} is missing.")
        else:
            firmware = self._uefi_firmware(image.os_type)[0]
        efivars: Optional[Path] = None
        if firmware is not None:
            efivars = Path(disk_path).with_suffix(".efivars.fd")
            if not efivars.exists():
                if self.arch == "aarch64" and self._uefi_firmware(image.os_type)[1] is None:
                    efivars = None  # It booted with -bios.
                else:
                    raise RuntimeError(
                        f"Cannot resume '{name}': its UEFI variable store {efivars} is missing."
                    )
            elif self.arch == "aarch64":
                efivars = _admit_qcow2_efivars(efivars)
        iso_path = state.get("iso_path")
        ports = state.get("exposed_ports") or {}
        return _Machine(
            name=name,
            os_type=image.os_type,
            disk=_admit_boot_disk(disk_path),
            memory_mb=state.get("memory_mb") or self.memory_mb,
            cpu_count=state.get("cpu_count") or self.cpu_count,
            # Not part of the machine: another VM may have taken it meanwhile.
            vnc_display=_find_free_vnc_display(int(state.get("vnc_display") or 0)),
            api_port=int(state.get("api_port") or self.api_port),
            guest_port=_guest_agent_port(image),
            exposed_ports={int(guest): int(host) for guest, host in ports.items()},
            restrict=state.get("network") == "none",
            enable_kvm=state.get("enable_kvm", True),
            firmware=firmware,
            efivars=efivars,
            iso_path=str(admit_iso(iso_path).path) if iso_path else None,
            extra_args=tuple(state.get("extra_args", self.extra_args)),
        )

    async def _restore_snapshot(self, name: str, qmp_port: int) -> None:
        """Load the snapshot of the paused VM ``name`` and let it run."""
        info = RuntimeInfo(host="localhost", api_port=0, name=name, qmp_port=qmp_port)
        await self._is_ready_qmp(info, timeout=30)
        async with await _QmpSession.open("localhost", qmp_port) as qmp:
            await _load_snapshot(qmp)

    @staticmethod
    async def _drop_snapshot(name: str, qmp_port: int) -> None:
        """Delete the snapshot a resumed VM no longer needs; it is as large as its memory."""
        try:
            async with await _QmpSession.open("localhost", qmp_port) as qmp:
                nodes = _snapshot_nodes(await _query_block(qmp))
                await qmp.run_job("snapshot-delete", {"tag": _SNAPSHOT_TAG, "devices": nodes})
        except Exception as exc:
            logger.warning(f"Could not delete the used snapshot of {name}: {exc}")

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
                        status = sandbox_state.mark_stopped(s)
                        if status is None:
                            continue  # deleted meanwhile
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
        # What each VM got of its own, for the record of a persistent one.
        self._owned_files: dict[str, list[str]] = {}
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

        from cua_sandbox import sandbox_state

        if sandbox_state.load(name) is not None:
            # stop() works by name, so it would stop that VM too.
            raise sandbox_state.name_taken(name)

        overlay, caller_disk = await _create_session_overlay(image, name, opts.get("disk_path"))
        disk_path = str(overlay) if overlay is not None else None

        # What this launch makes. A failed one deletes it, a persistent one too:
        # without a record nothing else ever would.
        new_overlay = _owned_overlay_path(overlay, caller_disk)
        new_efivars: Optional[Path] = None

        processes = self._qemu_processes()
        launch = _DaemonLaunch(processes, name)
        pidfile = ""
        try:
            if not disk_path:
                raise ValueError(
                    "WSL2 QEMU requires a disk image path. "
                    "Use Image.from_file('/path/to/disk.qcow2') or pass disk_path='...'"
                )

            from cua_sandbox.runtime.docker import _find_free_port

            memory = opts.get("memory_mb", self.memory_mb)
            cpus = opts.get("cpu_count", self.cpu_count)
            vnc_display = _find_free_vnc_display(int(opts.get("vnc_display", self.vnc_display)))
            hostfwd_port = int(opts.get("api_port") or _find_free_port(self.api_port))
            guest_port = _guest_agent_port(image)
            exposed_ports = _host_ports(image, guest_port, hostfwd_port)
            forwards = [
                f"hostfwd=tcp:127.0.0.1:{hostfwd_port}-:{guest_port}",
                *_exposed_forwards(exposed_ports, guest_port),
            ]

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
                if new_overlay is not None and Path(os.path.abspath(disk_path)) == new_overlay:
                    new_efivars = Path(os.path.abspath(efivars_win))
                sidecar = _sidecar_varstore(caller_disk)
                if sidecar is not None:
                    # Boot entries that belong to the caller's disk: a copy, never the file.
                    shutil.copyfile(sidecar, efivars_win)
                else:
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
                _netdev(",".join(forwards), restrict=opts.pop("network", None) == "none"),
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
            launch.run(["wsl", "--exec", *cmd], pidfile, timeout=30)

            info = RuntimeInfo(
                host="localhost",
                api_port=hostfwd_port,
                exposed_ports=exposed_ports or None,
                vnc_port=5900 + vnc_display,
                name=name,
                agent_type=image._agent_type,
                guest_server_port=guest_port,
            )
            await self.is_ready(info)
        except BaseException:
            if launch.undo():
                _release_session_disk(
                    self._session_disks,
                    name,
                    new_overlay,
                    self._retired_session_disks,
                    session_sidecars=self._session_sidecars,
                    created_sidecar=new_efivars,
                )
            raise

        _commit_session_disk(
            self._session_disks,
            name,
            new_overlay if ephemeral else None,
            self._retired_session_disks,
            session_sidecars=self._session_sidecars,
            created_sidecar=new_efivars if ephemeral else None,
        )
        self._owned_files[name] = _file_names(new_overlay, new_efivars)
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
