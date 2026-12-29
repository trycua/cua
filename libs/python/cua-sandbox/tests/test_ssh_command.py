"""Shell commands over SSH, against a real SSH server on loopback."""

from __future__ import annotations

import socket
import threading
import time
from contextlib import suppress

import paramiko
import pytest
from cua_sandbox.transport.ssh import SSHTransport
from cua_sandbox.transport.vncssh import VNCSSHTransport

pytestmark = pytest.mark.timeout(60)

FLOOD = 4 * 1024 * 1024  # more than an SSH channel holds before it is read


class Server(paramiko.ServerInterface):
    """Runs the scripted commands ``flood``, ``chatty``, ``mute`` and ``no-answer``."""

    def __init__(self) -> None:
        self.stop = threading.Event()
        self.ended = threading.Event()  # the client closed the command's channel
        self._listener = socket.create_server(("127.0.0.1", 0))
        self.port = self._listener.getsockname()[1]
        self._session: paramiko.Transport | None = None
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self) -> None:
        sock, _ = self._listener.accept()
        self._session = paramiko.Transport(sock)
        self._session.add_server_key(paramiko.ECDSAKey.generate())
        self._session.start_server(server=self)

    def check_auth_password(self, username, password):
        return paramiko.AUTH_SUCCESSFUL

    def check_channel_request(self, kind, chanid):
        return paramiko.OPEN_SUCCEEDED

    def check_channel_exec_request(self, channel, command):
        if command == b"no-answer":
            self.stop.wait(30)
        threading.Thread(target=self._run, args=(channel, command), daemon=True).start()
        return True

    def _run(self, channel: paramiko.Channel, command: bytes) -> None:
        try:
            if command == b"flood":
                channel.sendall_stderr(b"e" * FLOOD)
                channel.sendall(b"done")
                channel.send_exit_status(3)
            elif command == b"chatty":  # never silent, never finished
                while not self.stop.wait(0.05):
                    channel.sendall(b".")
            else:
                while not self.stop.wait(0.05) and not channel.closed:
                    pass
        except OSError:
            pass
        self.ended.set()
        with suppress(EOFError):  # the client may be gone already
            channel.close()

    def close(self) -> None:
        self.stop.set()
        self._listener.close()
        if self._session:
            self._session.close()


@pytest.fixture
def server():
    server = Server()
    yield server
    server.close()


@pytest.fixture(params=["ssh", "vncssh"])
async def transport(request, server, tmp_path):
    ssh = SSHTransport("127.0.0.1", server.port, host_key_file=str(tmp_path / "pin"))
    await ssh.connect()
    if request.param == "ssh":
        yield ssh
    else:
        both = VNCSSHTransport(ssh_host="127.0.0.1")
        both._ssh_client = ssh._client
        yield both
    server.stop.set()
    await ssh.disconnect()


async def test_a_command_may_fill_stderr_before_it_writes_stdout(transport):
    result = await transport.send("run_command", command="flood", timeout=30)
    assert (result["stdout"], len(result["stderr"]), result["returncode"]) == ("done", FLOOD, 3)


@pytest.mark.parametrize("command", ["chatty", "mute", "no-answer"])
async def test_the_timeout_covers_the_whole_command(transport, server, command):
    started = time.monotonic()
    with pytest.raises(TimeoutError, match="did not finish within 1s"):
        await transport.send("run_command", command=command, timeout=1)
    assert time.monotonic() - started < 10
    if command != "no-answer":
        assert server.ended.wait(10)  # the channel is closed, so the server can stop it
