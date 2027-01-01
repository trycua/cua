"""SSH port forwarding, against a real SSH server on loopback."""

from __future__ import annotations

import asyncio
import errno
import hashlib
import os
import queue
import socket
import threading
import time

import paramiko
import pytest
from cua_sandbox.transport import ssh
from cua_sandbox.transport.ssh import SSHTransport, _SSHTunnel

pytestmark = pytest.mark.timeout(60)

ACCEPT_TIMEOUT = 0.02
REFUSED_PORT = 1
UNANSWERED_PORT = 2


class Server(paramiko.ServerInterface):
    """Accepts one session and hands the test the far end of each forward."""

    def __init__(self) -> None:
        self.requests: list[tuple] = []
        self.release = threading.Event()  # lets UNANSWERED_PORT get its answer
        self._listener = socket.create_server(("127.0.0.1", 0))
        self.port = self._listener.getsockname()[1]
        self.session: paramiko.Transport | None = None
        self._ready = threading.Event()
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        sock, _ = self._listener.accept()
        self.session = paramiko.Transport(sock)
        self.session.add_server_key(paramiko.ECDSAKey.generate())
        self.session.start_server(server=self)
        self._ready.set()

    def check_auth_password(self, username, password):
        return paramiko.AUTH_SUCCESSFUL

    def check_channel_direct_tcpip_request(self, chanid, origin, destination):
        self.requests.append(destination)
        if destination[1] == REFUSED_PORT:
            return paramiko.OPEN_FAILED_CONNECT_FAILED
        if destination[1] == UNANSWERED_PORT:
            self.release.wait(30)
        return paramiko.OPEN_SUCCEEDED

    def accept(self) -> paramiko.Channel:
        assert self._ready.wait(10)
        channel = self.session.accept(10)
        assert channel is not None
        channel.settimeout(20)
        return channel

    def close(self) -> None:
        self.release.set()
        self._listener.close()
        if self.session:
            self.session.close()


@pytest.fixture
def server():
    server = Server()
    yield server
    server.close()


@pytest.fixture
async def transport(server, tmp_path):
    transport = SSHTransport("127.0.0.1", server.port, host_key_file=str(tmp_path / "pin"))
    await transport.connect()
    yield transport
    server.release.set()
    await transport.disconnect()


@pytest.fixture
def tunnel(transport):
    tunnel = _SSHTunnel.start(transport._client, "localhost", 8080, ACCEPT_TIMEOUT)
    yield tunnel
    tunnel.stop()


def connect(port: int, rcvbuf: int | None = None) -> socket.socket:
    sock = socket.socket()
    if rcvbuf:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, rcvbuf)
    sock.settimeout(20)
    sock.connect(("127.0.0.1", port))
    return sock


def read_all(stream) -> bytes:
    data = bytearray()
    while chunk := stream.recv(65536):
        data += chunk
    return bytes(data)


def in_thread(function, *args) -> "queue.Queue":
    """Run ``function`` in a thread; its result or exception is put in the queue."""
    result: queue.Queue = queue.Queue()

    def run():
        try:
            result.put(function(*args))
        except Exception as exc:
            result.put(exc)

    threading.Thread(target=run, daemon=True).start()
    return result


def wait_until(condition) -> None:
    deadline = time.monotonic() + 10
    while not condition():
        assert time.monotonic() < deadline, "condition was not met in time"
        time.sleep(0.005)


def tunnel_threads(tunnel) -> list[str]:
    prefix = f"ssh-tunnel-{tunnel.local_port}"
    return [t.name for t in threading.enumerate() if t.name.startswith(prefix)]


def assert_round_trip(server, port) -> None:
    with connect(port) as client:
        client.sendall(b"ping")
        channel = server.accept()
        assert channel.recv(4) == b"ping"
        channel.sendall(b"pong")
        assert client.recv(4) == b"pong"


async def test_an_idle_tunnel_keeps_accepting(server, tunnel):
    for _ in range(3):
        time.sleep(ACCEPT_TIMEOUT * 5)
        assert_round_trip(server, tunnel.local_port)
    assert set(server.requests) == {("localhost", 8080)}


async def test_the_default_accept_timeout_does_not_end_the_tunnel(server, transport):
    info = await transport.forward_tunnel(8080)
    await asyncio.sleep(1.6)  # it used to die after one second
    await asyncio.to_thread(assert_round_trip, server, info.port)


async def test_a_failed_accept_does_not_end_the_tunnel(server, tunnel, monkeypatch):
    real = tunnel._listener
    failures = [ConnectionAbortedError(errno.ECONNABORTED, "aborted"), OSError(errno.EMFILE, "x")]

    class Flaky:
        def accept(self):
            if failures:
                raise failures.pop()
            return real.accept()

        def fileno(self):
            return real.fileno()

    monkeypatch.setattr(tunnel, "_listener", Flaky())
    wait_until(lambda: not failures)
    assert_round_trip(server, tunnel.local_port)


async def test_the_listener_is_only_on_loopback(tunnel):
    assert tunnel._listener.getsockname() == ("127.0.0.1", tunnel.local_port)


async def test_large_transfers_in_both_directions_are_complete(server, tunnel):
    upload, download = os.urandom(6 * 1024 * 1024 + 7), os.urandom(5 * 1024 * 1024 + 3)
    with connect(tunnel.local_port, rcvbuf=4096) as client:
        channel = server.accept()

        def send(stream, data, end):
            stream.sendall(data)
            end()

        senders = [
            in_thread(send, client, upload, lambda: client.shutdown(socket.SHUT_WR)),
            in_thread(send, channel, download, channel.shutdown_write),
        ]
        # Nobody reads yet: every buffer on the way fills up first.
        time.sleep(0.3)
        received = in_thread(read_all, channel)
        downloaded = read_all(client)
        uploaded = received.get(timeout=30)
        assert [s.get(timeout=5) for s in senders] == [None, None]
    assert len(uploaded) == len(upload) and len(downloaded) == len(download)
    assert hashlib.sha256(uploaded).digest() == hashlib.sha256(upload).digest()
    assert hashlib.sha256(downloaded).digest() == hashlib.sha256(download).digest()


async def test_the_server_can_answer_after_the_client_stops_sending(server, tunnel):
    answer = os.urandom(1024 * 1024)
    with connect(tunnel.local_port) as client:
        channel = server.accept()
        client.sendall(b"request")
        client.shutdown(socket.SHUT_WR)
        assert read_all(channel) == b"request"  # the end of the request arrived
        sent = in_thread(channel.sendall, answer)
        assert len(received := client.recv(1)) == 1
        assert sent.get(timeout=20) is None
        channel.shutdown_write()
        assert received + read_all(client) == answer
    wait_until(lambda: len(tunnel_threads(tunnel)) == 1)
    assert not tunnel._connections


async def test_the_client_can_send_after_the_server_stops_sending(server, tunnel):
    with connect(tunnel.local_port) as client:
        channel = server.accept()
        channel.sendall(b"hello")
        channel.shutdown_write()
        assert read_all(client) == b"hello"
        client.sendall(b"still here")
        client.shutdown(socket.SHUT_WR)
        assert read_all(channel) == b"still here"
        wait_until(lambda: len(tunnel_threads(tunnel)) == 1)


async def test_data_sent_just_before_the_server_closes_is_delivered(server, tunnel):
    data = os.urandom(1024 * 1024)
    with connect(tunnel.local_port, rcvbuf=4096) as client:
        channel = server.accept()
        channel.sendall(data)
        channel.close()
        assert read_all(client) == data
        # The client is still open, and must not keep the connection alive.
        wait_until(lambda: len(tunnel_threads(tunnel)) == 1)


async def test_a_client_that_resets_closes_the_channel(server, tunnel):
    client = connect(tunnel.local_port)
    channel = server.accept()
    client.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\1\0\0\0\0\0\0\0")
    client.close()
    assert read_all(channel) == b""
    wait_until(lambda: channel.closed and not tunnel._connections)


async def test_a_refused_port_closes_only_that_connection(server, transport):
    tunnel = _SSHTunnel.start(transport._client, "localhost", REFUSED_PORT, ACCEPT_TIMEOUT)
    try:
        for _ in range(2):
            with connect(tunnel.local_port) as client:
                assert client.recv(1) == b""
        wait_until(lambda: not tunnel._connections)
        assert len(tunnel_threads(tunnel)) == 1
    finally:
        tunnel.stop()


async def test_a_slow_open_does_not_block_other_clients_or_stop(server, transport, monkeypatch):
    monkeypatch.setattr(ssh, "_STOP_GRACE", 0.1)
    tunnel = _SSHTunnel.start(transport._client, "localhost", UNANSWERED_PORT, ACCEPT_TIMEOUT)
    with connect(tunnel.local_port) as first, connect(tunnel.local_port) as second:
        wait_until(lambda: len(tunnel._connections) == 2)
        tunnel.stop()
        assert first.recv(1) == b"" and second.recv(1) == b""
    # A channel that opens after stop() is closed again.
    server.release.set()
    assert read_all(server.accept()) == b"" and read_all(server.accept()) == b""
    wait_until(lambda: not tunnel_threads(tunnel) and not tunnel._connections)


@pytest.mark.parametrize("blocked_in", ["recv", "send to client", "send to server"])
async def test_stop_ends_active_connections(server, tunnel, blocked_in):
    with connect(tunnel.local_port, rcvbuf=4096) as client:
        channel = server.accept()
        if blocked_in == "send to client":
            in_thread(channel.sendall, bytes(8 * 1024 * 1024))
            time.sleep(0.3)
        elif blocked_in == "send to server":
            in_thread(client.sendall, bytes(8 * 1024 * 1024))
            time.sleep(0.3)
        (connection,) = tunnel._connections

        started = time.monotonic()
        tunnel.stop()
        assert time.monotonic() - started < 0.9  # did not use up the grace period

        assert not tunnel_threads(tunnel) and not tunnel._connections
        assert tunnel._listener.fileno() == -1 and connection._sock.fileno() == -1
        assert connection._channel.closed
        with pytest.raises(OSError):
            connect(tunnel.local_port)
        if blocked_in == "recv":
            assert client.recv(1) == b"" and read_all(channel) == b""
    tunnel.stop()  # again is harmless


async def test_close_tunnel_and_disconnect_end_their_tunnels(server, transport):
    first = await transport.forward_tunnel(8080)
    second = await transport.forward_tunnel(9090)
    with connect(first.port) as one, connect(second.port) as two:
        channels = [server.accept(), server.accept()]
        await asyncio.gather(transport.close_tunnel(first), transport.close_tunnel(first))
        assert one.recv(1) == b""
        with pytest.raises(OSError):
            connect(first.port)

        (tunnel,) = transport._tunnels  # the other tunnel is untouched
        two.sendall(b"ping")
        assert sorted(channel.recv(4) for channel in channels) == [b"", b"ping"]
        await transport.disconnect()
        assert two.recv(1) == b""
        with pytest.raises(OSError):
            connect(second.port)
        assert not tunnel_threads(tunnel) and transport._tunnels == []
    await transport.close_tunnel(second)
