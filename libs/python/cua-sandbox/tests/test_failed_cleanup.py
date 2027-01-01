"""What a failed, cancelled or timed-out operation leaves behind: no sandbox,
port or connection that nobody owns, and no failure reported as success."""

from __future__ import annotations

import asyncio
import gc
import json
import subprocess
import threading
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from cua_sandbox import Image, Sandbox, sandbox_state
from cua_sandbox.builder import windows_unattend
from cua_sandbox.interfaces.tunnel import Tunnel, TunnelInfo
from cua_sandbox.runtime import hyperv, lume
from cua_sandbox.runtime import native as native_module
from cua_sandbox.runtime import qemu, tart
from cua_sandbox.runtime._qemu_process import QemuProcesses
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.docker import DockerRuntime
from cua_sandbox.runtime.hyperv import HyperVRuntime
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime, QEMUWSL2Runtime
from cua_sandbox.runtime.tart import TartRuntime
from cua_sandbox.transport import _vnc, ssh, vnc, vncssh
from cua_sandbox.transport.adb import ADBTransport
from cua_sandbox.transport.base import Transport
from cua_sandbox.transport.env import EnvTransport
from cua_sandbox.transport.grpc_emulator import GRPCEmulatorTransport

from ._disks import FakeProcesses


async def eventually(condition) -> None:
    for _ in range(500):
        if condition():
            return
        await asyncio.sleep(0.01)
    raise AssertionError("it did not happen within 5 s")


# -- Sandboxes the SDK has created ---------------------------------------------


@pytest.mark.parametrize("step", ["_remember", "_info"])
async def test_a_created_sandbox_is_deleted_when_recording_it_fails(monkeypatch, step):
    sandboxes = AsyncMock()
    monkeypatch.setattr(
        native_module, "local_runtime", lambda: SimpleNamespace(sandboxes=lambda: sandboxes)
    )

    def full(*args, **kwargs):
        raise OSError("disk full")

    owner = native_module if step == "_remember" else native_module.NativeRuntime
    monkeypatch.setattr(owner, step, full)

    with pytest.raises(OSError, match="disk full"):
        await DockerRuntime().start(Image.from_registry("registry.example/app:1"), "box")
    sandboxes.create.assert_awaited_once()
    sandboxes.delete.assert_awaited_once_with("box")


# -- adb forwards --------------------------------------------------------------


@pytest.fixture(params=[ADBTransport, lambda: GRPCEmulatorTransport(token="t")])
def adb(request):
    transport = request.param()
    transport._adb = "adb"
    return transport


async def test_a_forward_that_adb_did_not_remove_is_an_error(adb, monkeypatch):
    removal = [1, b"error: device offline"]
    removed = []

    def run(argv, **kwargs):
        if "--remove" not in argv:
            return subprocess.CompletedProcess(argv, 0, b"4001\n", b"")
        removed.append(argv[-1])
        return subprocess.CompletedProcess(argv, removal[0], b"", removal[1])

    monkeypatch.setattr(subprocess, "run", run)
    info = await adb.forward_tunnel(80)
    with pytest.raises(RuntimeError, match="device offline"):
        await adb.close_tunnel(info)

    # Still known, so disconnect() tries again.
    removal[:] = [0, b""]
    await adb.disconnect()
    assert removed == ["tcp:4001", "tcp:4001"]


@pytest.mark.parametrize(
    "answer", [b"adb: error: listener 'tcp:4001' not found", b"error: device 'x' not found"]
)
async def test_a_forward_that_is_already_gone_is_closed(adb, monkeypatch, answer):
    def run(argv, **kwargs):
        if "--remove" not in argv:
            return subprocess.CompletedProcess(argv, 0, b"4001\n", b"")
        return subprocess.CompletedProcess(argv, 1, b"", answer)

    monkeypatch.setattr(subprocess, "run", run)
    await adb.close_tunnel(await adb.forward_tunnel(80))


async def test_a_forward_made_for_a_cancelled_caller_is_removed(adb, monkeypatch):
    started, finish = threading.Event(), threading.Event()
    removed = []

    def run(argv, **kwargs):
        if "--remove" in argv:
            removed.append(argv[-1])
            return subprocess.CompletedProcess(argv, 0, b"", b"")
        started.set()
        assert finish.wait(5)
        return subprocess.CompletedProcess(argv, 0, b"4001\n", b"")

    monkeypatch.setattr(subprocess, "run", run)
    task = asyncio.create_task(adb.forward_tunnel(80))
    await eventually(started.is_set)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    finish.set()
    await eventually(lambda: removed == ["tcp:4001"])


# -- Connections ---------------------------------------------------------------


class Connection:
    closed = False

    def close(self) -> None:
        self.closed = True


@pytest.mark.parametrize("kind", ["ssh", "vnc", "vncssh-ssh", "vncssh-vnc"])
async def test_a_connection_made_for_a_cancelled_caller_is_closed(monkeypatch, kind):
    started, finish = threading.Event(), threading.Event()
    slow, first = Connection(), Connection()

    def dial(*args):
        started.set()
        assert finish.wait(5)
        return slow

    monkeypatch.setattr(_vnc, "close", lambda client: client.close())
    if kind == "ssh":
        monkeypatch.setattr(ssh, "connect_ssh", dial)
        transport = ssh.SSHTransport("127.0.0.1")
    elif kind == "vnc":
        monkeypatch.setattr(_vnc, "connect", dial)
        transport = vnc.VNCTransport()
    else:
        ssh_step = kind == "vncssh-ssh"
        monkeypatch.setattr(vncssh, "connect_ssh", dial if ssh_step else lambda *args: first)
        monkeypatch.setattr(_vnc, "connect", dial)
        transport = vncssh.VNCSSHTransport(ssh_host="127.0.0.1")

    task = asyncio.create_task(transport.connect())
    await eventually(started.is_set)
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert first.closed == (kind == "vncssh-vnc")
    finish.set()
    await eventually(lambda: slow.closed)


# -- Tunnels -------------------------------------------------------------------


async def test_leaving_a_tunnel_context_closes_every_tunnel():
    transport = AsyncMock(spec=Transport)
    first, second = TunnelInfo("h", 1, 9222), TunnelInfo("h", 2, 8080)
    transport.forward_tunnel.side_effect = [first, second]
    closed = []

    async def close(info):
        if info is first and not closed:
            raise RuntimeError("close failed")
        await asyncio.sleep(0)
        closed.append(info)

    transport.close_tunnel.side_effect = close
    with pytest.raises(RuntimeError, match="close failed"):
        async with Tunnel(transport).forward(9222, 8080):
            pass
    assert closed == [second]

    # Only the one that failed is left to close.
    await second.close()
    await first.close()
    assert closed == [second, first]


async def test_a_dropped_tunnel_info_does_not_lose_its_forward():
    class Forward(Connection):
        def local_addr(self):
            return "127.0.0.1:40001"

        def url(self):
            return None

        async def close(self):
            self.closed = True

    transport = EnvTransport(url="http://127.0.0.1:1")
    forwards = [Forward() for _ in range(50)]
    for forward in forwards:
        # The caller keeps no reference, so the next info may get the same id().
        transport._track_forward(forward, 80)
        gc.collect()
    await transport.disconnect()
    assert all(forward.closed for forward in forwards)


# -- Lume ----------------------------------------------------------------------


async def test_a_failed_command_in_a_lume_vm_is_an_error(monkeypatch):
    async def spawn(*argv, **kwargs):
        async def wait():
            return 5

        return SimpleNamespace(returncode=5, wait=wait)

    monkeypatch.setattr(lume.asyncio, "create_subprocess_exec", spawn)
    with pytest.raises(RuntimeError, match="'vm'.*exit 5"):
        await lume._lume_ssh("vm", "launchctl bootstrap")


# -- Hyper-V -------------------------------------------------------------------


def test_a_hung_powershell_is_ended(monkeypatch):
    def run(argv, *, timeout=None, **kwargs):
        assert timeout, "no timeout: this would wait forever"
        raise subprocess.TimeoutExpired(argv, timeout)

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(RuntimeError, match="did not finish"):
        hyperv._ps("Get-VM")
    assert hyperv._has_hyperv() is False


async def test_waiting_for_a_hyperv_address_keeps_the_event_loop_running(monkeypatch):
    loop_thread = threading.get_ident()
    calls = []

    def ps(script, *, timeout=None, **values):
        calls.append((threading.get_ident(), timeout))
        return "172.20.0.2"

    monkeypatch.setattr(hyperv, "_ps", ps)
    assert await HyperVRuntime()._wait_for_ip("id", timeout=10) == "172.20.0.2"
    [(thread, timeout)] = calls
    assert thread != loop_thread
    assert timeout is not None and timeout <= 30


@pytest.mark.parametrize("version", ["2022", "server-2022"])
async def test_a_hyperv_base_gets_the_answers_for_its_windows_version(
    monkeypatch, tmp_path, version
):
    answers = []

    def answer_iso(work_dir, product_key=None, *, version="11", **kwargs):
        answers.append(windows_unattend.generate_autounattend_xml(product_key, version=version))
        return work_dir / "unattend.iso"

    async def install(self, vm_name, disk, win_iso, unattend_iso):
        disk.write_text("disk")

    monkeypatch.setattr(hyperv, "download_windows_iso", lambda *args: tmp_path / "win.iso")
    monkeypatch.setattr(hyperv, "create_unattend_iso", answer_iso)
    monkeypatch.setattr(hyperv, "_ps", lambda script, **values: "")
    monkeypatch.setattr(HyperVRuntime, "_install_base", install)
    await HyperVRuntime(cache_dir=tmp_path / "hyperv")._ensure_base_image(version)

    [xml] = answers
    assert "Windows Server 2022 Standard Evaluation (Desktop Experience)" in xml
    assert "VK7JG-NPHTM-C97JM-9MPGT-3V66T" not in xml  # the key of Windows 11


# -- Tart ----------------------------------------------------------------------


@pytest.fixture
def tart_cli(monkeypatch, tmp_path):
    """``tart`` whose commands succeed, but for the answers a test sets."""
    monkeypatch.setenv("TART_HOME", str(tmp_path))
    answers, calls = {}, []

    async def run(*args):
        calls.append(args)
        if args[0] == "clone":
            (tmp_path / "vms" / args[2]).mkdir(parents=True)
        return answers.get(args[0], (0, "", ""))

    monkeypatch.setattr(tart, "_tart", run)
    return SimpleNamespace(answers=answers, calls=calls, vms=tmp_path / "vms")


async def test_a_tart_vm_that_does_not_stop_is_an_error(tart_cli):
    directory = tart_cli.vms / "dev"
    directory.mkdir(parents=True)
    record = {"id": "x", "name": "dev", "home": tart.home_tag(), "ephemeral": False}
    (directory / tart.OWNER_FILE).write_text(json.dumps(record))

    tart_cli.answers["stop"] = (1, "", "failed to forcefully terminate the VM")
    with pytest.raises(RuntimeError, match="tart stop failed: failed to forcefully"):
        await TartRuntime().stop("dev")

    tart_cli.answers["stop"] = (2, "", 'VM "dev" is not running')
    await TartRuntime().stop("dev")


async def test_a_tart_vm_without_the_requested_resources_is_refused(tart_cli):
    tart_cli.answers["set"] = (1, "", "disk size too small")
    with pytest.raises(RuntimeError, match="tart set failed: disk size too small"):
        await TartRuntime(disk_gb=1)._create_vm("image", "dev", ephemeral=True)
    [(_, _, temp)] = [call for call in tart_cli.calls if call[0] == "clone"]
    assert tart_cli.calls[-1] == ("delete", temp)
    assert "rename" not in [call[0] for call in tart_cli.calls]


async def test_waiting_for_tart_ssh_keeps_the_event_loop_running(monkeypatch):
    def blocking(*args, **kwargs):
        raise AssertionError("a blocking connect on the event loop")

    writer = AsyncMock()
    writer.close = lambda: None
    dialled = []

    async def dial(host, port, **kwargs):
        dialled.append((host, port))
        return AsyncMock(), writer

    monkeypatch.setattr("socket.create_connection", blocking)
    monkeypatch.setattr(asyncio, "open_connection", dial)
    assert await TartRuntime().is_ready(RuntimeInfo(host="192.0.2.1", api_port=22, name="vm"))
    assert dialled == [("192.0.2.1", 22)]


# -- QEMU ----------------------------------------------------------------------


@pytest.fixture
def wsl(monkeypatch, tmp_path):
    """WSL in which the launch of QEMU does not return in time. ``started``:
    whether QEMU itself came up."""
    host = FakeProcesses(tmp_path / "wsl-home")
    host.started = True

    def run(cmd, **kwargs):
        inner = cmd[2:]
        if "-daemonize" in inner:
            if host.started:
                host.launch(inner)
            raise subprocess.TimeoutExpired(cmd, kwargs["timeout"])
        try:
            return subprocess.CompletedProcess(cmd, 0, host.wsl(inner), "")
        except RuntimeError as error:
            return subprocess.CompletedProcess(cmd, 1, "", str(error))

    async def overlay(image, name, requested):
        path = tmp_path / "overlay.qcow2"
        path.write_bytes(b"session")
        return path, None

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.setattr(QEMUWSL2Runtime, "available", staticmethod(lambda: True))
    monkeypatch.setattr(QEMUWSL2Runtime, "_rebase_backing_file", lambda self, disk: None)
    monkeypatch.setattr(qemu, "_create_session_overlay", overlay)
    monkeypatch.setattr(
        qemu, "_admit_boot_disk", lambda path: SimpleNamespace(path=Path(path), format="qcow2")
    )
    host.overlay = tmp_path / "overlay.qcow2"
    return host


async def test_a_qemu_launch_that_timed_out_in_wsl_is_stopped(wsl):
    with pytest.raises(subprocess.TimeoutExpired):
        await QEMUWSL2Runtime().start(Image.linux(), "vm")
    assert wsl.commands == {} and len(wsl.signalled) == 1
    assert not wsl.overlay.exists()


async def test_a_qemu_launch_that_may_still_start_keeps_its_disk(wsl):
    wsl.started = False
    with pytest.raises(subprocess.TimeoutExpired):
        await QEMUWSL2Runtime().start(Image.linux(), "vm")
    assert wsl.overlay.exists()


async def test_an_interrupted_bare_metal_resume_stops_the_vm(monkeypatch, tmp_path):
    host = FakeProcesses(tmp_path)

    def interrupted(cmd, **kwargs):
        host.launch(cmd)
        raise KeyboardInterrupt

    pidfile = tmp_path / "qemu.pid"
    monkeypatch.setattr(subprocess, "run", interrupted)
    monkeypatch.setattr(sandbox_state, "load", lambda name: {"status": "suspended"})
    monkeypatch.setattr(QEMUBaremetalRuntime, "_is_native", lambda self, name: False)
    monkeypatch.setattr(QEMUBaremetalRuntime, "_saved_machine", lambda *args: None)
    monkeypatch.setattr(
        QEMUBaremetalRuntime,
        "_machine_cmd",
        lambda self, machine, socket, pidfile: ["qemu", "-pidfile", pidfile, "-daemonize"],
    )
    monkeypatch.setattr(QemuProcesses, "new_pidfile", lambda self, name: str(pidfile))
    monkeypatch.setattr(
        QemuProcesses,
        "_command",
        lambda self, pid: (
            ["qemu", "-name", "vm", "-pidfile", str(pidfile)] if pid in host.commands else None
        ),
    )
    monkeypatch.setattr(QemuProcesses, "_signal", lambda self, pid, force: host.signal(pid))
    with pytest.raises(KeyboardInterrupt):
        await QEMUBaremetalRuntime().resume(Image.linux(), "vm")
    assert host.commands == {}


async def test_a_persistent_wsl_sandbox_can_be_deleted(monkeypatch):
    stopped = []

    async def stop(self, name):
        stopped.append(name)

    monkeypatch.setattr(QEMUWSL2Runtime, "stop", stop)
    sandbox_state.save("box", runtime_type="qemu-wsl2", image={}, host="localhost", api_port=1)
    await Sandbox.delete("box")
    assert stopped == ["box"]
    assert sandbox_state.load("box") is None
