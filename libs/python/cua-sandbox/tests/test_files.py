"""The files interface over a transport that only has ``send``."""

import asyncio
import threading
from pathlib import Path
from unittest.mock import AsyncMock, call

import pytest
from cua_sandbox.interfaces.files import FileEntry, Files
from cua_sandbox.transport.base import Transport

pytestmark = pytest.mark.asyncio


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
