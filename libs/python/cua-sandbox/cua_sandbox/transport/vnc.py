"""VNC transport — uses vncdotool for screenshots and input over VNC.

Used by the Tart runtime for headless VMs that expose VNC but don't
run computer-server.
"""

from __future__ import annotations

import asyncio
import logging
from typing import Any, Dict, Optional

from cua_sandbox._threads import acquire
from cua_sandbox.transport import _vnc
from cua_sandbox.transport.base import Transport, convert_screenshot

logger = logging.getLogger(__name__)


class VNCTransport(Transport):
    """Transport that connects to a VM over VNC using vncdotool."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 5900,
        password: Optional[str] = None,
        environment: str = "linux",
    ):
        self._host = host
        self._port = port
        self._password = password
        self._environment = environment
        self._client: Any = None

    async def connect(self) -> None:
        self._client = await acquire(
            _vnc.connect, self._host, self._port, self._password, discard=_vnc.close
        )
        logger.info(f"VNC connected to {self._host}:{self._port}")

    async def get_display_url(self, *, share: bool = False) -> str:
        if share:
            raise NotImplementedError("share=True is not supported for local VNC transports.")
        return f"vnc://{self._host}:{self._port}"

    async def disconnect(self) -> None:
        client, self._client = self._client, None
        if client:
            try:
                await asyncio.to_thread(_vnc.close, client)
            except Exception:
                logger.debug("Closing the VNC connection failed", exc_info=True)

    async def send(self, action: str, **params: Any) -> Any:
        if action == "shell":
            raise NotImplementedError("Shell commands not supported over VNC")
        raise NotImplementedError(f"VNC transport does not support action: {action}")

    async def screenshot(self, format: str = "png", quality: int = 95) -> bytes:
        if not self._client:
            raise RuntimeError("VNC not connected")

        data = await asyncio.to_thread(_vnc.capture, self._client)
        return convert_screenshot(data, format, quality)

    async def get_screen_size(self) -> Dict[str, int]:
        if not self._client:
            raise RuntimeError("VNC not connected")
        return await asyncio.to_thread(_vnc.screen_size, self._client)

    async def get_environment(self) -> str:
        return self._environment
