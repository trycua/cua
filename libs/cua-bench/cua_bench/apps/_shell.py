"""Quoting for values that app launchers put into shell commands."""

from __future__ import annotations

import base64
import re
import shlex
from typing import Optional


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


def powershell(script: str) -> str:
    """A cmd.exe command that runs the PowerShell ``script`` as it is written."""
    # Encoded, so that neither cmd.exe nor PowerShell reinterprets a quote.
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    return (
        f"powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {encoded}"
    )


def windows_start_newest(program: str, argument: Optional[str] = None) -> str:
    """Start the newest installed ``program``, with at most one argument.

    ``program`` is a path below Program Files, with ``*`` for a directory whose
    name depends on the version. cmd.exe has no wildcards inside a path.
    """
    start = "Start-Process -FilePath $program.FullName"
    if argument is not None:
        # PowerShell also ends a literal at a typographic single quote.
        literal = re.sub("(['\u2018\u2019\u201a\u201b])", r"\1\1", windows_arg(argument))
        start += f" -ArgumentList '{literal}'"
    return powershell(f"""$ErrorActionPreference = 'Stop'
$program = Get-Item "$env:ProgramFiles\\{program}" -ErrorAction SilentlyContinue |
  Sort-Object {{ $_.VersionInfo.FileMajorPart }}, {{ $_.VersionInfo.FileMinorPart }} |
  Select-Object -Last 1
if (-not $program) {{ throw 'not installed: {program}' }}
{start}
""")
