"""One build of a cached image at a time, among all tasks and processes."""

from __future__ import annotations

import asyncio
import errno
import hashlib
import logging
import os
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from pathlib import Path

from cua_sandbox._paths import cua_home, guard_write

logger = logging.getLogger(__name__)

_POLL_S = 0.5
#: What a lock held through another descriptor reports (POSIX and Windows).
_HELD = {errno.EWOULDBLOCK, errno.EAGAIN, errno.EACCES, errno.EDEADLK}


def try_lock(fd: int) -> bool:
    """Whether this descriptor now has the lock of its file; closing it frees the lock."""
    try:
        if os.name == "nt":
            import msvcrt

            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno in _HELD:
            return False
        raise
    return True


@asynccontextmanager
async def build_lock(target: Path) -> AsyncIterator[None]:
    """Keep other builds of the cached file ``target`` out; look for it again
    once this is held, since the build that had the lock may have made it.

    The operating system frees the lock when its holder exits. The lock file
    stays: without it, two builds could lock two different files.
    """
    key = hashlib.sha256(os.path.abspath(target).encode()).hexdigest()[:32]
    path = cua_home() / "cua-sandbox" / "locks" / f"{key}.lock"
    guard_write(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    try:
        if not try_lock(fd):
            logger.info(f"Waiting for another build of {target}...")
            while not try_lock(fd):
                await asyncio.sleep(_POLL_S)
        yield
    finally:
        os.close(fd)
