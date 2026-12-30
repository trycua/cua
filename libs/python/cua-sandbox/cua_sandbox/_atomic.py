"""Files that appear under their final name complete, or not at all.

Work happens on a private name in the destination's directory, so publishing is
one rename on one filesystem. A failed or interrupted writer leaves whatever
had the final name before.
"""

from __future__ import annotations

import hashlib
import os
import secrets
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path


def _fsync_dir(path: Path) -> None:
    if os.name == "nt":  # Windows cannot open a directory
        return
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def sha256_file(path: Path) -> str:
    """The hex SHA-256 of a file's content."""
    with open(path, "rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def publish(partial: Path, dest: Path) -> None:
    """Flush the finished ``partial`` to disk and give it the name ``dest``."""
    os.chmod(partial, 0o600)
    with open(partial, "r+b") as f:
        os.fsync(f.fileno())
    os.replace(partial, dest)
    _fsync_dir(dest.parent)


def publish_dir(staged: Path, dest: Path, marker: Path) -> None:
    """Give the finished directory ``staged`` the name ``dest``.

    ``marker`` is a relative path that every complete directory has. A ``dest``
    without it is an unfinished install and is replaced; one with it was put
    there by another process meanwhile and is kept.
    """
    dest.parent.mkdir(parents=True, exist_ok=True)
    try:
        if (dest / marker).exists():
            return
        if os.path.lexists(dest):
            dest.rename(staged.with_name(f"{staged.name}.replaced"))
        staged.rename(dest)
    except OSError:
        if not (dest / marker).exists():
            raise


@contextmanager
def atomic_file(dest: Path) -> Iterator[Path]:
    """A new empty file (0600) to fill; it becomes ``dest`` when the block succeeds."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    partial = dest.with_name(f"{dest.name}.{secrets.token_hex(8)}.partial")
    os.close(os.open(partial, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
    try:
        yield partial
        publish(partial, dest)
    finally:
        partial.unlink(missing_ok=True)


@contextmanager
def staging_dir(parent: Path, prefix: str) -> Iterator[Path]:
    """A new directory (0700) in ``parent``, removed with what is left in it."""
    parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(
        dir=parent, prefix=prefix, suffix=".partial", ignore_cleanup_errors=True
    ) as path:
        yield Path(path)
