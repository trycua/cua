"""Persistent state tracking for local sandboxes.

Each running local sandbox writes a JSON file at
``$CUA_HOME/sandboxes/{name}.json`` (default ``~/.cua/sandboxes``). This lets
later connect and delete commands route to the original runtime across process
restarts.

Ephemeral sandboxes never write state files.

A record can hold secrets: the cua-spacesd token (``env_token``), the SSH and
VNC passwords of a VM driven over those, and whatever the image dict carries,
such as ``env`` values or a ``keystore_password``. So the directory is ``0700``
and every file ``0600``, a file is replaced whole or not at all, and neither may
be a symlink. Writers hold the same ``.lock`` file as the Rust core
(``cua-sandbox-core``'s ``StateStore``), which writes these files too; readers
need no lock.
"""

from __future__ import annotations

import json
import os
import stat
import time
from collections.abc import Iterator
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Optional

from cua_sandbox._atomic import atomic_file
from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._paths import cua_home, guard_write, patched_or

#: Import-time default; tests may patch it. Use :func:`state_dir`.
SANDBOX_STATE_DIR = cua_home() / "sandboxes"
_IMPORT_DEFAULT = SANDBOX_STATE_DIR

#: Taken by every writer, here and in the Rust core. Not a ``*.json`` file, so
#: no listing shows it.
_LOCK_NAME = ".lock"


class UnsafeStatePathError(PermissionError):
    """The state directory or a state file is a symlink, or not what it should be."""


def state_dir() -> Path:
    """``$CUA_HOME/sandboxes`` now (or the patched ``SANDBOX_STATE_DIR``)."""
    return patched_or(SANDBOX_STATE_DIR, _IMPORT_DEFAULT, "sandboxes")


def _state_path(name: str) -> Path:
    return state_dir() / f"{validate_sandbox_name(name)}.json"


def _is_link(info: os.stat_result) -> bool:
    """A symlink or, on Windows, a reparse point that leads elsewhere (a junction)."""
    return stat.S_ISLNK(info.st_mode) or bool(getattr(info, "st_reparse_tag", 0) & 0x20000000)


def _is_loose(info: os.stat_result) -> bool:
    """Whether other users have access to something this user owns."""
    return os.name == "posix" and info.st_uid == os.geteuid() and bool(info.st_mode & 0o077)


def _check_dir(directory: Path) -> bool:
    """Whether the state directory exists. A real one is made private (0700)."""
    try:
        info = directory.lstat()
    except FileNotFoundError:
        return False
    if _is_link(info) or not stat.S_ISDIR(info.st_mode):
        raise UnsafeStatePathError(f"refusing to use {directory}: it is not a real directory")
    if _is_loose(info):
        directory.chmod(0o700)
    return True


def _check_file(path: Path) -> bool:
    """Whether the state file exists. Anything but a regular file is refused."""
    try:
        info = path.lstat()
    except FileNotFoundError:
        return False
    if _is_link(info) or not stat.S_ISREG(info.st_mode):
        raise UnsafeStatePathError(f"refusing to use {path}: it is not a regular file")
    return True


def _open(path: Path, flags: int) -> int:
    """Open a regular file, never through a symlink, and make it private (0600)."""
    _check_file(path)
    # O_NOFOLLOW and O_NONBLOCK: it may have been replaced since the check.
    flags |= getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags | getattr(os, "O_BINARY", 0), 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode):
            raise UnsafeStatePathError(f"refusing to use {path}: it is not a regular file")
        if _is_loose(info):
            os.fchmod(fd, 0o600)
    except BaseException:
        os.close(fd)
        raise
    return fd


def _lock(fd: int) -> None:
    """Wait for the exclusive lock Rust's ``File::lock`` takes; closing ``fd`` frees it."""
    if os.name != "nt":
        import fcntl

        fcntl.flock(fd, fcntl.LOCK_EX)
        return
    import msvcrt

    while True:
        try:
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
            return
        except PermissionError:  # another writer holds it
            time.sleep(0.01)


@contextmanager
def _exclusive(directory: Path) -> Iterator[None]:
    """Keep every other writer out, so a read-modify-write loses no change."""
    guard_write(directory)
    if not _check_dir(directory):
        directory.mkdir(mode=0o700, parents=True, exist_ok=True)
        _check_dir(directory)
    fd = _open(directory / _LOCK_NAME, os.O_RDWR | os.O_CREAT)
    try:
        _lock(fd)
        yield
    finally:
        os.close(fd)


def _read(path: Path) -> Optional[dict]:
    """The record in ``path``; None when there is none or it is damaged."""
    try:
        with open(_open(path, os.O_RDONLY), "rb") as f:
            data = json.loads(f.read())
    except UnsafeStatePathError:
        raise
    except (ValueError, OSError):
        return None
    return data if isinstance(data, dict) else None


def _write(path: Path, data: dict) -> None:
    """Replace ``path`` in one step, with the lock held. It is 0600 from the start."""
    guard_write(path)
    _check_file(path)
    text = json.dumps(data, indent=2)
    attempts = 50 if os.name == "nt" else 1
    for attempt in range(1, attempts + 1):
        try:
            with atomic_file(path) as partial:
                partial.write_text(text, encoding="utf-8")
            return
        except PermissionError:
            # Windows cannot replace a file while a reader has it open.
            if attempt == attempts:
                raise
            time.sleep(0.01)


def save(
    name: str,
    *,
    runtime_type: str,
    image: dict,
    host: str,
    api_port: int,
    exposed_ports: Optional[dict] = None,
    vnc_port: Optional[int] = None,
    qmp_port: Optional[int] = None,
    grpc_port: Optional[int] = None,
    adb_serial: Optional[str] = None,
    sdk_root: Optional[str] = None,
    disk_path: Optional[str] = None,
    iso_path: Optional[str] = None,
    os_type: Optional[str] = None,
    vnc_display: Optional[int] = None,
    memory_mb: Optional[int] = None,
    cpu_count: Optional[int] = None,
    arch: Optional[str] = None,
    network: Optional[str] = None,
    owned_files: Optional[list[str]] = None,
    environment: Optional[str] = None,
    ssh_port: Optional[int] = None,
    ssh_username: Optional[str] = None,
    ssh_password: Optional[str] = None,
    ssh_key_filename: Optional[str] = None,
    ssh_host_key_file: Optional[str] = None,
    vnc_host: Optional[str] = None,
    vnc_password: Optional[str] = None,
    status: str = "running",
) -> None:
    """Write or overwrite the state file for a local sandbox."""
    path = _state_path(name)
    data: dict[str, Any] = {
        "name": name,
        "runtime_type": runtime_type,
        "image": image,
        "host": host,
        "api_port": api_port,
        "exposed_ports": exposed_ports,
        "vnc_port": vnc_port,
        "qmp_port": qmp_port,
        "grpc_port": grpc_port,
        "adb_serial": adb_serial,
        "sdk_root": sdk_root,
        "disk_path": disk_path,
        "iso_path": iso_path,
        "os_type": os_type,
        "vnc_display": vnc_display,
        "memory_mb": memory_mb,
        "cpu_count": cpu_count,
        "arch": arch,
        "network": network,
        "owned_files": owned_files,
        "environment": environment,
        "ssh_port": ssh_port,
        "ssh_username": ssh_username,
        "ssh_password": ssh_password,
        "ssh_key_filename": ssh_key_filename,
        "ssh_host_key_file": ssh_host_key_file,
        "vnc_host": vnc_host,
        "vnc_password": vnc_password,
        "status": status,
        "created_at": datetime.now(timezone.utc).isoformat(),
    }
    with _exclusive(path.parent):
        _write(path, data)


def load(name: str) -> Optional[dict]:
    """Load state for a named sandbox, or None if not found.

    Raises :class:`UnsafeStatePathError` for a symlink.
    """
    path = _state_path(name)
    return _read(path) if _check_dir(path.parent) else None


def name_taken(name: str) -> RuntimeError:
    """The error for a create that must not reuse the sandbox ``name``."""
    return RuntimeError(
        f"A sandbox named {name!r} already exists; delete it first with "
        f"Sandbox.delete({name!r}), or use another name"
    )


def update(name: str, **fields: Any) -> None:
    """Update specific fields in an existing state file."""
    path = _state_path(name)
    if not _check_dir(path.parent) or not _check_file(path):
        return
    with _exclusive(path.parent):
        data = _read(path)
        if data is None:  # deleted meanwhile, or damaged
            return
        data.update(fields)
        _write(path, data)


def mark_stopped(seen: dict) -> Optional[str]:
    """Record that the sandbox of ``seen``, a record from :func:`list_all`, is
    not running, unless its record changed since: a suspend that finished
    meanwhile has to stay a suspend, or nothing would resume its snapshot.

    Returns the status it has now, None when it was deleted.
    """
    path = _state_path(seen["name"])
    if not _check_dir(path.parent) or not _check_file(path):
        return None
    with _exclusive(path.parent):
        data = _read(path)
        if data == seen:
            data = {**seen, "status": "stopped"}
            _write(path, data)
    return data.get("status", "unknown") if data else None


def delete(name: str) -> None:
    """Remove the state file for a sandbox."""
    path = _state_path(name)
    if not _check_dir(path.parent) or not os.path.lexists(path):
        return
    with _exclusive(path.parent):  # or an update in progress would bring it back
        path.unlink(missing_ok=True)


def list_all() -> list[dict]:
    """Return all state file contents, without files that are damaged or symlinks."""
    directory = state_dir()
    if not _check_dir(directory):
        return []
    result = []
    for path in directory.glob("*.json"):
        try:
            data = _read(path)
        except UnsafeStatePathError:
            continue
        if data is not None:
            result.append(data)
    return result
