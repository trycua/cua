"""Blocking VNC calls on vncdotool, for the transports to run in a thread.

vncdotool runs every connection of the process on one Twisted reactor thread.
A Twisted reactor cannot be started again once stopped, so nothing here ever
calls ``vncdotool.api.shutdown()``: that would hang the other VNC sandboxes, and
every later one. The thread is a daemon and does not keep the process alive, but
the threads of Twisted's pool would: nothing here may use that pool.
"""

from __future__ import annotations

import queue
import socket
from io import BytesIO
from typing import Any, Optional

#: Seconds to wait for the VNC server in each call. vncdotool's default is forever.
TIMEOUT = 30.0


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
    from twisted.internet.defer import maybeDeferred
    from twisted.python.failure import Failure
    from vncdotool import api
    from vncdotool.client import VNCDoToolClient, VNCDoToolFactory

    left = iter(addresses)

    class Client(VNCDoToolClient):
        def copyScreen(self) -> Any:
            """A copy of the next full update. vncdotool's captureScreen encodes the
            image on the reactor thread, which every other connection waits for."""

            def copy(_: Any) -> Any:
                assert self.screen is not None
                return self.screen.copy()  # later updates are painted into the original

            return self.refreshScreen().addCallback(copy)

    class Factory(VNCDoToolFactory):
        protocol = Client
        connector: Any = None
        closing = False

        def dial(self, address: str) -> None:
            self.connector = reactor.connectTCP(
                address, port, self, timeout=TIMEOUT / len(addresses)
            )

        def hang_up(self) -> None:
            self.closing = True
            if self.connector is not None and self.connector.state != "disconnected":
                self.connector.disconnect()

        def clientConnectionFailed(self, connector: Any, reason: Any) -> None:
            address = None if self.closing else next(left, None)
            if address is None:
                super().clientConnectionFailed(connector, reason)
            else:
                self.dial(address)

    class Proxy(api.ThreadedVNCClientProxy):
        factory: Any  # a Factory; vncdotool declares its type

        def connect(self, *_args: Any, **_kwargs: Any) -> None:
            self.factory.deferred.addCallback(self._connected)
            reactor.callFromThread(self.factory.dial, next(left))

        def _connected(self, protocol: Any) -> Any:
            self.protocol = protocol
            return protocol

        def disconnect(self) -> None:
            # vncdotool's own waits behind the calls before it. After one the
            # server never answers, or an unfinished handshake, that is forever.
            reactor.callFromThread(self.factory.hang_up)

        def __getattr__(self, attr: str) -> Any:
            # vncdotool 1.x puts the results of all calls in one queue: calls from
            # two threads take each other's, and the late answer of a call that
            # timed out passes for that of the next. Here each call has its own.
            method = getattr(self.factory.protocol, attr)
            if not callable(method):
                return getattr(self.protocol, attr)

            def call(*args: Any, **kwargs: Any) -> Any:
                results: queue.SimpleQueue[Any] = queue.SimpleQueue()

                def run(protocol: Any) -> Any:
                    def deliver(result: Any) -> Any:
                        results.put(result)
                        return protocol  # what the next call gets, also after a failure

                    return maybeDeferred(method, protocol, *args, **kwargs).addBoth(deliver)

                def not_connected(reason: Any) -> Any:
                    results.put(reason)
                    return reason

                reactor.callFromThread(self.factory.deferred.addCallbacks, run, not_connected)
                try:
                    result = results.get(timeout=self.timeout)
                except queue.Empty:
                    raise TimeoutError("Timeout while waiting for client response") from None
                if isinstance(result, Failure):
                    result.raiseException()
                return result

            return call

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
        client.disconnect()
        if isinstance(error, TimeoutError):
            raise TimeoutError(
                f"The VNC server at {host}:{port} did not answer in {TIMEOUT:g}s"
            ) from error
        raise
    return client


def capture(client: Any, format: str, quality: int) -> bytes:
    """The screen as JPEG of that quality, or as PNG for any other format."""
    image = client.copyScreen()
    data = BytesIO()
    if format.lower() in ("jpeg", "jpg"):
        if image.mode != "RGB":  # JPEG has no alpha channel
            image = image.convert("RGB")
        image.save(data, format="JPEG", quality=quality)
    else:
        image.save(data, format="PNG")
    return data.getvalue()


def screen_size(client: Any) -> dict[str, int]:
    if client.screen is None:  # until the first update
        client.refreshScreen()
    return {"width": client.screen.width, "height": client.screen.height}


def close(client: Any) -> None:
    """Close this connection only."""
    client.disconnect()
