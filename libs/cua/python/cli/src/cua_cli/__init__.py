"""The Rust `cua` CLI for the `cua` Python package (run through its `cua`
console command).

The PyPI wheel is thin: it carries no binary, only `_release.json`, which
names the signed CLI archive of this exact release on GitHub Releases for
each platform with its size and SHA-256. The first run downloads the archive
for this machine, checks the hash and unpacks it into a per-version cache;
later runs start the cached binary directly.

Overrides (offline, air-gapped or pinned installs):
  CUA_CLI_BINARY         use this `cua` executable; nothing is downloaded
  CUA_CLI_DOWNLOAD_BASE  fetch the archives from this URL (a mirror, or
                         file:///dir/ holding them); the hashes still apply
  CUA_CLI_CACHE_DIR      where downloaded CLIs live
A leading `~` in the two paths is the home directory.

`python -m cua_cli fetch` downloads ahead of time (for Docker images and CI);
`python -m cua_cli path` prints the binary it would run.

A wheel built with the binary inside (`cua_cli/bin/`, local and CI builds)
uses that and never downloads.
"""

from __future__ import annotations

import hashlib
import http.client
import json
import os
import platform
import shutil
import sys
import tarfile
import tempfile
import urllib.parse
import urllib.request
import zipfile
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
EXE = "cua.exe" if os.name == "nt" else "cua"
BINARY_ENV = "CUA_CLI_BINARY"
BASE_ENV = "CUA_CLI_DOWNLOAD_BASE"
CACHE_ENV = "CUA_CLI_CACHE_DIR"
VERIFIED = ".sha256"


class FetchError(RuntimeError):
    """The CLI could not be downloaded or verified."""


def bundled() -> Path:
    """Where a wheel built with the binary inside installs it."""
    return HERE / "bin" / EXE


def release() -> dict | None:
    """The `_release.json` manifest of a thin wheel, if any."""
    path = HERE / "_release.json"
    return json.loads(path.read_text()) if path.is_file() else None


def platform_key() -> str:
    """This machine's key in the manifest, e.g. `darwin-arm64`, `windows-x64`."""
    machine = platform.machine().lower()
    arch = {"x86_64": "x64", "amd64": "x64", "arm64": "arm64", "aarch64": "arm64"}.get(machine)
    system = {"darwin": "darwin", "linux": "linux", "win32": "windows"}.get(sys.platform)
    if arch is None or system is None:
        raise FetchError(f"no cua CLI build for {sys.platform}/{machine}")
    if system == "linux" and platform.libc_ver()[0] not in ("glibc", ""):
        raise FetchError("the cua CLI needs glibc 2.31 or newer (musl is not supported)")
    return f"{system}-{arch}"


def _absolute(path: str) -> Path:
    """`path` with `~` expanded (a Dockerfile or an MCP config sets it as
    written), still valid after the process changes directory."""
    try:
        return Path(path).expanduser().absolute()
    except RuntimeError as e:
        raise FetchError(
            f"cannot find the home directory for {path}: set HOME, or {CACHE_ENV} or {BINARY_ENV} to an absolute path"
        ) from e


def _override() -> Path | None:
    """The `cua` executable $CUA_CLI_BINARY names, if set."""
    path = os.environ.get(BINARY_ENV)
    return _absolute(path) if path else None


def cache_root() -> Path:
    if os.environ.get(CACHE_ENV):
        return _absolute(os.environ[CACHE_ENV])
    if sys.platform == "darwin":
        return _absolute("~/Library/Caches") / "cua" / "cli"
    if os.name == "nt":
        return _absolute(os.environ.get("LOCALAPPDATA") or "~/AppData/Local") / "cua" / "cli"
    return _absolute(os.environ.get("XDG_CACHE_HOME") or "~/.cache") / "cua" / "cli"


def _cached(manifest: dict, key: str) -> Path:
    return cache_root() / manifest["version"] / key


def _download(url: str, dest: Path, size: int, sha256: str) -> None:
    h = hashlib.sha256()
    got = 0
    try:
        with urllib.request.urlopen(url, timeout=60) as r, dest.open("wb") as out:
            while chunk := r.read(1 << 20):
                got += len(chunk)
                if got > size:
                    raise FetchError(f"{url} is larger than the {size} bytes the wheel expects")
                h.update(chunk)
                out.write(chunk)
    except (OSError, http.client.HTTPException, ValueError) as e:  # ValueError: a non-ASCII URL
        raise FetchError(f"cannot download {url}: {e}") from e
    if got != size or h.hexdigest() != sha256:
        raise FetchError(
            f"{url} does not match this cua-cli release (sha256 {h.hexdigest()}, expected {sha256})"
        )


def _unpack(archive: Path, dest: Path) -> None:
    """Unpack the flat release archive: regular files only, no paths."""
    if archive.name.endswith(".zip"):
        with zipfile.ZipFile(archive) as z:
            for info in z.infolist():
                if info.is_dir():
                    continue
                if Path(info.filename).name != info.filename or info.filename.startswith("."):
                    raise FetchError(f"unexpected entry {info.filename!r} in {archive.name}")
                with z.open(info) as src, (dest / info.filename).open("wb") as out:
                    shutil.copyfileobj(src, out)
    else:
        with tarfile.open(archive, "r:gz") as t:
            for m in t.getmembers():
                name = m.name[2:] if m.name.startswith("./") else m.name
                if m.isdir() and name in ("", "."):
                    continue
                if not m.isfile() or Path(name).name != name or name.startswith("."):
                    raise FetchError(f"unexpected entry {m.name!r} in {archive.name}")
                src = t.extractfile(m)
                with (dest / name).open("wb") as out:
                    shutil.copyfileobj(src, out)
                (dest / name).chmod(0o755)


def _verified(final: Path, sha256: str) -> bool:
    """Whether `final` holds the complete, checked CLI of this release."""
    marker = final / VERIFIED
    return (final / EXE).is_file() and marker.is_file() and marker.read_text().strip() == sha256


def _base_url(manifest: dict[str, Any]) -> str:
    base = os.environ.get(BASE_ENV) or manifest["base_url"]
    # The value is never echoed: it may hold a password.
    try:
        parts = urllib.parse.urlsplit(base)
    except ValueError:
        raise FetchError(f"{BASE_ENV} is not a valid URL") from None
    if parts.scheme not in ("https", "http", "ftp", "file"):
        raise FetchError(f"{BASE_ENV} must be a URL that starts with https://, http://, ftp:// or file:///")
    if "@" in parts.netloc:
        raise FetchError(f"{BASE_ENV} must not contain a user name or password")
    # The archive name goes at the end of the URL, so a query cannot work, and
    # a signed one would be printed with the failed download.
    if "?" in base or "#" in base:
        raise FetchError(f"{BASE_ENV} must not contain a query (?) or fragment (#)")
    return base.rstrip("/") + "/"


def _target(manifest: dict) -> tuple[str, dict, Path]:
    """This machine's key, archive and cache directory."""
    key = platform_key()
    asset = manifest["assets"].get(key)
    if asset is None:
        raise FetchError(f"cua-cli {manifest['version']} has no build for {key}")
    return key, asset, _cached(manifest, key)


def fetch(manifest: dict | None = None, *, quiet: bool = False) -> Path:
    """Download, verify and cache this platform's CLI; return the binary."""
    manifest = manifest or release()
    if manifest is None:
        raise FetchError("this cua-cli has no release manifest to download from")
    key, asset, final = _target(manifest)
    exe = final / EXE
    try:
        if _verified(final, asset["sha256"]):
            return exe
    except OSError as e:
        raise FetchError(f"cannot read the cua CLI in {final}: {e}") from e

    url = _base_url(manifest) + asset["name"]
    try:
        final.parent.mkdir(parents=True, exist_ok=True)
        work = Path(tempfile.mkdtemp(prefix=f".{key}-", dir=final.parent))
    except OSError as e:
        raise FetchError(f"cannot write the cua CLI to {final.parent}: {e}") from e
    try:
        if not quiet:
            mb = asset["size"] / 1e6
            sys.stderr.write(f"cua: downloading the cua CLI {manifest['version']} for {key} ({mb:.0f} MB, once)...\n")
        archive = work / asset["name"]
        _download(url, archive, asset["size"], asset["sha256"])
        unpacked = work / "out"
        unpacked.mkdir()
        _unpack(archive, unpacked)
        if not (unpacked / EXE).is_file():
            raise FetchError(f"{asset['name']} has no {EXE}")
        (unpacked / VERIFIED).write_text(asset["sha256"] + "\n")
        # Another process may have finished first, and may be running its copy:
        # a good one is used, never replaced.
        if _verified(final, asset["sha256"]):
            return exe
        try:
            if final.exists():
                os.replace(final, work / "broken")
            os.replace(unpacked, final)
        except OSError:
            if not _verified(final, asset["sha256"]):
                raise
    except OSError as e:
        raise FetchError(f"cannot install the cua CLI in {final}: {e}") from e
    finally:
        shutil.rmtree(work, ignore_errors=True)
    return exe


def installed() -> Path | None:
    """What `binary()` returns when that needs no download, else None."""
    try:
        override = _override()
        if override:
            return override
        if bundled().is_file():
            return bundled()
        manifest = release()
        if manifest is None:
            return None
        _, asset, final = _target(manifest)
        return final / EXE if _verified(final, asset["sha256"]) else None
    except (FetchError, OSError):
        return None


def binary() -> Path:
    """Path of the `cua` executable: $CUA_CLI_BINARY, the bundled binary, or
    the verified download of this release (fetched on first use)."""
    override = _override()
    if override:
        return override
    if bundled().is_file():
        return bundled()
    if release() is not None:
        return fetch()
    return bundled()
