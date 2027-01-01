"""Tart runtime — uses Cirrus Labs' Tart CLI for Apple VZ framework VMs.

Tart manages macOS and Linux VMs using Apple's Virtualization.framework.
It supports pulling OCI images from registries (ghcr.io, etc.), running
headless VMs with VNC on the host side, and SSH into the guest.

Default SSH credentials for Tart VMs: admin/admin.
VNC is exposed on a random localhost port with a random password (parsed from stderr).

Usage::

    from cua_sandbox.runtime import TartRuntime

    async with sandbox(
        local=True,
        image=Image.from_registry("ghcr.io/cirruslabs/macos-tahoe-base:latest"),
        runtime=TartRuntime(),
        name="my-macos-vm",
    ) as sb:
        await sb.shell.run("uname -a")
        screenshot = await sb.screenshot()

A VM belongs to Cua only when its directory holds the ownership record that
:meth:`TartRuntime.start` writes. The record moves with ``tart rename``, is not
copied by ``tart clone`` and goes with ``tart delete``, so it never outlives the
VM. Only a VM that has one is ever stopped or deleted.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import shutil
import uuid
from pathlib import Path
from typing import Optional

from cua_sandbox._names import validate_sandbox_name
from cua_sandbox._paths import home_tag
from cua_sandbox._sdk import Unsupported
from cua_sandbox.image import Image
from cua_sandbox.runtime.base import Runtime, RuntimeInfo

logger = logging.getLogger(__name__)

TART_DEFAULT_USERNAME = "admin"
TART_DEFAULT_PASSWORD = "admin"


def _has_tart() -> bool:
    return shutil.which("tart") is not None


#: The ownership record in the directory of each VM this runtime creates.
OWNER_FILE = ".cua-sandbox.json"
#: The VM's pinned SSH host key. It is next to the record, so it lives exactly
#: as long as the VM: a new VM of the same name gets a new pin.
HOST_KEY_FILE = ".cua-sandbox-host-key"


def _vm_dir(name: str) -> Path:
    """Where Tart keeps the local VM ``name``."""
    home = os.environ.get("TART_HOME")
    return (Path(home) if home else Path.home() / ".tart") / "vms" / validate_sandbox_name(name)


def owner_record(name: str) -> Optional[dict]:
    """The ownership record of the VM ``name``, or None when there is no such
    VM or this cua home did not create it under that name."""
    try:
        record = json.loads((_vm_dir(name) / OWNER_FILE).read_text())
    except (OSError, ValueError):
        return None
    if not isinstance(record, dict):
        return None
    return record if (record.get("name"), record.get("home")) == (name, home_tag()) else None


async def _tart(*args: str) -> tuple[int, str, str]:
    """Run ``tart`` to completion; it does not outlive a cancelled caller."""
    proc = await asyncio.create_subprocess_exec(
        "tart", *args, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE
    )
    try:
        stdout, stderr = await proc.communicate()
    except BaseException:
        if proc.returncode is None:
            proc.kill()
            await proc.wait()
        raise
    return proc.returncode or 0, stdout.decode(), stderr.decode()


async def _drain(stream: asyncio.StreamReader, tail: Optional[bytearray] = None) -> None:
    """Read ``stream`` to its end, keeping its last bytes in ``tail``. A process
    whose output nobody reads stops once the pipe is full."""
    while chunk := await stream.read(65536):
        if tail is not None:
            tail += chunk
            del tail[:-4096]


async def _vm_exists(name: str) -> bool:
    if os.path.lexists(_vm_dir(name)):
        return True
    code, stdout, stderr = await _tart("list", "--source", "local", "--quiet")
    if code != 0:
        raise RuntimeError(f"tart list failed: {stderr.strip()}")
    # VM names are directory names, on a file system that ignores case.
    return name.casefold() in (line.strip().casefold() for line in stdout.splitlines())


def _refuse_image_steps(image: Image) -> None:
    """Refuse an image with env, files or layers: nothing here applies them, and
    the VM would come up without them. Names the steps, never their values."""
    steps = [name for name, used in (("env", image._env), ("copy", image._files)) if used]
    steps += dict.fromkeys(layer["type"] for layer in image._layers)
    if steps:
        raise Unsupported(
            f"TartRuntime does not apply image steps ({', '.join(steps)}). Bake them into the "
            "image, or run them in the sandbox with sb.shell.run()"
        )


async def _refuse_existing(name: str) -> None:
    if not await _vm_exists(name):
        return
    if owner_record(name):
        hint = f"delete it first with Sandbox.delete({name!r}), or use another name"
    else:
        hint = "cua did not create it, so use another name"
    raise RuntimeError(f"A Tart VM named {name!r} already exists; {hint}")


def _not_owned(name: str) -> RuntimeError:
    return RuntimeError(
        f"Refusing to stop or delete Tart VM {name!r}: this cua home did not create it. "
        f"If you do want it gone, run `tart delete {name}`"
    )


class TartRuntime(Runtime):
    """Apple Virtualization.framework runtime via Tart CLI.

    Uses VNC (host-side, random port) for screenshots and SSH for shell commands.

    ``start()`` always creates a new VM and refuses a name that is taken. It
    raises ``Unsupported`` for an image with env, files or layers.
    ``stop()`` deletes an ephemeral VM and only stops a persistent one. The VM
    is persistent when either this runtime or the sandbox is not ephemeral.
    """

    def __init__(
        self,
        *,
        ephemeral: bool = True,
        cpu_count: Optional[int] = None,
        memory_mb: Optional[int] = None,
        disk_gb: Optional[int] = None,
        display: str = "1024x768",
        ssh_username: str = TART_DEFAULT_USERNAME,
        ssh_password: str = TART_DEFAULT_PASSWORD,
    ):
        self.ephemeral = ephemeral
        self.cpu_count = cpu_count
        self.memory_mb = memory_mb
        self.disk_gb = disk_gb
        self.display = display
        self.ssh_username = ssh_username
        self.ssh_password = ssh_password
        self._proc: Optional[asyncio.subprocess.Process] = None
        self._drains: list[asyncio.Task] = []
        self._vm_name: Optional[str] = None
        self.vnc_host: Optional[str] = None
        self.vnc_port: Optional[int] = None
        self.vnc_password: Optional[str] = None

    async def start(self, image: Image, name: str, **opts) -> RuntimeInfo:
        validate_sandbox_name(name)
        if not _has_tart():
            raise RuntimeError("Tart CLI not found. Install via: brew install cirruslabs/cli/tart")

        registry_ref = image._registry
        if not registry_ref:
            raise ValueError(
                "TartRuntime requires an OCI registry image. "
                "Use Image.from_registry('ghcr.io/...') to specify one."
            )
        _refuse_image_steps(image)
        # Before the pull, which can take minutes. `tart rename` checks again.
        await _refuse_existing(name)

        logger.info(f"Pulling {registry_ref} ...")
        code, _, stderr = await _tart("pull", registry_ref)
        if code != 0:
            raise RuntimeError(f"tart pull failed: {stderr}")

        await self._create_vm(
            registry_ref,
            name,
            ephemeral=self._is_ephemeral(opts),
            cpu_count=opts.get("cpu_count"),
            memory_mb=opts.get("memory_mb"),
            disk_gb=opts.get("disk_size_gb"),
        )
        try:
            return await self._run_vm(registry_ref, name)
        except BaseException:
            # Nobody has used the new VM yet, so a failed start leaves none.
            try:
                await self.remove(name)
            except Exception as error:  # noqa: BLE001 - keep the start error
                logger.warning(f"Failed to remove Tart VM {name} after a failed start: {error}")
            raise

    def _is_ephemeral(self, opts: dict) -> bool:
        requested = opts.get("ephemeral")
        return self.ephemeral and (requested is None or bool(requested))

    async def _create_vm(
        self,
        registry_ref: str,
        name: str,
        *,
        ephemeral: bool,
        cpu_count: Optional[int] = None,
        memory_mb: Optional[int] = None,
        disk_gb: Optional[int] = None,
    ) -> None:
        """Clone and configure under a temporary name, then take ``name``.

        ``tart rename`` refuses a name that is taken, so no failure here can
        touch a VM other than the temporary one.
        """
        temp = f"cua-tmp-{uuid.uuid4().hex}"
        try:
            code, _, stderr = await _tart("clone", registry_ref, temp)
            if code != 0:
                raise RuntimeError(f"tart clone failed: {stderr}")

            cpu_count = cpu_count or self.cpu_count
            memory_mb = memory_mb or self.memory_mb
            disk_gb = disk_gb or self.disk_gb
            set_args = []
            if cpu_count:
                set_args += ["--cpu", str(cpu_count)]
            if memory_mb:
                set_args += ["--memory", str(memory_mb)]
            if disk_gb:
                set_args += ["--disk-size", str(disk_gb)]
            if self.display:
                set_args += ["--display", self.display]
            if set_args:
                code, _, stderr = await _tart("set", temp, *set_args)
                if code != 0:
                    raise RuntimeError(f"tart set failed: {stderr}")

            record = {"id": temp, "name": name, "home": home_tag(), "ephemeral": ephemeral}
            (_vm_dir(temp) / OWNER_FILE).write_text(json.dumps(record))

            code, _, stderr = await _tart("rename", temp, name)
            if code != 0:
                raise RuntimeError(f"tart rename failed: {stderr}")
        except BaseException:
            await _tart("delete", temp)
            raise

    async def _run_vm(self, registry_ref: str, name: str) -> RuntimeInfo:
        self._vm_name = name
        self.vnc_host = self.vnc_port = self.vnc_password = None

        # Start VM headless with VNC
        run_cmd = ["tart", "run", name, "--no-graphics", "--vnc-experimental"]
        logger.info(f"Starting VM: {' '.join(run_cmd)}")
        self._proc = await asyncio.create_subprocess_exec(
            *run_cmd,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        assert self._proc.stdout and self._proc.stderr
        errors = bytearray()
        stderr_drain = asyncio.create_task(_drain(self._proc.stderr, errors))
        self._drains = [stderr_drain]

        # Parse VNC URL from stdout (e.g. "vnc://:password@127.0.0.1:61777")
        vnc_line = await self._read_vnc_line(timeout=10)
        self._drains.append(asyncio.create_task(_drain(self._proc.stdout)))
        if vnc_line:
            m = re.search(r"vnc://:([^@]+)@([^:]+):(\d+)", vnc_line)
            if m:
                self.vnc_password = m.group(1)
                self.vnc_host = m.group(2)
                self.vnc_port = int(m.group(3))
                logger.info(f"VNC available at {self.vnc_host}:{self.vnc_port}")

        if not self.vnc_port:
            raise RuntimeError("Could not parse VNC port from tart output")

        # Brief check that it didn't crash
        if self._proc.returncode is not None:
            await stderr_drain
            raise RuntimeError(f"Tart VM crashed on launch: {errors.decode(errors='replace')}")

        # Get VM IP for SSH
        ip = await self._get_ip(name, timeout=120)
        if not ip:
            raise RuntimeError(f"Could not get IP for Tart VM {name}")

        env = "mac" if "macos" in registry_ref.lower() or "mac" in registry_ref.lower() else "linux"

        return RuntimeInfo(
            host=ip,
            api_port=22,
            vnc_port=self.vnc_port,
            vnc_host=self.vnc_host or "127.0.0.1",
            vnc_password=self.vnc_password,
            ssh_port=22,
            ssh_username=self.ssh_username,
            ssh_password=self.ssh_password,
            ssh_host_key_file=str(_vm_dir(name) / HOST_KEY_FILE),
            name=name,
            environment=env,
        )

    async def _read_vnc_line(self, timeout: float = 10) -> Optional[str]:
        """Read stdout lines until we find the VNC URL."""
        if not self._proc or not self._proc.stdout:
            return None
        try:
            deadline = asyncio.get_event_loop().time() + timeout
            while asyncio.get_event_loop().time() < deadline:
                line = await asyncio.wait_for(
                    self._proc.stdout.readline(),
                    timeout=max(0.1, deadline - asyncio.get_event_loop().time()),
                )
                if not line:  # tart exited
                    return None
                text = line.decode().strip()
                if "vnc://" in text.lower():
                    return text
        except (asyncio.TimeoutError, Exception):
            pass
        return None

    async def _get_ip(self, name: str, timeout: int = 120) -> Optional[str]:
        try:
            _, stdout, _ = await asyncio.wait_for(
                _tart("ip", name, "--wait", str(timeout)), timeout=timeout + 10
            )
            ip = stdout.strip()
            if ip:
                logger.info(f"VM {name} IP: {ip}")
                return ip
        except (asyncio.TimeoutError, Exception) as e:
            logger.warning(f"Could not get VM IP: {e}")
        return None

    async def is_ready(self, info: RuntimeInfo, timeout: float = 120) -> bool:
        """Wait until SSH is reachable."""
        deadline = asyncio.get_event_loop().time() + timeout
        while asyncio.get_event_loop().time() < deadline:
            try:
                _, writer = await asyncio.wait_for(
                    asyncio.open_connection(info.host, 22), timeout=5
                )
                writer.close()
                logger.info(f"Tart VM {info.name} SSH is reachable")
                return True
            except (OSError, asyncio.TimeoutError):
                pass
            await asyncio.sleep(3)
        raise TimeoutError(f"Tart VM {info.name} SSH not ready within {timeout}s")

    async def stop(self, name: str) -> None:
        """Stop the VM, and delete it when it is ephemeral.

        Raises ``RuntimeError`` for a VM that Cua did not create.
        """
        await self._stop(name, delete=False)

    async def remove(self, name: str) -> None:
        """Stop and delete the VM, ephemeral or not.

        Raises ``RuntimeError`` for a VM that Cua did not create.
        """
        await self._stop(name, delete=True)

    async def _stop(self, name: str, *, delete: bool) -> None:
        validate_sandbox_name(name)
        record = owner_record(name)
        if record is None:
            if await _vm_exists(name):
                raise _not_owned(name)
            return
        code, _, stderr = await _tart("stop", name)

        if self._vm_name == name and self._proc and self._proc.returncode is None:
            self._proc.terminate()
            try:
                await asyncio.wait_for(self._proc.wait(), timeout=10)
            except asyncio.TimeoutError:
                self._proc.kill()
                await self._proc.wait()
            self._proc = None
        elif code != 0 and "is not running" not in stderr:
            raise RuntimeError(f"tart stop failed: {stderr}")

        if delete or record.get("ephemeral") is True:
            # Stopping takes a while: the name may be another VM's by now.
            if owner_record(name) != record:
                raise _not_owned(name)
            code, _, stderr = await _tart("delete", name)
            if code != 0:
                raise RuntimeError(f"tart delete failed: {stderr}")
            logger.info(f"Deleted Tart VM: {name}")
