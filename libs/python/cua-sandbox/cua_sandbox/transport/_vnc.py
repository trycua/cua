"""Blocking VNC calls on vncdotool, for the transports to run in a thread.

vncdotool runs every connection of the process on one Twisted reactor thread.
A Twisted reactor cannot be started again once stopped, so nothing here ever
calls ``vncdotool.api.shutdown()``: that would hang the other VNC sandboxes, and
every later one. The thread is a daemon and does not keep the process alive, but
the threads of Twisted's pool would: nothing here may use that pool.
"""

from __future__ import annotations

import socket
import tempfile
from pathlib import Path
from typing import Any, Optional

#: Seconds to wait for the VNC server in each call. vncdotool's default is forever.
TIMEOUT = 30.0
#: Seconds to wait for a connection to close.
_CLOSE_TIMEOUT = 5.0


def _addresses(host: str, port: int) -> list[str]:
    """The IP addresses of ``host``, IPv4 first."""
    found = socket.getaddrinfo(host, port, type=socket.SOCK_STREAM)
    found.sort(key=lambda info: info[0] != socket.AF_INET)
    return list(dict.fromkeys(str(info[4][0]) for info in found))


def _dial(addresses: list[str], port: int, password: Optional[str]) -> Any:
    """Start connecting to the first of ``addresses`` that accepts.

    vncdotool's own dialling looks up even an IP address on Twisted's thread
    pool. Those threads are not daemons, so Python would wait for them at exit,
    forever. ``connectTCP`` with an IP address uses the reactor thread only.
    """
    from twisted.internet import reactor
    from vncdotool import api
    from vncdotool.client import VNCDoToolFactory

    left = iter(addresses)

    class Factory(VNCDoToolFactory):
        def dial(self, address: str) -> None:
            reactor.connectTCP(address, port, self, timeout=TIMEOUT / len(addresses))

        def clientConnectionFailed(self, connector: Any, reason: Any) -> None:
            address = next(left, None)
            if address is None:
                super().clientConnectionFailed(connector, reason)
            else:
                self.dial(address)

    class Proxy(api.ThreadedVNCClientProxy):
        def connect(self, *_args: Any, **_kwargs: Any) -> None:
            self.factory.deferred.addCallback(self._connected)
            reactor.callFromThread(self.factory.dial, next(left))

        def _connected(self, protocol: Any) -> Any:
            self.protocol = protocol
            return protocol

    return api.connect(
        f"::{port}", password=password, factory_class=Factory, proxy=Proxy, timeout=TIMEOUT
    )


def connect(host: str, port: int, password: Optional[str]) -> Any:
    """A client that has finished the VNC handshake. Raises when it cannot."""
    client = _dial(_addresses(host, port), port, password)
    try:
        # _dial() returns at once; the first call waits for the connection.
        client.pause(0)
    except BaseException as error:
        client.timeout = 0.1  # do not wait again for a server that does not answer
        client.disconnect()
        if isinstance(error, TimeoutError):
            raise TimeoutError(
                f"The VNC server at {host}:{port} did not answer in {TIMEOUT:g}s"
            ) from error
        raise
    return client


def capture(client: Any) -> bytes:
    """The screen as PNG."""
    with tempfile.TemporaryDirectory(prefix="cua-vnc-") as directory:
        path = Path(directory) / "screen.png"
        client.captureScreen(str(path))
        return path.read_bytes()


def screen_size(client: Any) -> dict[str, int]:
    if client.screen is None:  # until the first update
        client.refreshScreen()
    return {"width": client.screen.width, "height": client.screen.height}


def close(client: Any) -> None:
    """Close this connection only."""
    client.timeout = _CLOSE_TIMEOUT
    client.disconnect()
