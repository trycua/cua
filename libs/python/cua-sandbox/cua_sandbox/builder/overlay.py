"""QEMU qcow2 overlay (backing file) management.

Provides the 3-layer chain:
  Layer 0 (base):    windows-11-base-v3        - unattend + cua-spacesd
  Layer 1 (user):    windows-11-{key}          - user's .winget_install()/.run() etc
  Layer 2 (session): session-{uuid}.qcow2       - ephemeral sandbox runtime
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import secrets
import shutil
import subprocess
from pathlib import Path

from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._paths import cua_home, guard_write, patched_or
from cua_sandbox._qemu_args import wsl_to_win
from cua_sandbox.disk_image import (
    QCOW2,
    AdmittedDisk,
    DiskImageRefused,
    admit,
    managed_chain,
    read_header,
)

logger = logging.getLogger(__name__)

#: Import-time default; use :func:`images_dir`.
IMAGES_DIR = cua_home() / "cua-sandbox" / "images"
_IMAGES_DIR_DEFAULT = IMAGES_DIR


def images_dir() -> Path:
    """``$CUA_HOME/cua-sandbox/images`` now (or the patched ``IMAGES_DIR``)."""
    return patched_or(IMAGES_DIR, _IMAGES_DIR_DEFAULT, "cua-sandbox", "images")


def _backing_roots() -> list[Path]:
    """Where the backing files of cua's overlays are: here, or among the disks
    the SDK pulled."""
    return [images_dir(), cua_home() / "images" / "disks"]


def _is_overlay(path: Path) -> bool:
    """Whether ``path`` (canonical) is where this module puts overlays. Pulled
    images and imported bases are deeper in the same tree, and those may never
    have a backing file."""
    root = images_dir().resolve()
    if not path.is_relative_to(root):
        return False
    parts = path.relative_to(root).parts
    return len(parts) == 2 and (parts[0] == "sessions" or parts[1] == "disk.qcow2")


def _host_path(backing: str) -> str:
    # The WSL runtime rewrites the backing path of an overlay on a Windows host.
    return wsl_to_win(backing) if os.name == "nt" else backing


def admit_boot_disk(disk: str | Path) -> AdmittedDisk:
    """Admit a disk to boot: a self-contained image from anywhere, or an
    overlay cua made whose whole chain is in cua's image storage."""
    return managed_chain(
        disk, roots=_backing_roots(), is_overlay=_is_overlay, host_path=_host_path
    )[0]


def _import_base(disk: AdmittedDisk) -> AdmittedDisk:
    """Bring a base disk from elsewhere into cua's image storage: a hard link,
    or a copy when it is on another filesystem. Kept for later overlays."""
    info = disk.path.stat()
    identity = [str(disk.path), info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns]
    key = hashlib.sha256(json.dumps(identity).encode()).hexdigest()[:32]
    target = images_dir() / "imported" / key / f"disk.{disk.format}"
    guard_write(target)
    if not target.exists():
        target.parent.mkdir(parents=True, exist_ok=True)
        partial = target.with_name(f"{secrets.token_hex(8)}.partial")
        try:
            try:
                os.link(disk.path, partial)
            except OSError:
                logger.info(f"Copying base disk {disk.path} into {target}")
                shutil.copy2(disk.path, partial)
            os.replace(partial, target)
        finally:
            partial.unlink(missing_ok=True)
    imported = admit(target)
    if imported.format != disk.format:
        raise DiskImageRefused(imported.path, f"it was {disk.format} when it was imported")
    return imported


def _qemu_img() -> str:
    """Resolve qemu-img binary."""
    found = shutil.which("qemu-img")
    if found:
        return found
    from cua_sandbox.runtime.qemu_installer import qemu_bin

    parent = Path(qemu_bin("x86_64")).parent
    for name in ["qemu-img", "qemu-img.exe"]:
        p = parent / name
        if p.exists():
            return str(p)
    raise RuntimeError("qemu-img not found")


def create_overlay(backing: Path, overlay: Path) -> Path:
    """Create a qcow2 overlay with the given backing file.

    ``backing`` has to pass :func:`admit_boot_disk`; one from outside cua's
    image storage is imported first, so that a chain never leaves it.
    """
    base = admit_boot_disk(backing)
    if not any(base.path.is_relative_to(root.resolve()) for root in _backing_roots()):
        base = _import_base(base)
    overlay.parent.mkdir(parents=True, exist_ok=True)
    target = overlay.parent.resolve() / overlay.name
    if not _is_overlay(target):
        raise ValueError(f"Overlay {target} is not in cua's image storage ({images_dir()})")
    cmd = [
        _qemu_img(),
        "create",
        "-q",
        "-f",
        "qcow2",
        "-b",
        str(base.path),
        "-F",
        base.format,
        str(target),
    ]
    subprocess.run(cmd, check=True, capture_output=True)
    logger.info(f"Created overlay: {overlay} (backing: {base.path})")
    return overlay


def check_overlay(overlay: Path) -> None:
    """Refuse an overlay that is not a sound qcow2 in cua's image storage."""
    disk = admit_boot_disk(overlay)
    if disk.format != QCOW2:
        raise RuntimeError(f"The build left no qcow2 disk at {overlay}")
    try:
        subprocess.run(
            [_qemu_img(), "check", "-q", "-f", QCOW2, str(disk.path)],
            check=True,
            capture_output=True,
        )
    except subprocess.CalledProcessError as exc:
        if exc.returncode != 3:  # 3: leaked clusters, which only waste space
            detail = (exc.stderr or b"").decode(errors="replace").strip()
            raise RuntimeError(f"The built disk {overlay} is damaged: {detail}") from exc


def backing_file(overlay: Path) -> Path | None:
    """The backing file ``overlay`` names, as a path on this host."""
    backing = read_header(overlay.resolve(strict=True)).backing
    return None if backing is None else Path(_host_path(backing))


def commit_overlay(overlay: Path) -> None:
    """Commit an overlay's changes into its backing file (flattens one level)."""
    disk = admit_boot_disk(overlay)
    cmd = [_qemu_img(), "commit", "-q", "-f", disk.format, str(disk.path)]
    subprocess.run(cmd, check=True, capture_output=True)
    logger.info(f"Committed overlay: {overlay}")


def rebase_standalone(disk: Path) -> None:
    """Remove backing file reference, making the disk standalone."""
    # The backing file is dropped without being opened, so any may be named.
    path = disk.resolve(strict=True)
    if read_header(path).format != QCOW2:
        raise DiskImageRefused(path, "it is not a qcow2")
    cmd = [_qemu_img(), "rebase", "-u", "-f", QCOW2, "-b", "", str(path)]
    subprocess.run(cmd, check=True, capture_output=True)
    logger.info(f"Rebased standalone: {disk}")


#: Bump it when the setup of the base changes (``build.SETUP_SPACESD_PS1``). Older
#: bases keep their own path, because the overlays on them still need them.
BASE_REVISION = "v3"


def base_image_path(os_type: str, version: str) -> Path:
    """Path to the cached base image (OS + cua-spacesd installed)."""
    return images_dir() / f"{os_type}-{version}-base-{BASE_REVISION}" / "disk.qcow2"


def user_image_path(os_type: str, version: str, key: str) -> Path:
    """Path to the cached user image with this ``cache.cache_key``."""
    return images_dir() / f"{os_type}-{version}-{key}" / "disk.qcow2"


def session_overlay_path(name: str) -> Path:
    """Path to an ephemeral session overlay."""
    return images_dir() / "sessions" / f"{validate_sandbox_name(name)}.qcow2"
