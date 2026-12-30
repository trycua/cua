"""Downloads that never leave a partial or unverified file in place.

Every download goes to a unique temporary file next to its destination and is
renamed into place once it is complete, so parallel runs never see each other's
half-written files and an interrupted download is never mistaken for a finished
one. Standard library only.
"""

import hashlib
import os
import re
import shutil
import tempfile
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Callable, Optional, Tuple

CHUNK_SIZE = 1 << 20
_SHA256 = re.compile(r"[0-9a-f]{64}")

Progress = Callable[[int, Optional[int]], None]


class DownloadError(RuntimeError):
    """A download was incomplete or is not the expected file."""


def normalize_sha256(value: str) -> str:
    """``value`` as lowercase hex; anything but a full SHA-256 is refused."""
    digest = (value or "").strip().lower()
    if not _SHA256.fullmatch(digest):
        raise ValueError(f"{value!r} is not a SHA-256 (64 hex digits)")
    return digest


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as file:
        while chunk := file.read(CHUNK_SIZE):
            digest.update(chunk)
    return digest.hexdigest()


def _fetch(
    url: str, directory: Path, timeout: float, progress: Optional[Progress]
) -> Tuple[Path, str]:
    """``url`` in a new temporary file of ``directory``, and its SHA-256."""
    # Everything that can refuse the URL comes before the file is opened.
    if urllib.parse.urlsplit(url).scheme.lower() not in ("http", "https"):
        raise ValueError(f"not an http(s) URL: {url!r}")
    request = urllib.request.Request(url, headers={"User-Agent": "cua-bench"})
    directory.mkdir(parents=True, exist_ok=True)
    handle, name = tempfile.mkstemp(dir=directory, prefix=".download-", suffix=".partial")
    try:
        digest = hashlib.sha256()
        received = 0
        with (
            os.fdopen(handle, "wb") as file,
            urllib.request.urlopen(request, timeout=timeout) as response,
        ):
            length = response.headers.get("Content-Length")
            total = int(length) if length else None
            while chunk := response.read(CHUNK_SIZE):
                file.write(chunk)
                digest.update(chunk)
                received += len(chunk)
                if progress:
                    progress(received, total)
        if total is not None and received != total:
            raise DownloadError(f"{url}: got {received} of {total} bytes")
        return Path(name), digest.hexdigest()
    except BaseException:
        Path(name).unlink(missing_ok=True)
        raise


def download_verified(
    url: str,
    dest: Path,
    sha256: str,
    *,
    timeout: float = 60,
    progress: Optional[Progress] = None,
) -> Path:
    """``url`` at ``dest``, only if its SHA-256 is ``sha256``.

    On any failure ``dest`` keeps whatever it had before.
    """
    expected = normalize_sha256(sha256)
    partial, actual = _fetch(url, dest.parent, timeout, progress)
    try:
        if actual != expected:
            raise DownloadError(f"{url}: SHA-256 is {actual}, expected {expected}")
        os.replace(partial, dest)
    finally:
        partial.unlink(missing_ok=True)
    return dest


def reference_cache_dir() -> Path:
    """The per-user cache of reference files, shared by all runs."""
    from cua_bench.adapters.datasets import cache_dir

    return cache_dir("winarena")


def cached_reference(url: str, *, timeout: float = 60, retries: int = 3) -> Path:
    """The shared, read-only copy of ``url``, downloaded if needed.

    Stored as ``<sha256 of the URL>/<sha256 of the content>``: two URLs never
    share a file, and an entry whose content does not match its name is not used.
    """
    entry = reference_cache_dir() / hashlib.sha256(url.encode()).hexdigest()
    if entry.is_dir():
        for path in sorted(entry.iterdir()):
            if _SHA256.fullmatch(path.name) and sha256_of(path) == path.name:
                return path
    for attempt in range(1, retries + 1):
        try:
            partial, digest = _fetch(url, entry, timeout, None)
            break
        except (OSError, DownloadError):
            if attempt == retries:
                raise
    path = entry / digest
    os.replace(partial, path)
    return path


def copy_reference(url: str, dest: Path) -> Path:
    """A private copy of ``url`` at ``dest``, which the caller may modify."""
    shutil.copyfile(cached_reference(url), dest)
    return dest
