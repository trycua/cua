"""Values that reach a QEMU command line: names, paths and listen addresses."""

from __future__ import annotations

import re
from pathlib import Path

_SANDBOX_NAME = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}")

#: No human monitor. By default QEMU puts one on a VNC console, where it can
#: run host commands.
NO_MONITOR = ("-monitor", "none")


def validate_sandbox_name(name: str) -> str:
    """Return ``name`` when it is safe in file names and QEMU options."""
    if not isinstance(name, str) or not _SANDBOX_NAME.fullmatch(name):
        raise ValueError(
            f"Invalid sandbox name {name!r}: use 1 to 64 letters, digits, '.', '_' or '-', "
            "starting with a letter or digit"
        )
    return name


def opt_value(value: str | Path) -> str:
    """``value`` inside a comma-separated QEMU option (``-drive file=...``).

    QEMU reads ``,,`` as a literal comma, so no path can add options.
    """
    return str(value).replace(",", ",,")


def vnc_args(display: int) -> list[str]:
    """VNC on loopback only: it has no password."""
    return ["-vnc", f"127.0.0.1:{int(display)}"]


def win_to_wsl(path: Path | str) -> str:
    """Convert a Windows path to its WSL ``/mnt/<drive>/...`` path."""
    text = str(path).replace("\\", "/")
    if len(text) >= 2 and text[1] == ":":
        return f"/mnt/{text[0].lower()}{text[2:]}"
    return text


def wsl_to_win(path: str) -> str:
    """The reverse of :func:`win_to_wsl`; other paths are returned as they are."""
    match = re.match(r"/mnt/([a-z])(/.*)", path)
    return f"{match[1].upper()}:{match[2]}" if match else path
