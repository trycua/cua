"""The VNC transports against a real, minimal RFB server on loopback."""

from __future__ import annotations

import asyncio
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from io import BytesIO

import pytest
from cua_sandbox.transport import _vnc, vncssh
from cua_sandbox.transport.base import convert_screenshot
from cua_sandbox.transport.vnc import VNCTransport
from PIL import Image

pytestmark = pytest.mark.timeout(60)

WIDTH, HEIGHT = 8, 4


class RfbServer:
    """RFB 3.8 without authentication. ``answers=False`` accepts and says nothing."""

    def __init__(
        self, *, answers: bool = True, paints: bool = True, host: str = "127.0.0.1"
    ) -> None:
        self.answers, self.paints = answers, paints
        self.closed = threading.Event()  # a client went away
        family = socket.AF_INET6 if ":" in host else socket.AF_INET
        self._listener = socket.create_server((host, 0), family=family)
        self.port = self._listener.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                sock, _ = self._listener.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(sock,), daemon=True).start()

    def paint(self) -> None:
        """Send the screen to the last client."""
        rect = struct.pack(">HHHHi", 0, 0, WIDTH, HEIGHT, 0)
        self._sock.sendall(b"\0\0\0\x01" + rect + b"\x40" * (WIDTH * HEIGHT * 4))

    def _serve(self, sock: socket.socket) -> None:
        self._sock = sock

        def read(count: int) -> bytes:
            data = b""
            while len(data) < count:
                chunk = sock.recv(count - len(data))
                if not chunk:
                    raise EOFError
                data += chunk
            return data

        try:
            if not self.answers:
                read(1 << 20)
            sock.sendall(b"RFB 003.008\n")
            read(12)
            sock.sendall(b"\x01\x01")  # one security type: none
            read(1)
            sock.sendall(struct.pack(">I", 0))
            read(1)
            pixels = struct.pack(">BBBBHHHBBBxxx", 32, 24, 0, 1, 255, 255, 255, 16, 8, 0)
            sock.sendall(struct.pack(">HH", WIDTH, HEIGHT) + pixels + struct.pack(">I", 2) + b"vm")
            while True:
                kind = read(1)[0]
                if kind == 0:
                    read(19)
                elif kind == 2:
                    _, count = struct.unpack(">BH", read(3))
                    read(4 * count)
                elif kind == 3:
                    read(9)
                    if self.paints:
                        self.paint()
                else:
                    read({4: 7, 5: 5}[kind])
        except (EOFError, OSError):
            self.closed.set()
        finally:
            sock.close()

    def close(self) -> None:
        self._listener.close()


@pytest.fixture
def serve():
    servers = []

    def start(**kwargs) -> RfbServer:
        servers.append(RfbServer(**kwargs))
        return servers[-1]

    yield start
    for server in servers:
        server.close()


@pytest.fixture
def short_timeout(monkeypatch):
    """Only the tests of servers that never answer wait this long."""
    monkeypatch.setattr("cua_sandbox.transport._vnc.TIMEOUT", 0.5)


async def test_disconnecting_one_sandbox_leaves_the_others_working(serve):
    first = VNCTransport(port=serve().port)
    second = VNCTransport(port=serve().port)
    await first.connect()
    await second.connect()
    assert (await first.screenshot()).startswith(b"\x89PNG")

    await first.disconnect()

    assert (await second.screenshot()).startswith(b"\x89PNG")
    third = VNCTransport(port=serve().port)
    await third.connect()
    assert (await third.screenshot()).startswith(b"\x89PNG")
    await second.disconnect()
    await third.disconnect()


async def test_disconnect_closes_the_connection(serve):
    server = serve()
    transport = VNCTransport(port=server.port)
    await transport.connect()
    await transport.disconnect()
    assert server.closed.wait(10)


async def test_the_screen_size_is_known_before_the_first_screenshot(serve):
    transport = VNCTransport(port=serve().port)
    await transport.connect()
    assert await transport.get_screen_size() == {"width": WIDTH, "height": HEIGHT}
    await transport.disconnect()


async def test_connect_fails_when_nothing_listens():
    with socket.create_server(("127.0.0.1", 0)) as listener:
        port = listener.getsockname()[1]
    with pytest.raises(Exception, match="refused"):
        await VNCTransport(port=port).connect()


async def test_connect_gives_up_on_a_server_that_never_answers(serve, short_timeout):
    started = time.monotonic()
    with pytest.raises(TimeoutError, match="did not answer"):
        await VNCTransport(port=serve(answers=False).port).connect()
    assert time.monotonic() - started < 20


async def test_a_screenshot_that_never_comes_fails_and_leaves_no_file(
    serve, short_timeout, tmp_path, monkeypatch
):
    monkeypatch.setattr(tempfile, "tempdir", str(tmp_path))
    transport = VNCTransport(port=serve(paints=False).port)
    await transport.connect()
    with pytest.raises(TimeoutError):
        await transport.screenshot()
    assert list(tmp_path.iterdir()) == []
    await transport.disconnect()


@pytest.fixture(params=["vnc", "vncssh"])
async def painted(request, serve, monkeypatch):
    """A connected transport of each kind, and the screen its server paints."""
    server = serve()
    if request.param == "vnc":
        transport = VNCTransport(port=server.port)
    else:
        ssh = type("Client", (), {"close": lambda self: None})
        monkeypatch.setattr(vncssh, "connect_ssh", lambda *args: ssh())
        transport = vncssh.VNCSSHTransport(ssh_host="127.0.0.1", vnc_port=server.port)
    await transport.connect()
    yield transport, Image.new("RGB", (WIDTH, HEIGHT), (0x40, 0x40, 0x40))
    await transport.disconnect()


@pytest.mark.parametrize(
    "format, quality, saved_as",
    [
        ("png", 95, {"format": "PNG"}),
        ("PNG", 1, {"format": "PNG"}),
        ("jpeg", 95, {"format": "JPEG", "quality": 95}),
        ("JpG", 37, {"format": "JPEG", "quality": 37}),
    ],
)
async def test_a_screenshot_is_the_screen_in_the_requested_format(
    painted, format, quality, saved_as
):
    transport, screen = painted
    expected = BytesIO()
    screen.save(expected, **saved_as)
    assert await transport.screenshot(format=format, quality=quality) == expected.getvalue()


def test_a_screen_with_an_alpha_channel_is_saved_as_jpeg():
    screen = Image.new("RGBA", (WIDTH, HEIGHT), (200, 100, 50, 128))
    client = type("Client", (), {"copyScreen": lambda self: screen})()
    jpeg = _vnc.capture(client, "jpeg", 80)
    assert jpeg == convert_screenshot(_vnc.capture(client, "png", 80), "jpeg", 80)
    assert Image.open(BytesIO(jpeg)).mode == "RGB"


@pytest.mark.parametrize("format, encoded", [("png", ["PNG"]), ("jpeg", ["JPEG"])])
async def test_a_screenshot_is_encoded_once_and_off_the_shared_threads(
    painted, format, encoded, monkeypatch
):
    transport, _ = painted
    save, saves = Image.Image.save, []

    def recorded(self, fp, format=None, **params):
        saves.append((format, threading.current_thread()))
        return save(self, fp, format, **params)

    monkeypatch.setattr(Image.Image, "save", recorded)
    await transport.screenshot(format=format)

    assert [format for format, _ in saves] == encoded
    # The reactor thread serves every VNC sandbox, this one runs the event loop.
    assert saves[0][1].name != "Twisted Reactor"
    assert saves[0][1] is not threading.current_thread()


async def test_a_later_update_does_not_change_a_captured_screen(serve):
    transport = VNCTransport(port=serve().port)
    await transport.connect()
    captured = await asyncio.to_thread(transport._client.copyScreen)
    transport._client.screen.paste((255, 0, 0), (0, 0, WIDTH, HEIGHT))
    assert captured.getpixel((0, 0)) == (0x40, 0x40, 0x40)
    await transport.disconnect()


async def test_parallel_calls_each_get_their_own_answer(serve):
    server = serve()
    transport = VNCTransport(port=server.port)
    await transport.connect()
    # Answered at different speeds: a screenshot by the server, a pause by a timer.
    pauses = [asyncio.to_thread(transport._client.pause, 0.05) for _ in range(5)]
    shots = await asyncio.gather(*pauses, *(transport.screenshot() for _ in range(10)))
    assert all(shot.startswith(b"\x89PNG") for shot in shots[5:])
    await transport.disconnect()


async def test_a_late_answer_is_not_the_answer_to_the_next_call(serve):
    server = serve(paints=False)
    transport = VNCTransport(port=server.port)
    await transport.connect()
    transport._client.timeout = 0.3
    with pytest.raises(TimeoutError):
        await transport.screenshot()
    transport._client.timeout = 10
    server.paints = True
    following = asyncio.ensure_future(transport.screenshot())
    await asyncio.sleep(0.2)
    server.paint()  # the answer to the first one
    assert (await following).startswith(b"\x89PNG")
    await transport.disconnect()


async def test_disconnect_closes_a_connection_with_an_unanswered_call(serve, short_timeout):
    server = serve(paints=False)
    transport = VNCTransport(port=server.port)
    await transport.connect()
    with pytest.raises(TimeoutError):
        await transport.screenshot()
    await transport.disconnect()
    assert server.closed.wait(5)


async def test_a_handshake_that_times_out_closes_the_connection(serve, short_timeout):
    server = serve(answers=False)
    with pytest.raises(TimeoutError, match="did not answer"):
        await VNCTransport(port=server.port).connect()
    assert server.closed.wait(5)


async def test_ssh_is_closed_when_vnc_cannot_connect(monkeypatch):
    class Client:
        closed = False

        def close(self) -> None:
            self.closed = True

    client = Client()
    monkeypatch.setattr(vncssh, "connect_ssh", lambda *args: client)
    with socket.create_server(("127.0.0.1", 0)) as listener:
        port = listener.getsockname()[1]
    transport = vncssh.VNCSSHTransport(ssh_host="127.0.0.1", vnc_port=port)

    with pytest.raises(Exception, match="refused"):
        await transport.connect()

    assert client.closed
    assert transport._ssh_client is None


async def test_every_address_of_a_name_is_tried(serve, monkeypatch):
    try:
        server = serve(host="::1")
    except OSError:
        pytest.skip("needs IPv6 on loopback")

    def both(host, port, *args, **kwargs):
        return [
            (socket.AF_INET6, socket.SOCK_STREAM, 6, "", ("::1", port, 0, 0)),
            (socket.AF_INET, socket.SOCK_STREAM, 6, "", ("127.0.0.1", port)),
        ]

    monkeypatch.setattr("cua_sandbox.transport._vnc.socket.getaddrinfo", both)
    transport = VNCTransport(host="vm.test", port=server.port)
    await transport.connect()
    assert (await transport.screenshot()).startswith(b"\x89PNG")
    await transport.disconnect()


async def test_every_connection_is_dialled_on_the_reactor_thread(serve, monkeypatch):
    from twisted.internet import reactor

    dial, threads = reactor.connectTCP, []

    def recorded(*args, **kwargs):
        threads.append(threading.current_thread().name)
        return dial(*args, **kwargs)

    monkeypatch.setattr(reactor, "connectTCP", recorded)
    for _ in range(2):  # the reactor already runs for the second one
        transport = VNCTransport(port=serve().port)
        await transport.connect()
        await transport.disconnect()
    assert threads == ["Twisted Reactor"] * 2


async def test_no_thread_is_left_that_python_waits_for_at_exit(serve):
    transport = VNCTransport(host="localhost", port=serve().port)
    await transport.connect()
    await transport.screenshot()
    await transport.disconnect()
    assert not [t.name for t in threading.enumerate() if "twisted" in t.name and not t.daemon]


@pytest.mark.parametrize("host", ["localhost", "127.0.0.1"])
def test_a_connection_left_open_does_not_keep_the_process_alive(serve, host):
    program = f"""
import asyncio
from cua_sandbox.transport.vnc import VNCTransport

async def main():
    transport = VNCTransport(host="{host}", port={serve().port})
    await transport.connect()
    await transport.screenshot()

asyncio.run(main())
"""
    done = subprocess.run([sys.executable, "-c", program], timeout=40, env=os.environ)
    assert done.returncode == 0
