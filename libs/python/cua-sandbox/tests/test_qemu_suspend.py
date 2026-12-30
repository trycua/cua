"""Suspend and resume of bare-metal QEMU VMs, and what a VM may write to.

The first part talks to a QMP server that plays QEMU, to make it fail in every
place. The second part runs a real QEMU with a tiny guest of its own.
"""

from __future__ import annotations

import asyncio
import importlib
import json
import os
import shutil
import socket
import subprocess
import threading
import time
from pathlib import Path

import pytest
from cua_sandbox import _qmp, sandbox_state
from cua_sandbox.builder import overlay
from cua_sandbox.image import Image
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.android_emulator import AndroidEmulatorRuntime
from cua_sandbox.runtime.docker import _find_free_port
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime
from cua_sandbox.sandbox import Sandbox

from ._disks import overlay_of, qcow2

sandbox_module = importlib.import_module("cua_sandbox.sandbox")  # not the function

pytestmark = pytest.mark.skipif(not hasattr(socket, "AF_UNIX"), reason="needs AF_UNIX")


class FakeQemu:
    """QEMU's side of QMP: disks with snapshots, and jobs that end on their own.

    ``errors`` maps a command to the error it answers, ``job_errors`` one to the
    error its job ends with. An event precedes every reply.
    """

    def __init__(self, path: Path) -> None:
        self.commands: list[str] = []
        self.errors: dict[str, str] = {}
        self.job_errors: dict[str, str] = {}
        self.running = True
        self.saves = True
        self.hang_up_on = ""
        self.blocks = [
            {"device": "virtio0", "inserted": self._inserted("#disk", "qcow2")},
            {"device": "pflash0", "inserted": self._inserted("#code", "raw", ro=True)},
            {"device": "pflash1", "inserted": self._inserted("#vars", "raw")},
            {"device": "ide2-cd0"},
        ]
        self._jobs: dict[str, dict] = {}
        self._listener = socket.socket(socket.AF_UNIX)
        self._listener.bind(str(path))
        self._listener.listen(4)
        threading.Thread(target=self._serve, daemon=True).start()

    @staticmethod
    def _inserted(node: str, drv: str, *, ro: bool = False) -> dict:
        image: dict = {"snapshots": []}
        return {"node-name": node, "drv": drv, "ro": ro, "file": f"/{node}", "image": image}

    def snapshots(self, block: int = 0) -> list[dict]:
        return self.blocks[block]["inserted"]["image"]["snapshots"]

    def _serve(self) -> None:
        while True:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                return
            with conn, conn.makefile("rwb") as stream:

                def send(message: dict) -> None:
                    stream.write(json.dumps(message).encode() + b"\r\n")
                    stream.flush()

                send({"QMP": {}})
                while line := stream.readline():
                    request = json.loads(line)
                    command = request["execute"]
                    self.commands.append(command)
                    if command == self.hang_up_on:
                        break
                    send({"event": "JOB_STATUS_CHANGE", "data": {"status": "error"}})
                    if command in self.errors:
                        error = {"class": "GenericError", "desc": self.errors[command]}
                        send({"error": error})
                    else:
                        send({"return": self._run(command, request.get("arguments", {}))})

    def _run(self, command: str, arguments: dict):
        if command in ("stop", "cont"):
            self.running = command == "cont"
        elif command == "query-status":
            return {"running": self.running}
        elif command == "query-block":
            return self.blocks
        elif command == "query-jobs":
            jobs = list(self._jobs.values())
            for job in self._jobs.values():
                self._jobs[job["id"]] = {**job, "status": "concluded"}
            return jobs
        elif command == "job-dismiss":
            del self._jobs[arguments["id"]]
        elif command.startswith("snapshot-"):
            job = {"id": arguments["job-id"], "status": "running"}
            if command in self.job_errors:
                job["error"] = self.job_errors[command]
            else:
                self._snapshot(command, arguments)
            self._jobs[job["id"]] = job
        return {}

    def _snapshot(self, command: str, arguments: dict) -> None:
        for block in self.blocks:
            inserted = block.get("inserted", {})
            if inserted.get("node-name") not in arguments["devices"]:
                continue
            snapshots = inserted["image"]["snapshots"]
            if command == "snapshot-delete":
                snapshots[:] = [s for s in snapshots if s["name"] != arguments["tag"]]
            elif command == "snapshot-save" and self.saves:
                size = 100 if inserted["node-name"] == arguments["vmstate"] else 0
                snapshots.append({"name": arguments["tag"], "vm-state-size": size})

    def close(self) -> None:
        self._listener.close()


@pytest.fixture
def vm():
    """A "running" persistent sandbox named ``vm``."""
    port, path = _qmp.allocate("vm", lambda: _find_free_port())
    server = FakeQemu(path)
    server.port = port
    sandbox_state.save("vm", runtime_type="qemu-baremetal", image={}, host="localhost", api_port=1)
    yield server
    server.close()
    _qmp.release(port)


def _status() -> str:
    return sandbox_state.load("vm")["status"]


async def _suspend() -> None:
    await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")


# -- QMP -----------------------------------------------------------------------


async def test_a_command_skips_events_and_raises_errors(vm):
    assert await qemu._qmp_command("localhost", vm.port, "query-status") == {
        "return": {"running": True}
    }
    vm.errors["savevm"] = "The command savevm has not been found"
    with pytest.raises(qemu.QmpError, match="refused savevm: The command savevm has not"):
        await qemu._qmp_command("localhost", vm.port, "savevm", {"name": "x"})


async def test_an_error_while_negotiating_is_raised_too(vm):
    vm.errors["qmp_capabilities"] = "no"
    with pytest.raises(qemu.QmpError, match="qmp_capabilities"):
        await qemu._qmp_command("localhost", vm.port, "quit")
    assert "quit" not in vm.commands


async def test_a_closed_connection_is_not_a_reply(vm):
    vm.hang_up_on = "query-status"
    with pytest.raises(ConnectionError, match="during query-status"):
        await qemu._qmp_command("localhost", vm.port, "query-status")


# -- suspend() -----------------------------------------------------------------


async def test_suspend_saves_and_checks_before_it_quits(vm):
    vm.snapshots().append({"name": "cua-snapshot", "vm-state-size": 7})  # an old one
    await _suspend()
    assert vm.snapshots() == [{"name": "cua-snapshot", "vm-state-size": 100}]
    sent = [c for c in vm.commands if c not in ("query-jobs", "job-dismiss")]
    assert sent == [
        "qmp_capabilities",
        "query-block",
        "query-status",
        "stop",
        "snapshot-delete",
        "snapshot-save",
        "query-block",
        "quit",
    ]
    assert _status() == "suspended"


async def test_quit_may_close_the_connection_first(vm):
    vm.hang_up_on = "quit"
    await _suspend()
    assert _status() == "suspended"


@pytest.mark.parametrize(
    "fail",
    [
        lambda vm: vm.errors.update({"snapshot-save": "no such command"}),
        lambda vm: vm.job_errors.update({"snapshot-save": "No space left on device"}),
        lambda vm: vm.job_errors.update({"snapshot-delete": "I/O error"}),
        lambda vm: setattr(vm, "saves", False),
        lambda vm: setattr(vm, "hang_up_on", "snapshot-save"),
        lambda vm: vm.errors.update({"quit": "no"}),
    ],
    ids=["refused", "job failed", "delete failed", "nothing saved", "hung up", "quit refused"],
)
async def test_a_failed_save_lets_the_guest_go_on(vm, fail):
    fail(vm)
    with pytest.raises((RuntimeError, ConnectionError)):
        await _suspend()
    assert vm.running and vm.commands[-1] == "cont"
    assert ("quit" in vm.commands) == ("quit" in vm.errors)
    assert _status() == "running" and _qmp.port_of_sandbox("vm") == vm.port


async def test_a_cancelled_suspend_lets_the_guest_go_on(vm, monkeypatch):
    saving = asyncio.Event()

    async def save(_qmp_session, _nodes):
        saving.set()
        await asyncio.Event().wait()

    monkeypatch.setattr(qemu, "_save_snapshot", save)
    task = asyncio.create_task(_suspend())
    await asyncio.wait_for(saving.wait(), 5)
    assert not vm.running
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    assert vm.running and _status() == "running"


async def test_a_guest_that_was_paused_stays_paused(vm):
    vm.running = False
    vm.job_errors["snapshot-save"] = "no"
    with pytest.raises(qemu.QmpError):
        await _suspend()
    assert not vm.running and "cont" not in vm.commands


async def test_the_error_says_when_the_guest_could_not_go_on(vm):
    vm.job_errors["snapshot-save"] = "disk full"
    vm.errors["cont"] = "broken"
    with pytest.raises(qemu.QmpError, match="disk full") as failed:
        await _suspend()
    assert "could not be continued: QEMU refused cont: broken" in failed.value.__notes__[0]


async def test_a_raw_disk_is_refused_before_the_guest_is_paused(vm):
    vm.blocks[0]["inserted"]["drv"] = "raw"
    with pytest.raises(RuntimeError, match="only qcow2 disks can hold a snapshot"):
        await _suspend()
    assert "stop" not in vm.commands and _status() == "running"


async def test_an_ephemeral_vm_is_not_suspended(vm):
    sandbox_state.delete("vm")
    with pytest.raises(RuntimeError, match="ephemeral"):
        await _suspend()
    assert vm.commands == []


async def test_a_listing_does_not_undo_a_suspend_that_finishes_meanwhile(vm, monkeypatch):
    class Processes:
        def alive(self, name):
            sandbox_state.update(name, qmp_port=None, status="suspended")  # and QEMU quit
            return False

    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_processes", lambda self: Processes())
    listed = await QEMUBaremetalRuntime(use_sdk=False).list()
    assert [s["status"] for s in listed] == ["suspended"]
    assert _status() == "suspended"  # or resume() refuses it


async def test_an_android_listing_keeps_a_record_written_meanwhile(monkeypatch):
    def save(port):
        sandbox_state.save(
            "phone", runtime_type="androidemulator", image={}, host="localhost", api_port=port
        )

    def pgrep(cmd, **kwargs):
        save(2)  # started again
        return subprocess.CompletedProcess(cmd, 1)

    save(1)
    monkeypatch.setattr(subprocess, "run", pgrep)
    listed = await AndroidEmulatorRuntime().list()
    assert [s["status"] for s in listed] == ["running"]
    assert sandbox_state.load("phone")["status"] == "running"


async def test_restart_does_not_resume_when_suspend_failed(vm, monkeypatch):
    vm.job_errors["snapshot-save"] = "disk full"

    async def resume(*_args):
        raise AssertionError("resumed")

    monkeypatch.setattr(QEMUBaremetalRuntime, "resume", resume)
    with pytest.raises(qemu.QmpError, match="disk full"):
        await Sandbox.restart("vm")
    assert vm.running and _status() == "running"


# -- resume() ------------------------------------------------------------------


async def test_loading_needs_the_snapshot_and_reports_failures(vm):
    runtime = QEMUBaremetalRuntime()
    vm.running = False
    with pytest.raises(RuntimeError, match="no saved snapshot"):
        await runtime._restore_snapshot("vm", vm.port)
    vm.snapshots().append({"name": "cua-snapshot", "vm-state-size": 5})
    vm.job_errors["snapshot-load"] = "Unknown savevm section"
    with pytest.raises(qemu.QmpError, match="Unknown savevm section"):
        await runtime._restore_snapshot("vm", vm.port)
    assert not vm.running
    vm.job_errors.clear()
    await runtime._restore_snapshot("vm", vm.port)
    assert vm.running
    await runtime._drop_snapshot("vm", vm.port)
    assert vm.snapshots() == []


@pytest.mark.parametrize("status", ["running", "stopped"])
async def test_only_a_suspended_vm_is_resumed(vm, status):
    """Its disks are newer than any snapshot in them: loading one would lose data."""
    sandbox_state.update("vm", status=status)
    with pytest.raises(RuntimeError, match="not suspended"):
        await QEMUBaremetalRuntime().resume(Image.linux(kind="vm"), "vm")


# -- What is written to --------------------------------------------------------


def _build_disk(build_hash: str, *, suffix: str = ".partial", backing: bool = True) -> Path:
    directory = overlay.images_dir() / f"linux-24.04-{build_hash}-x1y2{suffix}"
    directory.mkdir(parents=True)
    base = overlay.images_dir() / "linux-24.04-base" / "disk.qcow2"
    base.parent.mkdir(exist_ok=True)
    base.write_bytes(qcow2())
    disk = directory / "disk.qcow2"
    disk.write_bytes(overlay_of(base.resolve()) if backing else qcow2())
    return disk


async def test_only_the_builders_disk_is_booted_in_place(monkeypatch, tmp_path):
    launched = []

    async def launch(self, image, name, *, ephemeral, build_disk=None, **opts):
        launched.append(build_disk)

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(QEMUBaremetalRuntime, "_launch", launch)
    mine = tmp_path / "disk.qcow2"
    mine.write_bytes(qcow2())
    ours = _build_disk("abc123")
    link = tmp_path / "link.qcow2"
    link.symlink_to(ours)
    refused = [
        (mine, "cua-build-abc123"),
        (link, "cua-build-abc123"),
        (ours, "cua-build-other"),
        (ours, "cua-build-"),
        (ours, "vm"),
        (_build_disk("def456", suffix=""), "cua-build-def456"),
        (_build_disk("fff000", backing=False), "cua-build-fff000"),
        (tmp_path / "missing.qcow2", "cua-build-abc123"),
    ]
    runtime = QEMUBaremetalRuntime(use_sdk=False)
    for disk, name in refused:
        image = Image.from_file(str(disk), os_type="linux")
        with pytest.raises(ValueError, match="Refusing to boot"):
            await runtime._start_build_vm(image, name)
        await runtime.start(image, name)
        assert launched.pop() is None, (disk, name)

    image = Image.from_file(str(ours), os_type="linux")
    await runtime.start(image, "cua-build-abc123")
    assert launched.pop() == ours
    await QEMUBaremetalRuntime().start(image, "cua-build-abc123")
    assert launched.pop() is None  # only the launcher the builder asks for


# -- A real QEMU ---------------------------------------------------------------

QEMU_X86 = shutil.which("qemu-system-x86_64")
real_qemu = pytest.mark.skipif(
    QEMU_X86 is None or shutil.which("qemu-img") is None, reason="QEMU not available"
)
SECTOR = 512
#: Where the guest keeps "OK" and every key it got.
GUEST_LOG = 0x7E00


def _boot_sector() -> bytes:
    """A guest that adds each key to its log in memory, and writes that to sector 1."""
    start = bytes.fromhex(
        "fb 31c0 8ed8 8ec0 8ed0 bc007c"  # sti; ds = es = ss = 0; sp = 7c00
        "8816007d"  # [7d00] = boot drive
        "bf007e c7054f4b 83c702"  # di = 7e00; [di] = "OK"; di += 2
    )
    loop = bytes.fromhex(
        "31c0 cd16 8805 47"  # wait for a key; [di++] = its character
        "b80103 b90200 30f6 8a16007d bb007e cd13"  # write 7e00 to sector 1
    )
    code = start + loop + bytes([0xEB, 256 - len(loop) - 2])  # jmp loop
    return code.ljust(SECTOR - 2, b"\0") + b"\x55\xaa"


async def _hmp(command: str) -> str:
    port = _qmp.port_of_sandbox("vm")
    reply = await qemu._qmp_command(
        "localhost", port, "human-monitor-command", {"command-line": command}
    )
    return reply["return"]


async def _guest_log(expected: bytes) -> bytes:
    """The guest's log once it is ``expected``, or as it is after some seconds."""
    deadline = time.monotonic() + 20
    while True:
        dump = await _hmp(f"xp /8xb {GUEST_LOG:#x}")
        log = bytes(int(value, 16) for value in dump.split(":")[1].split()).rstrip(b"\0")
        if log == expected or time.monotonic() > deadline:
            return log
        await asyncio.sleep(0.1)


async def _wait_until_listening(port: int) -> None:
    _, writer = await asyncio.open_connection("127.0.0.1", port)
    writer.close()


def _small_runtime(**options) -> QEMUBaremetalRuntime:
    # A display of its own for every test process; only a free one is probed for.
    display = 1000 + os.getpid() % 20000
    return QEMUBaremetalRuntime(
        memory_mb=128, cpu_count=1, vnc_display=display, use_sdk=False, **options
    )


@pytest.fixture
async def booted(monkeypatch, tmp_path):
    """Boot the guest from a disk of the "customer", and stop it afterwards."""
    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    disk = tmp_path / "customer.img"
    disk.write_bytes(_boot_sector() + bytes(8 << 20))
    original = disk.read_bytes()

    async def boot(os_type: str = "linux", arch: str = "x86_64", extra_args=(), **opts):
        runtime = _small_runtime(arch=arch, extra_args=list(extra_args))
        image = Image.from_file(str(disk), os_type=os_type).expose(8080)
        return await runtime.start(image, "vm", **opts)

    yield boot
    await QEMUBaremetalRuntime(use_sdk=False).stop("vm")
    assert disk.read_bytes() == original
    assert not list(tmp_path.glob("customer.efivars*"))


def _disk_sector_1(path: str) -> bytes:
    raw = Path(path).with_suffix(".raw")
    convert = ["qemu-img", "convert", "-f", "qcow2", "-O", "raw", path, str(raw)]
    subprocess.run(convert, check=True)
    return raw.read_bytes()[SECTOR : SECTOR + 8].rstrip(b"\0")


@real_qemu
async def test_a_real_vm_goes_on_where_it_was_suspended(booted):
    info = await booted(ephemeral=False)
    assert await _guest_log(b"OK") == b"OK"
    await _hmp("sendkey a")
    assert await _guest_log(b"OKa") == b"OKa"
    before = sandbox_state.load("vm")

    # Twice: the second snapshot replaces the first.
    log = b"OKa"
    for key in "bc":
        await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
        assert sandbox_state.load("vm")["status"] == "suspended"
        assert not QEMUBaremetalRuntime()._qemu_processes().alive("vm")
        assert _disk_sector_1(before["disk_path"]) == log
        with pytest.raises(OSError):
            await _wait_until_listening(info.exposed_ports[8080])

        # What Sandbox.resume does, up to the connection to a guest agent.
        image = Image.from_dict(sandbox_state.load("vm")["image"])
        resumed = await QEMUBaremetalRuntime(use_sdk=False).resume(image, "vm")
        assert (resumed.api_port, resumed.exposed_ports) == (info.api_port, info.exposed_ports)
        await _wait_until_listening(info.exposed_ports[8080])
        assert await _guest_log(log) == log
        await _hmp(f"sendkey {key}")
        log += key.encode()
        assert await _guest_log(log) == log

    assert sandbox_state.load("vm") == before
    assert "no snapshot" in (await _hmp("info snapshots")).lower()


@real_qemu
async def test_a_real_sandbox_is_created_and_restarted(monkeypatch, tmp_path):
    """Through the public API: what create() records is enough to go on from."""

    class NoGuestAgent:
        async def connect(self):
            return None

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr(sandbox_module, "_env_transport", lambda *_a, **_k: NoGuestAgent())
    disk = tmp_path / "customer.img"
    disk.write_bytes(_boot_sector() + bytes(8 << 20))
    runtime = _small_runtime()
    image = Image.from_file(str(disk), os_type="linux").expose(8080)
    try:
        created = await Sandbox.create(image, name="vm", local=True, runtime=runtime)
        ports = created.exposed_ports
        assert await _guest_log(b"OK") == b"OK"
        await _hmp("sendkey q")
        assert await _guest_log(b"OKq") == b"OKq"
        restarted = await Sandbox.restart("vm")
        assert await _guest_log(b"OKq") == b"OKq"
        assert restarted.exposed_ports == ports and list(ports) == [8080]
        await _wait_until_listening(ports[8080])
    finally:
        await Sandbox.delete("vm")
    assert disk.read_bytes()[SECTOR : SECTOR + 8] == bytes(8)


@real_qemu
async def test_a_real_vm_survives_a_failed_suspend(booted, monkeypatch):
    await booted(ephemeral=False)
    assert await _guest_log(b"OK") == b"OK"
    run_job = qemu._QmpSession.run_job

    async def bad_vmstate(self, command, arguments):
        if command == "snapshot-save":
            arguments = {**arguments, "vmstate": "no-such-node"}
        await run_job(self, command, arguments)

    monkeypatch.setattr(qemu._QmpSession, "run_job", bad_vmstate)
    with pytest.raises(qemu.QmpError, match="snapshot-save failed: .*no-such-node"):
        await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
    assert sandbox_state.load("vm")["status"] == "running"
    await _hmp("sendkey z")
    assert await _guest_log(b"OKz") == b"OKz"


@real_qemu
@pytest.mark.skipif(shutil.which("qemu-system-aarch64") is None, reason="QEMU not available")
async def test_a_real_aarch64_vm_is_resumed(booted):
    """The variable store is a qcow2 here, and part of the snapshot."""
    try:
        await booted(arch="aarch64", ephemeral=False)
    except RuntimeError as exc:
        if "No UEFI firmware" not in str(exc):
            raise
        pytest.skip("aarch64 UEFI firmware not available")
    await QEMUBaremetalRuntime(arch="aarch64", use_sdk=False).suspend("vm")
    image = Image.from_dict(sandbox_state.load("vm")["image"])
    await QEMUBaremetalRuntime(arch="aarch64", use_sdk=False).resume(image, "vm")
    status = await qemu._qmp_command("localhost", _qmp.port_of_sandbox("vm"), "query-status")
    assert status["return"]["running"] is True


@real_qemu
async def test_a_real_x86_uefi_vm_is_resumed_with_its_firmware(booted, monkeypatch):
    share = Path(os.path.realpath(QEMU_X86)).parent.parent / "share" / "qemu"
    system = [pair for pair in qemu._UEFI_FIRMWARE_CANDIDATES if pair[0].startswith("/")]
    bundled = (str(share / "edk2-x86_64-code.fd"), str(share / "edk2-i386-vars.fd"))
    monkeypatch.setattr(qemu, "_UEFI_FIRMWARE_CANDIDATES", [bundled, *system])
    if qemu._locate_uefi_firmware(share)[1] is None:
        pytest.skip("x86_64 UEFI firmware not available")

    await booted("windows", ephemeral=False)
    varstore = Path(sandbox_state.load("vm")["disk_path"]).with_suffix(".efivars.fd")
    flash = await _hmp("info mtree -f")
    assert "system.flash1" in flash
    await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
    saved = varstore.read_bytes()

    image = Image.from_dict(sandbox_state.load("vm")["image"])
    await QEMUBaremetalRuntime(use_sdk=False).resume(image, "vm")
    status = await qemu._qmp_command("localhost", _qmp.port_of_sandbox("vm"), "query-status")
    assert status["return"]["running"] is True
    assert "system.flash1" in await _hmp("info mtree -f")
    assert len(varstore.read_bytes()) == len(saved)


@real_qemu
async def test_a_real_ephemeral_vm_leaves_the_customers_disk_alone(booted):
    """The fixture compares that disk."""
    await booted()
    assert await _guest_log(b"OK") == b"OK"
    await _hmp("sendkey x")
    assert await _guest_log(b"OKx") == b"OKx"
    sessions = overlay.images_dir() / "sessions"
    [session] = sessions.glob("vm-*.qcow2")
    blocks = await qemu._qmp_command("localhost", _qmp.port_of_sandbox("vm"), "query-block")
    writable = [
        block["inserted"]["file"]
        for block in blocks["return"]
        if block.get("inserted") and not block["inserted"]["ro"]
    ]
    assert writable == [str(session.resolve())]


@real_qemu
async def test_a_real_qemu_that_refuses_to_start_says_why(booted):
    with pytest.raises(RuntimeError, match="launch failed.*no-such-device"):
        await booted(extra_args=["-device", "no-such-device"])
    assert list((overlay.images_dir() / "sessions").iterdir()) == []
    assert _qmp.port_of_sandbox("vm") is None


@real_qemu
def test_real_iso_install_disks_are_never_shared():
    first = QEMUBaremetalRuntime._create_disk_for_iso("vm", 1)
    second = QEMUBaremetalRuntime._create_disk_for_iso("vm", 1)
    assert first != second and first.exists() and second.exists()
    assert first.parent == second.parent and first.parent.name == "vm"
