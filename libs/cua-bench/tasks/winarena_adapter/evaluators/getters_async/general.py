"""Async general getters - command execution, terminal output."""

from typing import Any, Dict, Optional

from .base import require


async def get_vm_command_line(session, config: Dict[str, Any]) -> Optional[str]:
    """Execute a command and return stdout.

    Config:
        command (str): Command to execute
        shell (bool): Whether to use shell (default: False)

    Returns:
        Command output as string
    """
    command = require(config, "command")

    result = await session.run_command(command)

    if hasattr(result, "stdout"):
        return result.stdout
    return str(result)


async def get_vm_command_error(session, config: Dict[str, Any]) -> Optional[str]:
    """Execute a command and return stderr.

    Config:
        command (str): Command to execute

    Returns:
        Command stderr as string
    """
    command = require(config, "command")

    result = await session.run_command(command)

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
