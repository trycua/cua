"""``adb forward`` rules, which the adb server keeps after this process."""

from __future__ import annotations

import asyncio
import logging
import platform
import re
import shutil
import subprocess
from collections.abc import Callable
from functools import partial
from pathlib import Path
from typing import Any, Optional

from cua_sandbox._teardown import run_all
from cua_sandbox._threads import acquire
from cua_sandbox.interfaces.tunnel import TunnelInfo

logger = logging.getLogger(__name__)

#: A rule goes with its device, so either answer means that it is gone.
_GONE = re.compile(r"\b(listener|device) '[^']*' not found")


#: The env of the image, on the device: the runtime writes it before the image's steps run.
GUEST_ENV = "/data/local/tmp/.cua_env"


def with_image_env(command: str) -> str:
    """``command`` for ``adb shell``, run with the env of the image."""
    return f"[ -f {GUEST_ENV} ] && . {GUEST_ENV}; {command}"


def screen_size(wm_size: str) -> tuple[int, int] | None:
    """Width and height in the output of ``wm size``, or None when it has none.

    An override is what apps and touches use, whatever the physical panel has.
    """
    sizes = dict(re.findall(r"^\s*(\w+) size: *(\d+x\d+)\s*$", wm_size, re.MULTILINE))
    size = sizes.get("Override") or sizes.get("Physical")
    if size is None:
        return None
    width, height = size.split("x")
    return int(width), int(height)


def find_adb(sdk_root: str | None) -> str:
    """The ``adb`` of the SDK, else the one on ``PATH``."""
    if sdk_root:
        for ext in (".exe", "") if platform.system().lower() == "windows" else ("",):
            candidate = Path(sdk_root) / "platform-tools" / f"adb{ext}"
            if candidate.exists():
                return str(candidate)
    found = shutil.which("adb")
    if found:
        return found
    raise FileNotFoundError("adb not found. Install the Android SDK or set ANDROID_HOME.")


def run_adb(
    argv: list[str], *, timeout: Optional[float], **options: Any
) -> subprocess.CompletedProcess:
    """Run ``adb`` and return its bytes. Blocks."""
    try:
        return subprocess.run(argv, capture_output=True, timeout=timeout, **options)
    except subprocess.TimeoutExpired as error:
        # Its message and repr have the command, and that has the text that was typed.
        error.cmd = "adb"
        error.args = (error.cmd, timeout)
        raise


class AdbForwards:
    """The forwards of one device. ``run`` runs ``adb`` with the given
    arguments for that device and blocks until it is done."""

    def __init__(self, run: Callable[..., subprocess.CompletedProcess]) -> None:
        self._run = run
        self._open: list[TunnelInfo] = []

    async def open(self, sandbox_port: int | str) -> TunnelInfo:
        """Forward a TCP port or abstract socket of the device to a free host port."""
        kind = "localabstract" if isinstance(sandbox_port, str) else "tcp"
        port = await acquire(self._add, f"{kind}:{sandbox_port}", discard=self._remove)
        info = TunnelInfo(host="localhost", port=port, sandbox_port=sandbox_port)
        self._open.append(info)
        return info

    async def close(self, info: TunnelInfo) -> None:
        """Remove the forward. Raises when the port may still be reachable."""
        await asyncio.to_thread(self._remove, info.port)
        self._open = [i for i in self._open if i is not info]

    async def close_all(self) -> None:
        """Remove what is left of the forwards: the adb server would keep them,
        and the device's ports reachable on this machine, after this process."""

        async def close(info: TunnelInfo) -> None:
            try:
                await self.close(info)
            except Exception as error:  # noqa: BLE001 - reported, not raised
                logger.warning("Failed to remove the adb forward of port %s: %s", info.port, error)

        try:
            await run_all([partial(close, info) for info in self._open])
        finally:
            self._open.clear()

    def _add(self, target: str) -> int:
        result = self._run("forward", "tcp:0", target)
        if result.returncode != 0:
            raise RuntimeError(f"adb forward failed: {result.stderr.decode(errors='replace')}")
        return int(result.stdout.decode().strip())

    def _remove(self, port: int) -> None:
        result = self._run("forward", "--remove", f"tcp:{port}")
        error = result.stderr.decode(errors="replace").strip()
        if result.returncode != 0 and not _GONE.search(error):
            raise RuntimeError(f"adb forward --remove failed: {error}")
