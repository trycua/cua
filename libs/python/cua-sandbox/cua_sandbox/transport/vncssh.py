"""VNC + SSH transport — screenshots via VNC, shell commands via SSH.

VNC and SSH connect independently to the VM. No tunneling.
"""

from __future__ import annotations

import asyncio
import logging
from typing import Any, Dict, Optional

import paramiko
from cua_sandbox._teardown import run_all
from cua_sandbox._threads import acquire
from cua_sandbox.transport import _vnc
from cua_sandbox.transport._ssh import connect_ssh, run_command
from cua_sandbox.transport.base import Transport, convert_screenshot

logger = logging.getLogger(__name__)


class VNCSSHTransport(Transport):
    """Transport using SSH for commands and VNC for screenshots.

    ``ssh_host_key_file`` is the ``host_key_file`` of :class:`SSHTransport`.
    """

    def __init__(
        self,
        *,
        ssh_host: str,
        ssh_port: int = 22,
        ssh_username: str = "admin",
        ssh_password: Optional[str] = "admin",
        ssh_key_filename: Optional[str] = None,
        ssh_host_key_file: Optional[str] = None,
        vnc_host: str = "127.0.0.1",
        vnc_port: int = 5900,
        vnc_password: Optional[str] = None,
        environment: str = "linux",
    ):
        self._ssh_host = ssh_host
        self._ssh_port = ssh_port
        self._ssh_username = ssh_username
        self._ssh_password = ssh_password
        self._ssh_key_filename = ssh_key_filename
        self._ssh_host_key_file = ssh_host_key_file
        self._vnc_host = vnc_host
        self._vnc_port = vnc_port
        self._vnc_password = vnc_password
        self._environment = environment
        self._ssh_client: Optional[paramiko.SSHClient] = None
        self._vnc_client: Any = None

    async def connect(self) -> None:
        # Connect SSH
        self._ssh_client = await acquire(
            connect_ssh,
            self._ssh_host,
            self._ssh_port,
            self._ssh_username,
            self._ssh_password,
            self._ssh_key_filename,
            self._ssh_host_key_file,
            discard=lambda client: client.close(),
        )
        logger.info(f"SSH connected to {self._ssh_host}:{self._ssh_port}")

        # Connect VNC directly
        try:
            self._vnc_client = await acquire(
                _vnc.connect,
                self._vnc_host,
                self._vnc_port,
                self._vnc_password,
                discard=_vnc.close,
            )
        except BaseException:
            self._ssh_client.close()
            self._ssh_client = None
            raise
        logger.info(f"VNC connected to {self._vnc_host}:{self._vnc_port}")

    async def get_display_url(self, *, share: bool = False) -> str:
        if share:
            raise NotImplementedError("share=True is not supported for local VNC transports.")
        return f"vnc://{self._vnc_host}:{self._vnc_port}"

    async def disconnect(self) -> None:
        vnc_client, self._vnc_client = self._vnc_client, None
        ssh_client, self._ssh_client = self._ssh_client, None
        steps = []
        if vnc_client:
            steps.append(lambda: asyncio.to_thread(_vnc.close, vnc_client))
        if ssh_client:
            steps.append(lambda: asyncio.to_thread(ssh_client.close))
        await run_all(
            steps, on_error=lambda error: logger.debug("Closing a connection failed: %s", error)
        )

    async def send(self, action: str, **params: Any) -> Any:
        if not self._ssh_client:
            raise RuntimeError("SSH not connected")

        if action in ("shell", "run_command"):
            return await asyncio.to_thread(
                run_command,
                self._ssh_client,
                params.get("command", ""),
                params.get("timeout", 30),
            )
        raise NotImplementedError(f"VNCSSHTransport does not support action: {action}")

    async def screenshot(self, format: str = "png", quality: int = 95) -> bytes:
        if not self._vnc_client:
            raise RuntimeError("VNC not connected")

        data = await asyncio.to_thread(_vnc.capture, self._vnc_client)
        return convert_screenshot(data, format, quality)

    async def get_screen_size(self) -> Dict[str, int]:
        if not self._vnc_client:
            raise RuntimeError("VNC not connected")
        return await asyncio.to_thread(_vnc.screen_size, self._vnc_client)

    async def get_environment(self) -> str:
        return self._environment
