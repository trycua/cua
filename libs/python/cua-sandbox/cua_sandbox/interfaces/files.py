"""Files interface for file and directory operations inside the sandbox, backed by a Transport.

Wraps the computer-server file_handler commands (read_text, write_text,
read_bytes, write_bytes, file_exists, directory_exists, list_dir, create_dir,
delete_file, delete_dir, get_file_size).

Provides higher-level helpers on top of the wire commands:
- ``upload(local_path, remote_path)``: push a host file into the sandbox.
- ``download(remote_path, local_path)``: pull a sandbox file to the host.
- ``write_files(entries, create_parents=True)``: batch-write multiple text or binary files.
- ``walk(path, max_depth=None)``: recursively list sandbox directory entries.
- ``upload_dir(local_dir, remote_dir, exclude=None)``: recursively upload a host directory.
- ``download_dir(remote_dir, local_dir, exclude=None)``: recursively download a sandbox directory.
"""

from __future__ import annotations

import asyncio
import base64
import fnmatch
import os
import posixpath
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional, Union

from cua_sandbox.transport.base import Transport


@dataclass
class FileEntry:
    name: str
    path: str
    is_dir: bool
    size: Optional[int] = None


def _unwrap(result: Any, key: str, default: Any = None) -> Any:
    """computer-server returns dicts like {'success': True, 'content': ...}."""
    if isinstance(result, dict):
        return result.get(key, default)
    return default


def _normalize_remote_path(path: str) -> str:
    """Normalize a remote POSIX path while avoiding the leading double-slash quirk."""
    norm = posixpath.normpath(path)
    if norm.startswith("//") and not norm.startswith("///"):
        return "/" + norm.lstrip("/")
    return norm


def _join_remote(base: str, rel: str) -> str:
    """Join a remote POSIX base directory with a relative POSIX path."""
    if not rel:
        return base
    rel_clean = rel.lstrip("/")
    if base == "/":
        return f"/{rel_clean}"
    stripped = base.rstrip("/")
    if not stripped:
        return f"/{rel_clean}" if base.startswith("/") else rel_clean
    return f"{stripped}/{rel_clean}"


def _is_excluded(rel_posix: str, name: str, patterns: Optional[Sequence[str]]) -> bool:
    """Return True if a file or directory matches any glob exclusion pattern."""
    if not patterns:
        return False
    for raw_pattern in patterns:
        pattern = raw_pattern.rstrip("/") if raw_pattern != "/" else raw_pattern
        if not pattern:
            continue
        if fnmatch.fnmatchcase(name, pattern) or fnmatch.fnmatchcase(rel_posix, pattern):
            return True
    return False


def _has_windows_drive_prefix(value: str) -> bool:
    return len(value) >= 2 and value[1] == ":" and value[0].isalpha()


def _safe_relative_parts(
    entry: FileEntry,
    remote_root: str,
    current_rel: tuple[str, ...],
    visited: set[str],
) -> Optional[tuple[str, ...]]:
    """Validate a remote entry path against traversal attacks and return relative parts.

    Returns ``None`` when ``entry`` is a safe directory entry that points to an
    already-visited normalized path (cycle guard). Raises ``ValueError`` for any
    unsafe or escaping path.
    """
    if "\x00" in entry.name or "\\" in entry.name or "\x00" in entry.path or "\\" in entry.path:
        raise ValueError(f"Unsafe remote path: {entry.path or entry.name!r}")

    name_parts: tuple[str, ...] = ()
    if entry.name:
        if entry.name.startswith("/") or _has_windows_drive_prefix(entry.name):
            raise ValueError(f"Unsafe remote entry name: {entry.name!r}")
        raw_name_parts = entry.name.split("/")
        if any(p in ("", ".", "..") or _has_windows_drive_prefix(p) for p in raw_name_parts):
            raise ValueError(f"Unsafe remote entry name: {entry.name!r}")
        name_parts = tuple(raw_name_parts)

    path_rel_parts: tuple[str, ...] = ()
    if entry.path:
        raw_path_parts = entry.path.split("/")
        if any(p == ".." or _has_windows_drive_prefix(p) for p in raw_path_parts):
            raise ValueError(f"Unsafe remote path: {entry.path!r}")
        entry_norm = _normalize_remote_path(entry.path)
        if entry.is_dir and entry_norm in visited:
            return None
        if remote_root == "/":
            if not entry_norm.startswith("/") or entry_norm == "/":
                raise ValueError(f"Remote entry escapes source directory: {entry.path!r}")
            rel_str = entry_norm.lstrip("/")
        elif remote_root == ".":
            if (
                entry_norm.startswith("/")
                or entry_norm in (".", "..")
                or entry_norm.startswith("../")
            ):
                raise ValueError(f"Remote entry escapes source directory: {entry.path!r}")
            rel_str = entry_norm
        else:
            prefix = f"{remote_root}/"
            if not entry_norm.startswith(prefix):
                raise ValueError(f"Remote entry escapes source directory: {entry.path!r}")
            rel_str = entry_norm[len(prefix) :]
        parts = tuple(p for p in rel_str.split("/") if p)
        if not parts or any(p in (".", "..") or _has_windows_drive_prefix(p) for p in parts):
            raise ValueError(f"Unsafe remote path: {entry.path!r}")
        path_rel_parts = parts

    if path_rel_parts:
        return path_rel_parts
    if name_parts:
        return current_rel + name_parts
    raise ValueError("Remote entry has empty name and path")


class Files:
    """File and directory operations inside the sandbox.

    All paths are inside the sandbox unless otherwise noted.
    """

    def __init__(self, transport: Transport):
        self._t = transport

    # ── existence / metadata ─────────────────────────────────────────────
    async def exists(self, path: str) -> bool:
        result = await self._t.send("file_exists", path=path)
        return bool(_unwrap(result, "exists", False))

    async def is_dir(self, path: str) -> bool:
        result = await self._t.send("directory_exists", path=path)
        return bool(_unwrap(result, "exists", False))

    async def size(self, path: str) -> int:
        result = await self._t.send("get_file_size", path=path)
        return int(_unwrap(result, "size", 0) or 0)

    # ── directories ──────────────────────────────────────────────────────
    async def list(self, path: str) -> list[FileEntry]:
        result = await self._t.send("list_dir", path=path)
        raw = _unwrap(result, "files", []) or _unwrap(result, "entries", []) or []
        out: list[FileEntry] = []
        for item in raw:
            if isinstance(item, str):
                entry_path = f"{path.rstrip('/')}/{item}"
                out.append(
                    FileEntry(name=item, path=entry_path, is_dir=await self.is_dir(entry_path))
                )
            elif isinstance(item, dict):
                out.append(
                    FileEntry(
                        name=item.get("name", ""),
                        path=item.get("path", f"{path.rstrip('/')}/{item.get('name', '')}"),
                        is_dir=bool(item.get("is_dir", False)),
                        size=item.get("size"),
                    )
                )
        return out

    async def make_dir(self, path: str) -> None:
        await self._t.send("create_dir", path=path)

    async def remove_dir(self, path: str) -> None:
        await self._t.send("delete_dir", path=path)

    async def remove(self, path: str) -> None:
        await self._t.send("delete_file", path=path)

    # ── text I/O ─────────────────────────────────────────────────────────
    async def read_text(self, path: str) -> str:
        result = await self._t.send("read_text", path=path)
        return _unwrap(result, "content", "") or ""

    async def write_text(self, path: str, content: str) -> None:
        await self._t.send("write_text", path=path, content=content)

    # ── binary I/O ───────────────────────────────────────────────────────
    async def read_bytes(self, path: str, offset: int = 0, length: Optional[int] = None) -> bytes:
        read = getattr(self._t, "_read_bytes", None)
        data = await read(path, offset, length) if read is not None else None
        if data is not None:
            return data
        kwargs: dict[str, Any] = {"path": path, "offset": offset}
        if length is not None:
            kwargs["length"] = length
        result = await self._t.send("read_bytes", **kwargs)
        b64 = _unwrap(result, "content_b64", "") or _unwrap(result, "content", "") or ""
        if not b64:
            return b""
        return base64.b64decode(b64)

    async def write_bytes(self, path: str, content: bytes) -> None:
        # A copy of anything mutable, so that later changes are not sent.
        content = content if isinstance(content, bytes) else memoryview(content).tobytes()
        write = getattr(self._t, "_write_bytes", None)
        if write is not None and await write(path, content):
            return
        b64 = base64.b64encode(content).decode("ascii")
        await self._t.send("write_bytes", path=path, content_b64=b64)

    # ── host ↔ sandbox transfer ──────────────────────────────────────────
    async def upload(self, local_path: Union[str, Path], remote_path: str) -> None:
        """Push a file from the host into the sandbox."""
        data = await asyncio.to_thread(Path(local_path).read_bytes)
        await self.write_bytes(remote_path, data)

    async def download(self, remote_path: str, local_path: Union[str, Path]) -> None:
        """Pull a file from the sandbox down to the host."""
        data = await self.read_bytes(remote_path)
        await asyncio.to_thread(Path(local_path).write_bytes, data)

    # ── batch writes & directory sync ────────────────────────────────────
    async def write_files(
        self,
        entries: Union[
            Sequence[tuple[str, Union[str, bytes]]],
            Mapping[str, Union[str, bytes]],
        ],
        *,
        create_parents: bool = True,
    ) -> list[str]:
        """Write multiple text or binary files in order.

        Accepts either a ``{remote_path: content}`` mapping or a sequence of
        ``(remote_path, content)`` pairs. When ``create_parents`` is True,
        unique non-root POSIX parent directories are created before writing.
        Returns the list of written remote paths in input order.
        """
        if isinstance(entries, (str, bytes)):
            raise TypeError("entries must be a mapping or sequence of (path, content) pairs")

        raw_items = list(entries.items()) if isinstance(entries, Mapping) else list(entries)
        validated: list[tuple[str, Union[str, bytes]]] = []
        for item in raw_items:
            if not isinstance(item, tuple) or len(item) != 2:
                raise TypeError("each entry must be a (remote_path, content) 2-tuple")
            remote_path, content = item
            if not isinstance(remote_path, str):
                raise TypeError(f"remote_path must be str, got {type(remote_path).__name__}")
            if not isinstance(content, (str, bytes)):
                raise TypeError(
                    f"content for {remote_path!r} must be str or bytes, "
                    f"got {type(content).__name__}"
                )
            validated.append((remote_path, content))

        if not validated:
            return []

        if create_parents:
            seen_parents: set[str] = set()
            parents_to_create: list[str] = []
            for remote_path, _ in validated:
                parent = posixpath.dirname(remote_path)
                if parent and parent not in ("/", "."):
                    norm_parent = _normalize_remote_path(parent)
                    if norm_parent not in ("/", ".") and norm_parent not in seen_parents:
                        seen_parents.add(norm_parent)
                        parents_to_create.append(norm_parent)
            for parent in parents_to_create:
                await self.make_dir(parent)

        written: list[str] = []
        for remote_path, content in validated:
            if isinstance(content, str):
                await self.write_text(remote_path, content)
            else:
                await self.write_bytes(remote_path, content)
            written.append(remote_path)
        return written

    async def walk(self, path: str, *, max_depth: Optional[int] = None) -> list[FileEntry]:
        """Recursively walk a sandbox directory and return entries in sorted order.

        ``max_depth=0`` returns only the immediate entries of ``path`` without
        descending into subdirectories. ``max_depth=None`` traverses all nested
        subdirectories. Tracks visited normalized paths to prevent cycles.
        """
        if max_depth is not None and max_depth < 0:
            raise ValueError(f"max_depth must be >= 0 or None, got {max_depth}")

        visited: set[str] = {_normalize_remote_path(path)}
        results: list[FileEntry] = []

        async def _visit(current: str, depth: int) -> None:
            entries = sorted(await self.list(current), key=lambda e: e.path)
            for entry in entries:
                results.append(entry)
                if entry.is_dir and (max_depth is None or depth < max_depth):
                    norm_entry = _normalize_remote_path(entry.path)
                    if norm_entry not in visited:
                        visited.add(norm_entry)
                        await _visit(entry.path, depth + 1)

        await _visit(path, 0)
        return results

    async def upload_dir(
        self,
        local_dir: Union[str, Path],
        remote_dir: str,
        *,
        exclude: Optional[Sequence[str]] = None,
    ) -> list[str]:
        """Recursively upload a local directory tree into the sandbox.

        Directories and files matching any glob pattern in ``exclude`` (against
        basename or relative POSIX path) are skipped, pruning excluded subtrees
        before walking them. Returns the sorted list of uploaded remote paths.
        """
        local_root = Path(local_dir)
        if not local_root.exists():
            raise FileNotFoundError(f"Local directory does not exist: {local_root}")
        if not local_root.is_dir():
            raise NotADirectoryError(f"Local path is not a directory: {local_root}")

        remote_dirs: list[str] = [remote_dir]
        seen_remote_dirs: set[str] = {_normalize_remote_path(remote_dir)}
        files_to_upload: list[tuple[str, Path]] = []

        for dirpath, dirnames, filenames in os.walk(local_root, topdown=True, followlinks=False):
            current_dir = Path(dirpath)
            rel_dir = current_dir.relative_to(local_root)
            rel_dir_posix = "" if rel_dir == Path(".") else rel_dir.as_posix()

            kept_dirs: list[str] = []
            for dname in sorted(dirnames):
                child_local = current_dir / dname
                if child_local.is_symlink():
                    continue
                child_rel_posix = f"{rel_dir_posix}/{dname}" if rel_dir_posix else dname
                if _is_excluded(child_rel_posix, dname, exclude):
                    continue
                kept_dirs.append(dname)
                remote_subdir = _join_remote(remote_dir, child_rel_posix)
                norm_subdir = _normalize_remote_path(remote_subdir)
                if norm_subdir not in seen_remote_dirs:
                    seen_remote_dirs.add(norm_subdir)
                    remote_dirs.append(remote_subdir)
            dirnames[:] = kept_dirs

            for fname in sorted(filenames):
                child_rel_posix = f"{rel_dir_posix}/{fname}" if rel_dir_posix else fname
                if _is_excluded(child_rel_posix, fname, exclude):
                    continue
                remote_file = _join_remote(remote_dir, child_rel_posix)
                files_to_upload.append((remote_file, current_dir / fname))

        for rdir in remote_dirs:
            await self.make_dir(rdir)

        files_to_upload.sort(key=lambda pair: pair[0])
        uploaded: list[str] = []
        for remote_file, local_file in files_to_upload:
            await self.write_bytes(remote_file, await asyncio.to_thread(local_file.read_bytes))
            uploaded.append(remote_file)
        return uploaded

    async def download_dir(
        self,
        remote_dir: str,
        local_dir: Union[str, Path],
        *,
        exclude: Optional[Sequence[str]] = None,
    ) -> list[Path]:
        """Recursively download a sandbox directory tree to the host.

        Validates every remote entry path so entries containing ``..``, absolute
        or drive-prefixed segments, or destinations resolving outside ``local_dir``
        raise ``ValueError``. Returns the sorted list of written local ``Path``s.
        """
        local_root = Path(local_dir)
        local_root.mkdir(parents=True, exist_ok=True)
        resolved_root = local_root.resolve()

        remote_root = _normalize_remote_path(remote_dir)
        visited: set[str] = {remote_root}
        downloaded: list[Path] = []

        async def _visit(current_remote: str, current_rel: tuple[str, ...]) -> None:
            entries = sorted(await self.list(current_remote), key=lambda e: e.path)
            for entry in entries:
                rel_parts = _safe_relative_parts(entry, remote_root, current_rel, visited)
                if rel_parts is None:
                    continue

                rel_posix = "/".join(rel_parts)
                name = entry.name or rel_parts[-1]
                if _is_excluded(rel_posix, name, exclude):
                    continue

                dest = local_root.joinpath(*rel_parts)
                resolved_dest = dest.resolve()
                if (
                    not resolved_dest.is_relative_to(resolved_root)
                    or resolved_dest == resolved_root
                ):
                    raise ValueError(
                        f"Remote entry escapes destination directory: {entry.path or entry.name!r}"
                    )

                if entry.is_dir:
                    norm_entry = _normalize_remote_path(entry.path) if entry.path else ""
                    if norm_entry:
                        if norm_entry in visited:
                            continue
                        visited.add(norm_entry)
                    dest.mkdir(parents=True, exist_ok=True)
                    target_remote = entry.path or _join_remote(remote_dir, rel_posix)
                    await _visit(target_remote, rel_parts)
                else:
                    dest.parent.mkdir(parents=True, exist_ok=True)
                    source_remote = entry.path or _join_remote(remote_dir, rel_posix)
                    data = await self.read_bytes(source_remote)
                    await asyncio.to_thread(dest.write_bytes, data)
                    downloaded.append(dest)

        await _visit(remote_dir, ())
        downloaded.sort(key=lambda p: p.as_posix())
        return downloaded
