"""The legacy QEMU launchers delete only the session overlays they created."""

from __future__ import annotations

import subprocess
from pathlib import Path

import pytest
from cua_sandbox import sandbox_state
from cua_sandbox.builder import build
from cua_sandbox.image import Image
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime, QEMUWSL2Runtime


@pytest.fixture(autouse=True)
def launches(monkeypatch, tmp_path):
    """No QEMU, pkill, wsl or qemu-img: record commands and answer with success.

    Set ``launches.returncode`` to make the QEMU launch itself fail.
    """

    class Launches(list):
        returncode = 0

    calls = Launches()

    def run(cmd, *args, **kwargs):
        calls.append(cmd)
        launching = any("-daemonize" in str(part) for part in cmd)
        return subprocess.CompletedProcess(cmd, calls.returncode if launching else 0, "", "")

    async def ready(self, info, timeout=120):
        return True

    def overlay(backing, destination):
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_bytes(b"overlay")

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(qemu.subprocess, "run", run)
    # Always take the daemonize branch, whatever the host is.
    monkeypatch.setattr(qemu._plat, "system", lambda: "Linux")
    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")
    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", ready)
    monkeypatch.setattr(QEMUWSL2Runtime, "is_ready", ready)
    monkeypatch.setattr(QEMUWSL2Runtime, "_rebase_backing_file", lambda self, disk: None)
    monkeypatch.setattr(qemu, "QEMU_STORAGE_ROOT", tmp_path / "storage")
    monkeypatch.setattr(sandbox_state, "save", lambda name, **state: None)
    monkeypatch.setattr(sandbox_state, "delete", lambda name: None)
    monkeypatch.setattr(sandbox_state, "load", lambda name: None)
    monkeypatch.setattr(build, "create_overlay", overlay)
    # Deliberately not under a directory called "sessions".
    monkeypatch.setattr(build, "session_overlay_path", lambda name: tmp_path / "ovl" / f"{name}.q")
    monkeypatch.setattr(build, "user_image_path", lambda *a: tmp_path / "user.qcow2")
    (tmp_path / "user.qcow2").write_bytes(b"user layer")
    return calls


@pytest.fixture(params=[QEMUBaremetalRuntime, QEMUWSL2Runtime])
def runtime(request):
    return request.param()


def _disk(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"caller data")
    return path


def _layered(tmp_path: Path) -> Image:
    return Image.from_file(str(_disk(tmp_path / "base.qcow2"))).run("true")


@pytest.mark.parametrize(
    "relative",
    ["lab-sessions/caller.qcow2", "possessions/caller.qcow2", "disks/caller.qcow2"],
)
@pytest.mark.parametrize("via", ["disk_path", "from_file"])
async def test_stop_keeps_the_callers_disk(runtime, tmp_path, relative, via):
    disk = _disk(tmp_path / relative)
    if via == "disk_path":
        await runtime.start(Image.linux(), "vm", disk_path=str(disk))
    else:
        await runtime.start(Image.from_file(str(disk)), "vm")

    await runtime.stop("vm")

    assert disk.read_bytes() == b"caller data"


async def test_stop_removes_its_own_overlay_once(runtime, tmp_path):
    image = _layered(tmp_path)
    await runtime.start(image, "vm")
    overlay = tmp_path / "ovl" / "vm.q"
    assert overlay.exists()

    await runtime.stop("vm")
    assert not overlay.exists()

    _disk(overlay)  # whatever appears there later is not ours
    await runtime.stop("vm")
    assert overlay.exists()
    assert (tmp_path / "base.qcow2").exists()


async def test_stop_keeps_the_iso_install_disk(runtime, tmp_path):
    if isinstance(runtime, QEMUWSL2Runtime):
        pytest.skip("only the bare-metal launcher creates ISO install disks")
    iso = _disk(tmp_path / "install.iso")
    installed = _disk(tmp_path / "storage" / "my-sessions-vm" / "disk.qcow2")

    await runtime.start(Image.linux(), "my-sessions-vm", disk_path=str(iso))
    await runtime.stop("my-sessions-vm")

    assert installed.exists() and iso.exists()


async def test_persistent_mode_keeps_the_overlay(runtime, tmp_path):
    await runtime.start(_layered(tmp_path), "vm", ephemeral=False)
    await runtime.stop("vm")

    assert (tmp_path / "ovl" / "vm.q").exists()


async def test_each_vm_removes_only_its_own_overlay(runtime, tmp_path):
    image = _layered(tmp_path)
    await runtime.start(image, "a")
    await runtime.start(image, "b")
    a, b = tmp_path / "ovl" / "a.q", tmp_path / "ovl" / "b.q"

    await runtime.stop("b")
    assert a.exists() and not b.exists()

    await runtime.stop("a")
    assert not a.exists()


async def test_an_existing_overlay_is_not_overwritten(runtime, tmp_path):
    existing = _disk(tmp_path / "ovl" / "vm.q")

    await runtime.start(_layered(tmp_path), "vm")
    created = [p for p in existing.parent.glob("vm*.q") if p != existing]
    assert len(created) == 1 and existing.read_bytes() == b"caller data"

    await runtime.stop("vm")
    assert existing.read_bytes() == b"caller data"
    assert not created[0].exists()


@pytest.mark.parametrize("layered", [False, True])
async def test_failed_launch_leaves_only_the_callers_disk(runtime, launches, tmp_path, layered):
    disk = _disk(tmp_path / "lab-sessions" / "caller.qcow2")
    image = Image.from_file(str(disk))
    launches.returncode = 1

    with pytest.raises(RuntimeError, match="launch failed"):
        await runtime.start(image.run("true") if layered else image, "vm")

    assert not (tmp_path / "ovl" / "vm.q").exists()
    await runtime.stop("vm")
    assert disk.read_bytes() == b"caller data"
