"""SSH never logs in to a server whose host key it cannot vouch for."""

from __future__ import annotations

import os
import socket
import stat
import threading

import paramiko
import pytest
from cua_sandbox.runtime.base import RuntimeInfo
from cua_sandbox.transport import _ssh
from cua_sandbox.transport._ssh import HostKeyRefused, connect_ssh
from cua_sandbox.transport.ssh import SSHTransport


class Server:
    """An SSH server on loopback that records the passwords it is sent."""

    def __init__(self, *keys: paramiko.PKey):
        self.keys, self.passwords = list(keys), []
        self._sock = socket.create_server(("127.0.0.1", 0))
        self.port = self._sock.getsockname()[1]
        self._sessions: list[paramiko.Transport] = []
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        outer = self

        class Auth(paramiko.ServerInterface):
            def check_auth_password(self, username, password):
                outer.passwords.append(password)
                return paramiko.AUTH_SUCCESSFUL

            def get_allowed_auths(self, username):
                return "password"

        while True:
            try:
                sock, _ = self._sock.accept()
            except OSError:
                return
            session = paramiko.Transport(sock)
            self._sessions.append(session)
            for key in self.keys:
                session.add_server_key(key)
            try:
                session.start_server(event=threading.Event(), server=Auth())
            except (paramiko.SSHException, EOFError):
                pass

    def close(self):
        self._sock.close()
        for session in self._sessions:
            session.close()


@pytest.fixture(scope="module")
def keys():
    return [paramiko.ECDSAKey.generate(), paramiko.ECDSAKey.generate()]


@pytest.fixture(scope="module")
def rsa_key():
    return paramiko.RSAKey.generate(2048)


@pytest.fixture
def server(keys):
    server = Server(keys[0])
    yield server
    server.close()


@pytest.fixture(autouse=True)
def home(tmp_path, monkeypatch):
    """No test reads the user's own known_hosts."""
    monkeypatch.setenv("HOME", str(tmp_path))
    monkeypatch.setenv("USERPROFILE", str(tmp_path))
    return tmp_path


def connect(server, pin, host="127.0.0.1"):
    client = connect_ssh(host, server.port, "admin", "admin", None, pin and str(pin))
    client.close()


def test_the_first_key_is_pinned_and_then_required(server, keys, tmp_path):
    pin = tmp_path / "pin"
    connect(server, pin)
    text = pin.read_text()
    assert text == f"cua-sandbox {keys[0].get_name()} {keys[0].get_base64()}\n"
    if os.name == "posix":
        assert stat.S_IMODE(pin.stat().st_mode) == 0o600
    connect(server, pin)
    assert server.passwords == ["admin", "admin"]

    server.keys = [keys[1]]
    with pytest.raises(HostKeyRefused, match="not the known one"):
        connect(server, pin)
    assert server.passwords == ["admin", "admin"]  # nothing was sent to it
    assert pin.read_text() == text and list(tmp_path.iterdir()) == [pin]


def test_a_key_of_another_type_is_refused(server, rsa_key, tmp_path):
    pin = tmp_path / "pin"
    connect(server, pin)
    server.keys = [rsa_key]
    with pytest.raises(HostKeyRefused, match="not the known one"):
        connect(server, pin)
    assert server.passwords == ["admin"]


def test_a_new_key_type_on_the_server_does_not_break_the_pin(server, keys, rsa_key, tmp_path):
    server.keys = [rsa_key]
    connect(server, tmp_path / "pin")
    server.keys = [keys[0], rsa_key]
    connect(server, tmp_path / "pin")


def test_the_pin_follows_the_vm_to_another_address(server, keys, tmp_path):
    connect(server, tmp_path / "pin")
    moved = Server(keys[0])
    try:
        connect(moved, tmp_path / "pin")
        moved.keys = [keys[1]]
        with pytest.raises(HostKeyRefused):
            connect(moved, tmp_path / "pin")
    finally:
        moved.close()


@pytest.mark.parametrize(
    "text",
    ["", "garbage", "cua-sandbox ssh-ed25519 AAAA", "cua-sandbox ssh-ed25519 !", "other {key}"],
)
def test_a_damaged_pin_is_not_replaced(server, keys, tmp_path, text):
    pin = tmp_path / "pin"
    text = text.replace("{key}", f"{keys[0].get_name()} {keys[0].get_base64()}")
    pin.write_text(text)
    with pytest.raises(HostKeyRefused):
        connect(server, pin)
    assert server.passwords == [] and pin.read_text() == text


def test_two_first_connections_agree_on_one_key(keys, tmp_path):
    pin = tmp_path / "pin"
    _ssh._write_pin(pin, keys[0])
    _ssh._write_pin(pin, keys[0])
    with pytest.raises(HostKeyRefused, match="just pinned"):
        _ssh._write_pin(pin, keys[1])
    assert _ssh._read_pin(pin) == keys[0] and list(tmp_path.iterdir()) == [pin]


def test_without_a_pin_file_the_server_has_to_be_known(server, keys, home):
    with pytest.raises(HostKeyRefused, match="is not known"):
        connect(server, None)
    known = home / ".ssh" / "known_hosts"
    known.parent.mkdir()
    entry = f"[127.0.0.1]:{server.port} {keys[0].get_name()} "
    known.write_text(f"{entry}{keys[1].get_base64()}\n")
    with pytest.raises(HostKeyRefused, match="not the known one"):
        connect(server, None)
    assert server.passwords == []
    known.write_text(f"{entry}{keys[0].get_base64()}\n")
    connect(server, None)
    assert server.passwords == ["admin"]


def test_a_remote_server_is_never_pinned_on_first_use(server, tmp_path, monkeypatch):
    monkeypatch.setattr(_ssh, "_is_local", lambda host: False)
    with pytest.raises(HostKeyRefused, match="only a local VM"):
        connect(server, tmp_path / "pin")
    assert server.passwords == [] and list(tmp_path.iterdir()) == []


@pytest.mark.parametrize(
    ("host", "local"),
    [
        ("localhost", True),
        ("127.0.0.1", True),
        ("::1", True),
        ("192.168.64.2", True),
        ("fe80::1%en0", True),
        ("::ffff:127.0.0.1", True),
        ("::ffff:192.168.64.2", True),
        ("::ffff:8.8.8.8", False),
        ("8.8.8.8", False),
        ("2606:4700::1111", False),
        ("vm.example.com", False),
        ("localhost.example.com", False),
    ],
)
def test_what_counts_as_a_local_vm(host, local):
    assert _ssh._is_local(host) is local


@pytest.mark.timeout(10)
def test_read_pin_refuses_non_regular_files(keys, tmp_path):
    directory = tmp_path / "dir-pin"
    directory.mkdir()
    with pytest.raises(HostKeyRefused):
        _ssh._read_pin(directory)

    if os.name == "posix":
        real = tmp_path / "real"
        _ssh._write_pin(real, keys[0])
        link = tmp_path / "link"
        link.symlink_to(real)
        with pytest.raises(HostKeyRefused):
            _ssh._read_pin(link)

        dangling = tmp_path / "dangling"
        dangling.symlink_to(tmp_path / "missing")
        with pytest.raises(HostKeyRefused):
            _ssh._read_pin(dangling)

        fifo = tmp_path / "fifo"
        os.mkfifo(fifo)
        with pytest.raises(HostKeyRefused):
            _ssh._read_pin(fifo)


def test_write_pin_fsyncs_parent_dir_only_after_link(keys, tmp_path, monkeypatch):
    synced = []
    monkeypatch.setattr(_ssh, "_fsync_dir", synced.append)
    pin = tmp_path / "pin"
    _ssh._write_pin(pin, keys[0])
    assert synced == [tmp_path]
    _ssh._write_pin(pin, keys[0])
    assert synced == [tmp_path]


async def test_the_transport_uses_the_pin(server, keys, tmp_path):
    pin = tmp_path / "pin"
    for _ in range(2):
        transport = SSHTransport("127.0.0.1", server.port, host_key_file=str(pin))
        await transport.connect()
        await transport.disconnect()
    server.keys = [keys[1]]
    transport = SSHTransport("127.0.0.1", server.port, host_key_file=str(pin))
    with pytest.raises(HostKeyRefused):
        await transport.connect()
    with pytest.raises(RuntimeError, match="not connected"):
        await transport.send("shell", command="true")


async def test_a_sandbox_hands_the_vms_pin_to_its_transport(monkeypatch, tmp_path):
    """The whole path from the runtime's RuntimeInfo to the SSH connection."""
    from cua_sandbox import Image, Sandbox
    from cua_sandbox.runtime.tart import TartRuntime
    from cua_sandbox.transport import vncssh

    class Stop(Exception):
        pass

    seen = []

    def connect(*args):
        seen.append(args)
        raise Stop

    async def start(self, image, name, **_):
        return RuntimeInfo(
            host="192.168.64.2",
            api_port=22,
            ssh_port=22,
            vnc_port=5900,
            ssh_host_key_file=str(tmp_path / "pin"),
        )

    async def ready(self, info, timeout=120):
        return True

    monkeypatch.setattr(TartRuntime, "start", start)
    monkeypatch.setattr(TartRuntime, "is_ready", ready)
    monkeypatch.setattr(vncssh, "connect_ssh", connect)
    image = Image.from_registry("ghcr.io/cirruslabs/macos-tahoe-base:latest")
    with pytest.raises(Stop):
        await Sandbox.create(image, local=True, runtime=TartRuntime(), name="dev")
    assert seen == [("192.168.64.2", 22, "admin", "admin", None, str(tmp_path / "pin"))]
