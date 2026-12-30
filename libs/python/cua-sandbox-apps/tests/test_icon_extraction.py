"""Icon extraction in creator submit_result: agent-supplied paths never reach a shell unquoted.

Fixes trycua/cua#8523 (reported by soarkit).
"""

from __future__ import annotations

import asyncio
import base64
import json
import shlex
import struct
import subprocess
import zlib
from pathlib import Path
from types import SimpleNamespace

import pytest

pytest.importorskip("claude_agent_sdk")

from cua_sandbox_apps.pipeline import creator_agent  # noqa: E402

NASTY_PATHS = [
    "icon.png",
    "with space.png",
    "semi; touch PWNED.png",
    "pipe|touch PWNED.png",
    "dollar$(touch PWNED).png",
    "back`touch PWNED`tick.png",
    "single'quote.png",
    'double"quote.png',
    "-leading-dash.png",
    "amp&&touch PWNED.png",
]


def _png(width: int, height: int) -> bytes:
    def chunk(kind: bytes, body: bytes) -> bytes:
        crc = zlib.crc32(kind + body) & 0xFFFFFFFF
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    raw = b"".join(b"\x00" + b"\x00\x00\x00" * width for _ in range(height))
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", zlib.compress(raw))
        + chunk(b"IEND", b"")
    )


class RecordingShell:
    """Runs commands with bash in a scratch directory, like a real guest."""

    def __init__(self, cwd: Path):
        self.cwd = cwd
        self.commands: list[str] = []

    async def run(self, command: str, timeout: int = 120):
        self.commands.append(command)
        p = subprocess.run(
            ["bash", "-c", command], cwd=self.cwd, capture_output=True, text=True, timeout=timeout
        )
        return SimpleNamespace(stdout=p.stdout, stderr=p.stderr, returncode=p.returncode)


class FileApi:
    def __init__(self, cwd: Path):
        self.cwd = cwd
        self.reads: list[str] = []

    async def size(self, path: str) -> int:
        return (self.cwd / path).stat().st_size

    async def read_bytes(self, path: str, offset: int = 0, length: int | None = None) -> bytes:
        self.reads.append(path)
        with open(self.cwd / path, "rb") as file:
            file.seek(offset)
            return file.read(-1 if length is None else length)


class NoFileApi:
    async def size(self, path: str) -> int:
        raise NotImplementedError("no file API on this image")

    async def read_bytes(self, path: str, offset: int = 0, length: int | None = None) -> bytes:
        raise NotImplementedError("no file API on this image")


def _sandbox(tmp_path: Path, *, file_api: bool):
    guest = tmp_path / "guest"
    guest.mkdir()
    shell = RecordingShell(guest)
    files = FileApi(guest) if file_api else NoFileApi()
    return guest, SimpleNamespace(shell=shell, files=files)


@pytest.mark.parametrize("file_api", [True, False], ids=["file-api", "shell-fallback"])
@pytest.mark.parametrize("name", NASTY_PATHS)
def test_nasty_icon_path_is_one_literal_argument(tmp_path, file_api, name):
    guest, sb = _sandbox(tmp_path, file_api=file_api)
    (guest / name).write_bytes(_png(64, 64))
    out = tmp_path / "out"
    out.mkdir()

    saved = asyncio.run(creator_agent._extract_icon(sb, name, out))

    assert saved is not None and saved.read_bytes() == _png(64, 64)
    assert saved.name == "install-icon-64x64.png"
    assert not (guest / "PWNED").exists()
    if file_api:
        assert sb.shell.commands == []
        assert sb.files.reads == [name]
    else:
        limit = creator_agent.MAX_FILE_BYTES + 1
        (command,) = sb.shell.commands
        assert command == f"head -c {limit} < {shlex.quote(name)} 2>/dev/null | base64"


def test_injection_in_missing_file_runs_nothing(tmp_path):
    guest, sb = _sandbox(tmp_path, file_api=False)
    out = tmp_path / "out"
    out.mkdir()

    with pytest.raises(NotImplementedError):
        asyncio.run(creator_agent._extract_icon(sb, "x; touch PWNED", out))

    assert not (guest / "PWNED").exists()


def test_normal_path_uses_header_width_then_path_hint(tmp_path):
    guest, sb = _sandbox(tmp_path, file_api=True)
    (guest / "usr/share/icons/hicolor/256x256/apps").mkdir(parents=True)
    (guest / "usr/share/icons/hicolor/256x256/apps/app.png").write_bytes(_png(32, 32))
    (guest / "usr/share/icons/hicolor/128x128.svg").parent.mkdir(parents=True, exist_ok=True)
    (guest / "usr/share/icons/hicolor/128x128.svg").write_bytes(b"<svg/>")
    out = tmp_path / "out"
    out.mkdir()

    png = asyncio.run(
        creator_agent._extract_icon(sb, "usr/share/icons/hicolor/256x256/apps/app.png", out)
    )
    svg = asyncio.run(creator_agent._extract_icon(sb, "usr/share/icons/hicolor/128x128.svg", out))

    assert png.name == "install-icon-32x32.png"  # real PNG width wins over the path
    assert svg.name == "install-icon-128x128.svg"  # no header: falls back to the path


def test_unsafe_extension_and_non_string_paths_are_rejected(tmp_path):
    guest, sb = _sandbox(tmp_path, file_api=True)
    (guest / "a.p ng;x").write_bytes(b"data")
    out = tmp_path / "out"
    out.mkdir()

    saved = asyncio.run(creator_agent._extract_icon(sb, "a.p ng;x", out))
    assert saved is not None and saved.suffix == ".png"
    assert asyncio.run(creator_agent._extract_icon(sb, ["x"], out)) is None
    assert asyncio.run(creator_agent._extract_icon(sb, "", out)) is None


@pytest.mark.parametrize("file_api", [True, False], ids=["file-api", "shell-fallback"])
@pytest.mark.parametrize("known_size", [True, False], ids=["size", "no-size"])
def test_an_oversized_icon_is_not_copied_to_the_host(tmp_path, monkeypatch, file_api, known_size):
    monkeypatch.setattr(creator_agent, "MAX_FILE_BYTES", 1000, raising=False)
    guest, sb = _sandbox(tmp_path, file_api=file_api)
    (guest / "big.png").write_bytes(b"x" * 5000)
    if file_api and not known_size:  # such as a device

        async def size(path):
            return 0

        sb.files.size = size
    out = tmp_path / "out"
    out.mkdir()

    with pytest.raises(ValueError, match="larger than 1000 bytes"):
        asyncio.run(creator_agent._extract_icon(sb, "big.png", out))
    assert not list(out.iterdir())


def test_base64_decode_fallback_roundtrip_matches_bytes(tmp_path):
    guest, sb = _sandbox(tmp_path, file_api=False)
    (guest / "i.png").write_bytes(_png(16, 16))
    got = asyncio.run(creator_agent._read_sandbox_file(sb, "i.png"))
    assert got == base64.b64decode(base64.b64encode(_png(16, 16)))


def test_icons_of_one_size_do_not_replace_each_other(tmp_path):
    guest, sb = _sandbox(tmp_path, file_api=True)
    icons = {"app.png": _png(64, 64), "doc.png": _png(64, 32), "tray.png": _png(64, 16)}
    for name, data in icons.items():
        (guest / name).write_bytes(data)
    out = tmp_path / "out"
    out.mkdir()

    saved: list[Path] = []
    for name in icons:
        saved.append(asyncio.run(creator_agent._extract_icon(sb, name, out, saved)))

    assert [path.read_bytes() for path in saved] == list(icons.values())
    assert saved[0].name == "install-icon-64x64.png"


@pytest.mark.parametrize("check", ["screenshot", "script"])
def test_a_check_by_the_model_does_not_stop_the_other_agents(tmp_path, monkeypatch, check):
    import io
    import sys
    import threading

    others_ran = threading.Event()

    class Client:
        def invoke_model(self, **_):
            seen = others_ran.wait(5)
            text = "PASS: ok" if seen else "FAIL: the event loop was blocked"
            return {"body": io.BytesIO(json.dumps({"content": [{"text": text}]}).encode())}

    boto3 = SimpleNamespace(client=lambda *_, **__: Client())
    monkeypatch.setitem(sys.modules, "boto3", boto3)
    shot = tmp_path / "shot.png"
    shot.write_bytes(_png(1, 1))

    async def other_agent():
        others_ran.set()

    async def main():
        if check == "screenshot":
            checked = creator_agent._verify_screenshot(shot, "App")
        else:
            checked = creator_agent._verify_metadata_script("dpkg -L app", "App")
        return (await asyncio.gather(checked, other_agent()))[0]

    assert asyncio.run(main()) == (True, "PASS: ok")
