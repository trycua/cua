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
from cua_sandbox.runtime import native as native_module
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime._qemu_process import QemuProcesses
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.native import NativeRuntime
from cua_sandbox.runtime.qemu import (
    NativeQEMURuntime,
    QEMUBaremetalRuntime,
    QEMUWSL2Runtime,
)

from ._disks import FakeProcesses, fake_qemu_img_create


@pytest.fixture(autouse=True)
def launches(monkeypatch, tmp_path):
    """No QEMU, signals, wsl or qemu-img: record commands and answer with success.

    Set ``launches.returncode`` to make the QEMU launch itself fail.
    """

    class Launches(list):
        returncode = 0

    calls = Launches()
    host = FakeProcesses(tmp_path / "wsl-home")

    def run(cmd, *args, **kwargs):
        calls.append(cmd)
        in_wsl = cmd[:2] == ["wsl", "--exec"]
        inner = cmd[2:] if in_wsl else cmd
        code, out, err = 0, "", ""
        if "-daemonize" in inner:
            code = calls.returncode
            if code == 0:
                host.launch(inner)
        elif in_wsl:
            try:
                out = host.wsl(inner)
            except RuntimeError as exc:
                code, err = 1, str(exc)
        elif cmd[1] == "create":
            fake_qemu_img_create(cmd)
        return subprocess.CompletedProcess(cmd, code, out, err)

    def signal(self, pid, force):
        calls.append(["kill", str(pid)])
        host.signal(pid)

    async def ready(self, info, timeout=120):
        return True

    def overlay(backing, destination):
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.write_bytes(b"overlay")

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(qemu.subprocess, "run", run)
    monkeypatch.setattr("cua_sandbox.builder.overlay._qemu_img", lambda: "qemu-img")
    monkeypatch.setattr(QemuProcesses, "_command", lambda self, pid: host.commands.get(pid))
    monkeypatch.setattr(QemuProcesses, "_signal", signal)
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

    async def cached_user_image(image, base_path):
        return tmp_path / "user.qcow2"

    monkeypatch.setattr(build, "build_user_image", cached_user_image)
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
    storage = tmp_path / "storage" / "my-sessions-vm"
    installed = _disk(storage / "disk.qcow2")

    await runtime.start(Image.linux(), "my-sessions-vm", disk_path=str(iso), ephemeral=False)
    [fresh] = [disk for disk in storage.glob("*.qcow2") if disk != installed]
    await runtime.stop("my-sessions-vm")
    assert fresh.exists()

    await runtime.start(Image.linux(), "my-sessions-vm", disk_path=str(iso))
    [mine] = [disk for disk in storage.glob("*.qcow2") if disk not in (installed, fresh)]
    await runtime.stop("my-sessions-vm")
    assert not mine.exists()  # an ephemeral VM takes its install disk with it

    assert installed.read_bytes() == b"caller data" and fresh.exists() and iso.exists()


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


@pytest.mark.parametrize("layered", [False, True])
async def test_a_failed_persistent_launch_leaves_no_disk(runtime, launches, tmp_path, layered):
    disk = _disk(tmp_path / "caller.qcow2")
    image = Image.from_file(str(disk))
    launches.returncode = 1

    with pytest.raises(RuntimeError, match="launch failed"):
        await runtime.start(image.run("true") if layered else image, "vm", ephemeral=False)

    assert list((tmp_path / "ovl").iterdir()) == []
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
    assert not any("pkill" in str(p) or "taskkill" in str(p) for c in calls for p in c)
    return [c for c in calls if "kill" in c]


def _failing_popen(returncode: int, message: bytes, spawned: list):
    """Popen for a QEMU that writes ``message`` to the stderr it is given, and exits."""

    def popen(cmd, *, stderr, **kwargs):
        # A pipe that nobody reads blocks QEMU once it is full.
        assert stderr is not subprocess.PIPE
        stderr.write(message)
        spawned.append(_FakePopen(returncode=returncode))
        return spawned[-1]

    return popen


def _enable_popen_mode(monkeypatch) -> None:
    monkeypatch.setattr(qemu._plat, "system", lambda: "Windows")
    monkeypatch.setattr(time, "sleep", lambda _seconds: None)


async def test_popen_nonzero_exit_pops_closes_and_removes_overlay(monkeypatch, launches, tmp_path):
    _enable_popen_mode(monkeypatch)
    spawned: list = []
    monkeypatch.setattr(qemu.subprocess, "Popen", _failing_popen(1, b"disk error", spawned))
    rt = QEMUBaremetalRuntime()

    with pytest.raises(RuntimeError, match="disk error"):
        await rt.start(_layered(tmp_path), "vm")

    (proc,) = spawned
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
    spawned: list = []
    monkeypatch.setattr(qemu.subprocess, "Popen", _failing_popen(2, b"bad \xff disk", spawned))
    rt = QEMUBaremetalRuntime()

    with pytest.raises(RuntimeError, match="bad \ufffd disk"):
        await rt.start(_layered(tmp_path), "vm")

    (proc,) = spawned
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
        # Cut short: QEMU may still come up on the overlay, so that has to stay.
        subprocess.TimeoutExpired(cmd="qemu", timeout=30),
        UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid"),
    ],
)
async def test_daemonize_run_exception_keeps_only_an_overlay_that_may_be_in_use(
    runtime, monkeypatch, launches, tmp_path, exc
):
    real_run = qemu.subprocess.run

    def fail_run(cmd, *args, **kwargs):
        if "-daemonize" in cmd:
            launches.append(cmd)
            raise exc
        return real_run(cmd, *args, **kwargs)

    monkeypatch.setattr(qemu.subprocess, "run", fail_run)

    with pytest.raises(type(exc)):
        await runtime.start(_layered(tmp_path), "vm")

    assert (tmp_path / "ovl" / "vm.q").exists() != isinstance(exc, OSError)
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
        self._ephemeral_by_name[name] = opts.get("ephemeral", self.ephemeral)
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
    _patch_uuid_tokens(monkeypatch, "cccc3333" * 4, "eeee5555" * 4)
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
    assert [p.name for p in live_overlay.parent.iterdir()] == ["dup.q"]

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
    _patch_uuid_tokens(monkeypatch, "12121212" * 4, "56565656" * 4)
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

    # A caller's disk without layers (no Popen entry) also overrides stale state.
    launches.clear()
    await runtime.start(Image.from_file(str(android_disk), os_type="android"), "vm-direct")
    ovl_direct = runtime._session_disks["vm-direct"]
    assert ovl_direct.exists() and ovl_direct != android_disk
    assert "vm-direct" not in runtime._processes
    await runtime.stop("vm-direct")
    assert deleted == []
    assert _stop_commands(launches)
    assert android_disk.read_bytes() == b"caller data" and not ovl_direct.exists()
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


def _patch_real_native_sdk(monkeypatch):
    """Stub the Rust SDK boundary while exercising real NativeRuntime.start/stop/delete."""

    class _InvalidPlacement(Exception):
        pass

    class _InvalidArgument(Exception):
        pass

    class FakeSandboxes:
        def __init__(self) -> None:
            self.created: list[SimpleNamespace] = []
            self.deleted: list[str] = []
            self.suspended: list[str] = []
            self.resumed: list[str] = []
            self.on_create = None
            self.fail_delete: BaseException | None = None
            self.fail_suspend: BaseException | None = None

        async def create(self, options):
            self.created.append(options)
            if self.on_create is not None:
                await self.on_create(options)
            return SimpleNamespace(
                info=lambda: SimpleNamespace(services={"env": 3211}),
                wait_ready=self._wait_ready,
            )

        async def _wait_ready(self, probes, timeout_ms):
            return None

        async def delete(self, name: str) -> None:
            if self.fail_delete is not None:
                exc = self.fail_delete
                self.fail_delete = None
                raise exc
            self.deleted.append(name)

        async def connect(self, name: str):
            sandboxes = self

            class Handle:
                def info(self):
                    return SimpleNamespace(services={"env": 3211})

                async def suspend(self) -> None:
                    if sandboxes.fail_suspend is not None:
                        exc = sandboxes.fail_suspend
                        sandboxes.fail_suspend = None
                        raise exc
                    sandboxes.suspended.append(name)

                async def resume(self) -> None:
                    sandboxes.resumed.append(name)

            return Handle()

    fake = FakeSandboxes()
    stub_native = SimpleNamespace(
        SandboxCreateOptions=lambda **kwargs: SimpleNamespace(**kwargs),
        ReadinessProbe=lambda **kwargs: SimpleNamespace(**kwargs),
        CuaError=SimpleNamespace(
            InvalidPlacement=_InvalidPlacement,
            InvalidArgument=_InvalidArgument,
        ),
    )

    async def no_layers(self, info, image) -> None:
        return None

    monkeypatch.setattr(native_module, "native", lambda: stub_native)
    monkeypatch.setattr(
        native_module, "local_runtime", lambda: SimpleNamespace(sandboxes=lambda: fake)
    )
    monkeypatch.setattr(native_module, "_require_spacesd_for_layers", lambda _ref: None)
    monkeypatch.setattr(NativeRuntime, "_apply_layers", no_layers)
    return fake


def _windows_layered(tmp_path: Path, filename: str = "win-base.qcow2") -> Image:
    return Image.from_file(str(_disk(tmp_path / filename)), os_type="windows").run("true")


def _patch_windows_uefi(monkeypatch, tmp_path: Path, runtime, *, with_template: bool = True):
    """Stub UEFI firmware lookup and WSL copy so tests create real .efivars.fd sidecars."""
    code = _disk(tmp_path / "OVMF_CODE.fd")
    vars_tpl = tmp_path / "OVMF_VARS.fd"
    if with_template:
        vars_tpl.write_bytes(b"ovmf-vars-template")
    if isinstance(runtime, QEMUBaremetalRuntime):
        monkeypatch.setattr(
            qemu,
            "_locate_uefi_firmware",
            lambda _dir: (code, vars_tpl if with_template else None),
        )
        return None

    copied: list[str] = []

    real_wsl = QEMUWSL2Runtime._wsl

    def fake_wsl(args: list[str], timeout: float = 30) -> str:
        if args[0] == "cp":
            Path(args[-1]).write_bytes(b"ovmf-vars-template")
            copied.append(args[-1])
            return ""
        return real_wsl(args, timeout)

    monkeypatch.setattr(
        qemu,
        "_locate_uefi_firmware_in",
        lambda _exists: (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd" if with_template else None,
        ),
    )
    monkeypatch.setattr(QEMUWSL2Runtime, "_wsl", staticmethod(fake_wsl))
    return copied


async def test_native_runtime_per_call_ephemeral_override_and_fallback(monkeypatch, tmp_path):
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    rt_ephem = NativeQEMURuntime(ephemeral=True)
    await rt_ephem.start(image, "persist", ephemeral=False)
    await rt_ephem.start(image, "temp", ephemeral=True)
    persist_ovl = tmp_path / "ovl" / "persist.q"
    temp_ovl = tmp_path / "ovl" / "temp.q"
    assert persist_ovl.exists() and temp_ovl.exists()
    assert rt_ephem.ephemeral is True

    await rt_ephem.stop("persist")
    assert sdk.suspended == ["persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()
    assert rt_ephem._ephemeral_by_name["persist"] is False

    await rt_ephem.stop("temp")
    assert sdk.deleted == ["temp"]
    assert not temp_ovl.exists()
    assert rt_ephem._ephemeral_by_name == {"persist": False}

    # Deleting the suspended VM later removes it, its overlay, and its recorded flag.
    await rt_ephem.delete("persist")
    assert sdk.deleted == ["temp", "persist"]
    assert not persist_ovl.exists()
    assert rt_ephem._ephemeral_by_name == {}

    # An unknown name is kept, whatever the constructor's default.
    await rt_ephem.stop("unknown-ephem")
    assert sdk.suspended[-1] == "unknown-ephem"
    assert "unknown-ephem" not in sdk.deleted

    rt_persist = NativeQEMURuntime(ephemeral=False)
    await rt_persist.start(image, "default-persist")
    await rt_persist.start(image, "override-temp", ephemeral=True)
    default_ovl = tmp_path / "ovl" / "default-persist.q"
    override_ovl = tmp_path / "ovl" / "override-temp.q"

    await rt_persist.stop("default-persist")
    assert sdk.suspended[-1] == "default-persist"
    assert default_ovl.exists()

    await rt_persist.stop("override-temp")
    assert sdk.deleted[-1] == "override-temp"
    assert not override_ovl.exists()

    await rt_persist.stop("unknown-persist")
    assert sdk.suspended[-1] == "unknown-persist"
    assert rt_persist._ephemeral_by_name == {"default-persist": False}


async def test_native_runtime_failed_start_and_stop_preserve_ephemeral_record(
    monkeypatch, tmp_path
):
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    rt = NativeQEMURuntime(ephemeral=True)
    await rt.start(image, "persist", ephemeral=False)
    persist_ovl = tmp_path / "ovl" / "persist.q"

    async def fail_create(_options):
        raise RuntimeError("create failed")

    sdk.on_create = fail_create
    with pytest.raises(RuntimeError, match="create failed"):
        await rt.start(image, "persist", ephemeral=True)
    with pytest.raises(RuntimeError, match="create failed"):
        await rt.start(image, "never-started", ephemeral=False)
    assert rt._ephemeral_by_name == {"persist": False}
    sdk.on_create = None

    for exc in (RuntimeError("suspend timeout"), KeyboardInterrupt()):
        sdk.fail_suspend = exc
        with pytest.raises(type(exc)):
            await rt.stop("persist")
        assert rt._ephemeral_by_name == {"persist": False}
        assert sdk.deleted == []
        assert persist_ovl.exists()

    await rt.stop("persist")
    assert sdk.suspended == ["persist"]
    assert sdk.deleted == []
    assert rt._ephemeral_by_name == {"persist": False}

    # Direct delete() clears the recorded ephemeral flag (including after suspend).
    await rt.delete("persist")
    assert "persist" not in rt._ephemeral_by_name
    await rt.start(image, "direct-del", ephemeral=False)
    await rt.delete("direct-del")
    assert rt._ephemeral_by_name == {}

    # Failed delete() on a persistent-default runtime keeps the True override for retry.
    rt_persist = NativeQEMURuntime(ephemeral=False)
    await rt_persist.start(image, "temp", ephemeral=True)
    sdk.fail_delete = RuntimeError("delete timeout")
    with pytest.raises(RuntimeError, match="delete timeout"):
        await rt_persist.stop("temp")
    assert rt_persist._ephemeral_by_name == {"temp": True}
    await rt_persist.stop("temp")
    assert sdk.deleted[-1] == "temp"
    assert rt_persist._ephemeral_by_name == {}


async def test_native_runtime_persistent_stop_resume_stop_suspends_until_delete(
    monkeypatch, tmp_path
):
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    rt = NativeQEMURuntime(ephemeral=True)
    await rt.start(image, "persist", ephemeral=False)
    persist_ovl = tmp_path / "ovl" / "persist.q"
    assert persist_ovl.exists()

    await rt.stop("persist")
    assert sdk.suspended == ["persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()
    assert rt._ephemeral_by_name == {"persist": False}

    await rt.resume(image, "persist")
    assert sdk.resumed == ["persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()
    assert rt._ephemeral_by_name == {"persist": False}

    await rt.stop("persist")
    assert sdk.suspended == ["persist", "persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()
    assert rt._ephemeral_by_name == {"persist": False}

    await rt.delete("persist")
    assert sdk.deleted == ["persist"]
    assert not persist_ovl.exists()
    assert rt._ephemeral_by_name == {}


async def test_native_runtime_persistent_repeated_stop_suspends_without_deleting(
    monkeypatch, tmp_path
):
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    rt = NativeQEMURuntime(ephemeral=True)
    await rt.start(image, "persist", ephemeral=False)
    persist_ovl = tmp_path / "ovl" / "persist.q"
    assert persist_ovl.exists()

    await rt.stop("persist")
    await rt.stop("persist")
    assert sdk.suspended == ["persist", "persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()
    assert rt._ephemeral_by_name == {"persist": False}


async def test_native_runtime_explicit_ephemeral_none_falls_back_to_default(monkeypatch, tmp_path):
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    rt_ephem = NativeQEMURuntime(ephemeral=True)
    await rt_ephem.start(image, "none-ephem", ephemeral=None)
    assert rt_ephem._ephemeral_by_name == {"none-ephem": True}
    await rt_ephem.stop("none-ephem")
    assert sdk.deleted == ["none-ephem"]
    assert sdk.suspended == []
    assert not (tmp_path / "ovl" / "none-ephem.q").exists()
    assert rt_ephem._ephemeral_by_name == {}

    rt_persist = NativeQEMURuntime(ephemeral=False)
    await rt_persist.start(image, "none-persist", ephemeral=None)
    assert rt_persist._ephemeral_by_name == {"none-persist": False}
    await rt_persist.stop("none-persist")
    assert sdk.suspended == ["none-persist"]
    assert sdk.deleted == ["none-ephem"]
    assert (tmp_path / "ovl" / "none-persist.q").exists()
    assert rt_persist._ephemeral_by_name == {"none-persist": False}


async def test_qemu_wrapper_concurrent_per_call_ephemeral_does_not_mutate_shared_native(
    runtime, monkeypatch, tmp_path
):
    monkeypatch.delenv("CUA_SANDBOX_LEGACY_QEMU", raising=False)
    sdk = _patch_real_native_sdk(monkeypatch)
    image = _layered(tmp_path)

    both_entered = asyncio.Event()
    in_flight = 0
    observed_attr: list[bool] = []

    async def overlap_create(_options):
        nonlocal in_flight
        observed_attr.append(runtime._native.ephemeral)
        in_flight += 1
        if in_flight == 2:
            both_entered.set()
        await both_entered.wait()

    sdk.on_create = overlap_create
    await asyncio.gather(
        runtime.start(image, "vm-ephem", ephemeral=True),
        runtime.start(image, "vm-persist", ephemeral=False),
    )

    assert observed_attr == [True, True]
    assert runtime._native.ephemeral is True
    ephem_ovl = tmp_path / "ovl" / "vm-ephem.q"
    persist_ovl = tmp_path / "ovl" / "vm-persist.q"
    assert ephem_ovl.exists() and persist_ovl.exists()

    await runtime.stop("vm-persist")
    assert sdk.suspended == ["vm-persist"]
    assert sdk.deleted == []
    assert persist_ovl.exists()

    await runtime.stop("vm-ephem")
    assert sdk.deleted == ["vm-ephem"]
    assert not ephem_ovl.exists()
    assert runtime._native._ephemeral_by_name == {"vm-persist": False}


async def test_ephemeral_windows_efivars_removed_on_stop_and_safe_on_reuse(
    runtime, monkeypatch, tmp_path
):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)
    await runtime.start(_windows_layered(tmp_path), "win-vm")

    overlay = tmp_path / "ovl" / "win-vm.q"
    efivars = tmp_path / "ovl" / "win-vm.efivars.fd"
    assert overlay.exists() and efivars.exists()

    await runtime.stop("win-vm")
    assert not overlay.exists() and not efivars.exists()
    assert runtime._session_disks == {}
    assert runtime._session_sidecars == {}

    # A caller file later placed at the deleted sidecar path stays untouched.
    _disk(efivars)
    await runtime.stop("win-vm")
    assert efivars.read_bytes() == b"caller data"


async def test_baremetal_windows_efivars_without_template_removed_on_stop(monkeypatch, tmp_path):
    rt = QEMUBaremetalRuntime()
    _patch_windows_uefi(monkeypatch, tmp_path, rt, with_template=False)
    await rt.start(_windows_layered(tmp_path), "win-notpl")

    efivars = tmp_path / "ovl" / "win-notpl.efivars.fd"
    assert efivars.exists() and efivars.stat().st_size == 256 * 1024

    await rt.stop("win-notpl")
    assert not efivars.exists()
    assert rt._session_sidecars == {}


@pytest.mark.parametrize("stage", ["copy_partial", "launch", "is_ready", "cancel"])
async def test_ephemeral_windows_efivars_removed_on_failed_start(
    runtime, monkeypatch, launches, tmp_path, stage
):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)

    if stage == "copy_partial":
        if isinstance(runtime, QEMUBaremetalRuntime):

            def partial_copy(_src, dst):
                Path(dst).write_bytes(b"partial")
                raise OSError("disk full")

            monkeypatch.setattr(shutil, "copy2", partial_copy)
        else:

            def partial_wsl(args: list[str], timeout: float = 30) -> str:
                assert args[0] == "cp"
                Path(args[-1]).write_bytes(b"partial")
                raise RuntimeError("cp interrupted")

            monkeypatch.setattr(QEMUWSL2Runtime, "_wsl", staticmethod(partial_wsl))
        expected = OSError if isinstance(runtime, QEMUBaremetalRuntime) else RuntimeError
    elif stage == "launch":
        launches.returncode = 1
        expected = RuntimeError
    else:
        exc = TimeoutError("not ready") if stage == "is_ready" else asyncio.CancelledError()

        async def fail_ready(self, info, timeout=120):
            raise exc

        monkeypatch.setattr(type(runtime), "is_ready", fail_ready)
        expected = type(exc)

    with pytest.raises(expected):
        await runtime.start(_windows_layered(tmp_path), "win-fail")

    assert not (tmp_path / "ovl" / "win-fail.q").exists()
    assert not (tmp_path / "ovl" / "win-fail.efivars.fd").exists()
    assert runtime._session_disks == {}
    assert runtime._session_sidecars == {}


async def test_windows_efivars_preserves_persistent_caller_preexisting_and_dangling_symlink(
    runtime, monkeypatch, tmp_path
):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)

    # Persistent overlay keeps its sidecar.
    await runtime.start(_windows_layered(tmp_path), "win-persist", ephemeral=False)
    await runtime.stop("win-persist")
    assert (tmp_path / "ovl" / "win-persist.q").exists()
    assert (tmp_path / "ovl" / "win-persist.efivars.fd").exists()

    # A caller's sidecar is copied for the overlay, and nothing is put next to a caller's disk.
    caller_existing = _disk(tmp_path / "caller-a" / "win.qcow2")
    caller_existing_efi = _disk(tmp_path / "caller-a" / "win.efivars.fd")
    await runtime.start(Image.from_file(str(caller_existing), os_type="windows"), "win-caller-a")
    copied = runtime._session_disks["win-caller-a"].with_suffix(".efivars.fd")
    assert copied.read_bytes() == b"caller data"
    copied.write_bytes(b"guest data")
    await runtime.stop("win-caller-a")
    assert not copied.exists()
    assert caller_existing_efi.read_bytes() == b"caller data"

    caller_fresh = _disk(tmp_path / "caller-b" / "win.qcow2")
    caller_fresh_efi = tmp_path / "caller-b" / "win.efivars.fd"
    await runtime.start(Image.from_file(str(caller_fresh), os_type="windows"), "win-caller-b")
    assert not caller_fresh_efi.exists()
    await runtime.stop("win-caller-b")
    assert [p.name for p in caller_fresh.parent.iterdir()] == ["win.qcow2"]

    # Pre-existing sidecar matching a new ephemeral overlay name is neither overwritten nor removed.
    pre_efi = _disk(tmp_path / "ovl" / "win-pre.efivars.fd")
    await runtime.start(_windows_layered(tmp_path), "win-pre")
    assert pre_efi.read_bytes() == b"caller data"
    await runtime.stop("win-pre")
    assert not (tmp_path / "ovl" / "win-pre.q").exists()
    assert pre_efi.read_bytes() == b"caller data"

    # Dangling symlink at the sidecar path is not traversed or unlinked.
    missing_target = tmp_path / "outside-efi.fd"
    link = tmp_path / "ovl" / "win-link.efivars.fd"
    link.symlink_to(missing_target)
    await runtime.start(_windows_layered(tmp_path), "win-link")
    await runtime.stop("win-link")
    assert not (tmp_path / "ovl" / "win-link.q").exists()
    assert link.is_symlink() and not missing_target.exists()


async def test_windows_efivars_concurrent_restart_and_chdir(runtime, monkeypatch, tmp_path):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)
    _patch_uuid_tokens(monkeypatch, "aaaa1111" * 4, "bbbb2222" * 4, "cccc3333" * 4)
    win_img = _windows_layered(tmp_path)

    # Distinct concurrent VMs do not share or delete each other's sidecar.
    await runtime.start(win_img, "a")
    await runtime.start(win_img, "b")
    efi_a = tmp_path / "ovl" / "a.efivars.fd"
    efi_b = tmp_path / "ovl" / "b.efivars.fd"
    await runtime.stop("a")
    assert not efi_a.exists() and efi_b.exists()
    await runtime.stop("b")
    assert not efi_b.exists()

    # Concurrent same-name start: first fails after second wins; second's sidecar stays intact.
    first_ready = asyncio.Event()
    second_done = asyncio.Event()
    call_no = 0

    async def interleaved_ready(self, info, timeout=120):
        nonlocal call_no
        call_no += 1
        if call_no == 1:
            first_ready.set()
            await second_done.wait()
            raise TimeoutError("first timed out")
        return True

    monkeypatch.setattr(type(runtime), "is_ready", interleaved_ready)
    t1 = asyncio.create_task(runtime.start(win_img, "dup"))
    await first_ready.wait()
    await runtime.start(win_img, "dup")
    second_done.set()
    with pytest.raises(TimeoutError, match="first timed out"):
        await t1

    assert not (tmp_path / "ovl" / "dup.efivars.fd").exists()
    assert (tmp_path / "ovl" / "dup-aaaa1111.efivars.fd").exists()

    # Unstopped Windows -> Linux restart still cleans up the retired Windows sidecar.
    async def ok_ready(self, info, timeout=120):
        return True

    monkeypatch.setattr(type(runtime), "is_ready", ok_ready)
    await runtime.start(win_img, "dup")
    await runtime.start(_layered(tmp_path), "dup")
    await runtime.stop("dup")
    assert not (tmp_path / "ovl" / "dup-aaaa1111.efivars.fd").exists()
    assert not (tmp_path / "ovl" / "dup-bbbb2222.efivars.fd").exists()
    assert runtime._session_disks == {}
    assert runtime._retired_session_disks == {}
    assert runtime._session_sidecars == {}

    # Relative overlay path survives os.chdir() before failed is_ready() and before stop().
    dir_a = tmp_path / "chdir-a"
    dir_b = tmp_path / "chdir-b"
    dir_a.mkdir()
    decoy = _disk(dir_b / "rel" / "relvm.efivars.fd")
    monkeypatch.setattr(build, "session_overlay_path", lambda name: Path("rel") / f"{name}.q")

    monkeypatch.chdir(dir_a)
    await runtime.start(win_img, "relvm")
    real_efi = dir_a / "rel" / "relvm.efivars.fd"
    assert real_efi.exists()
    monkeypatch.chdir(dir_b)
    await runtime.stop("relvm")
    assert not real_efi.exists()
    assert decoy.read_bytes() == b"caller data"

    # Relative overlay path also survives os.chdir() inside a failed is_ready().
    async def chdir_and_fail(self, info, timeout=120):
        os.chdir(dir_b)
        raise TimeoutError("moved cwd")

    monkeypatch.setattr(type(runtime), "is_ready", chdir_and_fail)
    monkeypatch.chdir(dir_a)
    with pytest.raises(TimeoutError, match="moved cwd"):
        await runtime.start(win_img, "relvm")
    assert not (dir_a / "rel" / "relvm.q").exists()
    assert not real_efi.exists()
    assert decoy.read_bytes() == b"caller data"
    assert runtime._session_disks == {}
    assert runtime._session_sidecars == {}


async def test_windows_efivars_recreated_overlay_path_preserves_new_caller_sidecar(
    runtime, monkeypatch, tmp_path
):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)
    win_img = _windows_layered(tmp_path)
    ovl = tmp_path / "ovl" / "reuse.q"
    efi = tmp_path / "ovl" / "reuse.efivars.fd"

    await runtime.start(win_img, "reuse")
    assert ovl in runtime._session_sidecars

    # External removal plus a new caller sidecar at the same path.
    ovl.unlink()
    efi.unlink()
    _disk(efi)

    await runtime.start(win_img, "reuse")
    assert ovl not in runtime._session_sidecars
    await runtime.stop("reuse")
    assert not ovl.exists()
    assert efi.read_bytes() == b"caller data"
    assert runtime._session_sidecars == {}

    # Same setup when the second start fails after recreating ovl: drop stale mapping, keep caller sidecar.
    efi.unlink()
    await runtime.start(win_img, "reuse")
    ovl.unlink()
    efi.unlink()
    _disk(efi)

    async def fail_ready(self, info, timeout=120):
        raise RuntimeError("boom")

    monkeypatch.setattr(type(runtime), "is_ready", fail_ready)
    with pytest.raises(RuntimeError, match="boom"):
        await runtime.start(win_img, "reuse")
    assert not ovl.exists()
    assert efi.read_bytes() == b"caller data"
    assert runtime._session_disks == {}
    assert runtime._session_sidecars == {}


async def test_stop_keyboard_interrupt_in_stop_daemonized_is_retryable(
    runtime, monkeypatch, tmp_path
):
    _patch_windows_uefi(monkeypatch, tmp_path, runtime)
    await runtime.start(_windows_layered(tmp_path), "win-int")

    overlay = tmp_path / "ovl" / "win-int.q"
    efivars = tmp_path / "ovl" / "win-int.efivars.fd"
    attempts = 0
    real_stop = type(runtime)._stop_daemonized

    def interrupt_once(self, name: str) -> None:
        nonlocal attempts
        attempts += 1
        if attempts == 1:
            raise KeyboardInterrupt()
        real_stop(self, name)

    monkeypatch.setattr(type(runtime), "_stop_daemonized", interrupt_once)

    with pytest.raises(KeyboardInterrupt):
        await runtime.stop("win-int")

    assert overlay.exists() and efivars.exists()
    assert "win-int" in runtime._session_disks
    assert overlay in runtime._session_sidecars
    assert "win-int" in runtime._legacy_names

    await runtime.stop("win-int")
    assert not overlay.exists() and not efivars.exists()
    assert runtime._session_disks == {}
    assert runtime._session_sidecars == {}
    assert "win-int" not in runtime._legacy_names


async def test_stop_keyboard_interrupt_in_popen_close_preserves_proc_for_retry(
    monkeypatch, tmp_path
):
    _enable_popen_mode(monkeypatch)
    proc = _FakePopen(returncode=None)
    calls = 0
    real_terminate = proc.terminate

    def interrupt_once() -> None:
        nonlocal calls
        calls += 1
        if calls == 1:
            raise KeyboardInterrupt()
        real_terminate()

    proc.terminate = interrupt_once
    monkeypatch.setattr(qemu.subprocess, "Popen", lambda *a, **k: proc)

    rt = QEMUBaremetalRuntime()
    await rt.start(_layered(tmp_path), "popen-int")
    overlay = tmp_path / "ovl" / "popen-int.q"

    with pytest.raises(KeyboardInterrupt):
        await rt.stop("popen-int")
    assert rt._processes.get("popen-int") is proc
    assert overlay.exists()

    await rt.stop("popen-int")
    assert proc.terminated
    assert not overlay.exists()
    assert rt._processes == {}
    assert rt._session_disks == {}
