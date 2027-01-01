"""Layer executor — runs Image layers through cua-spacesd.

Given a sandbox's cua-spacesd (a ``cua.SpacesdClient``, a ``cua.Sandbox``
handle, or its URL), translates each Image layer dict into shell commands and
file uploads (ProcessService / FilesystemService) and executes them in order.
"""

from __future__ import annotations

import asyncio
import base64
import logging
import ntpath
import os
import re
import shlex
import time
from pathlib import Path
from typing import Any, Optional

from cua_sandbox._guest_commands import (
    WINDOWS_TEMP_COMMAND,
    PowerShellExpression,
    check_packages,
    powershell_command,
    powershell_file_content,
    powershell_quote,
    powershell_run,
    powershell_run_file,
    private_guest_path,
    sudo_prefix,
    windows_script_path,
    write_env,
)
from cua_sandbox.builder._downloads import INSTALL_UV_SH

logger = logging.getLogger(__name__)

#: Run as root with: the uploaded file, its destination and the name of its
#: source, which it keeps in a destination that is a directory (as with ``cp``).
_INSTALL_FILE_SH = r"""set -eu
dst="$2"
case "$dst" in
*/) mkdir -p -- "$dst" ;;
*) mkdir -p -- "$(dirname -- "$dst")" ;;
esac
[ ! -d "$dst" ] || dst="${dst%/}/$3"
if [ -d "$dst" ]; then
    echo "$dst is a directory" >&2
    exit 1
fi
mv -f -- "$1" "$dst"
"""

_OS_EXT = {"linux": "sh", "macos": "sh", "android": "sh", "windows": "ps1"}


#: As in the catalog. An ID can come from a serialized image, and is part of a path.
_APP_ID_RE = re.compile(r"[a-z0-9][a-z0-9-]{0,63}")


def _find_app_script(app_id: str, os_type: str, kind: str) -> str | None:
    """The text of a script of *app_id* in cua-sandbox-apps, or None if not found."""
    if not isinstance(app_id, str) or not _APP_ID_RE.fullmatch(app_id):
        raise ValueError(f"Invalid app id {app_id!r}: use lowercase letters, digits and hyphens")
    try:
        import cua_sandbox_apps
    except ImportError:
        return None
    ext = _OS_EXT.get(os_type, "sh")
    apps_dir = Path(cua_sandbox_apps.__file__).parent / "apps"
    script_path = apps_dir / app_id / os_type / f"{kind}.{ext}"
    return script_path.read_text(encoding="utf-8") if script_path.is_file() else None


def _find_app_install_script(app_id: str, os_type: str) -> str | None:
    """Locate the install script for *app_id* from cua-sandbox-apps."""
    return _find_app_script(app_id, os_type, "install")


def _find_app_launch_script(app_id: str, os_type: str) -> str | None:
    """Locate the launch script for *app_id* from cua-sandbox-apps."""
    return _find_app_script(app_id, os_type, "launch")


class LayerExecutor:
    """Execute Image layer specs against a running cua-spacesd."""

    def __init__(
        self,
        target: Any,
        timeout: float = 600,
        os_type: str = "linux",
        *,
        token: Optional[str] = None,
        ready_timeout: float = 300,
    ):
        """
        Args:
            target: the spacesd URL (``http://host:3211``) or a connected
                ``cua.SpacesdClient``.
            timeout: default per-command timeout in seconds.
            os_type: guest OS; ``run`` layers are wrapped per OS.
            token: spacesd token for a URL target.
            ready_timeout: how long to wait for the driver to answer (a VM
                that just booted starts it late).
        """
        self.os_type = os_type  # "linux", "macos", "windows", "android"
        self.timeout = timeout
        self._token = token
        self._ready_timeout = ready_timeout
        if isinstance(target, str):
            self.base_url = target.rstrip("/")
            self._env: Any = None
        else:
            self.base_url = None
            self._env = target

    @classmethod
    async def for_sandbox(
        cls, handle: Any, *, os_type: str = "linux", ready_timeout: float = 300
    ) -> "LayerExecutor":
        """An executor for a ``cua.Sandbox`` handle (waits for the driver)."""
        env = await _wait_for_env(lambda: handle.spacesd(15_000), ready_timeout)
        return cls(env, os_type=os_type, ready_timeout=ready_timeout)

    async def _client(self) -> Any:
        if self._env is None:
            from cua_sandbox._sdk import connect_url

            url = self.base_url
            assert url is not None
            sandbox = await connect_url(url, self._token)
            self._env = await _wait_for_env(lambda: sandbox.spacesd(15_000), self._ready_timeout)
        return self._env

    async def run_command(self, command: str, timeout: float | None = None) -> dict:
        """Run a shell command in the guest and return the result dict."""
        from cua_sandbox.transport.env import _output_dict

        t = timeout or self.timeout
        env = await self._client()
        return _output_dict(await env.sh(command, int(t * 1000)))

    async def write_file(
        self,
        path: str,
        content_b64: str,
        timeout: float | None = None,
        *,
        permissions: int | None = None,
    ) -> dict:
        """Upload a file to the guest (chunked, SHA-256 verified). It is created
        with the Unix ``permissions``, or the default ones."""
        env = await self._client()
        options = None
        if permissions is not None:
            from cua_sandbox._sdk import native

            options = native().UploadOptions(permissions=permissions)
        try:
            await env.upload(path, base64.b64decode(content_b64), options)
        except Exception as error:  # noqa: BLE001 - reported like a failed layer
            return {"success": False, "return_code": 1, "error": str(error)}
        return {"success": True, "return_code": 0}

    async def execute_layer(self, layer: dict) -> dict:
        """Execute a single Image layer and return the result."""
        lt = layer["type"]
        handler = getattr(self, f"_exec_{lt}", None)
        if handler is None:
            raise ValueError(f"Unknown layer type: {lt}")
        return await handler(layer)

    async def execute_layers(self, layers: list[dict]) -> list[dict]:
        """Execute all layers sequentially. Raises on first failure."""
        results = []
        for i, layer in enumerate(layers):
            lt = layer["type"]
            logger.info(f"Executing layer {i + 1}/{len(layers)}: {lt}")
            result = await self.execute_layer(layer)
            rc = result.get("return_code", result.get("returncode", -1))
            success = result.get("success", rc == 0)
            if not success or rc not in (0, None):
                detail = result.get("stderr") or result.get("error") or ""
                logger.error(f"Layer {lt} failed (rc={rc}): {detail}")
                raise RuntimeError(f"Layer {i + 1} ({lt}) failed with exit code {rc}: {detail}")
            logger.info(f"Layer {lt} completed successfully")
            results.append(result)
        return results

    # ── Per-layer-type handlers ──────────────────────────────────────────

    def _is_windows(self) -> bool:
        return self.os_type == "windows"

    async def _exec_run(self, layer: dict) -> dict:
        cmd = layer["command"]
        if self._is_windows():
            pass
        elif self.os_type == "linux":
            # Linux containers run as a non-root user; use sudo for root access
            cmd = f"sudo bash -c '. /etc/profile.d/cua-env.sh 2>/dev/null; {_bash_escape(cmd)}'"
        elif self.os_type == "macos":
            # macOS VMs: default password is "lume"; pipe it to sudo -S for root access
            cmd = (
                f"echo lume | sudo -S bash -c "
                f"'. /etc/profile.d/cua-env.sh 2>/dev/null; {_bash_escape(cmd)}'"
            )
        else:
            # Android: stock Android uses mksh/sh, not bash; env file is pushed by android_emulator
            cmd = f"sh -c '. /data/local/tmp/.cua_env 2>/dev/null; {_bash_escape(cmd)}'"
        return await self.run_command(cmd)

    async def _exec_apt_install(self, layer: dict) -> dict:
        pkgs = shlex.join(check_packages("apt", layer["packages"]))
        return await self.run_command(
            f"sudo DEBIAN_FRONTEND=noninteractive apt-get update -qq && "
            f"sudo DEBIAN_FRONTEND=noninteractive apt-get install -y {pkgs}"
        )

    async def _exec_brew_install(self, layer: dict) -> dict:
        pkgs = shlex.join(check_packages("brew", layer["packages"]))
        return await self.run_command(f"brew install {pkgs}", timeout=900)

    async def _exec_choco_install(self, layer: dict) -> dict:
        pkgs = check_packages("choco", layer["packages"])
        return await self.run_command(
            powershell_run(["choco", "install", "-y", *pkgs]), timeout=900
        )

    async def _exec_winget_install(self, layer: dict) -> dict:
        install = [
            "winget",
            "install",
            "--accept-source-agreements",
            "--accept-package-agreements",
            "-e",
            "--id",
        ]
        pkgs = check_packages("winget", layer["packages"])
        return await self.run_command(
            powershell_run(*([*install, pkg] for pkg in pkgs)), timeout=900
        )

    async def _exec_uv_install(self, layer: dict) -> dict:
        pkgs = check_packages("uv", layer["packages"])
        if self._is_windows():
            project = PowerShellExpression("(Join-Path $env:USERPROFILE 'cua-server')")
            return await self.run_command(
                powershell_run(["uv", "add", "--directory", project, *pkgs]), timeout=600
            )
        # Linux/macOS: install uv if missing, then install packages system-wide. Only
        # root can write to the system Python of Linux, and sudo has a PATH of its own.
        # Homebrew's belongs to the user.
        sudo = 'sudo env PATH="$PATH" ' if self.os_type == "linux" else ""
        return await self.run_command(
            f"{INSTALL_UV_SH}{sudo}uv pip install --system --break-system-packages "
            f"{shlex.join(pkgs)}",
            timeout=600,
        )

    async def _exec_pip_install(self, layer: dict) -> dict:
        pkgs = check_packages("pip", layer["packages"])
        if self._is_windows():
            return await self.run_command(powershell_run(["pip", "install", *pkgs]), timeout=600)
        return await self.run_command(
            f"pip3 install --break-system-packages {shlex.join(pkgs)}", timeout=600
        )

    async def _exec_env(self, layer: dict) -> dict:
        variables = layer.get("variables", {})
        return await write_env(self, variables.items(), self.os_type, layer=True)

    async def _exec_copy(self, layer: dict) -> dict:
        src = layer["src"]
        dst = layer["dst"]
        if not os.path.exists(src):
            return {"success": False, "return_code": 1, "error": f"Source not found: {src}"}
        with open(src, "rb") as f:
            content_b64 = base64.b64encode(f.read()).decode()
        name = os.path.basename(src)
        if self._is_windows():
            if dst.endswith(("\\", "/")):
                dst += name
            dst_dir = ntpath.dirname(dst)
            if dst_dir:
                made = await self.run_command(
                    powershell_command(
                        f"[void][IO.Directory]::CreateDirectory({powershell_quote(dst_dir)})"
                    )
                )
                if not made.get("success"):
                    return made
            result = await self.write_file(dst, content_b64)
            if not result.get("success", False):
                return {"success": False, "return_code": 1, "error": result.get("error", "")}
            return {"success": True, "return_code": 0}
        # Linux/macOS: write to temp then sudo mv to handle root-owned destinations
        tmp_path = private_guest_path()
        result = await self.write_file(tmp_path, content_b64)
        if not result.get("success", False):
            return {"success": False, "return_code": 1, "error": result.get("error", "")}
        r = await self.run_command(
            f"{sudo_prefix(self.os_type)} sh -c {_sh_quote(_INSTALL_FILE_SH)} cua-copy "
            f"{tmp_path} {_sh_quote(dst)} {_sh_quote(name)}; "
            f"code=$?; rm -f {tmp_path}; exit $code"
        )
        rc = r.get("return_code", r.get("returncode", -1))
        return {"success": rc == 0, "return_code": rc, "stderr": r.get("stderr", "")}

    async def _exec_app_install(self, layer: dict) -> dict:
        """Install an app from cua-sandbox-apps. Reads its install script and runs it."""
        app_id = layer["app_id"]
        # Locate the install script from the apps catalog
        script = _find_app_install_script(app_id, self.os_type)
        if script is None:
            return {
                "success": False,
                "return_code": 1,
                "stderr": f"No install script found for app '{app_id}' on {self.os_type}. "
                f"Install cua-sandbox-apps or run 'cua-sandbox-apps generate' first.",
            }
        if self._is_windows():
            temp = await self.run_command(WINDOWS_TEMP_COMMAND)
            if not temp.get("success"):
                return temp
            path = windows_script_path(temp["stdout"])
            content_b64 = base64.b64encode(powershell_file_content(script)).decode()
            written = await self.write_file(path, content_b64)
            if not written.get("success"):
                return written
            return await self.run_command(
                powershell_command(powershell_run_file(path)), timeout=900
            )
        return await self.run_command(f"bash -c {_sh_quote(script)}", timeout=900)

    async def _exec_expose(self, layer: dict) -> dict:
        # Expose is a no-op at layer execution time — ports are mapped by the runtime
        return {"success": True, "return_code": 0}

    async def _exec_apk_install(self, layer: dict) -> dict:
        # APK install: transfer the APK file to the device and install via adb
        apk_paths = layer.get("packages", [])
        results = []
        for apk_path in apk_paths:
            if not os.path.exists(apk_path):
                return {
                    "success": False,
                    "return_code": 1,
                    "error": f"APK not found: {apk_path}",
                }
            remote_path = f"/data/local/tmp/{os.path.basename(apk_path)}"
            with open(apk_path, "rb") as f:
                content_b64 = base64.b64encode(f.read()).decode()
            r = await self.write_file(remote_path, content_b64)
            if not r.get("success", False):
                return r
            r = await self.run_command(f"pm install -r {shlex.quote(remote_path)}", timeout=120)
            if not r.get("success", False):
                return r
            results.append(r)
        return results[-1] if results else {"success": True, "return_code": 0}

    async def _exec_pwa_install(self, layer: dict) -> dict:
        # PWA install — just a placeholder; actual install happens via the sandbox
        return {"success": True, "return_code": 0}


async def _wait_for_env(open_env: Any, ready_timeout: float) -> Any:
    """Connect to cua-spacesd, retrying while it is not up yet."""
    from cua_sandbox._sdk import SpacesdNotAvailable, is_env_not_available

    deadline = time.monotonic() + ready_timeout
    delay = 1.0
    while True:
        try:
            return await open_env()
        except Exception as error:  # noqa: BLE001 - classified below
            if not is_env_not_available(error):
                raise
            if time.monotonic() >= deadline:
                raise SpacesdNotAvailable(
                    f"cua-spacesd did not answer within {ready_timeout:.0f}s: {error}"
                ) from error
            await asyncio.sleep(delay)
            delay = min(delay * 2, 5.0)


def _bash_escape(s: str) -> str:
    """Escape a command string for embedding inside single-quoted bash -c '...'."""
    # Replace single quotes: end the single-quote, add escaped single-quote, restart
    return s.replace("'", "'\\''")


def _sh_quote(s: str) -> str:
    """Wrap string in single quotes, escaping any existing single quotes."""
    return "'" + _bash_escape(s) + "'"
