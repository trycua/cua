"""Apps interface — install and launch apps from the cua-sandbox-apps catalog."""

from __future__ import annotations

from typing import Optional

from cua_sandbox.interfaces.shell import CommandResult
from cua_sandbox.transport.base import Transport

#: Transports say "mac"; the catalog's directories are named as in ``Image.os_type``.
_CATALOG_OS = {"mac": "macos", "darwin": "macos"}


class Apps:
    """Install and launch cataloged applications inside the sandbox."""

    def __init__(self, transport: Transport, os_type: Optional[str] = None):
        self._t = transport
        self._os_type = os_type

    async def _guest_os(self) -> str:
        """The guest's OS; the transport is asked once when the runtime did not say."""
        if not self._os_type:
            self._os_type = await self._t.get_environment()
        return _CATALOG_OS.get(self._os_type, self._os_type)

    async def install(self, app_id: str) -> CommandResult:
        """Install an app by its catalog ID (e.g. ``"unity"``, ``"godot-engine"``)."""
        from cua_sandbox.builder.executor import _find_app_install_script

        os_type = await self._guest_os()
        script = _find_app_install_script(app_id, os_type)
        if script is None:
            return CommandResult(
                stdout="",
                returncode=1,
                stderr=f"No install script for '{app_id}' on {os_type}. "
                f"Install cua-sandbox-apps or run 'cua-sandbox-apps generate'.",
            )
        result = await self._t.send(
            "run_command", command=f"bash -c {_sh_quote(script)}", timeout=900
        )
        if isinstance(result, dict):
            return CommandResult(
                stdout=result.get("stdout", ""),
                stderr=result.get("stderr", ""),
                returncode=result.get("return_code", result.get("returncode", -1)),
            )
        return CommandResult(
            stdout=getattr(result, "stdout", ""),
            stderr=getattr(result, "stderr", ""),
            returncode=getattr(result, "returncode", -1),
        )

    async def launch(self, app_id: str) -> CommandResult:
        """Launch a previously-installed app by its catalog ID."""
        from cua_sandbox.builder.executor import _find_app_launch_script

        os_type = await self._guest_os()
        script = _find_app_launch_script(app_id, os_type)
        if script is None:
            return CommandResult(
                stdout="",
                returncode=1,
                stderr=f"No launch script for '{app_id}' on {os_type}.",
            )
        result = await self._t.pty_create(command=f"bash -c {_sh_quote(script)}")
        pid = result.get("pid") if isinstance(result, dict) else None
        return CommandResult(stdout=str(pid or ""), stderr="", returncode=0)


def _sh_quote(s: str) -> str:
    return "'" + s.replace("'", "'\\''") + "'"
