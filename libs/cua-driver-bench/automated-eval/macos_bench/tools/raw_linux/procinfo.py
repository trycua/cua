# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Who a pid is: its name, command line and parent, read from /proc.

The raw-linux runner and the trial's AT-SPI census use it to name an app that does not answer on the AT-SPI bus. The
bus daemon still reports a hung app's pid, but a pid alone cannot say which process stalled once the trial is over.
"""

from __future__ import annotations

from pathlib import Path
from typing import Any

PROC = Path("/proc")
MAX_CMDLINE = 500


def _comm(base: Path) -> str | None:
    try:
        return (base / "comm").read_text("utf-8", "replace").strip()
    except OSError:
        return None


def identity(pid: int, proc: Path = PROC) -> dict[str, Any]:
    """Name, command line, executable, parent and start time of ``pid``; ``{"pid": pid, "gone": True}`` if unreadable."""
    base = proc / str(int(pid))
    name = _comm(base) if pid > 0 else None
    if name is None:
        return {"pid": pid, "gone": True}
    out: dict[str, Any] = {"pid": pid, "name": name}
    try:
        argv = [
            a.decode("utf-8", "replace") for a in (base / "cmdline").read_bytes().split(b"\0") if a
        ]
        out["cmdline"] = " ".join(argv)[:MAX_CMDLINE]
    except OSError:
        out["cmdline"] = None
    try:
        out["exe"] = str((base / "exe").readlink())
    except OSError:
        out["exe"] = None
    try:
        # field 22 (starttime) tells a reused pid apart; the fields after the ")" of comm start at field 3
        out["start_ticks"] = int((base / "stat").read_text().rsplit(")", 1)[1].split()[19])
    except (OSError, IndexError, ValueError):
        out["start_ticks"] = None
    ppid = None
    try:
        for line in (base / "status").read_text().splitlines():
            if line.startswith("PPid:"):
                ppid = int(line.split()[1])
                break
    except (OSError, IndexError, ValueError):
        pass
    out["ppid"] = ppid
    out["parent"] = _comm(proc / str(ppid)) if ppid else None
    return out
