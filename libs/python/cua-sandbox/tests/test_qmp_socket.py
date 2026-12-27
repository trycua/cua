"""QMP over a private UNIX socket: where it is, who removes it, and the clients."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

import pytest
from cua_sandbox import _qmp, sandbox_state
from cua_sandbox.image import Image
from cua_sandbox.registry import qemu_builder
from cua_sandbox.runtime import qemu
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.runtime.docker import _find_free_port
from cua_sandbox.runtime.qemu import QEMUBaremetalRuntime
from cua_sandbox.sandbox import _fallback_transport
from cua_sandbox.transport.qmp import QMPTransport

from ._disks import qcow2

pytestmark = pytest.mark.skipif(not hasattr(socket, "AF_UNIX"), reason="needs AF_UNIX")

GREETING = {"QMP": {"version": {}, "capabilities": []}}


class QmpServer:
    """A QMP server on a UNIX socket, serving one connection after another."""

    def __init__(self, path: Path) -> None:
        self.connections: list[list[dict]] = []
        self.closed = threading.Semaphore(0)
        self._listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._listener.bind(str(path))
        self._listener.listen(4)
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        while True:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                return
            requests: list[dict] = []
            self.connections.append(requests)
            with conn, conn.makefile("rwb") as stream:

                def send(message: dict) -> None:
                    stream.write(json.dumps(message).encode() + b"\r\n")
                    stream.flush()

                send(GREETING)
                while line := stream.readline():
                    requests.append(json.loads(line))
                    command = requests[-1]["execute"]
                    if len(requests) == 1 and command != "qmp_capabilities":
                        send({"error": {"class": "CommandNotFound", "desc": "negotiate first"}})
                    elif command == "bad":
                        send({"error": {"class": "GenericError", "desc": "no"}})
                    else:
                        if command == "query-status":
                            send({"event": "RESUME"})
                        send({"return": {"status": "running"} if command == "query-status" else {}})
            self.closed.release()

    def close(self) -> None:
        self._listener.close()

    @property
    def commands(self) -> list[list[str]]:
        return [[r["execute"] for r in requests] for requests in self.connections]


@pytest.fixture
def vm():
    """The number and server of a "running" sandbox named ``vm``."""
    port, path = _qmp.allocate("vm", lambda: _find_free_port())
    server = QmpServer(path)
    server.port, server.path = port, path
    yield server
    server.close()
    _qmp.release(port)


# -- The socket path -----------------------------------------------------------


def _check_private(path: Path) -> None:
    info = path.parent.lstat()
    assert stat.S_ISDIR(info.st_mode) and stat.S_IMODE(info.st_mode) == 0o700
    assert info.st_uid == os.getuid()
    assert len(os.fsencode(path)) < 104
    with socket.socket(socket.AF_UNIX) as sock:
        sock.bind(str(path))  # the kernel takes it


def test_the_directory_is_private_whatever_the_umask():
    before = os.umask(0)
    try:
        path = _qmp.create_socket_path()
    finally:
        os.umask(before)
    _check_private(path)
    _qmp.remove_socket(path)
    assert not path.parent.exists()
    _qmp.remove_socket(path)  # a second time is fine


def test_a_short_cua_home_is_the_first_choice(monkeypatch):
    home = Path(tempfile.mkdtemp(dir="/tmp"))
    monkeypatch.setenv("CUA_HOME", str(home))
    path = _qmp.create_socket_path()
    assert path.parent.parent == home / "run"
    _qmp.remove_socket(path)
    (home / "run").rmdir()
    home.rmdir()


def test_long_directories_are_not_used(monkeypatch, tmp_path):
    """macOS refuses socket paths of 104 bytes and more; the limit is in bytes."""
    long = tmp_path / ("\u00e9" * 45)
    long.mkdir()
    monkeypatch.setenv("CUA_HOME", str(long))
    monkeypatch.setattr(_qmp.tempfile, "gettempdir", lambda: str(long))
    path = _qmp.create_socket_path()
    assert path.parent.parent == Path("/tmp")
    _check_private(path)
    _qmp.remove_socket(path)
    assert list(long.iterdir()) == []


@pytest.mark.parametrize("spare", [0, 1])
def test_the_length_limit_is_exact(monkeypatch, spare):
    base = Path("/tmp") / ("x" * (103 - _qmp._SUFFIX_BYTES - len("/tmp/") + spare))
    monkeypatch.setattr(_qmp, "_base_dirs", lambda: iter([base]))
    try:
        if spare:
            with pytest.raises(RuntimeError, match="too long"):
                _qmp.create_socket_path()
        else:
            path = _qmp.create_socket_path()
            assert len(os.fsencode(path)) == 103
            _check_private(path)
            _qmp.remove_socket(path)
    finally:
        if base.exists():
            base.rmdir()


def test_a_directory_others_can_open_is_refused(monkeypatch, tmp_path):
    def mkdtemp(prefix, dir):
        made = Path(dir) / f"{prefix}abcdefgh"
        made.mkdir()
        made.chmod(0o755)
        return str(made)

    monkeypatch.setattr(_qmp.tempfile, "mkdtemp", mkdtemp)
    monkeypatch.setattr(_qmp, "_SUFFIX_BYTES", -1000)
    monkeypatch.setattr(_qmp, "_base_dirs", lambda: iter([tmp_path]))
    with pytest.raises(RuntimeError, match="private"):
        _qmp.create_socket_path()
    assert list(tmp_path.iterdir()) == []


def test_only_our_own_sockets_are_removed(tmp_path):
    other = tmp_path / "qmp.sock"
    other.write_text("")
    with pytest.raises(ValueError):
        _qmp.remove_socket(other)
    assert other.exists()


def test_commas_in_the_path_add_no_options():
    assert _qmp.qmp_args("/a,server=off/q.sock") == [
        "-qmp",
        "unix:/a,,server=off/q.sock,server=on,wait=off",
    ]


# -- The number in state files -------------------------------------------------


def test_numbers_name_sockets_and_are_never_shared():
    ports = iter([5001, 5001, 5002, 5003])
    one, path = _qmp.allocate("a", lambda: next(ports))
    two, _ = _qmp.allocate("a", lambda: next(ports))
    other, other_path = _qmp.allocate("b", lambda: next(ports))
    assert (one, two, other) == (5001, 5002, 5003)
    assert _qmp.socket_of_port(5001) == str(path)
    assert _qmp.socket_of_port(5004) is None and _qmp.socket_of_port(None) is None
    os.utime(_qmp._entry(5001), (1, 1))
    assert _qmp.port_of_sandbox("a") == 5002 and _qmp.port_of_sandbox("c") is None
    _qmp.release_sandbox("a")
    assert _qmp.port_of_sandbox("a") is None and not path.parent.exists()
    assert other_path.parent.exists()
    _qmp.release(other)
    assert not other_path.parent.exists()


def test_a_failed_allocation_leaves_no_directory(monkeypatch):
    made = []
    create = _qmp.create_socket_path
    monkeypatch.setattr(_qmp, "create_socket_path", lambda: made.append(create()) or made[-1])

    def no_port():
        raise OSError("none left")

    with pytest.raises(OSError, match="none left"):
        _qmp.allocate("a", no_port)
    assert not made[0].parent.exists()


# -- The clients ---------------------------------------------------------------


@pytest.mark.parametrize("by", ["socket", "number", "sandbox"])
async def test_the_transport_speaks_qmp_over_the_socket(vm, by):
    transport = {
        "socket": lambda: QMPTransport(qmp_socket=vm.path),
        "number": lambda: QMPTransport("127.0.0.1", vm.port),
        # What Sandbox builds from RuntimeInfo and from state files.
        "sandbox": lambda: _fallback_transport("localhost", qmp_port=vm.port),
    }[by]()
    await transport.connect()
    # The event before the reply is skipped.
    assert await transport._execute("query-status") == {"return": {"status": "running"}}
    with pytest.raises(RuntimeError, match="QMP error"):
        await transport._execute("bad")
    await transport.send("hotkey", keys=["ctrl", "c"])
    await transport.disconnect()
    assert await asyncio.to_thread(vm.closed.acquire, timeout=5)
    assert vm.commands == [["qmp_capabilities", "query-status", "bad", "send-key"]]


async def test_a_number_on_another_host_is_a_tcp_port(vm, monkeypatch):
    dialled = []

    async def dial(host, port):
        dialled.append((host, port))
        raise ConnectionRefusedError

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(ConnectionRefusedError):
        await _qmp.open_port("192.0.2.1", vm.port)
    assert dialled == [("192.0.2.1", vm.port)] and vm.connections == []


async def test_a_gone_socket_is_an_error_not_a_tcp_connection(monkeypatch):
    port, _ = _qmp.allocate("vm", lambda: _find_free_port())

    async def dial(*_):
        raise AssertionError("fell back to TCP")

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(OSError):
        await _qmp.open_port("localhost", port)
    _qmp.release(port)


def test_the_blocking_client(vm):
    assert _qmp.execute(vm.path, "query-status") == {"return": {"status": "running"}}
    with pytest.raises(RuntimeError, match="QMP error"):
        _qmp.execute(vm.path, "bad", {"x": 1})
    assert vm.connections[1][1] == {"execute": "bad", "arguments": {"x": 1}}
    assert vm.closed.acquire(timeout=5) and vm.closed.acquire(timeout=5)


def test_the_client_inside_wsl(vm, monkeypatch):
    """The source sent to WSL's Python runs on its own, here in this Python."""
    run = subprocess.run

    def wsl(cmd, **kwargs):
        assert cmd[:4] == ["wsl", "--exec", "python3", "-"]
        return run([sys.executable, "-I", *cmd[3:]], **kwargs)

    monkeypatch.setattr(qemu_builder.subprocess, "run", wsl)
    qemu_builder._wsl_qmp(str(vm.path), "send-key", qemu_builder._ENTER)
    assert vm.connections[0][1] == {"execute": "send-key", "arguments": qemu_builder._ENTER}
    with pytest.raises(subprocess.CalledProcessError):
        qemu_builder._wsl_qmp(str(vm.path), "bad")


async def test_without_af_unix_the_client_calls_winsock(vm, monkeypatch):
    """Python on Windows: no AF_UNIX, no open_unix_connection."""
    dialled = []

    def winsock(sock, path):
        dialled.append(path)
        socket.socket.connect(sock, path)

    monkeypatch.setattr(_qmp, "_winsock_connect", winsock)
    monkeypatch.delattr(asyncio, "open_unix_connection")
    af_unix = socket.AF_UNIX
    with monkeypatch.context() as patch:
        patch.delattr(socket, "AF_UNIX")
        if af_unix != 1:
            pytest.skip("AF_UNIX has another value here")
        sock = _qmp.connect(vm.path, timeout=3)
        assert _qmp.exchange(sock, {"execute": "query-status"})["return"]
        reader, writer = await _qmp.open_connection(vm.path)
        assert json.loads(await reader.readline()) == GREETING
        writer.close()
    assert dialled == [str(vm.path)] * 2


def test_the_winsock_address():
    address = _qmp._sockaddr_un("C:\\q")
    assert address == b"\x01\x00C:\\q" + b"\0" * 104 and len(address) == 110
    with pytest.raises(OSError, match="too long"):
        _qmp._sockaddr_un("x" * 108)


# -- The runtime ---------------------------------------------------------------


async def test_ready_check_and_boot_key_use_the_socket(vm, monkeypatch):
    async def no_sleep(_seconds):
        pass

    monkeypatch.setattr(qemu.asyncio, "sleep", no_sleep)
    runtime = QEMUBaremetalRuntime()
    info = RuntimeInfo(host="localhost", api_port=1, name="vm", qmp_port=vm.port)
    assert await runtime.is_ready(info, timeout=5)
    await runtime._send_boot_key(info)
    assert vm.commands[-1] == ["qmp_capabilities", *["send-key"] * 5]


async def test_suspend_finds_the_socket_and_removes_it(vm):
    # Sandbox.create writes no qmp_port for a VM it reaches through cua-spacesd.
    sandbox_state.save("vm", runtime_type="qemu-baremetal", image={}, host="localhost", api_port=1)
    await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
    assert [commands[1] for commands in vm.commands] == ["stop", "savevm", "quit"]
    assert not vm.path.parent.exists() and _qmp.port_of_sandbox("vm") is None
    assert sandbox_state.load("vm")["status"] == "suspended"


@pytest.mark.parametrize("launch", ["start", "resume"])
async def test_a_failed_launch_removes_its_socket(monkeypatch, tmp_path, launch):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    image = Image.from_file(str(disk), os_type="linux")
    launched = []

    def run(cmd, **_):
        launched.append(Path(cmd[cmd.index("-qmp") + 1].split(":")[1].split(",")[0]))
        assert launched[-1].parent.is_dir()
        return subprocess.CompletedProcess(cmd, 1, "", "no such machine")

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr("platform.system", lambda: "Linux")
    monkeypatch.setattr(qemu.subprocess, "run", run)
    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")
    sandbox_state.save(
        "vm",
        runtime_type="qemu-baremetal",
        image={},
        host="localhost",
        api_port=1,
        vnc_display=1,
        disk_path=str(disk),
        qmp_port=4444,
    )
    with pytest.raises(RuntimeError, match="no such machine"):
        await getattr(QEMUBaremetalRuntime(), launch)(image, "vm")
    [path] = launched
    assert not path.parent.exists() and _qmp.port_of_sandbox("vm") is None


QEMU = shutil.which("qemu-system-aarch64") or shutil.which("qemu-system-x86_64")


@pytest.mark.skipif(QEMU is None, reason="QEMU not available")
def test_a_real_qemu_listens_there(monkeypatch):
    """Without a guest: QEMU takes the arguments, commas included, and answers."""
    base = Path(tempfile.mkdtemp(prefix="q,x=y", dir="/tmp"))
    monkeypatch.setattr(_qmp, "_base_dirs", lambda: iter([base]))
    try:
        with _qmp.private_socket() as path:
            args = ["-machine", "none", "-nodefaults", "-display", "none", *_qmp.qmp_args(path)]
            proc = subprocess.Popen([QEMU, *args], stderr=subprocess.PIPE)
            try:
                for _ in range(100):
                    if path.exists() or proc.poll() is not None:
                        break
                    threading.Event().wait(0.1)
                assert "return" in _qmp.execute(path, "query-status")
                assert "return" in _qmp.execute(path, "quit")
                assert proc.wait(timeout=10) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.communicate()
        assert list(base.iterdir()) == []
    finally:
        base.rmdir()
