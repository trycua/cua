"""Async general getters - command execution, terminal output."""

from typing import Any, Dict, Optional

from ...commands import command_line
from .base import require


async def get_vm_command_line(session, config: Dict[str, Any]) -> Optional[str]:
    """Execute a command and return stdout.

    Config:
        command (str or list): Command to execute
        shell (bool): Whether to use shell (default: False)

    Returns:
        Command output as string
    """
    result = await session.run_command(command_line(require(config, "command")))
    stdout = result.stdout if hasattr(result, "stdout") else str(result)
    stderr = getattr(result, "stderr", "")
    # Metrics such as "not_contain" would pass on the missing output. (findstr
    # also exits non-zero when it finds nothing, but has no error to report.)
    if getattr(result, "exit_code", 0) != 0 and stderr.strip() and not stdout.strip():
        raise RuntimeError(f"the command failed: {stderr}")
    return stdout


async def get_vm_command_error(session, config: Dict[str, Any]) -> Optional[str]:
    """Execute a command and return stderr.

    Config:
        command (str or list): Command to execute

    Returns:
        Command stderr as string
    """
    result = await session.run_command(command_line(require(config, "command")))

    if hasattr(result, "stderr"):
        return result.stderr
    return ""


async def get_vm_terminal_output(session, config: Dict[str, Any]) -> Optional[str]:
    """Get terminal output.

    Note: This is a simplified implementation. The original WAA used
    a persistent terminal session.

    Returns:
        Last terminal output or None
    """
    raise NotImplementedError("vm_terminal_output needs a persistent terminal session")
