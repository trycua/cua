"""An image or download is in the cache complete, or not at all."""

from __future__ import annotations

import hashlib
import io
import json
import os
import re
import stat
import subprocess
import urllib.error
import urllib.request
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox._atomic import atomic_file, staging_dir
from cua_sandbox.builder import build, build_guest, cache, overlay, windows_unattend
from cua_sandbox.image import Image
from cua_sandbox.registry import qemu_builder

from ._disks import overlay_of, qcow2


def test_a_file_appears_when_it_is_complete(tmp_path):
    dest = tmp_path / "new" / "file"
    with atomic_file(dest) as partial:
        assert partial.parent == dest.parent and not dest.exists()
        if os.name == "posix":
            assert stat.S_IMODE(partial.stat().st_mode) == 0o600
        partial.write_text("new")
    assert dest.read_text() == "new" and list(dest.parent.iterdir()) == [dest]


@pytest.mark.parametrize("error", [RuntimeError, KeyboardInterrupt])
def test_a_failure_keeps_the_old_file(tmp_path, error):
    dest = tmp_path / "file"
    dest.write_text("good")
    with pytest.raises(error):
        with atomic_file(dest) as partial:
            partial.write_text("hal")
            raise error
    assert dest.read_text() == "good" and list(tmp_path.iterdir()) == [dest]


def test_a_staging_directory_is_private_and_removed(tmp_path):
    with pytest.raises(KeyboardInterrupt):
        with staging_dir(tmp_path, "build-") as directory:
            (directory / "disk").write_text("x")
            if os.name == "posix":
                assert stat.S_IMODE(directory.stat().st_mode) == 0o700
            raise KeyboardInterrupt
    assert list(tmp_path.iterdir()) == []


# -- downloads -----------------------------------------------------------------


def test_an_interrupted_download_is_not_cached(tmp_path, monkeypatch):
    dest = tmp_path / "windows.iso"

    def retrieve(url, path):
        Path(path).write_bytes(b"half")
        assert not dest.exists()
        raise urllib.error.ContentTooShortError("retrieval incomplete", None)

    monkeypatch.setattr(windows_unattend, "_retrieve", retrieve)
    with pytest.raises(urllib.error.ContentTooShortError):
        windows_unattend.download_file("https://example.com/w.iso", dest, sha256="0" * 64)
    assert list(tmp_path.iterdir()) == []


def test_a_stalled_or_shortened_download_fails(tmp_path, monkeypatch):
    class Response(io.BytesIO):
        headers = {"Content-Length": "100"}

    timeouts = []

    def urlopen(url, data=None, timeout=None, **kwargs):
        timeouts.append(timeout)
        return Response(b"half")

    monkeypatch.setattr(urllib.request, "urlopen", urlopen)
    with pytest.raises(Exception, match="ended after 4 of 100 bytes"):
        windows_unattend.download_file("https://example.com/w.iso", tmp_path / "w", sha256="0" * 64)
    assert all(timeouts)
    assert list(tmp_path.iterdir()) == []


@pytest.mark.parametrize("good", [True, False])
def test_the_virtio_iso_is_checked_before_it_is_cached(tmp_path, monkeypatch, good):
    pinned = hashlib.sha256(b"virtio").hexdigest()
    monkeypatch.setattr(qemu_builder, "VIRTIO_ISO_SHA256", pinned)
    (tmp_path / "virtio-win.iso").write_bytes(b"an older release")
    content = b"virtio" if good else b"other"
    monkeypatch.setattr(
        windows_unattend, "_retrieve", lambda url, path: Path(path).write_bytes(content)
    )
    if good:
        assert qemu_builder.download_virtio_iso(tmp_path).read_bytes() == b"virtio"
    else:
        with pytest.raises(RuntimeError, match="pinned release"):
            qemu_builder.download_virtio_iso(tmp_path)
        assert list(tmp_path.iterdir()) == []


def test_download_file_verifies_existing_sha256_and_redownloads_atomically(tmp_path, monkeypatch):
    dest = tmp_path / "artifact.bin"
    good = b"good-bytes"
    digest = hashlib.sha256(good).hexdigest()
    calls: list[Path] = []
    dest.write_bytes(good)

    def retrieve(url, path):
        target = Path(path)
        calls.append(target)
        assert target != dest and dest.read_bytes() == b"stale"
        target.write_bytes(payload[0])

    payload = [good]
    monkeypatch.setattr(windows_unattend, "_retrieve", retrieve)
    assert windows_unattend.download_file("https://example.com/a", dest, sha256=digest) == dest
    assert calls == []

    dest.write_bytes(b"stale")
    assert windows_unattend.download_file("https://example.com/a", dest, sha256=digest) == dest
    assert len(calls) == 1 and dest.read_bytes() == good
    assert list(tmp_path.iterdir()) == [dest]

    dest.write_bytes(b"stale")
    payload[0] = b"corrupt"
    with pytest.raises(RuntimeError, match="pinned release"):
        windows_unattend.download_file("https://example.com/a", dest, sha256=digest)
    assert list(tmp_path.iterdir()) == [dest]


def test_every_windows_iso_is_pinned_to_one_build():
    assert set(windows_unattend.WINDOWS_ISOS) == {
        "11",
        "10",
        "server-2025",
        "server-2022",
        "server-2019",
    }
    digests = [sha256 for _, sha256 in windows_unattend.WINDOWS_ISOS.values()]
    assert all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in digests)
    assert len(set(digests)) == len(digests)
    assert all(path.endswith("_en-us.iso") for path, _ in windows_unattend.WINDOWS_ISOS.values())


@pytest.mark.parametrize("version", ["server-2022", "2022"])
def test_a_windows_iso_is_checked_before_it_is_used(tmp_path, monkeypatch, version):
    pin = ("dbazure/w.iso", hashlib.sha256(b"windows").hexdigest())
    monkeypatch.setitem(windows_unattend.WINDOWS_ISOS, "server-2022", pin)
    iso = tmp_path / "windows-server-2022.iso"
    content = [b"tampered"]
    urls = []

    def retrieve(url, path):
        urls.append(url)
        Path(path).write_bytes(content[0])

    monkeypatch.setattr(windows_unattend, "_retrieve", retrieve)
    with pytest.raises(RuntimeError, match="pinned release"):
        windows_unattend.download_windows_iso(version, tmp_path)
    assert list(tmp_path.iterdir()) == []

    # One that an earlier version cached without a check is no exception.
    iso.write_bytes(b"unchecked")
    content[0] = b"windows"
    assert windows_unattend.download_windows_iso(version, tmp_path) == iso
    assert iso.read_bytes() == b"windows"
    assert set(urls) == {"https://software-static.download.prss.microsoft.com/dbazure/w.iso"}

    # The checked one is used again, without the network.
    assert windows_unattend.download_windows_iso(version, tmp_path) == iso
    assert len(urls) == 2


def test_an_unpinned_windows_is_not_downloaded(tmp_path, monkeypatch):
    monkeypatch.setattr(windows_unattend, "_retrieve", lambda *a: pytest.fail("downloaded"))
    with pytest.raises(ValueError, match="Cannot auto-download Windows 7"):
        windows_unattend.download_windows_iso("7", tmp_path)
    own = tmp_path / "own.iso"
    own.write_bytes(b"mine")
    assert windows_unattend.download_windows_iso("7", iso_path=str(own)) == own


# -- base image ----------------------------------------------------------------


@pytest.mark.parametrize("fails", [True, False])
async def test_a_rebuild_replaces_the_base_only_when_it_worked(monkeypatch, fails):
    base = overlay.base_image_path("windows", "11")
    base.parent.mkdir(parents=True)
    base.write_bytes(b"old")

    def build_image(config, *, work_dir, **_):
        assert base.read_bytes() == b"old"
        if fails:
            raise RuntimeError("install failed")
        work_dir.mkdir()
        (work_dir / "disk.qcow2").write_bytes(b"new")
        return work_dir / "disk.qcow2"

    monkeypatch.setattr(qemu_builder, "build_image", build_image)
    # "old" is under the minimum size, so it is built again.
    if fails:
        with pytest.raises(RuntimeError, match="install failed"):
            await build.ensure_base_image("windows", "11")
        assert base.read_bytes() == b"old"
    else:
        assert await build.ensure_base_image("windows", "11") == base
        assert base.read_bytes() == b"new"
        assert list((base.parent / "build").iterdir()) == []


# -- user image ----------------------------------------------------------------


@pytest.fixture
def user_build(monkeypatch, tmp_path):
    """A build VM whose layers can fail. Returns what it saw."""
    from cua_sandbox.builder import executor
    from cua_sandbox.runtime import qemu

    seen = SimpleNamespace(
        error=None,
        disks=[],
        stopped=0,
        checked=[],
        alive=False,
        clean_shutdown=True,
        polls_before_exit=0,
        proc=None,
        baked_bytes=b"baked",
    )

    def create_overlay(backing, disk):
        assert overlay._is_overlay(disk.resolve())
        disk.parent.mkdir(parents=True, exist_ok=True)
        disk.write_bytes(b"overlay")

    def is_alive(_name):
        if seen.polls_before_exit > 0:
            seen.polls_before_exit -= 1
            return True
        return seen.alive

    class Runtime:
        def __init__(self, **_):
            self._processes = {}

        def _qemu_processes(self):
            return SimpleNamespace(alive=is_alive)

        async def start(self, image, name):
            seen.disks.append(Path(image._disk_path))
            seen.alive = True
            if seen.proc is not None:
                self._processes[name] = seen.proc
            return SimpleNamespace(host="localhost", api_port=1)

        async def stop(self, name):
            seen.stopped += 1
            seen.alive = False

    class Executor:
        def __init__(self, *_, **__):
            pass

        async def execute_layers(self, layers):
            seen.disks[-1].write_bytes(b"half")
            if seen.error:
                raise seen.error
            seen.disks[-1].write_bytes(seen.baked_bytes)

        async def run_command(self, command):
            if seen.clean_shutdown:
                seen.alive = False
            return {"success": True, "return_code": 0}

    async def connect(url, access, *, ready_timeout):
        return object()

    async def no_sleep(_seconds):
        pass

    monkeypatch.setattr(build, "create_overlay", create_overlay)
    monkeypatch.setattr(build, "check_overlay", lambda disk: seen.checked.append(disk))
    monkeypatch.setattr(build.asyncio, "sleep", no_sleep)
    monkeypatch.setattr(qemu, "QEMUBaremetalRuntime", Runtime)
    monkeypatch.setattr(executor, "LayerExecutor", Executor)
    monkeypatch.setattr(build_guest, "connect", connect)
    seen.base = tmp_path / "base.qcow2"
    seen.base.write_bytes(b"base")
    return seen


def _user_disk(image, base):
    inputs = build._cache_inputs(image, base)
    return overlay.user_image_path("windows", "11", cache.cache_key(inputs))


async def test_a_failed_user_image_is_not_cached(user_build):
    image = Image.windows("11").run("setup.exe")
    user_disk = _user_disk(image, user_build.base)

    user_build.error = RuntimeError("layer failed")
    with pytest.raises(RuntimeError, match="layer failed"):
        await build.build_user_image(image, user_build.base)
    assert user_build.stopped == 1 and list(overlay.images_dir().iterdir()) == []

    user_build.error = None
    assert await build.build_user_image(image, user_build.base) == user_disk
    assert user_disk.read_bytes() == b"baked"
    assert json.loads(user_disk.with_suffix(".json").read_text())["inputs"]["os_type"] == "windows"
    assert list(overlay.images_dir().iterdir()) == [user_disk.parent]
    await build.build_user_image(image, user_build.base)
    assert len(user_build.disks) == 2

    user_build.error = RuntimeError("layer failed")
    with pytest.raises(RuntimeError, match="layer failed"):
        await build.build_user_image(image, user_build.base, force=True)
    assert user_disk.read_bytes() == b"baked"


async def test_a_user_image_without_its_metadata_is_built_again(user_build):
    """What an older version left when it was interrupted."""
    image = Image.windows("11").run("setup.exe")
    user_disk = _user_disk(image, user_build.base)
    user_disk.parent.mkdir(parents=True)
    user_disk.write_bytes(b"half")
    await build.create_session_disk(image, "box", base_disk=user_build.base)
    assert user_disk.read_bytes() == b"baked"


async def test_a_user_image_that_does_not_shut_down_cleanly_is_not_cached(user_build, monkeypatch):
    image = Image.windows("11").run("setup.exe")
    clock = iter(range(0, 10_000, 60))
    monkeypatch.setattr(build.time, "monotonic", lambda: next(clock))
    user_build.clean_shutdown = False
    with pytest.raises(RuntimeError, match="did not shut down cleanly"):
        await build.build_user_image(image, user_build.base)
    assert user_build.stopped == 1
    assert user_build.checked == []
    assert list(overlay.images_dir().iterdir()) == []


async def test_a_user_image_with_nonzero_vm_exit_is_not_cached(user_build):
    image = Image.windows("11").run("setup.exe")
    user_build.proc = SimpleNamespace(returncode=139, poll=lambda: 139)
    with pytest.raises(RuntimeError, match="exited with code 139"):
        await build.build_user_image(image, user_build.base)
    assert user_build.stopped == 1
    assert user_build.checked == []
    assert list(overlay.images_dir().iterdir()) == []


async def test_a_user_image_waits_for_delayed_clean_shutdown(user_build):
    image = Image.windows("11").run("setup.exe")
    user_build.polls_before_exit = 2
    user_disk = await build.build_user_image(image, user_build.base)
    assert user_disk.read_bytes() == b"baked"
    assert len(user_build.checked) == 1 and user_build.checked[0].parent.name.endswith(".partial")


@pytest.mark.parametrize("returncode", [0, 2, 3])
async def test_a_user_image_runs_qemu_img_check_before_publish(user_build, monkeypatch, returncode):
    image = Image.windows("11").run("setup.exe")
    base = overlay.base_image_path("windows", "11")
    base.parent.mkdir(parents=True)
    base.write_bytes(qcow2())
    user_disk = _user_disk(image, base)
    user_build.baked_bytes = overlay_of(base.resolve())
    seen_cmds: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        seen_cmds.append(cmd)
        assert not user_disk.exists()
        assert Path(cmd[-1]).parent.name.endswith(".partial")
        if returncode != 0:
            raise subprocess.CalledProcessError(returncode, cmd, stderr=b"2 errors")
        return subprocess.CompletedProcess(cmd, 0, b"", b"")

    monkeypatch.setattr(build, "check_overlay", overlay.check_overlay)
    monkeypatch.setattr(overlay, "_qemu_img", lambda: "qemu-img")
    monkeypatch.setattr(overlay.subprocess, "run", fake_run)

    if returncode == 2:
        with pytest.raises(RuntimeError, match="damaged: 2 errors"):
            await build.build_user_image(image, base)
        assert not user_disk.exists()
        assert not list(overlay.images_dir().glob("*.partial"))
    else:
        assert await build.build_user_image(image, base) == user_disk
        assert user_disk.exists() and user_disk.with_suffix(".json").exists()
    assert len(seen_cmds) == 1 and seen_cmds[0][:4] == ["qemu-img", "check", "-q", "-f"]
