"""Status of a recorded run variant, without asking any container runtime.

The runner records ``status`` (queued, starting, running, completed, failed,
cancelled) and ``reward`` in ``runs.json`` and writes ``result.json`` next to
the variant's ``run.log``. A variant that a process which no longer exists
left ``starting`` or ``running`` is reported from its ``result.json``, or as
``failed``; one that it left ``queued`` never ran and is ``failed``.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any, Dict, Optional, Tuple

from . import process
from .process import State

FINAL = ("completed", "failed", "cancelled", "stopped")


def _alive(session: Dict[str, Any], processes: Dict[Path, Tuple[State, Any]]) -> bool:
    """Whether the process running ``session`` is, or may be, still there.

    A pid alone proves nothing (the OS reuses it), so this asks the run's
    process record; see :mod:`cua_bench.sessions.process`.
    """
    if not session.get("output_dir"):
        return False
    run_dir = Path(session["output_dir"]).parent
    if run_dir not in processes:
        processes[run_dir] = process.check(run_dir)
    state, recorded = processes[run_dir]
    if state not in (State.RUNNING, State.UNVERIFIED):
        return False
    return recorded is None or process.runs_session(recorded, session)


def read_result(session: Dict[str, Any]) -> Optional[Dict[str, Any]]:
    """The variant's ``result.json``; None if it is missing, damaged or written
    by another run in the same ``--output-dir``."""
    output_dir = session.get("output_dir")
    if not output_dir:
        return None
    try:
        result = json.loads((Path(output_dir) / "result.json").read_text())
    except (OSError, ValueError):
        return None
    if not isinstance(result, dict):
        return None
    if result.get("session_id") not in (None, session.get("session_id")):
        return None
    return result


def session_status(
    session: Dict[str, Any], processes: Optional[Dict[Path, Tuple[State, Any]]] = None
) -> Dict[str, Any]:
    """``{"status": ..., "reward": ...}`` for a runs.json entry.

    Pass one ``processes`` dict for many sessions to look each run's process up once.
    """
    status = session.get("status") or "unknown"
    reward = session.get("reward")
    processes = {} if processes is None else processes
    if status in ("starting", "running") or (status == "queued" and session.get("output_dir")):
        if not _alive(session, processes):
            # A queued variant never started, so a result there is not its own.
            result = None if status == "queued" else read_result(session)
            if result is not None:
                status = result.get("status") or "failed"
                reward = result.get("reward", reward)
            else:
                status = "failed"
    if status == "failed" and reward is None:
        reward = 0.0
    return {"session_id": session.get("session_id"), "status": status, "reward": reward}


def session_logs(session: Dict[str, Any], tail: Optional[int] = None) -> str:
    output_dir = session.get("output_dir")
    if not output_dir:
        return ""
    try:
        text = (Path(output_dir) / "run.log").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""
    if tail:
        text = "\n".join(text.splitlines()[-tail:])
    return text
