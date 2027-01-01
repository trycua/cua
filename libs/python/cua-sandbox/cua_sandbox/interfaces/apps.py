"""Apps interface — install and launch apps from the cua-sandbox-apps catalog."""

from __future__ import annotations

from typing import Optional

from cua_sandbox._guest_commands import (
    WINDOWS_TEMP_COMMAND,
    powershell_command,
    powershell_file_content,
    powershell_run_file,
    windows_script_path,
)
from cua_sandbox.interfaces.files import Files
from cua_sandbox.interfaces.shell import CommandResult, Shell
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
        if os_type == "windows":
            command = powershell_command(await self._upload_powershell(script))
        else:
            command = f"bash -c {_sh_quote(script)}"
        return await Shell(self._t).run(command, timeout=900)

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
        if os_type == "windows":
            # A terminal on Windows runs its command in PowerShell.
            command = await self._upload_powershell(script)
        else:
            command = f"bash -c {_sh_quote(script)}"
        result = await self._t.pty_create(command=command)
        pid = result.get("pid") if isinstance(result, dict) else None
        return CommandResult(stdout=str(pid or ""), stderr="", returncode=0)

    async def _upload_powershell(self, script: str) -> str:
        """Upload ``script`` to a Windows guest; returns the PowerShell code that runs it."""
        temp = await Shell(self._t).run(WINDOWS_TEMP_COMMAND, timeout=60)
        if not temp.success:
            raise RuntimeError(f"Cannot find the temporary folder of the guest: {temp.stderr}")
        path = windows_script_path(temp.stdout)
        await Files(self._t).write_bytes(path, powershell_file_content(script))
        return powershell_run_file(path)


def _sh_quote(s: str) -> str:
    return "'" + s.replace("'", "'\\''") + "'"
