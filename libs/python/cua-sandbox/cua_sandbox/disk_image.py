"""Admission of VM disk images, by their headers, before any QEMU tool opens them.

Several disk formats can name other files: a qcow2 backing file or external
data file, a VMDK extent, a VHD parent. QEMU opens those files with the user's
rights and shows their contents to the guest. An image somebody else made must
therefore never reach ``qemu-img`` (not even ``qemu-img info``) or QEMU before
this module has read its header:

* :func:`admit`: an image from outside. A self-contained qcow2 or a raw disk,
  nothing else.
* :func:`managed_chain`: a qcow2 chain cua made in its own image storage.

Only headers are read, and a file an image names is never opened to decide
about that image. The format is always passed on explicitly, so QEMU never
guesses it from bytes a guest or an image author controls. The rules are those
of ``cua-vmm``'s ``disk_image.rs``.
"""

from __future__ import annotations

import os
import stat
import struct
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import BinaryIO, Optional

QCOW2 = "qcow2"
RAW = "raw"

_QCOW2_MAGIC = b"QFI\xfb"
_V2_HEADER = 72
_V3_HEADER = 104

# incompatible_features: the guest data is in another file.
_INCOMPAT_DATA_FILE = 1 << 2
# Dirty, corrupt, compression type and extended L2 entries: these change how
# this file is read, never which files are.
_INCOMPAT_KNOWN = 1 << 0 | 1 << 1 | 1 << 3 | 1 << 4
# autoclear_features: the external data file is raw.
_AUTOCLEAR_RAW_DATA_FILE = 1 << 1

_EXT_END = 0
_EXT_BACKING_FORMAT = 0xE2792ACA
_EXT_DATA_FILE = 0x44415441
_EXT_CRYPTO = 0x0537BE77

_MAX_BACKING_NAME = 1023  # the largest backing file name QEMU accepts
_MAX_VIRTUAL_SIZE = 1 << 50
_MAX_CHAIN = 16
# Bytes at the start and end of a file searched for other formats.
_PROBE_HEAD = 4096
_PROBE_TAIL = 512

_TRUNCATED = "its qcow2 header is truncated"
_MALFORMED_EXTENSIONS = "its qcow2 header extensions are malformed"

_SIGNATURES: tuple[tuple[bytes, str], ...] = (
    (b"KDMV", "a VMDK disk"),
    (b"COWD", "a VMDK disk"),
    (b"conectix", "a VHD disk"),
    (b"vhdxfile", "a VHDX disk"),
    (b"QED\0", "a QED disk"),
    (b"<<< ", "a VDI disk"),
    (b"Bochs Virtual HD Image", "a Bochs disk"),
    (b"WithoutFreeSpace", "a Parallels disk"),
    (b"WithouFreSpacExt", "a Parallels disk"),
    (b"#!/bin/sh\n#V2.0 Format\n", "a cloop image"),
    (b"LUKS\xba\xbe", "a LUKS encrypted disk"),
    (b"json:", "a QEMU block device description"),
    (b"nbd:", "a QEMU block device description"),
    (b"nbd+unix:", "a QEMU block device description"),
)
_VDI_SIGNATURE = struct.pack("<I", 0xBEDA107F)


class DiskImageRefused(ValueError):
    """A disk image that QEMU must not open."""

    def __init__(self, path: Path, why: str) -> None:
        super().__init__(f"disk image {path} is refused: {why}")


@dataclass(frozen=True)
class AdmittedDisk:
    """A disk whose header was checked: opening ``path`` (canonical) as
    ``format`` opens no file but the ones checked with it."""

    path: Path
    format: str


@dataclass(frozen=True)
class DiskHeader:
    """What the header of a disk says. ``backing`` is as the image names it."""

    format: str
    backing: Optional[str] = None
    backing_format: Optional[str] = None


class _Malformed(ValueError):
    pass


def admit(path: str | Path) -> AdmittedDisk:
    """Admit an image from outside: a self-contained qcow2 or a raw disk."""
    canonical = Path(path).resolve(strict=True)
    header = read_header(canonical)
    if header.backing is not None:
        raise DiskImageRefused(
            canonical,
            f"it is a qcow2 with a backing file ({header.backing!r}); flatten it first with "
            "`qemu-img convert -O qcow2 <disk> <new disk>`, if you trust it",
        )
    _require_no_stray_backing_format(canonical, header)
    return AdmittedDisk(canonical, header.format)


def admit_iso(path: str | Path) -> AdmittedDisk:
    """Admit an installer ISO, which is only ever attached as raw."""
    disk = admit(path)
    if disk.format != RAW:
        raise DiskImageRefused(disk.path, "it is used as an ISO but it is a qcow2 disk")
    return disk


def managed_chain(
    path: str | Path,
    *,
    roots: Sequence[Path],
    is_overlay: Callable[[Path], bool],
    host_path: Callable[[str], str] = lambda name: name,
) -> list[AdmittedDisk]:
    """The backing chain of ``path``, the file itself first, all admitted.

    Only a file for which ``is_overlay`` holds may have a backing file, and
    every backing file must be in one of ``roots``. Each is placed there before
    it is opened, and its format must be the one the overlay records.
    ``host_path`` maps a recorded backing name to a path on this host.
    """
    canonical_roots = [r.resolve() for r in roots]
    current = Path(path).resolve(strict=True)
    chain: list[AdmittedDisk] = []
    recorded: Optional[str] = None
    while True:
        header = read_header(current)
        if chain and recorded != header.format:
            raise DiskImageRefused(
                current,
                f"it is {header.format}, but the disk on top of it records "
                f"{recorded or 'no format'}",
            )
        chain.append(AdmittedDisk(current, header.format))
        if header.backing is None:
            _require_no_stray_backing_format(current, header)
            return chain
        if not is_overlay(current):
            raise DiskImageRefused(
                current,
                f"it has a backing file ({header.backing!r}), but cua did not create it; flatten "
                "it first with `qemu-img convert -O qcow2 <disk> <new disk>`, if you trust it",
            )
        name = Path(host_path(header.backing))
        # Placed by its name first: resolving a path already touches it.
        if (
            not name.is_absolute()
            or ".." in name.parts
            or not any(name.is_relative_to(r) for r in (*roots, *canonical_roots))
        ):
            raise DiskImageRefused(current, _outside(header.backing))
        backing = name.resolve(strict=True)
        if not any(backing.is_relative_to(r) for r in canonical_roots):
            raise DiskImageRefused(current, _outside(header.backing))
        if len(chain) >= _MAX_CHAIN or any(d.path == backing for d in chain):
            raise DiskImageRefused(current, "its backing chain is a loop or too long")
        recorded = header.backing_format
        current = backing


def _outside(backing: str) -> str:
    return (
        f"its backing file ({backing!r}) is outside cua's image storage; "
        "delete this overlay to have it rebuilt"
    )


def _require_no_stray_backing_format(path: Path, header: DiskHeader) -> None:
    if header.backing_format is not None:
        raise DiskImageRefused(
            path, "it is a qcow2 that names a backing format without a backing file"
        )


def _open_regular(path: Path) -> tuple[BinaryIO, int]:
    """Open regular file ``path`` (canonical, so not a symlink). A FIFO or a
    device is refused without waiting for its other end."""
    if not stat.S_ISREG(os.lstat(path).st_mode):
        raise DiskImageRefused(path, "it is not a regular file")
    flags = os.O_RDONLY
    for name in ("O_BINARY", "O_NONBLOCK", "O_NOFOLLOW", "O_CLOEXEC"):
        flags |= getattr(os, name, 0)
    file = os.fdopen(os.open(path, flags), "rb")
    info = os.fstat(file.fileno())
    if not stat.S_ISREG(info.st_mode):
        file.close()
        raise DiskImageRefused(path, "it is not a regular file")
    return file, info.st_size


def read_header(path: Path) -> DiskHeader:
    """Read the header of ``path``: a qcow2 without external data (its backing
    file is for the caller to judge), or a raw disk."""
    file, length = _open_regular(path)
    with file:
        if length == 0:
            raise DiskImageRefused(path, "it is empty")
        head = file.read(_PROBE_HEAD)
        if head.startswith(_QCOW2_MAGIC):
            try:
                cluster = _cluster_size(head)
                file.seek(0)
                return _parse_qcow2(file.read(cluster), cluster)
            except _Malformed as exc:
                raise DiskImageRefused(path, str(exc)) from None
        file.seek(max(0, length - _PROBE_TAIL))
        tail = file.read(_PROBE_TAIL)
    other = _other_format(head, tail)
    if other is not None:
        raise DiskImageRefused(
            path,
            f"it is {other}; only self-contained qcow2 and raw disks are supported (convert it "
            "with `qemu-img convert -O qcow2 <disk> <new disk>`, if you trust it)",
        )
    return DiskHeader(RAW)


def _other_format(head: bytes, tail: bytes) -> Optional[str]:
    """The structured format of a file that is not qcow2, by the signatures
    QEMU probes for."""
    for magic, name in _SIGNATURES:
        if head.startswith(magic):
            return name
    # VDI's signature proper: the text before it is free-form.
    if head[64:68] == _VDI_SIGNATURE:
        return "a VDI disk"
    if _is_vmdk_descriptor(head):
        return "a VMDK descriptor"
    # The footers of a fixed VHD (512 bytes, or 511 from old Virtual PC) and of a DMG.
    if tail.startswith(b"conectix") or tail[1:9] == b"conectix":
        return "a VHD disk"
    if tail.startswith(b"koly"):
        return "a DMG image"
    return None


def _is_vmdk_descriptor(head: bytes) -> bool:
    """Whether ``head`` starts a VMDK descriptor, read as QEMU's probe does:
    the first line that is neither blank nor a comment sets ``version``. The
    usual first comment is enough too. A byte order mark and lines that end in
    a lone CR hide nothing."""
    text = head.removeprefix(b"\xef\xbb\xbf").lstrip()
    if text[:21].lower() == b"# disk descriptorfile":
        return True
    for line in text.replace(b"\r", b"\n").split(b"\n"):
        line = line.strip()
        if line and not line.startswith(b"#"):
            return line[:7].lower() == b"version" and line[7:].lstrip().startswith(b"=")
    return False


def _uint(data: bytes, at: int, size: int) -> int:
    field = data[at : at + size]
    if len(field) != size:
        raise _Malformed(_TRUNCATED)
    return int.from_bytes(field, "big")


def _cluster_size(head: bytes) -> int:
    """The cluster size of the qcow2 starting with ``head``: the header, its
    extensions and the backing file name are all in cluster 0."""
    version = _uint(head, 4, 4)
    if version == 1:
        raise _Malformed("it is a QCOW version 1 disk, which is not supported")
    if version not in (2, 3):
        raise _Malformed(f"its qcow2 version ({version}) is not supported")
    bits = _uint(head, 20, 4)
    if not 9 <= bits <= 21:
        raise _Malformed(f"its qcow2 cluster size (2^{bits}) is invalid")
    return 1 << bits


def _parse_qcow2(data: bytes, cluster: int) -> DiskHeader:
    """Parse the first cluster of a qcow2 (shorter when the file is)."""
    version = _uint(data, 4, 4)
    backing_at = _uint(data, 8, 8)
    backing_len = _uint(data, 16, 4)
    size = _uint(data, 24, 8)
    if not 0 < size <= _MAX_VIRTUAL_SIZE:
        raise _Malformed(f"its qcow2 virtual size ({size} bytes) is invalid")
    if _uint(data, 32, 4) != 0:
        raise _Malformed("it is encrypted, which is not supported")
    header_len = _V2_HEADER
    if version == 3:
        incompatible = _uint(data, 72, 8)
        autoclear = _uint(data, 88, 8)
        if incompatible & _INCOMPAT_DATA_FILE or autoclear & _AUTOCLEAR_RAW_DATA_FILE:
            raise _Malformed("it keeps its data in an external data file")
        if incompatible & ~_INCOMPAT_KNOWN:
            raise _Malformed(f"it uses unknown incompatible qcow2 features ({incompatible:#x})")
        header_len = _uint(data, 100, 4)
        if not _V3_HEADER <= header_len <= cluster or header_len % 8:
            raise _Malformed(f"its qcow2 header length ({header_len}) is invalid")
    if len(data) < header_len:
        raise _Malformed(_TRUNCATED)

    backing: Optional[str] = None
    ext_end = cluster
    if backing_at or backing_len:
        if not backing_at or not backing_len:
            raise _Malformed("its qcow2 header has half a backing file reference")
        if not header_len <= backing_at < cluster:
            raise _Malformed("its qcow2 backing file name is outside the header")
        if backing_len > min(_MAX_BACKING_NAME, cluster - backing_at):
            raise _Malformed("its qcow2 backing file name is too long")
        name = data[backing_at : backing_at + backing_len]
        if len(name) != backing_len:
            raise _Malformed(_TRUNCATED)
        try:
            backing = name.decode("utf-8")
        except UnicodeDecodeError:
            backing = "\0"
        if "\0" in backing:
            raise _Malformed("its qcow2 backing file name is not text")
        ext_end = backing_at

    return DiskHeader(QCOW2, backing, _walk_extensions(data, header_len, ext_end))


def _walk_extensions(data: bytes, at: int, end: int) -> Optional[str]:
    """Check the header extensions, exactly as far as QEMU reads them, and
    return the backing format they name."""
    backing_format: Optional[str] = None
    while at < end:
        kind, length = _uint(data, at, 4), _uint(data, at + 4, 4)
        at += 8
        if at > end:
            raise _Malformed(_MALFORMED_EXTENSIONS)
        if kind == _EXT_END:
            break
        # The padding ends in the header as well.
        padded = (length + 7) & ~7
        if padded > end - at:
            raise _Malformed(_MALFORMED_EXTENSIONS)
        value = data[at : at + length]
        if len(value) != length:
            raise _Malformed(_TRUNCATED)
        if kind == _EXT_DATA_FILE:
            raise _Malformed("it names an external data file")
        if kind == _EXT_CRYPTO:
            raise _Malformed("it is encrypted, which is not supported")
        if kind == _EXT_BACKING_FORMAT:
            if backing_format is not None:
                raise _Malformed("it names two backing formats")
            backing_format = value.decode("utf-8", "replace")
        at += padded
    return backing_format
