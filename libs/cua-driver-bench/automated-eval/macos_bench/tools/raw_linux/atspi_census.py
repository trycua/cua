# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Every app on the desktop's AT-SPI bus, and whether it answers, before a raw-linux trial starts.

Usage: atspi_census.py [TIMEOUT_MS]   (inside the bench's Linux session, with the AT-SPI bus)

Asks each application the bus lists for its name with a short AT-SPI timeout (default 1000 ms) and prints one JSON
object: ``apps`` (pid, name, answered, ms and the process's identity from /proc) and ``unresponsive`` (the pids that
did not answer). The harness writes it into the trial and hands the unresponsive pids to the trial's runner as
suspects, so the first script already asks them briefly instead of paying the full timeout once.
"""

from __future__ import annotations

import json
import sys
import time
from pathlib import Path
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import procinfo  # noqa: E402

DEFAULT_TIMEOUT_MS = 1000


def census(
    desktop: Any,
    timeout_ms: int,
    clock: Callable[[], float] = time.monotonic,
    identify: Callable[[int], dict[str, Any]] = procinfo.identity,
) -> dict[str, Any]:
    """Ask every child of the AT-SPI desktop for its name; an error or an answer near the timeout is unresponsive."""
    apps: list[dict[str, Any]] = []
    for i in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(i)
        if app is None:
            continue
        try:
            pid = int(app.get_process_id())  # answered by the bus daemon, not the app
        except Exception:  # noqa: BLE001 - gone between the listing and the call
            continue
        started = clock()
        name, error = None, None
        try:
            name = app.get_name() or ""
        except Exception as exc:  # noqa: BLE001 - a dead or hung app on the bus
            error = str(exc)[:200]
        ms = round((clock() - started) * 1000)
        answered = error is None and ms < timeout_ms * 0.9
        row = {"pid": pid, "name": name, "answered": answered, "ms": ms, "proc": identify(pid)}
        if error:
            row["error"] = error
        apps.append(row)
    return {
        "timeout_ms": timeout_ms,
        "apps": apps,
        "unresponsive": sorted({a["pid"] for a in apps if not a["answered"]}),
    }


def main(argv: list[str]) -> int:
    timeout_ms = (
        int(argv[0]) if argv and argv[0].isdigit() and int(argv[0]) > 0 else DEFAULT_TIMEOUT_MS
    )
    import gi

    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi

    Atspi.set_timeout(timeout_ms, timeout_ms)
    print(json.dumps(census(Atspi.get_desktop(0), timeout_ms)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
