"""SSH transport — shell commands and file transfer over SSH.

Screenshots are not natively supported; pair with VNCSSHTransport for
full desktop interaction over SSH-tunneled VNC.
"""

from __future__ import annotations

import logging
import socket
import threading
import time
from contextlib import suppress
from typing import TYPE_CHECKING, Any, Callable, Dict, List, Optional, Set

if TYPE_CHECKING:
    from cua_sandbox.interfaces.tunnel import TunnelInfo

import paramiko
from cua_sandbox.transport._ssh import connect_ssh
from cua_sandbox.transport.base import Transport

logger = logging.getLogger(__name__)

_ACCEPT_TIMEOUT = 0.2  # how often an idle tunnel checks whether it was stopped
_OPEN_TIMEOUT = 30.0  # for the server to connect to the forwarded port
_STOP_GRACE = 1.0  # how long stop() waits for the connections it has aborted
_CHUNK = 32768  # paramiko's default maximum packet size


class SSHTransport(Transport):
    """Transport that executes commands over SSH using paramiko.

    The server's host key has to be in ``~/.ssh/known_hosts``. For a local VM,
    ``host_key_file`` names a file of its own instead: the first connection
    stores the VM's key there and later ones require it.
    """

    def __init__(
        self,
        host: str,
        port: int = 22,
        username: str = "admin",
        password: Optional[str] = "admin",
        key_filename: Optional[str] = None,
        environment: str = "linux",
        host_key_file: Optional[str] = None,
    ):
        self._host = host
        self._port = port
        self._username = username
        self._password = password
        self._key_filename = key_filename
        self._environment = environment
        self._host_key_file = host_key_file
        self._client: Optional[paramiko.SSHClient] = None
        self._tunnels: List[_SSHTunnel] = []

    async def connect(self) -> None:
        import asyncio

        loop = asyncio.get_event_loop()
        self._client = await loop.run_in_executor(
            None,
            connect_ssh,
            self._host,
            self._port,
            self._username,
            self._password,
            self._key_filename,
            self._host_key_file,
        )
        logger.info(f"SSH connected to {self._host}:{self._port}")

    async def disconnect(self) -> None:
        import asyncio

        client, self._client = self._client, None
        tunnels, self._tunnels = self._tunnels, []

        def teardown() -> None:
            # The session goes first: that closes every channel at once, so
            # stopping a tunnel never waits for a server that stopped answering.
            if client:
                client.close()
            for t in tunnels:
                t.stop()

        await asyncio.get_running_loop().run_in_executor(None, teardown)

    async def send(self, action: str, **params: Any) -> Any:
        import asyncio

        if not self._client:
            raise RuntimeError("SSH not connected")

        if action in ("shell", "run_command"):
            command = params.get("command", "")
            loop = asyncio.get_event_loop()
            _, stdout, stderr = await loop.run_in_executor(
                None, lambda: self._client.exec_command(command, timeout=params.get("timeout", 30))
            )
            out = await loop.run_in_executor(None, stdout.read)
            err = await loop.run_in_executor(None, stderr.read)
            exit_code = stdout.channel.recv_exit_status()
            return {
                "stdout": out.decode(errors="replace"),
                "stderr": err.decode(errors="replace"),
                "returncode": exit_code,
            }
        raise NotImplementedError(f"SSH transport does not support action: {action}")

    async def screenshot(self, format: str = "png", quality: int = 95) -> bytes:
        raise NotImplementedError(
            "SSH transport does not support screenshots. "
            "Use VNCSSHTransport for screenshot support over SSH-tunneled VNC."
        )

    async def get_screen_size(self) -> Dict[str, int]:
        raise NotImplementedError("SSH transport does not support screen size queries.")

    async def get_environment(self) -> str:
        return self._environment

    # ── Tunnel ────────────────────────────────────────────────────────────────

    async def forward_tunnel(self, sandbox_port: int) -> "TunnelInfo":
        """Open an SSH local-forward from a free host port to *sandbox_port* on the remote."""
        from cua_sandbox.interfaces.tunnel import TunnelInfo

        if not self._client:
            raise RuntimeError("SSH not connected")

        # Only binds a loopback port, so there is no await here: a cancelled
        # caller cannot leave behind a listener that nobody owns.
        tunnel = _SSHTunnel.start(self._client, "localhost", sandbox_port)
        self._tunnels.append(tunnel)
        info = TunnelInfo(host="localhost", port=tunnel.local_port, sandbox_port=sandbox_port)
        return info

    async def close_tunnel(self, info: "TunnelInfo") -> None:
        import asyncio

        to_close = [t for t in self._tunnels if t.local_port == info.port]
        self._tunnels = [t for t in self._tunnels if t not in to_close]
        loop = asyncio.get_running_loop()
        await asyncio.gather(*(loop.run_in_executor(None, t.stop) for t in to_close))


class _SSHTunnel:
    """SSH local-forward: listens on a free loopback port, pipes to the remote."""

    def __init__(
        self,
        ssh_client: paramiko.SSHClient,
        remote_host: str,
        remote_port: int,
        accept_timeout: float,
    ):
        self._ssh_client = ssh_client
        self._remote = (remote_host, remote_port)
        self._accept_timeout = accept_timeout
        self._listener = socket.create_server(("127.0.0.1", 0), backlog=128)
        self._listener.settimeout(accept_timeout)
        self.local_port: int = self._listener.getsockname()[1]
        self._stop_event = threading.Event()
        self._lock = threading.Lock()
        self._connections: Set[_ForwardedConnection] = set()
        self._thread = threading.Thread(
            target=self._serve, name=f"ssh-tunnel-{self.local_port}", daemon=True
        )

    @classmethod
    def start(
        cls,
        ssh_client: paramiko.SSHClient,
        remote_host: str,
        remote_port: int,
        accept_timeout: float = _ACCEPT_TIMEOUT,
    ) -> "_SSHTunnel":
        tunnel = cls(ssh_client, remote_host, remote_port, accept_timeout)
        try:
            tunnel._thread.start()
        except BaseException:
            tunnel._listener.close()
            raise
        return tunnel

    def stop(self) -> None:
        """Close the listener and every forwarded connection."""
        self._stop_event.set()
        # The accept thread closes the listener itself. Closing it from here
        # would not wake accept(), and could hand it a reused descriptor.
        self._thread.join()
        with self._lock:
            connections = list(self._connections)
        for connection in connections:
            connection.abort()
        deadline = time.monotonic() + _STOP_GRACE
        for connection in connections:
            connection.join(max(0.0, deadline - time.monotonic()))

    def _serve(self) -> None:
        with self._listener:
            while not self._stop_event.is_set():
                try:
                    sock, peer = self._listener.accept()
                except TimeoutError:  # an OSError too, but only means "idle"
                    continue
                except OSError as exc:
                    if self._listener.fileno() == -1:
                        break
                    # A client that already hung up, or no free descriptors:
                    # neither is a reason to stop serving the port.
                    logger.warning("SSH tunnel on port %d: accept: %s", self.local_port, exc)
                    self._stop_event.wait(self._accept_timeout)
                    continue
                self._forward(sock, peer)

    def _forward(self, sock: socket.socket, peer: Any) -> None:
        connection = _ForwardedConnection(
            sock, lambda: self._open_channel(peer), self._discard, f"{self._thread.name}-connection"
        )
        with self._lock:
            self._connections.add(connection)
        try:
            connection.start()
        except RuntimeError as exc:  # the process is out of threads
            logger.warning("SSH tunnel on port %d: %s", self.local_port, exc)
            self._discard(connection)
            sock.close()

    def _discard(self, connection: "_ForwardedConnection") -> None:
        with self._lock:
            self._connections.discard(connection)

    def _open_channel(self, peer: Any) -> paramiko.Channel:
        transport = self._ssh_client.get_transport()
        if transport is None:
            raise paramiko.SSHException("SSH session is closed")
        return transport.open_channel("direct-tcpip", self._remote, peer, timeout=_OPEN_TIMEOUT)


class _ForwardedConnection:
    """One client of a tunnel, copied by two threads, one per direction.

    Both ends block, so a slow reader slows the writer down and nothing is
    dropped. The end of one direction is passed on as a half-close, and the
    other direction continues. The connection is over once both have ended,
    the channel is closed, or the client is gone.
    """

    def __init__(
        self,
        sock: socket.socket,
        open_channel: Callable[[], paramiko.Channel],
        on_done: Callable[["_ForwardedConnection"], None],
        name: str,
    ):
        sock.settimeout(None)
        self._sock = sock
        self._open_channel = open_channel
        self._on_done = on_done
        self._lock = threading.Lock()
        self._channel: Optional[paramiko.Channel] = None
        self._aborted = False
        self._directions = 2
        self._thread = threading.Thread(target=self._run, name=name, daemon=True)
        self._upstream = threading.Thread(
            target=self._copy_to_remote, name=f"{name}-upstream", daemon=True
        )

    def start(self) -> None:
        self._thread.start()

    def join(self, timeout: float) -> None:
        self._thread.join(timeout)

    def abort(self) -> None:
        """End both directions now, waking the threads that are blocked in them."""
        with self._lock:
            self._aborted = True
            channel = self._channel
            # shutdown() wakes a blocked recv() or send(); close() would not.
            with suppress(OSError):
                self._sock.shutdown(socket.SHUT_RDWR)
        if channel is not None:
            channel.close()

    def _run(self) -> None:
        try:
            # Here rather than in the accept loop, which must not wait for it.
            channel = self._open_channel()
            with self._lock:
                self._channel = channel
                aborted = self._aborted
            if not aborted:
                self._upstream.start()
                self._copy_to_client(channel)
        except Exception as exc:
            logger.debug("%s: %s", self._thread.name, exc)
        finally:
            try:
                self.abort()
            except Exception as exc:  # the SSH session is failing as well
                logger.debug("%s: %s", self._thread.name, exc)
            if self._upstream.ident is not None:
                self._upstream.join()
            with self._lock:
                self._sock.close()
            self._on_done(self)

    def _copy_to_client(self, channel: paramiko.Channel) -> None:
        while data := channel.recv(_CHUNK):
            self._sock.sendall(data)
        with suppress(OSError):
            self._sock.shutdown(socket.SHUT_WR)
        self._direction_ended(channel)
        # The client may still be sending. This returns when the channel is
        # closed, by the server or because the other direction ended.
        channel.recv_exit_status()

    def _copy_to_remote(self) -> None:
        channel = self._channel
        assert channel is not None
        try:
            while data := self._sock.recv(_CHUNK):
                channel.sendall(data)
            channel.shutdown_write()
            self._direction_ended(channel)
        except Exception as exc:
            logger.debug("%s: %s", self._upstream.name, exc)
            # What the server sent before this can still be read from the channel.
            with suppress(Exception):
                channel.close()

    def _direction_ended(self, channel: paramiko.Channel) -> None:
        with self._lock:
            self._directions -= 1
            both = self._directions == 0
        if both:
            channel.close()
