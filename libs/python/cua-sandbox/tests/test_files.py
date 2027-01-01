"""Unit tests for Files interface: listing, batch writes, walking, and directory sync."""

from __future__ import annotations

import asyncio
import base64
import posixpath
import threading
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock, call

import pytest
from cua_sandbox.interfaces.files import FileEntry, Files
from cua_sandbox.sync import _SyncProxy
from cua_sandbox.transport.base import Transport


class _InMemoryFSTransport(Transport):
    """Hermetic in-memory POSIX filesystem transport for round-trip Files tests."""

    def __init__(self) -> None:
        self.dirs: set[str] = {"/"}
        self.files: dict[str, bytes] = {}
        self.calls: list[tuple[str, dict[str, Any]]] = []

    async def connect(self) -> None:
        pass

    async def disconnect(self) -> None:
        pass

    async def send(self, action: str, **params: Any) -> Any:
        self.calls.append((action, dict(params)))
        if action == "create_dir":
            path = posixpath.normpath(params["path"])
            parts = path.strip("/").split("/") if path.strip("/") else []
            cur = "/" if path.startswith("/") else ""
            if cur:
                self.dirs.add(cur)
            for part in parts:
                cur = f"{cur.rstrip('/')}/{part}" if cur else part
                self.dirs.add(cur)
            return {"success": True}
        if action == "write_text":
            path = posixpath.normpath(params["path"])
            self.files[path] = params["content"].encode("utf-8")
            return {"success": True}
        if action == "write_bytes":
            path = posixpath.normpath(params["path"])
            self.files[path] = base64.b64decode(params["content_b64"])
            return {"success": True}
        if action == "read_bytes":
            path = posixpath.normpath(params["path"])
            data = self.files[path]
            return {"success": True, "content_b64": base64.b64encode(data).decode("ascii")}
        if action == "read_text":
            path = posixpath.normpath(params["path"])
            return {"success": True, "content": self.files[path].decode("utf-8")}
        if action == "directory_exists":
            path = posixpath.normpath(params["path"])
            return {"success": True, "exists": path in self.dirs}
        if action == "file_exists":
            path = posixpath.normpath(params["path"])
            return {"success": True, "exists": path in self.files}
        if action == "list_dir":
            base = posixpath.normpath(params["path"])
            entries: list[dict[str, Any]] = []
            seen: set[str] = set()
            for d in sorted(self.dirs):
                if d != base and posixpath.dirname(d) == base and d not in seen:
                    seen.add(d)
                    entries.append(
                        {"name": posixpath.basename(d), "path": d, "is_dir": True, "size": 0}
                    )
            for f, data in sorted(self.files.items()):
                if posixpath.dirname(f) == base and f not in seen:
                    seen.add(f)
                    entries.append(
                        {
                            "name": posixpath.basename(f),
                            "path": f,
                            "is_dir": False,
                            "size": len(data),
                        }
                    )
            return {"success": True, "files": entries}
        raise AssertionError(f"Unexpected transport action: {action!r}")

    async def screenshot(self, format: str = "png", quality: int = 95) -> bytes:
        return b""

    async def get_screen_size(self) -> dict:
        return {"width": 0, "height": 0}

    async def get_environment(self) -> str:
        return "linux"


@pytest.mark.parametrize("path", ["/work", "/work/", "/", "work"])
async def test_list_classifies_name_only_entries(path):
    transport = AsyncMock(spec=Transport)
    transport.send.side_effect = [
        {"success": True, "files": ["subdir", "note.txt"]},
        {"success": True, "exists": True},
        {"success": True, "exists": False},
    ]
    prefix = path.rstrip("/")

    entries = await Files(transport).list(path)

    assert entries == [
        FileEntry("subdir", f"{prefix}/subdir", True),
        FileEntry("note.txt", f"{prefix}/note.txt", False),
    ]
    assert transport.send.await_args_list == [
        call("list_dir", path=path),
        call("directory_exists", path=f"{prefix}/subdir"),
        call("directory_exists", path=f"{prefix}/note.txt"),
    ]


async def test_list_propagates_directory_lookup_failure():
    transport = AsyncMock(spec=Transport)
    transport.send.side_effect = [
        {"success": True, "files": ["subdir"]},
        RuntimeError("connection closed"),
    ]

    with pytest.raises(RuntimeError, match="connection closed"):
        await Files(transport).list("/work")


# ── write_files ──────────────────────────────────────────────────────────


async def test_write_files_mapping_creates_unique_parents_and_routes_text_and_bytes():
    transport = AsyncMock(spec=Transport)
    transport.send.return_value = {"success": True}
    files = Files(transport)

    written = await files.write_files(
        {
            "/app/src/main.py": "print('hi')\n",
            "/app/src/util.py": "x = 1\n",
            "/app/assets/icon.bin": b"\x89PNG\x00\xff",
        }
    )

    assert written == [
        "/app/src/main.py",
        "/app/src/util.py",
        "/app/assets/icon.bin",
    ]
    assert transport.send.await_args_list == [
        call("create_dir", path="/app/src"),
        call("create_dir", path="/app/assets"),
        call("write_text", path="/app/src/main.py", content="print('hi')\n"),
        call("write_text", path="/app/src/util.py", content="x = 1\n"),
        call(
            "write_bytes",
            path="/app/assets/icon.bin",
            content_b64=base64.b64encode(b"\x89PNG\x00\xff").decode("ascii"),
        ),
    ]


async def test_write_files_sequence_preserves_order_and_supports_no_create_parents():
    transport = AsyncMock(spec=Transport)
    transport.send.return_value = {"success": True}
    files = Files(transport)

    written = await files.write_files(
        [
            ("/work/z.txt", "first"),
            ("/work/a.bin", b"\x01\x02"),
        ],
        create_parents=False,
    )

    assert written == ["/work/z.txt", "/work/a.bin"]
    assert transport.send.await_args_list == [
        call("write_text", path="/work/z.txt", content="first"),
        call(
            "write_bytes",
            path="/work/a.bin",
            content_b64=base64.b64encode(b"\x01\x02").decode("ascii"),
        ),
    ]


async def test_write_files_skips_root_and_empty_parents():
    transport = AsyncMock(spec=Transport)
    transport.send.return_value = {"success": True}

    written = await Files(transport).write_files(
        {
            "/top.txt": "a",
            "relative.txt": "b",
            "./dot.txt": "c",
        }
    )

    assert written == ["/top.txt", "relative.txt", "./dot.txt"]
    assert all(c.args[0] != "create_dir" for c in transport.send.await_args_list)


async def test_write_files_empty_input_makes_no_calls():
    transport = AsyncMock(spec=Transport)
    files = Files(transport)

    assert await files.write_files({}) == []
    assert await files.write_files([]) == []
    assert transport.send.await_count == 0


@pytest.mark.parametrize(
    "bad_entries",
    [
        {"/app/bad.txt": 123},
        {"/app/ok.txt": "fine", "/app/bad.bin": None},
        [("/app/bad.txt", ["not", "bytes"])],
        "not-a-sequence-of-pairs",
        b"not-a-sequence-of-pairs",
        [("missing-content",)],
        [(123, "non-string-path")],
    ],
)
async def test_write_files_rejects_invalid_inputs_before_writing(bad_entries):
    transport = AsyncMock(spec=Transport)

    with pytest.raises(TypeError):
        await Files(transport).write_files(bad_entries)  # type: ignore[arg-type]

    assert transport.send.await_count == 0


# ── walk ─────────────────────────────────────────────────────────────────


async def test_walk_traverses_recursively_in_deterministic_order():
    fs = _InMemoryFSTransport()
    files = Files(fs)
    await files.write_files(
        {
            "/proj/README.md": "# demo\n",
            "/proj/src/b.py": "b = 2\n",
            "/proj/src/a.py": "a = 1\n",
            "/proj/src/nested/deep.txt": "deep\n",
        }
    )

    entries = await files.walk("/proj")

    assert [(e.path, e.is_dir) for e in entries] == [
        ("/proj/README.md", False),
        ("/proj/src", True),
        ("/proj/src/a.py", False),
        ("/proj/src/b.py", False),
        ("/proj/src/nested", True),
        ("/proj/src/nested/deep.txt", False),
    ]


async def test_walk_respects_max_depth():
    fs = _InMemoryFSTransport()
    files = Files(fs)
    await files.write_files(
        {
            "/proj/root.txt": "r",
            "/proj/a/mid.txt": "m",
            "/proj/a/b/leaf.txt": "l",
        }
    )

    depth0 = await files.walk("/proj", max_depth=0)
    assert [e.path for e in depth0] == ["/proj/a", "/proj/root.txt"]

    depth1 = await files.walk("/proj", max_depth=1)
    assert [e.path for e in depth1] == [
        "/proj/a",
        "/proj/a/b",
        "/proj/a/mid.txt",
        "/proj/root.txt",
    ]


async def test_walk_rejects_negative_max_depth():
    transport = AsyncMock(spec=Transport)

    with pytest.raises(ValueError, match="max_depth"):
        await Files(transport).walk("/proj", max_depth=-1)

    assert transport.send.await_count == 0


async def test_walk_guards_against_directory_cycles():
    transport = AsyncMock(spec=Transport)
    listing = {
        "/work": {
            "files": [
                {"name": "sub", "path": "/work/sub", "is_dir": True},
                {"name": "a.txt", "path": "/work/a.txt", "is_dir": False},
            ]
        },
        "/work/sub": {
            "files": [
                # Self-referential and parent-referential symlink entries
                {"name": "back", "path": "/work", "is_dir": True},
                {"name": "self", "path": "/work/sub/", "is_dir": True},
                {"name": "b.txt", "path": "/work/sub/b.txt", "is_dir": False},
            ]
        },
    }

    async def _send(action: str, **params: Any) -> Any:
        assert action == "list_dir"
        return listing[params["path"]]

    transport.send.side_effect = _send

    entries = await Files(transport).walk("/work")

    assert [e.path for e in entries] == [
        "/work/a.txt",
        "/work/sub",
        "/work",
        "/work/sub/",
        "/work/sub/b.txt",
    ]
    # Each directory listed at most once despite cycle entries
    assert transport.send.await_count == 2


# ── upload_dir & download_dir ────────────────────────────────────────────


async def test_upload_dir_and_download_dir_round_trip_with_excludes(tmp_path: Path):
    src = tmp_path / "src_tree"
    (src / "pkg").mkdir(parents=True)
    (src / "pkg" / "app.py").write_text("print('hello')\n", encoding="utf-8")
    (src / "pkg" / "data.bin").write_bytes(b"\x00\x01\x02\xff\xfe")
    (src / "pkg" / "cached.pyc").write_bytes(b"pyc-ignored")
    (src / "config").mkdir()
    (src / "config" / "prod.secret").write_text("top-secret", encoding="utf-8")
    (src / "config" / "public.toml").write_text("mode = 'ok'\n", encoding="utf-8")
    (src / ".git").mkdir()
    (src / ".git" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (src / "__pycache__").mkdir()
    (src / "__pycache__" / "app.cpython-313.pyc").write_bytes(b"bytecode")
    (src / "node_modules" / "dep").mkdir(parents=True)
    (src / "node_modules" / "dep" / "index.js").write_text("module.exports = 1", encoding="utf-8")

    fs = _InMemoryFSTransport()
    files = Files(fs)

    uploaded = await files.upload_dir(
        src,
        "/sandbox/app",
        exclude=[".git", "__pycache__", "node_modules/", "*.pyc", "config/*.secret"],
    )

    assert uploaded == [
        "/sandbox/app/config/public.toml",
        "/sandbox/app/pkg/app.py",
        "/sandbox/app/pkg/data.bin",
    ]
    assert "/sandbox/app/.git" not in fs.dirs
    assert "/sandbox/app/__pycache__" not in fs.dirs
    assert "/sandbox/app/node_modules" not in fs.dirs
    assert fs.files["/sandbox/app/pkg/data.bin"] == b"\x00\x01\x02\xff\xfe"

    # Now download back to a fresh local directory, excluding *.toml
    dst = tmp_path / "dst_tree"
    downloaded = await files.download_dir("/sandbox/app", dst, exclude=["*.toml"])

    assert downloaded == [
        dst / "pkg" / "app.py",
        dst / "pkg" / "data.bin",
    ]
    assert (dst / "pkg" / "app.py").read_text(encoding="utf-8") == "print('hello')\n"
    assert (dst / "pkg" / "data.bin").read_bytes() == b"\x00\x01\x02\xff\xfe"
    assert not (dst / "config" / "public.toml").exists()


async def test_upload_dir_empty_directory_creates_remote_root(tmp_path: Path):
    empty = tmp_path / "empty"
    empty.mkdir()
    fs = _InMemoryFSTransport()

    uploaded = await Files(fs).upload_dir(empty, "/sandbox/empty")

    assert uploaded == []
    assert "/sandbox/empty" in fs.dirs


async def test_upload_dir_skips_symlink_directory_loops(tmp_path: Path):
    root = tmp_path / "loop_src"
    root.mkdir()
    (root / "ok.txt").write_text("ok", encoding="utf-8")
    (root / "self_link").symlink_to(root, target_is_directory=True)
    fs = _InMemoryFSTransport()

    uploaded = await Files(fs).upload_dir(root, "/sandbox/loop")

    assert uploaded == ["/sandbox/loop/ok.txt"]
    assert "/sandbox/loop/self_link" not in fs.dirs


async def test_upload_dir_validates_local_path(tmp_path: Path):
    transport = AsyncMock(spec=Transport)
    files = Files(transport)

    with pytest.raises(FileNotFoundError):
        await files.upload_dir(tmp_path / "missing", "/remote")

    single_file = tmp_path / "file.txt"
    single_file.write_text("x", encoding="utf-8")
    with pytest.raises(NotADirectoryError):
        await files.upload_dir(single_file, "/remote")

    assert transport.send.await_count == 0


async def test_download_dir_empty_remote_creates_local_root(tmp_path: Path):
    fs = _InMemoryFSTransport()
    await Files(fs).make_dir("/sandbox/empty")
    dst = tmp_path / "empty_out"

    downloaded = await Files(fs).download_dir("/sandbox/empty", dst)

    assert downloaded == []
    assert dst.is_dir()


async def test_download_dir_skips_excluded_remote_subdirs_before_listing(tmp_path: Path):
    transport = AsyncMock(spec=Transport)
    listed: list[str] = []

    async def _send(action: str, **params: Any) -> Any:
        if action == "list_dir":
            listed.append(params["path"])
            if params["path"] == "/repo":
                return {
                    "files": [
                        {"name": ".git", "path": "/repo/.git", "is_dir": True},
                        {"name": "src", "path": "/repo/src", "is_dir": True},
                    ]
                }
            if params["path"] == "/repo/src":
                return {
                    "files": [
                        {"name": "main.py", "path": "/repo/src/main.py", "is_dir": False},
                    ]
                }
            raise AssertionError(f"Should not descend into excluded dir: {params['path']}")
        if action == "read_bytes":
            return {"content_b64": base64.b64encode(b"ok").decode("ascii")}
        raise AssertionError(action)

    transport.send.side_effect = _send
    dst = tmp_path / "out"

    downloaded = await Files(transport).download_dir("/repo", dst, exclude=[".git"])

    assert listed == ["/repo", "/repo/src"]
    assert downloaded == [dst / "src" / "main.py"]


async def test_download_dir_guards_against_remote_directory_cycles(tmp_path: Path):
    transport = AsyncMock(spec=Transport)

    async def _send(action: str, **params: Any) -> Any:
        if action == "list_dir":
            if params["path"] == "/work":
                return {
                    "files": [
                        {"name": "loop", "path": "/work", "is_dir": True},
                        {"name": "note.txt", "path": "/work/note.txt", "is_dir": False},
                    ]
                }
            raise AssertionError(f"Unexpected list_dir: {params['path']}")
        if action == "read_bytes":
            return {"content_b64": base64.b64encode(b"safe").decode("ascii")}
        raise AssertionError(action)

    transport.send.side_effect = _send
    dst = tmp_path / "cycle_out"

    downloaded = await Files(transport).download_dir("/work", dst)

    assert downloaded == [dst / "note.txt"]
    assert (dst / "note.txt").read_bytes() == b"safe"


@pytest.mark.parametrize(
    "malicious_entry",
    [
        {"name": "../escape.txt", "path": "/work/../escape.txt", "is_dir": False},
        {"name": "sub/../../escape.txt", "path": "/work/sub/../../escape.txt", "is_dir": False},
        {"name": "/etc/passwd", "path": "/etc/passwd", "is_dir": False},
        {"name": "passwd", "path": "/etc/passwd", "is_dir": False},
        {"name": "secret.txt", "path": "/work2/secret.txt", "is_dir": False},
        {"name": "C:evil.txt", "path": "/work/C:evil.txt", "is_dir": False},
        {"name": "C:\\evil.txt", "path": "/work/C:\\evil.txt", "is_dir": False},
        {"name": "..\\evil.txt", "path": "/work/..\\evil.txt", "is_dir": False},
        {"name": "bad\x00name.txt", "path": "/work/bad\x00name.txt", "is_dir": False},
        {"name": "..", "path": "/work", "is_dir": True},
    ],
)
async def test_download_dir_blocks_path_traversal(tmp_path: Path, malicious_entry: dict[str, Any]):
    transport = AsyncMock(spec=Transport)
    transport.send.return_value = {"files": [malicious_entry]}
    dst = tmp_path / "safe_root"

    with pytest.raises(ValueError):
        await Files(transport).download_dir("/work", dst)

    # Confirm no files leaked outside or into safe_root
    assert list(dst.iterdir()) == []


async def test_download_dir_blocks_host_symlink_escape(tmp_path: Path):
    outside = tmp_path / "outside"
    outside.mkdir()
    dst = tmp_path / "dest"
    dst.mkdir()
    (dst / "link").symlink_to(outside, target_is_directory=True)

    transport = AsyncMock(spec=Transport)
    transport.send.side_effect = [
        {"files": [{"name": "link", "path": "/work/link", "is_dir": True}]},
    ]

    with pytest.raises(ValueError, match="escapes destination"):
        await Files(transport).download_dir("/work", dst)

    assert list(outside.iterdir()) == []


# ── sync wrapper parity ──────────────────────────────────────────────────


def test_sync_proxy_supports_batch_walk_and_directory_sync(tmp_path: Path):
    fs = _InMemoryFSTransport()
    sync_files = _SyncProxy(Files(fs))

    written = sync_files.write_files(
        {
            "/sync/a.txt": "alpha",
            "/sync/sub/b.bin": b"\xde\xad\xbe\xef",
        }
    )
    assert written == ["/sync/a.txt", "/sync/sub/b.bin"]

    walked = sync_files.walk("/sync")
    assert [e.path for e in walked] == ["/sync/a.txt", "/sync/sub", "/sync/sub/b.bin"]

    dst = tmp_path / "downloaded"
    downloaded = sync_files.download_dir("/sync", dst)
    assert downloaded == [dst / "a.txt", dst / "sub" / "b.bin"]

    reuploaded = sync_files.upload_dir(dst, "/sync_copy")
    assert reuploaded == ["/sync_copy/a.txt", "/sync_copy/sub/b.bin"]
    assert fs.files["/sync_copy/sub/b.bin"] == b"\xde\xad\xbe\xef"


async def test_a_transport_with_only_send_gets_base64():
    transport = AsyncMock(spec=Transport)
    transport.send.side_effect = [{"success": True}, {"success": True, "content_b64": "AP8="}]
    files = Files(transport)

    await files.write_bytes("/work/blob", b"\x00\xff")
    assert await files.read_bytes("/work/blob", offset=3, length=2) == b"\x00\xff"

    assert transport.send.await_args_list == [
        call("write_bytes", path="/work/blob", content_b64="AP8="),
        call("read_bytes", path="/work/blob", offset=3, length=2),
    ]


async def test_the_event_loop_runs_while_a_host_file_is_read_and_written(tmp_path, monkeypatch):
    transport = AsyncMock(spec=Transport)
    transport.send.side_effect = [{"success": True}, {"success": True, "content_b64": "AP8="}]
    source, target = tmp_path / "source", tmp_path / "target"
    source.write_bytes(b"\x00\xff")
    loop = asyncio.get_running_loop()
    ran = []

    def once_the_loop_has_run(real):
        def wrapper(*args):
            event = threading.Event()
            loop.call_soon_threadsafe(event.set)
            ran.append((real.__name__, event.wait(2)))
            return real(*args)

        return wrapper

    with monkeypatch.context() as patch:
        for name in ("read_bytes", "write_bytes"):
            patch.setattr(Path, name, once_the_loop_has_run(getattr(Path, name)))
        await Files(transport).upload(source, "/work/blob")
        await Files(transport).download("/work/blob", target)

    assert ran == [("read_bytes", True), ("write_bytes", True)]
    assert target.read_bytes() == b"\x00\xff"
