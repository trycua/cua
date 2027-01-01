"""QMP over a private UNIX socket: where it is, who removes it, and the clients."""

from __future__ import annotations

import asyncio
import ctypes
import json
import os
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import suppress
from pathlib import Path
from types import SimpleNamespace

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

from ._disks import fake_qemu_img_create, qcow2

pytestmark = pytest.mark.skipif(not hasattr(socket, "AF_UNIX"), reason="needs AF_UNIX")

GREETING = {"QMP": {"version": {}, "capabilities": []}}
#: The base directory of last resort, as the kernel names it (macOS: /private/tmp).
TMP = Path("/tmp").resolve()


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
            # A client that leaves with unread data resets the connection.
            with suppress(ConnectionError), conn, conn.makefile("rwb") as stream:

                def send(message: dict, *, echo_id: dict | None = None) -> None:
                    # QEMU repeats the id of every command it could parse.
                    if echo_id is not None and "id" in echo_id:
                        message = {**message, "id": echo_id["id"]}
                    stream.write(json.dumps(message).encode() + b"\r\n")
                    stream.flush()

                send(GREETING)
                while line := stream.readline():
                    requests.append(json.loads(line))
                    request = requests[-1]
                    command = request["execute"]
                    if len(requests) == 1 and command != "qmp_capabilities":
                        send(
                            {"error": {"class": "CommandNotFound", "desc": "negotiate first"}},
                            echo_id=request,
                        )
                    elif command == "bad":
                        send({"error": {"class": "GenericError", "desc": "no"}}, echo_id=request)
                    else:
                        if command == "query-status":
                            send({"event": "RESUME"})
                        send(
                            {"return": {"status": "running"} if command == "query-status" else {}},
                            echo_id=request,
                        )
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
    home = Path(tempfile.mkdtemp(dir=TMP))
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
    assert path.parent.parent == TMP
    _check_private(path)
    _qmp.remove_socket(path)
    assert list(long.iterdir()) == []


@pytest.mark.parametrize("spare", [0, 1])
def test_the_length_limit_is_exact(monkeypatch, spare):
    base = TMP / ("x" * (103 - _qmp._SUFFIX_BYTES - len(f"{TMP}/") + spare))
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


@pytest.fixture
def private():
    """A socket path in a private directory, removed whatever a test put there."""
    path = _qmp.create_socket_path()
    yield path
    shutil.rmtree(path.parent, ignore_errors=True)


def _bind(path: Path) -> None:
    with socket.socket(socket.AF_UNIX) as sock:
        sock.bind(str(path))


def test_removal_does_not_follow_a_symlinked_directory(private, tmp_path):
    _bind(private)
    link = tmp_path / "cua-qmp-abcdefgh"
    link.symlink_to(private.parent)
    with pytest.raises(ValueError, match="not a directory"):
        _qmp.remove_socket(link / "qmp.sock")
    assert private.is_socket() and link.is_symlink()


@pytest.mark.parametrize("kind", ["file", "symlink", "directory"])
def test_only_sockets_are_removed(private, tmp_path, kind):
    target = tmp_path / "precious"
    target.write_text("keep")
    if kind == "file":
        private.write_text("keep")
    elif kind == "symlink":
        private.symlink_to(target)
    else:
        private.mkdir()
    with pytest.raises(ValueError, match="not a socket"):
        _qmp.remove_socket(private)
    assert os.path.lexists(private) and target.read_text() == "keep"


@pytest.mark.parametrize("wrong", ["mode", "owner"])
def test_a_socket_in_a_directory_that_is_not_private_is_kept(private, monkeypatch, wrong):
    _bind(private)
    if wrong == "mode":
        private.parent.chmod(0o755)
    else:
        uid = os.getuid()
        monkeypatch.setattr(os, "getuid", lambda: uid + 1)
    with pytest.raises(ValueError, match="not a private directory"):
        _qmp.remove_socket(private)
    assert private.is_socket()


def _info(kind: int, tag: int = 0) -> SimpleNamespace:
    return SimpleNamespace(st_mode=kind, st_reparse_tag=tag)


def test_windows_removal_refuses_links_but_not_sockets(private, tmp_path):
    """Windows' UNIX sockets are reparse points themselves; junctions and symlinks lead elsewhere."""
    assert not _qmp._is_link(_info(stat.S_IFREG, 0x80000023))  # IO_REPARSE_TAG_AF_UNIX
    assert _qmp._is_link(_info(stat.S_IFDIR, 0xA0000003))  # IO_REPARSE_TAG_MOUNT_POINT
    assert _qmp._is_link(_info(stat.S_IFLNK, 0xA000000C))  # IO_REPARSE_TAG_SYMLINK
    link = tmp_path / "cua-qmp-abcdefgh"
    link.symlink_to(private.parent)
    private.symlink_to(tmp_path / "x")
    for path in (link / "qmp.sock", private):
        with pytest.raises(ValueError):
            _qmp._unlink_socket_windows(path)
    private.unlink()
    _bind(private)
    _qmp._unlink_socket_windows(private)
    assert not os.path.lexists(private)


@pytest.mark.parametrize(
    ("mode", "owner", "safe"),
    [
        (0o700, "me", True),
        (0o755, "me", True),
        (0o775, "me", False),
        (0o1777, "me", False),
        (0o1777, "root", True),
        (0o777, "root", False),
        (0o755, "other", False),
        (0o1777, "other", False),
    ],
)
def test_which_base_directories_are_safe(monkeypatch, mode, owner, safe):
    uids = {"me": os.getuid(), "root": 0, "other": os.getuid() + 1}
    if os.getuid() == 0 and owner != "other":
        pytest.skip("this user is root")
    info = SimpleNamespace(st_mode=stat.S_IFDIR | mode, st_uid=uids[owner])
    monkeypatch.setattr(Path, "lstat", lambda self: info)
    assert _qmp._is_safe_base(Path("/base")) is safe


def test_an_unsafe_base_directory_is_skipped(monkeypatch, tmp_path):
    unsafe = tmp_path / "run"
    unsafe.mkdir()
    unsafe.chmod(0o777)
    link = tmp_path / "link"
    link.symlink_to(unsafe)
    loop = tmp_path / "loop"
    loop.symlink_to(loop)
    monkeypatch.setattr(_qmp, "_SUFFIX_BYTES", -1000)  # tmp_path is long on macOS
    monkeypatch.setattr(_qmp, "_base_dirs", lambda: iter([unsafe, link, loop, Path("/tmp")]))
    path = _qmp.create_socket_path()
    assert path.parent.parent == TMP and list(unsafe.iterdir()) == []
    _qmp.remove_socket(path)


@pytest.mark.parametrize("failure", ["lstat", "longer"])
def test_a_failure_after_mkdtemp_tries_the_next_base(monkeypatch, tmp_path, failure):
    made = []
    mkdtemp, is_private = tempfile.mkdtemp, _qmp._is_private

    def longer(prefix, dir):
        name = prefix + "x" * (100 if failure == "longer" and not made else 8)
        made.append(Path(mkdtemp(prefix=name, dir=dir)))
        return str(made[-1])

    def checked(directory):
        if failure == "lstat" and directory == made[0]:
            raise PermissionError("no")
        return is_private(directory)

    monkeypatch.setattr(_qmp.tempfile, "mkdtemp", longer)
    monkeypatch.setattr(_qmp, "_is_private", checked)
    monkeypatch.setattr(_qmp, "_base_dirs", lambda: iter([TMP, TMP]))
    path = _qmp.create_socket_path()
    assert path.parent == made[1] and not made[0].exists()
    _qmp.remove_socket(path)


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


def test_entries_are_private_whatever_the_umask():
    before = os.umask(0)
    try:
        port, _ = _qmp.allocate("a", lambda: 5001)
    finally:
        os.umask(before)
    assert stat.S_IMODE(_qmp._entry(port).lstat().st_mode) == 0o600
    assert stat.S_IMODE(_qmp._registry().lstat().st_mode) == 0o700
    _qmp.release(port)


@pytest.mark.parametrize("tampered", ["symlink", "mode", "owner"])
async def test_a_registry_others_could_write_is_refused(monkeypatch, tmp_path, tampered):
    port, path = _qmp.allocate("a", lambda: 5001)
    registry = _qmp._registry()
    if tampered == "symlink":
        registry.rename(tmp_path / "moved")
        registry.symlink_to(tmp_path / "moved")
    elif tampered == "mode":
        registry.chmod(0o777)
    created = []
    create = _qmp.create_socket_path
    monkeypatch.setattr(_qmp, "create_socket_path", lambda: created.append(create()) or created[-1])
    with monkeypatch.context() as patch:
        if tampered == "owner":
            is_private = _qmp._is_private_dir
            ino = registry.lstat().st_ino
            patch.setattr(
                _qmp, "_is_private_dir", lambda info: info.st_ino != ino and is_private(info)
            )
        with pytest.raises(ConnectionError, match="not a private directory"):
            _qmp.allocate("b", lambda: 5002)
        with pytest.raises(ConnectionError, match="not a private directory"):
            await _qmp.open_port("localhost", port)
        _qmp.release(port)  # neither raises nor trusts what is there
        _qmp.release_sandbox("a")
    assert not created[0].parent.exists() and path.parent.exists()
    _qmp.remove_socket(path)


def test_allocation_gives_up_on_numbers_that_are_all_taken():
    port, _ = _qmp.allocate("a", lambda: 5001)
    tried = []
    with pytest.raises(RuntimeError, match="No free number"):
        _qmp.allocate("b", lambda: tried.append(5001) or 5001)
    assert len(tried) == 64
    _qmp.release(port)


POISON = {
    "elsewhere": '{"name": "vm", "socket": "/etc/passwd"}',
    "nul": '{"name": "vm", "socket": "/tmp/cua-qmp-abcdefgh\\u0000/qmp.sock"}',
    "relative": '{"name": "vm", "socket": "cua-qmp-abcdefgh/qmp.sock"}',
    "number": '{"name": "vm", "socket": 7}',
    "not json": "{",
    "not a dict": "[]",
}


@pytest.mark.parametrize("poison", [*POISON, "symlink", "not a socket"])
async def test_a_poisoned_entry_is_never_dialled_and_can_be_released(
    monkeypatch, private, tmp_path, poison
):
    port, path = _qmp.allocate("vm", lambda: 5001)
    _qmp.remove_socket(path)
    entry = _qmp._entry(port)
    target = tmp_path / "target.json"
    target.write_text(json.dumps({"name": "vm", "socket": str(private)}))
    if poison == "symlink":
        entry.unlink()
        entry.symlink_to(target)
    elif poison == "not a socket":
        private.write_text("keep")
        entry.write_text(target.read_text())
    else:
        entry.write_text(POISON[poison])

    async def dial(*_, **__):
        raise AssertionError("fell back to TCP")

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(OSError):
        await _qmp.open_port("localhost", port)
    if poison in ("elsewhere", "nul", "relative", "number", "not a socket"):
        _qmp.release_sandbox("vm")  # what stop() and suspend() call
    else:
        _qmp.release(port)
    assert not os.path.lexists(entry) and target.exists() and private.parent.is_dir()
    assert poison != "not a socket" or private.read_text() == "keep"


def test_an_entry_released_meanwhile_is_not_the_latest(monkeypatch):
    _qmp.allocate("a", lambda: 5001)
    _qmp.allocate("a", lambda: 5002)
    ports = _qmp._ports("a")
    _qmp.release(5002)
    monkeypatch.setattr(_qmp, "_ports", lambda name: ports)
    assert _qmp.port_of_sandbox("a") == 5001
    _qmp.release(5001)
    assert _qmp.port_of_sandbox("a") is None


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
    assert (await transport._execute("query-status"))["return"] == {"status": "running"}
    with pytest.raises(RuntimeError, match="QMP error"):
        await transport._execute("bad")
    await transport.send("hotkey", keys=["ctrl", "c"])
    await transport.disconnect()
    assert await asyncio.to_thread(vm.closed.acquire, timeout=5)
    assert vm.commands == [["qmp_capabilities", "query-status", "bad", "send-key"]]


async def test_a_number_on_another_host_is_a_tcp_port_when_the_caller_names_it(vm, monkeypatch):
    dialled = []

    async def dial(host, port):
        dialled.append((host, port))
        raise ConnectionRefusedError

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(ConnectionError, match="another host"):
        await _qmp.open_port("192.0.2.1", vm.port)
    with pytest.raises(ConnectionError, match="another host"):
        await qemu._qmp_command("192.0.2.1", vm.port, "quit")
    assert dialled == []
    with pytest.raises(ConnectionRefusedError):
        await QMPTransport("192.0.2.1", vm.port).connect()
    assert dialled == [("192.0.2.1", vm.port)] and vm.connections == []


async def test_a_gone_socket_is_an_error_not_a_tcp_connection(monkeypatch):
    port, _ = _qmp.allocate("vm", lambda: _find_free_port())

    async def dial(*_):
        raise AssertionError("fell back to TCP")

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(OSError):
        await _qmp.open_port("localhost", port)
    _qmp.release(port)


async def test_loopback_in_any_case_is_this_host(vm):
    reader, writer = await _qmp.open_port("LOCALHOST", vm.port)
    assert json.loads(await reader.readline()) == GREETING
    writer.close()
    transport = QMPTransport("LocalHost", vm.port)
    assert transport._socket == str(vm.path)


async def test_a_transport_of_a_stopped_vm_does_not_dial_its_number(vm, monkeypatch):
    transport = QMPTransport("localhost", vm.port)
    vm.close()
    _qmp.release(vm.port)
    monkeypatch.setattr(asyncio, "open_connection", None)
    with pytest.raises(FileNotFoundError):
        await transport.connect()


class Stranger:
    """A TCP or UNIX server that is not QEMU; ``received`` is what clients sent it."""

    def __init__(self, says: bytes, path: Path | None = None) -> None:
        self.received: list[bytes] = []
        self.closed = threading.Semaphore(0)
        self._says = says
        self._listener = socket.socket(socket.AF_UNIX if path else socket.AF_INET)
        self._listener.bind(str(path) if path else ("127.0.0.1", 0))
        self._listener.listen(4)
        self.port = 0 if path else self._listener.getsockname()[1]
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        while True:
            try:
                conn, _ = self._listener.accept()
            except OSError:
                return
            with conn:
                conn.settimeout(5)
                conn.sendall(self._says)
                data = b""
                try:
                    while chunk := conn.recv(4096):
                        data += chunk
                except ConnectionError:
                    pass
            self.received.append(data)
            self.closed.release()

    def close(self) -> None:
        self._listener.close()


@pytest.mark.parametrize(
    "says",
    [b"SSH-2.0-OpenSSH_9.9\r\n", b'{"event": "X"}\n', b'["QMP"]\n', b'"QMP"\n', b"\xff\n"],
)
@pytest.mark.parametrize("client", ["command", "transport", "boot key", "ready", "blocking"])
async def test_a_peer_without_a_greeting_receives_nothing(monkeypatch, private, says, client):
    stranger = Stranger(says, private if client == "blocking" else None)

    async def no_sleep(_seconds):
        pass

    info = RuntimeInfo(host="localhost", api_port=1, name="vm", qmp_port=stranger.port)
    # The boot key goes on trying; one connection is enough here.
    monkeypatch.setattr(qemu, "range", lambda _: [0], raising=False)
    monkeypatch.setattr(qemu.asyncio, "sleep", no_sleep)
    try:
        if client == "command":
            with pytest.raises(ConnectionError, match="greeting"):
                await qemu._qmp_command("127.0.0.1", stranger.port, "quit")
        elif client == "transport":
            transport = QMPTransport("127.0.0.1", stranger.port)
            with pytest.raises(ConnectionError, match="greeting"):
                await transport.connect()
            assert transport._writer is None
        elif client == "boot key":
            await QEMUBaremetalRuntime()._send_boot_key(info)
        elif client == "ready":
            with pytest.raises(TimeoutError):
                await QEMUBaremetalRuntime()._is_ready_qmp(info, timeout=0.01)
        else:
            with pytest.raises(ConnectionError, match="greeting"):
                _qmp.execute(private, "quit")
        assert await asyncio.to_thread(stranger.closed.acquire, timeout=5)
    finally:
        stranger.close()
    assert set(stranger.received) == {b""}


async def test_a_qemu_of_an_older_release_is_reached_over_loopback_tcp():
    stranger = Stranger(json.dumps(GREETING).encode() + b"\r\n" + b'{"return": {}}\r\n' * 2)
    try:
        assert await qemu._qmp_command("localhost", stranger.port, "stop") == {"return": {}}
        assert await asyncio.to_thread(stranger.closed.acquire, timeout=5)
    finally:
        stranger.close()
    assert b'"stop"' in stranger.received[0]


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
    assert vm.connections[1][1] == {"execute": "bad"}


def test_the_client_inside_wsl_wants_a_greeting(private, monkeypatch):
    run = subprocess.run
    monkeypatch.setattr(
        qemu_builder.subprocess,
        "run",
        lambda cmd, **kwargs: run([sys.executable, "-I", *cmd[3:]], **kwargs),
    )
    stranger = Stranger(b"hello\n", private)
    try:
        with pytest.raises(subprocess.CalledProcessError) as failed:
            qemu_builder._wsl_qmp(str(private), "quit")
        assert "no QMP greeting" in failed.value.stderr
        assert stranger.closed.acquire(timeout=5)
    finally:
        stranger.close()
    assert stranger.received == [b""]


@pytest.mark.parametrize(
    "printed",
    [
        "",
        "/",
        "/tmp/cua-qmp-abcdefg",
        "/tmp/cua-qmp-abcdefghi",
        "/tmp/cua-qmp-abcdef/x",
        "/tmp/cua-qmp-../../ho",
        "/tmp/cua-qmp-abcdefgh\n/home",
        "warning\n/tmp/cua-qmp-abcdefgh",
    ],
)
def test_what_mktemp_prints_in_wsl_is_checked(monkeypatch, printed):
    ran = []
    monkeypatch.setattr(qemu_builder, "_wsl", lambda args: ran.append(args) or f"{printed}\n")
    with pytest.raises(RuntimeError, match="in WSL"):
        with qemu_builder._wsl_qmp_socket():
            raise AssertionError("used")
    assert [args[0] for args in ran] == ["mktemp"]


def test_the_socket_directory_in_wsl_is_removed(monkeypatch):
    ran = []
    made = "/tmp/cua-qmp-aB3dE6gH"
    monkeypatch.setattr(qemu_builder, "_wsl", lambda args: ran.append(args) or f"{made}\n")
    with qemu_builder._wsl_qmp_socket() as path:
        assert path == f"{made}/qmp.sock"
    assert ran[1:] == [["rm", "-f", "--", path], ["rmdir", "--", made]]


async def test_without_af_unix_the_client_calls_winsock(vm, monkeypatch):
    """Python on Windows: no AF_UNIX."""
    dialled = []

    def winsock(sock, path):
        dialled.append(path)
        socket.socket.connect(sock, path)

    monkeypatch.setattr(_qmp, "_winsock_connect", winsock)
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


class FakeSocket:
    """Records calls in order; ``error`` is its SO_ERROR."""

    def __init__(self, error: int = 0) -> None:
        self.calls: list[tuple] = []
        self.error = error

    def __getattr__(self, name):
        def call(*args):
            self.calls.append((name, *args))
            return self.error if name == "getsockopt" else 7

        return call


@pytest.fixture
def fake_socket(monkeypatch):
    sock = FakeSocket()
    monkeypatch.setattr(_qmp.socket, "socket", lambda *_: sock)
    return sock


def test_the_timeout_covers_connecting(fake_socket, monkeypatch):
    _qmp.connect("/q", timeout=3)
    assert fake_socket.calls == [("settimeout", 3), ("connect", "/q")]


@pytest.mark.parametrize("outcome", ["at once", "later", "timeout", "refused", "interrupt"])
def test_winsock_connects_within_the_timeout(fake_socket, monkeypatch, outcome):
    def dial(sock, path):
        sock.calls.append(("dial", path))
        if outcome == "interrupt":
            raise KeyboardInterrupt
        if outcome != "at once":
            raise BlockingIOError(10035, "WSAEWOULDBLOCK")

    def select(readable, writable, failed, timeout):
        assert (readable, writable, failed, timeout) == ([], [fake_socket], [fake_socket], 3)
        return {
            "later": ([], [fake_socket], []),
            "timeout": ([], [], []),
            "refused": ([], [], [fake_socket]),
        }[outcome]

    fake_socket.error = 10061 if outcome == "refused" else 0
    monkeypatch.delattr(socket, "AF_UNIX")
    monkeypatch.setattr(_qmp, "_winsock_connect", dial)
    monkeypatch.setattr(_qmp.select, "select", select)
    raised = {"timeout": TimeoutError, "refused": ConnectionError, "interrupt": KeyboardInterrupt}
    if outcome in raised:
        with pytest.raises(raised[outcome]):
            _qmp.connect("/q", timeout=3)
        assert fake_socket.calls[-1] == ("close",)
    else:
        _qmp.connect("/q", timeout=3)
        assert fake_socket.calls[-1] == ("settimeout", 3)
    assert fake_socket.calls[:2] == [("setblocking", False), ("dial", "/q")]


def test_the_winsock_call(fake_socket, monkeypatch):
    def connect(*args):
        connect.args = args
        return connect.result

    monkeypatch.setattr(ctypes, "WinDLL", lambda *_, **__: SimpleNamespace(connect=connect), False)
    monkeypatch.setattr(ctypes, "get_last_error", lambda: 10035, False)
    monkeypatch.setattr(ctypes, "WinError", lambda code: BlockingIOError(code, ""), False)
    connect.result = 0
    _qmp._winsock_connect(fake_socket, "C:\\q")
    assert connect.args == (7, _qmp._sockaddr_un("C:\\q"), 110)
    assert connect.argtypes == [ctypes.c_size_t, ctypes.c_void_p, ctypes.c_int]
    assert connect.restype is ctypes.c_int
    connect.result = -1
    with pytest.raises(BlockingIOError):
        _qmp._winsock_connect(fake_socket, "C:\\q")


@pytest.mark.parametrize("failure", [OSError("no"), asyncio.CancelledError()])
async def test_a_failed_connection_closes_its_socket(vm, monkeypatch, failure):
    dialled = []
    connect = _qmp.connect
    monkeypatch.setattr(
        _qmp, "connect", lambda *args: dialled.append(connect(*args)) or dialled[-1]
    )

    async def fail(**_):
        raise failure

    monkeypatch.setattr(asyncio, "open_connection", fail)
    with pytest.raises(type(failure)):
        await _qmp.open_connection(vm.path)
    assert dialled[0].fileno() == -1


async def test_a_slow_connect_blocks_nothing_and_is_closed_when_cancelled(vm, monkeypatch):
    dialled = []
    connect = _qmp.connect
    started, go = threading.Event(), threading.Event()

    def slow(*args):
        started.set()
        assert go.wait(5)
        dialled.append(connect(*args))
        return dialled[-1]

    monkeypatch.setattr(_qmp, "connect", slow)
    task = asyncio.create_task(_qmp.open_connection(vm.path))
    assert await asyncio.to_thread(started.wait, 5)  # this loop still runs
    task.cancel()
    with pytest.raises(asyncio.CancelledError):
        await task
    go.set()
    deadline = time.monotonic() + 5
    while not (dialled and dialled[0].fileno() == -1) and time.monotonic() < deadline:
        await asyncio.sleep(0.01)
    assert dialled[0].fileno() == -1


def test_the_winsock_address():
    address = _qmp._sockaddr_un("C:\\q")
    assert address == b"\x01\x00C:\\q" + b"\0" * 104 and len(address) == 110
    with pytest.raises(OSError, match="too long"):
        _qmp._sockaddr_un("x" * 108)
    with pytest.raises(OSError, match="NUL"):
        _qmp._sockaddr_un("C:\\q\0.sock")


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


@pytest.fixture
def saves(monkeypatch):
    """suspend() without the snapshot itself, which test_qemu_suspend.py covers."""

    async def nothing(*_args):
        return []

    monkeypatch.setattr(qemu, "_query_block", nothing)
    monkeypatch.setattr(qemu, "_snapshot_nodes", lambda blocks: ["disk"])
    monkeypatch.setattr(qemu, "_save_snapshot", nothing)


async def test_suspend_finds_the_socket_and_removes_it(vm, saves):
    # Sandbox.create writes no qmp_port for a VM it reaches through cua-spacesd.
    sandbox_state.save("vm", runtime_type="qemu-baremetal", image={}, host="localhost", api_port=1)
    await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
    assert vm.commands == [["qmp_capabilities", "query-status", "stop", "quit"]]
    assert not vm.path.parent.exists() and _qmp.port_of_sandbox("vm") is None
    state = sandbox_state.load("vm")
    assert state["status"] == "suspended" and state["qmp_port"] is None


@pytest.mark.parametrize("status", ["suspended", "stopped", "running", None])
async def test_suspend_never_guesses_a_tcp_port(monkeypatch, status):
    """No socket of ours, and no running VM of an older release: nothing to dial."""
    if status:
        sandbox_state.save(
            "vm",
            runtime_type="qemu-baremetal",
            image={},
            host="localhost",
            api_port=1,
            status=status,
            qmp_port=None if status == "running" else 4444,
        )

    async def dial(*_, **__):
        raise AssertionError("dialled")

    monkeypatch.setattr(asyncio, "open_connection", dial)
    with pytest.raises(RuntimeError, match="no running QEMU"):
        await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")


async def test_suspend_reaches_a_running_vm_of_an_older_release(saves):
    stranger = Stranger(json.dumps(GREETING).encode() + b"\r\n" + b'{"return": {}}\r\n' * 4)
    sandbox_state.save(
        "vm",
        runtime_type="qemu-baremetal",
        image={},
        host="localhost",
        api_port=1,
        qmp_port=stranger.port,
    )
    try:
        await QEMUBaremetalRuntime(use_sdk=False).suspend("vm")
        assert await asyncio.to_thread(stranger.closed.acquire, timeout=5)
    finally:
        stranger.close()
    sent = [json.loads(line)["execute"] for line in stranger.received[0].splitlines()]
    assert sent == ["qmp_capabilities", "query-status", "stop", "quit"]
    assert sandbox_state.load("vm")["qmp_port"] is None


@pytest.mark.parametrize("launch", ["start", "resume"])
async def test_a_failed_launch_removes_its_socket(monkeypatch, tmp_path, launch):
    disk = tmp_path / "disk.qcow2"
    disk.write_bytes(qcow2())
    image = Image.from_file(str(disk), os_type="linux")
    launched = []

    def run(cmd, **_):
        if "create" in cmd:
            fake_qemu_img_create(cmd)
            return subprocess.CompletedProcess(cmd, 0, "", "")
        launched.append(Path(cmd[cmd.index("-qmp") + 1].split(":")[1].split(",")[0]))
        assert launched[-1].parent.is_dir()
        return subprocess.CompletedProcess(cmd, 1, "", "no such machine")

    monkeypatch.setenv("CUA_SANDBOX_LEGACY_QEMU", "1")
    monkeypatch.setattr("platform.system", lambda: "Linux")
    monkeypatch.setattr(qemu.subprocess, "run", run)
    monkeypatch.setattr("cua_sandbox.builder.overlay._qemu_img", lambda: "qemu-img")
    monkeypatch.setattr(QEMUBaremetalRuntime, "_qemu_bin", lambda self: "qemu-system-x86_64")
    if launch == "resume":
        sandbox_state.save(
            "vm",
            runtime_type="qemu-baremetal",
            image={},
            host="localhost",
            api_port=1,
            vnc_display=1,
            disk_path=str(disk),
            status="suspended",
        )
    with pytest.raises(RuntimeError, match="no such machine"):
        await getattr(QEMUBaremetalRuntime(), launch)(image, "vm")
    [path] = launched
    assert not path.parent.exists() and _qmp.port_of_sandbox("vm") is None
    if launch == "resume":  # it can be tried again
        assert sandbox_state.load("vm")["status"] == "suspended"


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
