"""The cache of built images: what a built disk is keyed by, and when a cached
one may be used.

The QEMU builder and the Hyper-V runtime share this module. A key covers
everything that decides what is on the disk: the content of the base, the disk
format, the architecture, the OS, and every build step with the content of the
files it takes from this computer. The same inputs are stored next to the disk,
and a cached disk is used only while they and the disk's own digest match.
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import re
from pathlib import Path
from typing import Any

from cua_sandbox._atomic import atomic_file, sha256_file
from cua_sandbox._paths import cua_home, guard_write
from cua_sandbox.builder._downloads import INSTALL_UV_SH
from cua_sandbox.image import Image, registry_image

logger = logging.getLogger(__name__)

#: Bump it when the inputs change or an older build cannot be trusted: it is in
#: every key, so no disk cached under another version is ever used.
CACHE_VERSION = "v2"

#: Files up to this size are hashed every time; the digest of a larger one is
#: remembered for as long as its identity, size and times stay the same.
_ALWAYS_HASH_BYTES = 64 << 20

_DIGEST_RE = re.compile(r"[0-9a-f]{64}")


def _identity(path: Path) -> list[Any]:
    info = path.stat()
    return [
        str(path),
        info.st_dev,
        info.st_ino,
        info.st_size,
        info.st_mtime_ns,
        info.st_ctime_ns,
    ]


def _json_sha256(value: Any) -> str:
    return hashlib.sha256(json.dumps(value, sort_keys=True).encode()).hexdigest()


def content_digest(path: str | Path) -> str:
    """The SHA-256 of the content of ``path``.

    Raises ``OSError`` when it cannot be read, and ``RuntimeError`` when it is
    written to meanwhile.
    """
    path = Path(path).resolve(strict=True)
    before = _identity(path)
    remembered = cua_home() / "cua-sandbox" / "digests" / _json_sha256(before)
    large = path.stat().st_size > _ALWAYS_HASH_BYTES
    if large:
        try:
            digest = remembered.read_text(encoding="ascii")
        except (OSError, UnicodeDecodeError):
            digest = ""
        if _DIGEST_RE.fullmatch(digest):
            return digest
        logger.info(f"Hashing {path} (once, until it changes)...")
    digest = sha256_file(path)
    if _identity(path) != before:
        raise RuntimeError(f"{path} changed while it was being read; try again")
    if large:
        try:
            guard_write(remembered)
            with atomic_file(remembered) as partial:
                partial.write_text(digest, encoding="ascii")
        except OSError as error:  # e.g. a read-only cua home
            logger.debug(f"Cannot remember the digest of {path}: {error}")
    return digest


def _step_inputs(step: dict, os_type: str) -> dict:
    """A build step, with the content of what it takes from this computer and
    the pins of what it downloads."""
    from cua_sandbox.builder.executor import _find_app_install_script

    content: dict[str, Any] = {}
    if step["type"] == "app_install":
        script = _find_app_install_script(step["app_id"], os_type)
        content["script"] = script and hashlib.sha256(script.encode()).hexdigest()
    elif step["type"] == "uv_install" and os_type != "windows":
        content["script"] = hashlib.sha256(INSTALL_UV_SH.encode()).hexdigest()
    elif step["type"] == "apk_install":
        content["apks"] = [content_digest(p) for p in step["packages"] if os.path.exists(p)]
    elif step["type"] == "pwa_install" and step.get("keystore"):
        content["keystore"] = content_digest(step["keystore"])
    return {"step": step, "content": content}


def cache_inputs(image: Image, base: Path, *, disk_format: str, arch: str) -> dict[str, Any]:
    """Everything that decides what is on the disk built from ``image`` on ``base``.

    Reads the base and every copied file, so call it off the event loop. A file
    that cannot be read raises ``OSError``. Environment values are only in it as
    digests, because it is stored next to the disk.
    """
    resolved = image._resolved
    inputs = {
        "version": CACHE_VERSION,
        "base": {
            "sha256": content_digest(base),
            "reference": registry_image(image) if image._disk_path is None else None,
            "digest": resolved.digest if resolved else None,
        },
        "format": disk_format,
        "arch": arch,
        "os_type": image.os_type,
        "distro": image.distro,
        "os_version": image.version,
        "env": [[k, hashlib.sha256(v.encode()).hexdigest()] for k, v in image._env],
        # A file copied to a directory keeps its name.
        "files": [[os.path.basename(src), dst, content_digest(src)] for src, dst in image._files],
        "steps": [_step_inputs(step, image.os_type) for step in image._layers],
    }
    # As it reads back from the metadata file (tuples become lists).
    return json.loads(json.dumps(inputs))


def cache_key(inputs: dict[str, Any]) -> str:
    """The name of the disk built from ``inputs`` in the cache."""
    return f"{CACHE_VERSION}-{_json_sha256(inputs)[:32]}"


def _metadata_path(disk: Path) -> Path:
    return disk.with_suffix(".json")


def write_metadata(disk: Path, inputs: dict[str, Any]) -> None:
    """Record what ``disk`` was built from. Written last: without it the disk is
    not a finished one."""
    guard_write(_metadata_path(disk))
    record = {"inputs": inputs, "disk_sha256": content_digest(disk)}
    with atomic_file(_metadata_path(disk)) as partial:
        partial.write_text(json.dumps(record, indent=2), encoding="utf-8")


def is_cached(disk: Path, inputs: dict[str, Any]) -> bool:
    """Whether ``disk`` is a finished image, built from exactly ``inputs``, that
    nothing has changed since."""
    if not disk.is_file():
        return False
    try:
        record = json.loads(_metadata_path(disk).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        record = None
    if not isinstance(record, dict) or record.get("inputs") != inputs:
        logger.warning(f"Not using the cached image {disk}: its metadata does not match")
        return False
    if record.get("disk_sha256") != content_digest(disk):
        logger.warning(f"Not using the cached image {disk}: it changed after it was built")
        return False
    return True


def require_unchanged(before: dict[str, Any], after: dict[str, Any]) -> None:
    """Refuse a build whose base or files were edited while it ran: the disk
    would not be what its key says."""
    if before != after:
        changed = ", ".join(k for k in before if before[k] != after[k])
        raise RuntimeError(
            f"The inputs of the image changed while it was being built ({changed}); "
            "it is not cached. Build it again"
        )
