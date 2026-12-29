"""Quoting for values that app launchers put into shell commands."""

from __future__ import annotations

import re
import shlex


def posix_path(path: str) -> str:
    """``path`` as one sh word. Only a leading ``~`` keeps its meaning."""
    home = re.match(r"~[A-Za-z0-9._-]*(/|$)", path)
    prefix = home.group() if home else ""
    rest = path[len(prefix) :]
    return prefix + (shlex.quote(rest) if rest or not prefix else "")


def windows_arg(value: str) -> str:
    """``value`` as one double-quoted cmd.exe argument."""
    if re.search(r'["%\r\n\x00]', value) or value.endswith("\\"):
        raise ValueError(f"not usable as a Windows argument: {value!r}")
    return f'"{value}"'
