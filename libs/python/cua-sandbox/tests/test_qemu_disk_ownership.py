"""QEMU runtimes delete only the session overlays they created."""

from __future__ import annotations

import asyncio
import io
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
