"""Base utilities for async getters.

All async getters receive a `session` object (cua-bench DesktopSession)
and a `config` dict with getter-specific parameters.

The session provides async methods that make HTTP calls to cua-computer-server:
- session.run_command(cmd) -> CommandResult
- session.read_bytes(path) -> bytes
- session.read_text(path) -> str
- session.file_exists(path) -> bool
- session.get_accessibility_tree() -> dict
- session.new_file(name) -> Path, a private local file of this run
- etc.

A missing file on the VM reads as None. Any other failure raises: a getter
must not turn an error into a value that would be graded.
"""

import base64
import re
from typing import Any, Dict, Optional


def require(config: Dict[str, Any], key: str) -> Any:
    """``config[key]``; a getter without its parameters cannot answer."""
    value = config.get(key)
    if not value:
        raise ValueError(f"the {config.get('type')!r} getter needs {key!r}")
    return value


def parse_bool(result: Dict[str, Any]) -> bool:
    """The true/false a script printed; anything else means that it failed."""
    answer = result["stdout"].strip().lower()
    if answer not in ("true", "false"):
        raise RuntimeError(
            f"expected true or false, got {result['stdout']!r} "
            f"(exit code {result['exit_code']}): {result['stderr']}"
        )
    return answer == "true"


def ps_quote(text: str) -> str:
    """``text`` as a PowerShell string literal."""
    # PowerShell takes the typographic single quotes for the plain one.
    return "'" + re.sub("(['\u2018\u2019\u201a\u201b])", r"\1\1", text) + "'"


async def run_powershell(session, script: str) -> Dict[str, Any]:
    """Run a PowerShell script (any quotes, any number of lines) on the VM.

    Args:
        session: cua-bench DesktopSession
        script: PowerShell script to run

    Returns:
        Dict with 'stdout', 'stderr', 'exit_code'
    """
    # Encoded: cmd.exe, which runs the command, would end a script at its first
    # newline and expand its quotes. Progress records would end up in stderr.
    script = f"$ProgressPreference = 'SilentlyContinue'\n{script}"
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    result = await session.run_command(f"powershell -NoProfile -EncodedCommand {encoded}")

    return {
        "stdout": result.stdout if hasattr(result, "stdout") else str(result),
        "stderr": result.stderr if hasattr(result, "stderr") else "",
        "exit_code": result.exit_code if hasattr(result, "exit_code") else 0,
    }


async def get_registry_value(session, key_path: str, value_name: str) -> Optional[str]:
    """Get a Windows registry value.

    Args:
        session: cua-bench DesktopSession
        key_path: Registry key path (e.g., "HKCU:\\Software\\...")
        value_name: Name of the value to retrieve

    Returns:
        The value as a string, or None if not found
    """
    result = await run_powershell(
        session, f"Get-ItemPropertyValue -Path {ps_quote(key_path)} -Name {ps_quote(value_name)}"
    )

    if result["exit_code"] == 0 and result["stdout"]:
        return result["stdout"].strip()
    return None


async def get_registry_binary(session, key_path: str, value_name: str) -> Optional[bytes]:
    """Get a Windows registry binary value.

    Args:
        session: cua-bench DesktopSession
        key_path: Registry key path
        value_name: Name of the value to retrieve

    Returns:
        The binary value as bytes, or None if not found
    """
    # Get binary value as comma-separated bytes
    result = await run_powershell(
        session,
        f"(Get-ItemPropertyValue -Path {ps_quote(key_path)} -Name {ps_quote(value_name)}) -join ','",
    )

    if result["exit_code"] == 0 and result["stdout"]:
        try:
            byte_values = [int(b) for b in result["stdout"].strip().split(",")]
            return bytes(byte_values)
        except (ValueError, TypeError):
            return None
    return None
