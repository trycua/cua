"""Blocking VNC calls on vncdotool, for the transports to run in a thread.

vncdotool runs every connection of the process on one Twisted reactor thread.
A Twisted reactor cannot be started again once stopped, so nothing here ever
calls ``vncdotool.api.shutdown()``: that would hang the other VNC sandboxes, and
every later one. The thread is a daemon and does not keep the process alive.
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


def _numeric(host: str, port: int) -> str:
    """``host`` as an IPv4 address when it has one.

    Twisted looks a name up on a thread that would keep the process from
    exiting for as long as the reactor runs.
    """
    try:
        found = socket.getaddrinfo(host, port, socket.AF_INET, socket.SOCK_STREAM)
    except OSError:
        return host
    return str(found[0][4][0])


def connect(host: str, port: int, password: Optional[str]) -> Any:
    """A client that has finished the VNC handshake. Raises when it cannot."""
    from vncdotool import api

    client = api.connect(f"{_numeric(host, port)}::{port}", password=password, timeout=TIMEOUT)
    try:
        # api.connect() returns at once; the first call waits for the connection.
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
