"""QEMU runtimes delete only the session overlays they created."""

from __future__ import annotations

import asyncio
import io
import os
import shutil
import subprocess
import time
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_sandbox import sandbox_state
from cua_sandbox.builder import build
from cua_sandbox.image import Image
from cua_sandbox.runtime import docker as docker_runtime
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.native import NativeRuntime
from cua_sandbox.runtime.qemu import (
    NativeQEMURuntime,
    QEMUBaremetalRuntime,
    QEMUWSL2Runtime,
)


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


class _FakePopen:
    def __init__(
        self,
        *,
        returncode: int | None = None,
        stderr: bytes = b"boom",
        wait_timeout: bool = False,
    ) -> None:
        self.returncode = returncode
        self.stderr = io.BytesIO(stderr)
        self.stdin = None
        self.stdout = None
        self.terminated = False
        self.killed = False
        self.wait_calls: list[float | None] = []
        self._wait_timeout = wait_timeout

    def poll(self) -> int | None:
        return self.returncode

    def terminate(self) -> None:
        self.terminated = True

    def kill(self) -> None:
        self.killed = True
        self.returncode = -9

    def wait(self, timeout: float | None = None) -> int:
        self.wait_calls.append(timeout)
        if self._wait_timeout and not self.killed:
            raise subprocess.TimeoutExpired(cmd="qemu", timeout=timeout or 0)
        if self.returncode is None:
            self.returncode = 0
        return self.returncode


def _stop_commands(calls: list) -> list:
    return [c for c in calls if any("pkill" in str(p) or "taskkill" in str(p) for p in c)]


def _enable_popen_mode(monkeypatch) -> None:
    monkeypatch.setattr(qemu._plat, "system", lambda: "Windows")
    monkeypatch.setattr(time, "sleep", lambda _seconds: None)


async def test_popen_nonzero_exit_pops_closes_and_removes_overlay(monkeypatch, launches, tmp_path):
    _enable_popen_mode(monkeypatch)
    proc = _FakePopen(returncode=1, stderr=b"disk error")
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: proc)
    rt = QEMUBaremetalRuntime()

    with pytest.raises(RuntimeError, match="disk error"):
        await rt.start(_layered(tmp_path), "vm")

    assert "vm" not in rt._processes
    assert proc.stderr.closed
    assert not proc.terminated
    assert not _stop_commands(launches)
    assert not (tmp_path / "ovl" / "vm.q").exists()
    assert (tmp_path / "base.qcow2").read_bytes() == b"caller data"


@pytest.mark.parametrize("exc", [FileNotFoundError("no qemu"), OSError("exec failed")])
async def test_popen_spawn_error_removes_overlay(monkeypatch, launches, tmp_path, exc):
    _enable_popen_mode(monkeypatch)

    def fail_popen(*args, **kwargs):
        raise exc

    monkeypatch.setattr(qemu.subprocess, "Popen", fail_popen)
    rt = QEMUBaremetalRuntime()

    with pytest.raises(type(exc)):
        await rt.start(_layered(tmp_path), "vm")

    assert "vm" not in rt._processes
    assert not _stop_commands(launches)
    assert not (tmp_path / "ovl" / "vm.q").exists()


async def test_popen_invalid_utf8_stderr_still_cleans_up(monkeypatch, launches, tmp_path):
    _enable_popen_mode(monkeypatch)
    proc = _FakePopen(returncode=2, stderr=b"\xff\xfe")
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: proc)
    rt = QEMUBaremetalRuntime()

    with pytest.raises(UnicodeDecodeError):
        await rt.start(_layered(tmp_path), "vm")

    assert "vm" not in rt._processes
    assert proc.stderr.closed
    assert not proc.terminated
    assert not _stop_commands(launches)
    assert not (tmp_path / "ovl" / "vm.q").exists()


@pytest.mark.parametrize("exc", [TimeoutError("not ready"), asyncio.CancelledError()])
@pytest.mark.parametrize("wait_timeout", [False, True])
async def test_popen_is_ready_failure_terminates_and_removes_overlay(
    monkeypatch, tmp_path, exc, wait_timeout
):
    _enable_popen_mode(monkeypatch)
    proc = _FakePopen(returncode=None, wait_timeout=wait_timeout)
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: proc)

    async def fail_ready(self, info, timeout=120):
        raise exc

    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", fail_ready)
    rt = QEMUBaremetalRuntime()

    with pytest.raises(type(exc)):
        await rt.start(_layered(tmp_path), "vm")

    assert "vm" not in rt._processes
    assert proc.terminated
    assert proc.killed is wait_timeout
    assert proc.stderr.closed
    assert not (tmp_path / "ovl" / "vm.q").exists()


@pytest.mark.parametrize(
    "exc",
    [
        FileNotFoundError("qemu missing"),
        OSError("spawn failed"),
        subprocess.TimeoutExpired(cmd="qemu", timeout=30),
        UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid"),
    ],
)
async def test_daemonize_run_exception_removes_overlay_without_pkill(
    runtime, monkeypatch, launches, tmp_path, exc
):
    def fail_run(cmd, *args, **kwargs):
        launches.append(cmd)
        if any("-daemonize" in str(part) for part in cmd):
            raise exc
        return subprocess.CompletedProcess(cmd, 0, "", "")

    monkeypatch.setattr(qemu.subprocess, "run", fail_run)

    with pytest.raises(type(exc)):
        await runtime.start(_layered(tmp_path), "vm")

    assert not (tmp_path / "ovl" / "vm.q").exists()
    assert not _stop_commands(launches)
    assert (tmp_path / "base.qcow2").read_bytes() == b"caller data"


@pytest.mark.parametrize("exc", [TimeoutError("timed out"), asyncio.CancelledError()])
async def test_daemonize_is_ready_failure_stops_vm_and_removes_overlay(
    runtime, monkeypatch, launches, tmp_path, exc
):
    async def fail_ready(self, info, timeout=120):
        raise exc

    monkeypatch.setattr(type(runtime), "is_ready", fail_ready)

    with pytest.raises(type(exc)):
        await runtime.start(_layered(tmp_path), "vm")

    assert not (tmp_path / "ovl" / "vm.q").exists()
    assert _stop_commands(launches)
    assert (tmp_path / "base.qcow2").read_bytes() == b"caller data"


async def test_baremetal_pre_launch_failures_remove_overlay(monkeypatch, launches, tmp_path):
    rt = QEMUBaremetalRuntime()

    monkeypatch.setattr(
        docker_runtime, "_find_free_port", lambda *_a, **_k: (_ for _ in ()).throw(OSError("busy"))
    )
    with pytest.raises(OSError, match="busy"):
        await rt.start(_layered(tmp_path), "vm-port")
    assert not (tmp_path / "ovl" / "vm-port.q").exists()
    assert not _stop_commands(launches)


async def test_baremetal_qemu_bin_and_efivars_failures_remove_overlay(
    monkeypatch, launches, tmp_path
):
    rt = QEMUBaremetalRuntime()

    monkeypatch.setattr(
        QEMUBaremetalRuntime,
        "_qemu_bin",
        lambda self: (_ for _ in ()).throw(FileNotFoundError("no binary")),
    )
    with pytest.raises(FileNotFoundError, match="no binary"):
        await rt.start(_layered(tmp_path), "vm-bin")
    assert not (tmp_path / "ovl" / "vm-bin.q").exists()
    assert not _stop_commands(launches)

    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")
    code = _disk(tmp_path / "OVMF_CODE.fd")
    vars_tpl = _disk(tmp_path / "OVMF_VARS.fd")
    monkeypatch.setattr(qemu, "_locate_uefi_firmware", lambda _dir: (code, vars_tpl))
    monkeypatch.setattr(
        shutil, "copy2", lambda *_a, **_k: (_ for _ in ()).throw(OSError("disk full"))
    )
    win_img = Image.from_file(str(_disk(tmp_path / "win.qcow2")), os_type="windows").run("true")
    with pytest.raises(OSError, match="disk full"):
        await rt.start(win_img, "vm-efi")
    assert not (tmp_path / "ovl" / "vm-efi.q").exists()
    assert not _stop_commands(launches)


async def test_wsl2_rebase_and_ovmf_failures_remove_overlay(monkeypatch, launches, tmp_path):
    rt = QEMUWSL2Runtime()

    monkeypatch.setattr(
        QEMUWSL2Runtime,
        "_rebase_backing_file",
        lambda self, _disk: (_ for _ in ()).throw(RuntimeError("rebase failed")),
    )
    with pytest.raises(RuntimeError, match="rebase failed"):
        await rt.start(_layered(tmp_path), "vm-rebase")
    assert not (tmp_path / "ovl" / "vm-rebase.q").exists()
    assert not _stop_commands(launches)

    monkeypatch.setattr(QEMUWSL2Runtime, "_rebase_backing_file", lambda self, _disk: None)
    monkeypatch.setattr(
        qemu, "_locate_uefi_firmware_in", lambda _exists: ("/usr/share/OVMF/OVMF_CODE.fd", None)
    )
    win_img = Image.from_file(str(_disk(tmp_path / "win.qcow2")), os_type="windows").run("true")
    with pytest.raises(RuntimeError, match="no matching variable store"):
        await rt.start(win_img, "vm-ovmf")
    assert not (tmp_path / "ovl" / "vm-ovmf.q").exists()
    assert not _stop_commands(launches)

    monkeypatch.setattr(
        qemu,
        "_locate_uefi_firmware_in",
        lambda _exists: ("/usr/share/OVMF/OVMF_CODE.fd", "/usr/share/OVMF/OVMF_VARS.fd"),
    )
    monkeypatch.setattr(
        QEMUWSL2Runtime,
        "_wsl",
        staticmethod(lambda _cmd, timeout=30: (_ for _ in ()).throw(RuntimeError("cp failed"))),
    )
    with pytest.raises(RuntimeError, match="cp failed"):
        await rt.start(win_img, "vm-efi")
    assert not (tmp_path / "ovl" / "vm-efi.q").exists()
    assert not _stop_commands(launches)


async def test_broken_symlink_at_session_overlay_path_is_skipped(runtime, tmp_path):
    ovl_dir = tmp_path / "ovl"
    ovl_dir.mkdir(parents=True, exist_ok=True)
    missing_target = tmp_path / "outside-target.qcow2"
    link = ovl_dir / "vm.q"
    link.symlink_to(missing_target)
    assert link.is_symlink() and not link.exists()

    await runtime.start(_layered(tmp_path), "vm")
    created = [p for p in ovl_dir.iterdir() if p != link]
    assert len(created) == 1
    assert link.is_symlink() and not missing_target.exists()

    await runtime.stop("vm")
    assert link.is_symlink() and not missing_target.exists()
    assert not created[0].exists()


async def test_create_session_disk_retries_collisions_from_base_stem(monkeypatch, tmp_path):
    ovl_dir = tmp_path / "ovl"
    _disk(ovl_dir / "vm.q")
    (ovl_dir / "vm-11111111.q").symlink_to(tmp_path / "dangling-target")
    tokens = iter(["11111111" * 4, "22222222" * 4])
    monkeypatch.setattr(build.uuid, "uuid4", lambda: SimpleNamespace(hex=next(tokens)))

    created = await build.create_session_disk(_layered(tmp_path), "vm")

    assert created == ovl_dir / "vm-22222222.q"
    assert created.exists()
    assert not (tmp_path / "dangling-target").exists()


async def test_relative_overlay_survives_chdir(runtime, monkeypatch, tmp_path):
    dir_a = tmp_path / "a"
    dir_b = tmp_path / "b"
    dir_a.mkdir()
    decoy = _disk(dir_b / "ovl" / "vm.q")
    monkeypatch.setattr(build, "session_overlay_path", lambda name: Path("ovl") / f"{name}.q")

    monkeypatch.chdir(dir_a)
    await runtime.start(_layered(tmp_path), "vm")
    real_overlay = dir_a / "ovl" / "vm.q"
    assert real_overlay.exists()

    monkeypatch.chdir(dir_b)
    await runtime.stop("vm")
    assert not real_overlay.exists()
    assert decoy.read_bytes() == b"caller data"


async def test_abspath_does_not_follow_symlink_overlay_target(runtime, monkeypatch, tmp_path):
    victim = _disk(tmp_path / "victim.qcow2")
    link = tmp_path / "ovl" / "vm.q"
    link.parent.mkdir(parents=True, exist_ok=True)
    link.symlink_to(victim)

    async def return_link(*args, **kwargs):
        return link

    monkeypatch.setattr(build, "create_session_disk", return_link)

    await runtime.start(_layered(tmp_path), "vm")
    await runtime.stop("vm")

    assert not link.is_symlink() and not link.exists()
    assert victim.read_bytes() == b"caller data"


async def test_native_qemu_tracks_created_overlay_without_sessions_name(monkeypatch, tmp_path):
    deleted: list[str] = []

    async def fake_delete(self, name: str) -> None:
        deleted.append(name)

    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
    rt = NativeQEMURuntime()
    image = _layered(tmp_path)

    ref = await rt._image_ref(image, "vm")
    overlay = tmp_path / "ovl" / "vm.q"
    assert ref == f"disk:{overlay}"
    assert "sessions" not in str(overlay)
    assert overlay.exists()

    await rt.delete("vm")
    assert deleted == ["vm"]
    assert not overlay.exists()

    # Subsequent deletion leaves any caller disk placed at that path alone.
    _disk(overlay)
    await rt.delete("vm")
    assert overlay.read_bytes() == b"caller data"


async def test_native_qemu_preserves_caller_disks_and_clears_stale_entry(monkeypatch, tmp_path):
    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
    rt = NativeQEMURuntime()

    await rt._image_ref(_layered(tmp_path), "vm")
    stale_overlay = tmp_path / "ovl" / "vm.q"
    assert stale_overlay.exists()

    caller_from_file = _disk(tmp_path / "sessions" / "caller1.qcow2")
    caller_from_opt = _disk(tmp_path / "sessions" / "caller2.qcow2")
    assert await rt._image_ref(Image.from_file(str(caller_from_file)), "vm") == (
        f"disk:{caller_from_file}"
    )
    reg_image = Image.from_registry("registry.example/desktop:1", kind="vm")
    assert await rt._image_ref(reg_image, "vm-opt", disk_path=str(caller_from_opt)) == (
        f"disk:{caller_from_opt}"
    )
    assert await rt._image_ref(reg_image, "vm-reg") == "vm:registry.example/desktop:1"
    assert "vm-reg" not in rt._session_disks

    await rt.delete("vm")
    await rt.delete("vm-opt")
    assert caller_from_file.read_bytes() == b"caller data"
    assert caller_from_opt.read_bytes() == b"caller data"
    assert stale_overlay.exists()


async def test_native_qemu_relative_overlay_and_failed_start_cleanup(monkeypatch, tmp_path):
    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)

    dir_a = tmp_path / "a"
    dir_b = tmp_path / "b"
    dir_a.mkdir()
    decoy = _disk(dir_b / "ovl" / "vm.q")
    monkeypatch.setattr(build, "session_overlay_path", lambda name: Path("ovl") / f"{name}.q")

    rt = NativeQEMURuntime()
    monkeypatch.chdir(dir_a)
    await rt._image_ref(_layered(tmp_path), "vm")
    real_overlay = dir_a / "ovl" / "vm.q"
    assert real_overlay.exists()

    monkeypatch.chdir(dir_b)
    await rt.delete("vm")
    assert not real_overlay.exists()
    assert decoy.read_bytes() == b"caller data"

    # If start() fails after _image_ref creates an overlay, remove it right away.
    monkeypatch.chdir(dir_a)

    async def fail_after_ref(self, image, name, **opts):
        await self._image_ref(image, name, **opts)
        raise RuntimeError("sdk create failed")

    monkeypatch.setattr(NativeRuntime, "start", fail_after_ref)
    with pytest.raises(RuntimeError, match="sdk create failed"):
        await rt.start(_layered(tmp_path), "vm")
    assert not real_overlay.exists()

    # If start() fails before _image_ref runs, keep a previously tracked overlay.
    existing = _disk(dir_a / "ovl" / "keep.q")
    rt._session_disks["keep"] = existing

    async def fail_before_ref(self, image, name, **opts):
        raise ValueError("bad option")

    monkeypatch.setattr(NativeRuntime, "start", fail_before_ref)
    with pytest.raises(ValueError, match="bad option"):
        await rt.start(_layered(tmp_path), "keep")
    assert existing.exists()


async def test_native_qemu_skips_tracking_if_builder_returns_caller_disk(monkeypatch, tmp_path):
    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
    caller = _disk(tmp_path / "sessions" / "direct.qcow2")

    async def return_caller(*args, **kwargs):
        return caller

    monkeypatch.setattr(build, "create_session_disk", return_caller)
    rt = NativeQEMURuntime()
    image = Image.from_file(str(caller)).run("true")

    assert await rt._image_ref(image, "vm") == f"disk:{caller}"
    await rt.delete("vm")
    assert caller.read_bytes() == b"caller data"


def _patch_native_sdk(monkeypatch) -> list[str]:
    """Patch NativeRuntime.start/delete to invoke _image_ref without calling the Rust SDK."""
    deleted: list[str] = []

    async def fake_start(self, image, name, **opts):
        await self._image_ref(image, name, **opts)
        return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

    async def fake_delete(self, name: str) -> None:
        deleted.append(name)

    monkeypatch.setattr(NativeRuntime, "start", fake_start)
    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
    return deleted


def _patch_uuid_tokens(monkeypatch, *tokens: str) -> None:
    iterator = iter(tokens)
    monkeypatch.setattr(build.uuid, "uuid4", lambda: SimpleNamespace(hex=next(iterator)))


@pytest.mark.parametrize("exc", [RuntimeError("sdk create failed"), asyncio.CancelledError()])
async def test_native_qemu_concurrent_same_name_first_fails_keeps_winner(
    monkeypatch, tmp_path, exc
):
    _patch_uuid_tokens(monkeypatch, "11111111" * 4)
    deleted: list[str] = []
    first_ref_ready = asyncio.Event()
    second_done = asyncio.Event()
    call_no = 0

    async def interleaved_start(self, image, name, **opts):
        nonlocal call_no
        call_no += 1
        mine = call_no
        await self._image_ref(image, name, **opts)
        if mine == 1:
            first_ref_ready.set()
            await second_done.wait()
            raise exc
        return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

    async def fake_delete(self, name: str) -> None:
        deleted.append(name)

    monkeypatch.setattr(NativeRuntime, "start", interleaved_start)
    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)

    rt = NativeQEMURuntime()
    image = _layered(tmp_path)
    ovl_dir = tmp_path / "ovl"
    first_overlay = ovl_dir / "dup.q"
    second_overlay = ovl_dir / "dup-11111111.q"

    t1 = asyncio.create_task(rt.start(image, "dup"))
    await first_ref_ready.wait()
    assert first_overlay.exists()

    t2 = asyncio.create_task(rt.start(image, "dup"))
    await t2
    assert second_overlay.exists()
    second_done.set()

    with pytest.raises(type(exc)):
        await t1

    assert not first_overlay.exists()
    assert second_overlay.exists()
    assert rt._session_disks == {"dup": second_overlay}

    await rt.delete("dup")
    assert deleted == ["dup"]
    assert not second_overlay.exists()
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}
    assert (tmp_path / "base.qcow2").read_bytes() == b"caller data"


async def test_native_qemu_concurrent_same_name_second_fails_keeps_first_tracked(
    monkeypatch, tmp_path
):
    _patch_uuid_tokens(monkeypatch, "22222222" * 4)
    first_ref_ready = asyncio.Event()
    second_failed = asyncio.Event()
    call_no = 0

    async def interleaved_start(self, image, name, **opts):
        nonlocal call_no
        call_no += 1
        mine = call_no
        await self._image_ref(image, name, **opts)
        if mine == 1:
            first_ref_ready.set()
            await second_failed.wait()
            return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)
        raise RuntimeError("already exists")

    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "start", interleaved_start)
    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)

    rt = NativeQEMURuntime()
    image = _layered(tmp_path)
    first_overlay = tmp_path / "ovl" / "dup.q"
    second_overlay = tmp_path / "ovl" / "dup-22222222.q"

    t1 = asyncio.create_task(rt.start(image, "dup"))
    await first_ref_ready.wait()

    with pytest.raises(RuntimeError, match="already exists"):
        await rt.start(image, "dup")
    assert not second_overlay.exists()
    assert first_overlay.exists()
    second_failed.set()

    await t1
    assert first_overlay.exists()
    assert rt._session_disks == {"dup": first_overlay}

    await rt.delete("dup")
    assert not first_overlay.exists()
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}


async def test_native_qemu_concurrent_same_name_early_fail_and_both_fail(monkeypatch, tmp_path):
    _patch_uuid_tokens(monkeypatch, "33333333" * 4, "44444444" * 4)
    first_ready = asyncio.Event()
    second_ready = asyncio.Event()
    release_first = asyncio.Event()
    release_second = asyncio.Event()
    call_no = 0
    outcomes = {1: RuntimeError("first boom"), 2: None}

    async def interleaved_start(self, image, name, **opts):
        nonlocal call_no
        call_no += 1
        mine = call_no
        await self._image_ref(image, name, **opts)
        if mine in (1, 3):
            first_ready.set()
            await release_first.wait()
        else:
            second_ready.set()
            await release_second.wait()
        err = outcomes[mine]
        if err is not None:
            raise err
        return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "start", interleaved_start)
    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)

    rt = NativeQEMURuntime()
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-33333333.q"

    t1 = asyncio.create_task(rt.start(image, "dup"))
    await first_ready.wait()
    t2 = asyncio.create_task(rt.start(image, "dup"))
    await second_ready.wait()

    release_first.set()
    with pytest.raises(RuntimeError, match="first boom"):
        await t1
    assert not ovl1.exists() and ovl2.exists()

    release_second.set()
    await t2
    assert rt._session_disks == {"dup": ovl2}
    await rt.delete("dup")
    assert not ovl2.exists()

    # Both concurrent starts fail: neither overlay leaks.
    first_ready.clear()
    second_ready.clear()
    release_first.clear()
    release_second.clear()
    outcomes = {3: RuntimeError("boom-3"), 4: RuntimeError("boom-4")}
    ovl3 = tmp_path / "ovl" / "dup.q"
    ovl4 = tmp_path / "ovl" / "dup-44444444.q"

    t3 = asyncio.create_task(rt.start(image, "dup"))
    await first_ready.wait()
    t4 = asyncio.create_task(rt.start(image, "dup"))
    await second_ready.wait()
    release_first.set()
    release_second.set()
    with pytest.raises(RuntimeError, match="boom-3"):
        await t3
    with pytest.raises(RuntimeError, match="boom-4"):
        await t4
    assert not ovl3.exists() and not ovl4.exists()
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}


@pytest.mark.parametrize("winner", ["second", "first"])
@pytest.mark.parametrize("exc", [TimeoutError("not ready"), asyncio.CancelledError()])
async def test_legacy_qemu_concurrent_same_name_start_preserves_winner(
    runtime, monkeypatch, tmp_path, winner, exc
):
    _patch_uuid_tokens(monkeypatch, "aaaa1111" * 4)
    first_entered = asyncio.Event()
    resume_first = asyncio.Event()
    call_no = 0

    async def interleaved_ready(self, info, timeout=120):
        nonlocal call_no
        call_no += 1
        mine = call_no
        if mine == 1:
            first_entered.set()
            await resume_first.wait()
            if winner == "second":
                raise exc
            return True
        if winner == "first":
            raise exc
        return True

    monkeypatch.setattr(type(runtime), "is_ready", interleaved_ready)
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-aaaa1111.q"

    t1 = asyncio.create_task(runtime.start(image, "dup"))
    await first_entered.wait()
    assert ovl1.exists()

    if winner == "second":
        await runtime.start(image, "dup")
        assert ovl2.exists()
        resume_first.set()
        with pytest.raises(type(exc)):
            await t1
        assert not ovl1.exists()
        assert ovl2.exists()
        assert runtime._session_disks == {"dup": ovl2}
    else:
        with pytest.raises(type(exc)):
            await runtime.start(image, "dup")
        assert not ovl2.exists()
        assert ovl1.exists()
        resume_first.set()
        await t1
        assert ovl1.exists()
        assert runtime._session_disks == {"dup": ovl1}

    await runtime.stop("dup")
    assert not ovl1.exists()
    assert not ovl2.exists()
    assert runtime._session_disks == {}
    assert runtime._retired_session_disks == {}


async def test_baremetal_popen_concurrent_same_name_start_keeps_winner_proc_and_overlay(
    monkeypatch, tmp_path
):
    _enable_popen_mode(monkeypatch)
    _patch_uuid_tokens(monkeypatch, "bbbb2222" * 4)
    proc1 = _FakePopen(returncode=None)
    proc2 = _FakePopen(returncode=None)
    procs = iter([proc1, proc2])
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: next(procs))

    first_entered = asyncio.Event()
    resume_first = asyncio.Event()
    call_no = 0

    async def interleaved_ready(self, info, timeout=120):
        nonlocal call_no
        call_no += 1
        if call_no == 1:
            first_entered.set()
            await resume_first.wait()
            raise TimeoutError("first timed out")
        return True

    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", interleaved_ready)
    rt = QEMUBaremetalRuntime()
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-bbbb2222.q"

    t1 = asyncio.create_task(rt.start(image, "dup"))
    await first_entered.wait()
    await rt.start(image, "dup")
    resume_first.set()

    with pytest.raises(TimeoutError, match="first timed out"):
        await t1

    assert proc1.terminated and proc1.stderr.closed
    assert not proc2.terminated and rt._processes.get("dup") is proc2
    assert not ovl1.exists() and ovl2.exists()

    await rt.stop("dup")
    assert proc2.terminated and proc2.stderr.closed
    assert not ovl2.exists()
    assert rt._processes == {}
    assert rt._session_disks == {}


@pytest.mark.parametrize("kind", ["native", "baremetal", "wsl2"])
async def test_failed_duplicate_start_against_running_vm_keeps_live_overlay_tracked(
    monkeypatch, tmp_path, kind
):
    _patch_uuid_tokens(monkeypatch, "cccc3333" * 4)
    should_fail = False
    if kind == "native":

        async def maybe_fail_start(self, image, name, **opts):
            await self._image_ref(image, name, **opts)
            if should_fail:
                raise RuntimeError("already running")
            return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

        async def fake_delete(self, name: str) -> None:
            return None

        monkeypatch.setattr(NativeRuntime, "start", maybe_fail_start)
        monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
        rt = NativeQEMURuntime()
        teardown = rt.delete
    else:
        rt = QEMUBaremetalRuntime() if kind == "baremetal" else QEMUWSL2Runtime()
        teardown = rt.stop

        async def maybe_fail_ready(self, info, timeout=120):
            if should_fail:
                raise RuntimeError("already running")
            return True

        monkeypatch.setattr(type(rt), "is_ready", maybe_fail_ready)

    image = _layered(tmp_path)
    caller = _disk(tmp_path / "sessions" / "caller.qcow2")
    live_overlay = tmp_path / "ovl" / "dup.q"
    failed_overlay = tmp_path / "ovl" / "dup-cccc3333.q"

    await rt.start(image, "dup")
    assert live_overlay.exists()
    should_fail = True

    with pytest.raises(RuntimeError, match="already running"):
        await rt.start(image, "dup")
    assert not failed_overlay.exists()
    assert live_overlay.exists()

    with pytest.raises(RuntimeError, match="already running"):
        await rt.start(Image.from_file(str(caller)), "dup")
    assert caller.read_bytes() == b"caller data"
    assert live_overlay.exists()

    await teardown("dup")
    assert not live_overlay.exists()
    assert caller.read_bytes() == b"caller data"
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}


@pytest.mark.parametrize("kind", ["native", "baremetal", "wsl2"])
async def test_unstopped_same_name_restart_cleans_up_both_overlays_on_stop(
    monkeypatch, tmp_path, kind
):
    _patch_uuid_tokens(monkeypatch, "dddd4444" * 4)
    if kind == "native":
        _patch_native_sdk(monkeypatch)
        rt = NativeQEMURuntime()
        teardown = rt.delete
    else:
        rt = QEMUBaremetalRuntime() if kind == "baremetal" else QEMUWSL2Runtime()
        teardown = rt.stop

    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-dddd4444.q"

    await rt.start(image, "dup")
    await rt.start(image, "dup")
    assert ovl1.exists() and ovl2.exists()

    await teardown("dup")
    assert not ovl1.exists()
    assert not ovl2.exists()
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}

    # A caller disk later placed at the retired path must stay untouched.
    _disk(ovl1)
    await teardown("dup")
    assert ovl1.read_bytes() == b"caller data"


async def test_native_qemu_concurrent_caller_disk_winner_and_failed_overlay_loser(
    monkeypatch, tmp_path
):
    first_ready = asyncio.Event()
    second_done = asyncio.Event()
    call_no = 0

    async def interleaved_start(self, image, name, **opts):
        nonlocal call_no
        call_no += 1
        await self._image_ref(image, name, **opts)
        if call_no == 1:
            first_ready.set()
            await second_done.wait()
            raise RuntimeError("layered failed")
        return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "start", interleaved_start)
    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)

    rt = NativeQEMURuntime()
    caller = _disk(tmp_path / "sessions" / "caller.qcow2")
    loser_overlay = tmp_path / "ovl" / "dup.q"

    t1 = asyncio.create_task(rt.start(_layered(tmp_path), "dup"))
    await first_ready.wait()
    await rt.start(Image.from_file(str(caller)), "dup")
    second_done.set()

    with pytest.raises(RuntimeError, match="layered failed"):
        await t1

    assert not loser_overlay.exists()
    assert caller.read_bytes() == b"caller data"
    assert rt._session_disks == {}
    await rt.delete("dup")
    assert caller.read_bytes() == b"caller data"


async def test_wsl2_native_reuses_runtime_and_cleans_up_multiple_vms(
    monkeypatch, launches, tmp_path
):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    deleted = _patch_native_sdk(monkeypatch)
    created_natives: list[NativeQEMURuntime] = []
    real_cls = NativeQEMURuntime

    def make_native(**kwargs):
        instance = real_cls(**kwargs)
        created_natives.append(instance)
        return instance

    monkeypatch.setattr(qemu, "NativeQEMURuntime", make_native)

    rt = QEMUWSL2Runtime(cpu_count=4, memory_mb=4096)
    image = _layered(tmp_path)
    ovl_a = tmp_path / "ovl" / "vm-a.q"
    ovl_b = tmp_path / "ovl" / "vm-b.q"

    await rt.start(image, "vm-a")
    native_after_a = rt._native
    await rt.start(image, "vm-b")

    assert len(created_natives) == 1
    assert rt._native is native_after_a
    assert ovl_a.exists() and ovl_b.exists()
    assert set(rt._native._session_disks) == {"vm-a", "vm-b"}

    await rt.stop("vm-a")
    assert deleted == ["vm-a"]
    assert not ovl_a.exists() and ovl_b.exists()

    await rt.stop("vm-b")
    assert deleted == ["vm-a", "vm-b"]
    assert not ovl_b.exists()
    assert rt._native._session_disks == {}
    assert not _stop_commands(launches)

    # Stopping again delegates to native delete without shelling out to WSL or touching new files.
    _disk(ovl_a)
    await rt.stop("vm-a")
    assert ovl_a.read_bytes() == b"caller data"
    assert not _stop_commands(launches)


async def test_wsl2_native_and_legacy_vms_coexist_on_same_runtime(monkeypatch, launches, tmp_path):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    deleted = _patch_native_sdk(monkeypatch)

    rt = QEMUWSL2Runtime()
    native_img = Image.from_file(str(_disk(tmp_path / "linux.qcow2")), os_type="linux").run("true")
    legacy_img = Image.from_file(str(_disk(tmp_path / "android.qcow2")), os_type="android").run(
        "true"
    )
    ovl_native = tmp_path / "ovl" / "vm-native.q"
    ovl_legacy = tmp_path / "ovl" / "vm-legacy.q"

    await rt.start(native_img, "vm-native")
    await rt.start(legacy_img, "vm-legacy")
    assert ovl_native.exists() and ovl_legacy.exists()

    await rt.stop("vm-legacy")
    assert deleted == []
    assert not ovl_legacy.exists() and ovl_native.exists()
    assert _stop_commands(launches)

    await rt.stop("vm-native")
    assert deleted == ["vm-native"]
    assert not ovl_native.exists()

    # Reusing a previously native name on the legacy path routes stop() to legacy cleanup.
    launches.clear()
    await rt.start(legacy_img, "vm-native")
    assert ovl_native.exists()
    await rt.stop("vm-native")
    assert deleted == ["vm-native"]
    assert not ovl_native.exists()
    assert _stop_commands(launches)


async def test_wsl2_concurrent_native_starts_share_one_runtime_and_isolate_failures(
    monkeypatch, tmp_path
):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    deleted = _patch_native_sdk(monkeypatch)
    created_natives: list[NativeQEMURuntime] = []
    real_cls = NativeQEMURuntime

    def make_native(**kwargs):
        instance = real_cls(**kwargs)
        created_natives.append(instance)
        return instance

    monkeypatch.setattr(qemu, "NativeQEMURuntime", make_native)

    rt = QEMUWSL2Runtime()
    image = _layered(tmp_path)
    await asyncio.gather(rt.start(image, "vm-a"), rt.start(image, "vm-b"))
    assert len(created_natives) == 1
    assert (tmp_path / "ovl" / "vm-a.q").exists()
    assert (tmp_path / "ovl" / "vm-b.q").exists()

    async def fail_start(self, img, name, **opts):
        await self._image_ref(img, name, **opts)
        raise RuntimeError("boom")

    monkeypatch.setattr(NativeRuntime, "start", fail_start)
    with pytest.raises(RuntimeError, match="boom"):
        await rt.start(image, "vm-fail")
    assert not (tmp_path / "ovl" / "vm-fail.q").exists()
    assert "vm-fail" not in rt._native_names
    assert set(rt._native._session_disks) == {"vm-a", "vm-b"}

    await rt.stop("vm-a")
    await rt.stop("vm-b")
    assert deleted == ["vm-a", "vm-b"]
    assert not (tmp_path / "ovl" / "vm-a.q").exists()
    assert not (tmp_path / "ovl" / "vm-b.q").exists()


@pytest.mark.parametrize("kind", ["native", "baremetal", "wsl2"])
async def test_failed_recreated_identical_overlay_path_pops_equal_entry(
    monkeypatch, tmp_path, kind
):
    should_fail = False
    if kind == "native":

        async def maybe_fail_start(self, image, name, **opts):
            await self._image_ref(image, name, **opts)
            if should_fail:
                raise RuntimeError("boom")
            return RuntimeInfo(host="127.0.0.1", api_port=3211, name=name)

        async def fake_delete(self, name: str) -> None:
            return None

        monkeypatch.setattr(NativeRuntime, "start", maybe_fail_start)
        monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
        rt = NativeQEMURuntime()
        teardown = rt.delete
    else:
        rt = QEMUBaremetalRuntime() if kind == "baremetal" else QEMUWSL2Runtime()
        teardown = rt.stop

        async def maybe_fail_ready(self, info, timeout=120):
            if should_fail:
                raise RuntimeError("boom")
            return True

        monkeypatch.setattr(type(rt), "is_ready", maybe_fail_ready)

    image = _layered(tmp_path)
    await rt.start(image, "vm")
    p1 = rt._session_disks["vm"]
    assert p1.exists()

    # Remove on disk so the retry recreates the exact same path as a distinct Path instance.
    p1.unlink()
    p2 = Path(str(p1))
    assert p1 == p2 and p1 is not p2

    async def recreate_same_path(*args, **kwargs):
        p2.write_bytes(b"overlay-2")
        return p2

    monkeypatch.setattr(build, "create_session_disk", recreate_same_path)
    should_fail = True
    with pytest.raises(RuntimeError, match="boom"):
        await rt.start(image, "vm")

    assert not p2.exists()
    assert "vm" not in rt._session_disks

    # A future caller file at that exact path must stay untouched on stop/delete.
    _disk(p1)
    await teardown("vm")
    assert p1.read_bytes() == b"caller data"


async def test_native_qemu_direct_image_ref_retires_previous_and_preserves_on_failure(
    monkeypatch, tmp_path
):
    _patch_uuid_tokens(monkeypatch, "eeee5555" * 4, "77778888" * 4)

    async def fake_delete(self, name: str) -> None:
        return None

    monkeypatch.setattr(NativeRuntime, "delete", fake_delete)
    rt = NativeQEMURuntime()
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "vm.q"
    ovl2 = tmp_path / "ovl" / "vm-eeee5555.q"

    assert await rt._image_ref(image, "vm") == f"disk:{ovl1}"
    assert rt._session_disks == {"vm": ovl1}
    assert rt._retired_session_disks == {}

    real_create = build.create_session_disk
    for exc in (RuntimeError("build failed"), asyncio.CancelledError()):

        async def fail_create(*args, _exc=exc, **kwargs):
            raise _exc

        monkeypatch.setattr(build, "create_session_disk", fail_create)
        with pytest.raises(type(exc)):
            await rt._image_ref(image, "vm")
        assert rt._session_disks == {"vm": ovl1}
        assert ovl1.exists()

    monkeypatch.setattr(build, "create_session_disk", real_create)
    assert await rt._image_ref(image, "vm") == f"disk:{ovl2}"
    assert rt._session_disks == {"vm": ovl2}
    assert rt._retired_session_disks == {"vm": {ovl1}}

    async def fail_again(*args, **kwargs):
        raise RuntimeError("still failing")

    monkeypatch.setattr(build, "create_session_disk", fail_again)
    with pytest.raises(RuntimeError, match="still failing"):
        await rt._image_ref(image, "vm")
    assert rt._session_disks == {"vm": ovl2}
    assert rt._retired_session_disks == {"vm": {ovl1}}

    await rt.delete("vm")
    assert not ovl1.exists()
    assert not ovl2.exists()
    assert rt._session_disks == {}
    assert rt._retired_session_disks == {}

    # A direct _image_ref returning vm: or a caller disk still clears prior tracking.
    monkeypatch.setattr(build, "create_session_disk", real_create)
    stale_vm = tmp_path / "ovl" / "vm.q"
    await rt._image_ref(image, "vm")
    assert rt._session_disks == {"vm": stale_vm}
    reg_image = Image.from_registry("registry.example/desktop:1", kind="vm")
    assert await rt._image_ref(reg_image, "vm") == "vm:registry.example/desktop:1"
    assert "vm" not in rt._session_disks
    assert "vm" not in rt._retired_session_disks

    caller = _disk(tmp_path / "direct.qcow2")

    async def return_caller(*args, **kwargs):
        return caller

    await rt._image_ref(image, "vm")
    monkeypatch.setattr(build, "create_session_disk", return_caller)
    assert await rt._image_ref(Image.from_file(str(caller)).run("true"), "vm") == f"disk:{caller}"
    assert "vm" not in rt._session_disks
    assert "vm" not in rt._retired_session_disks


@pytest.mark.parametrize("failure", ["exit", "timeout", "cancel"])
async def test_baremetal_popen_failed_second_start_keeps_running_first_proc(
    monkeypatch, tmp_path, failure
):
    _enable_popen_mode(monkeypatch)
    _patch_uuid_tokens(monkeypatch, "ffff6666" * 4)
    proc1 = _FakePopen(returncode=None)
    proc2 = _FakePopen(returncode=1 if failure == "exit" else None, stderr=b"dup failed")
    procs = iter([proc1, proc2])
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: next(procs))

    second_call = False

    async def maybe_fail_ready(self, info, timeout=120):
        if second_call:
            if failure == "timeout":
                raise TimeoutError("second timed out")
            if failure == "cancel":
                raise asyncio.CancelledError()
        return True

    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", maybe_fail_ready)
    rt = QEMUBaremetalRuntime()
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-ffff6666.q"

    await rt.start(image, "dup")
    assert rt._processes.get("dup") is proc1
    second_call = True

    expected = {"exit": RuntimeError, "timeout": TimeoutError, "cancel": asyncio.CancelledError}[
        failure
    ]
    with pytest.raises(expected):
        await rt.start(image, "dup")

    assert proc2.stderr.closed
    assert proc2.terminated is (failure != "exit")
    assert not proc1.terminated and not proc1.stderr.closed
    assert rt._processes.get("dup") is proc1
    assert ovl1.exists() and not ovl2.exists()

    await rt.stop("dup")
    assert proc1.terminated and proc1.stderr.closed
    assert not ovl1.exists()
    assert rt._processes == {}
    assert rt._session_disks == {}


async def test_baremetal_popen_concurrent_first_wins_second_fails_keeps_first_proc(
    monkeypatch, tmp_path
):
    _enable_popen_mode(monkeypatch)
    _patch_uuid_tokens(monkeypatch, "99997777" * 4)
    proc1 = _FakePopen(returncode=None)
    proc2 = _FakePopen(returncode=None)
    procs = iter([proc1, proc2])
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: next(procs))

    first_entered = asyncio.Event()
    resume_first = asyncio.Event()
    call_no = 0
    seen_during_second: object = None

    async def interleaved_ready(self, info, timeout=120):
        nonlocal call_no, seen_during_second
        call_no += 1
        if call_no == 1:
            first_entered.set()
            await resume_first.wait()
            return True
        seen_during_second = self._processes.get("dup")
        raise TimeoutError("second timed out")

    monkeypatch.setattr(QEMUBaremetalRuntime, "is_ready", interleaved_ready)
    rt = QEMUBaremetalRuntime()
    image = _layered(tmp_path)
    ovl1 = tmp_path / "ovl" / "dup.q"
    ovl2 = tmp_path / "ovl" / "dup-99997777.q"

    t1 = asyncio.create_task(rt.start(image, "dup"))
    await first_entered.wait()
    assert "dup" not in rt._processes

    with pytest.raises(TimeoutError, match="second timed out"):
        await rt.start(image, "dup")
    assert seen_during_second is None
    assert proc2.terminated and proc2.stderr.closed
    assert not ovl2.exists() and ovl1.exists()

    resume_first.set()
    await t1
    assert rt._processes.get("dup") is proc1
    assert rt._session_disks == {"dup": ovl1}

    await rt.stop("dup")
    assert proc1.terminated and proc1.stderr.closed
    assert not ovl1.exists()
    assert rt._processes == {}
    assert rt._session_disks == {}


async def test_cross_backend_native_to_legacy_with_stale_native_state_routes_and_cleans_up(
    runtime, monkeypatch, launches, tmp_path
):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    _patch_uuid_tokens(monkeypatch, "12121212" * 4)
    deleted = _patch_native_sdk(monkeypatch)
    states: dict[str, dict] = {
        "vm": {"name": "vm", "runtime_type": "qemu", "services": {"env": 3211}},
        "vm-direct": {"name": "vm-direct", "runtime_type": "qemu", "services": {"env": 3211}},
    }
    monkeypatch.setattr(sandbox_state, "load", lambda name: states.get(name))
    monkeypatch.setattr(sandbox_state, "delete", lambda name: states.pop(name, None))

    native_img = Image.from_file(str(_disk(tmp_path / "linux.qcow2")), os_type="linux").run("true")
    android_disk = _disk(tmp_path / "android.qcow2")
    legacy_layered = Image.from_file(str(android_disk), os_type="android").run("true")
    ovl_native = tmp_path / "ovl" / "vm.q"
    ovl_legacy = tmp_path / "ovl" / "vm-12121212.q"

    await runtime.start(native_img, "vm")
    assert ovl_native.exists()

    # Unstopped native -> legacy ephemeral=True leaves native state intact on disk.
    await runtime.start(legacy_layered, "vm", ephemeral=True)
    assert ovl_legacy.exists()
    assert sandbox_state.load("vm") is not None

    launches.clear()
    await runtime.stop("vm")
    assert deleted == []
    assert _stop_commands(launches)
    assert not ovl_legacy.exists()
    assert not ovl_native.exists()
    assert runtime._session_disks == {}
    assert runtime._retired_session_disks == {}
    assert runtime._native._session_disks == {}
    assert runtime._native._retired_session_disks == {}
    assert "vm" not in runtime._legacy_names

    # Direct caller-disk legacy start (no overlay, no Popen entry) also overrides stale state.
    launches.clear()
    await runtime.start(Image.from_file(str(android_disk), os_type="android"), "vm-direct")
    assert "vm-direct" not in runtime._session_disks
    assert "vm-direct" not in runtime._processes
    await runtime.stop("vm-direct")
    assert deleted == []
    assert _stop_commands(launches)
    assert android_disk.read_bytes() == b"caller data"
    assert "vm-direct" not in runtime._legacy_names


async def test_cross_backend_unstopped_legacy_to_native_cleans_up_both_overlays(
    runtime, monkeypatch, launches, tmp_path
):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    _patch_uuid_tokens(monkeypatch, "34343434" * 4)
    deleted = _patch_native_sdk(monkeypatch)

    legacy_img = Image.from_file(str(_disk(tmp_path / "android.qcow2")), os_type="android").run(
        "true"
    )
    native_img = Image.from_file(str(_disk(tmp_path / "linux.qcow2")), os_type="linux").run("true")
    ovl_legacy = tmp_path / "ovl" / "vm.q"
    ovl_native = tmp_path / "ovl" / "vm-34343434.q"

    await runtime.start(legacy_img, "vm", ephemeral=True)
    await runtime.start(native_img, "vm")
    assert ovl_legacy.exists() and ovl_native.exists()

    launches.clear()
    await runtime.stop("vm")
    assert deleted == ["vm"]
    assert not _stop_commands(launches)
    assert not ovl_native.exists()
    assert not ovl_legacy.exists()
    assert runtime._session_disks == {}
    assert runtime._retired_session_disks == {}
    assert runtime._native._session_disks == {}
    assert runtime._native._retired_session_disks == {}

    # A caller disk later placed at either retired path must stay untouched.
    _disk(ovl_legacy)
    _disk(ovl_native)
    await runtime.stop("vm")
    assert ovl_legacy.read_bytes() == b"caller data"
    assert ovl_native.read_bytes() == b"caller data"


async def test_owned_overlay_path_skips_symlinked_parent_and_hardlink(
    runtime, monkeypatch, tmp_path
):
    real_dir = tmp_path / "real"
    caller = _disk(real_dir / "base.qcow2")
    link_dir = tmp_path / "link-dir"
    link_dir.symlink_to(real_dir, target_is_directory=True)
    aliased = link_dir / "base.qcow2"

    assert qemu._owned_overlay_path(aliased, caller) is None

    async def return_aliased(*args, **kwargs):
        return aliased

    monkeypatch.setattr(build, "create_session_disk", return_aliased)
    await runtime.start(Image.from_file(str(caller)).run("true"), "vm-alias")
    assert runtime._session_disks == {}
    await runtime.stop("vm-alias")
    assert caller.read_bytes() == b"caller data"

    caller2 = _disk(tmp_path / "base2.qcow2")
    hard = tmp_path / "ovl" / "hard.q"
    hard.parent.mkdir(parents=True, exist_ok=True)
    os.link(caller2, hard)

    assert qemu._owned_overlay_path(hard, caller2) is None

    async def return_hard(*args, **kwargs):
        return hard

    monkeypatch.setattr(build, "create_session_disk", return_hard)
    await runtime.start(Image.from_file(str(caller2)).run("true"), "vm-hard")
    assert runtime._session_disks == {}
    await runtime.stop("vm-hard")
    assert caller2.read_bytes() == b"caller data"
    assert hard.read_bytes() == b"caller data"

    # A symlink overlay pointing at the caller disk stays tracked so only the symlink is unlinked.
    sym = tmp_path / "ovl" / "sym.q"
    sym.symlink_to(caller2)
    assert qemu._owned_overlay_path(sym, caller2) == sym
