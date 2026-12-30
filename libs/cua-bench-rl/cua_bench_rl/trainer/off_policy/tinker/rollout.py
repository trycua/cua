from __future__ import annotations

import os
import re
import subprocess
from pathlib import Path

# ---------------------------------------------------------------------------
# Internal helpers
# ---------------------------------------------------------------------------

_ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
# How long a timed-out `cb` may take to release its sandboxes before it is killed.
STOP_GRACE_SECONDS = 60.0
_RUN_ID_RE = re.compile(r"Run ID:\s+([a-f0-9-]{8,})")


def _get_run_output_dir(run_id: str) -> Path:
    xdg_data = os.environ.get("XDG_DATA_HOME", os.path.expanduser("~/.local/share"))
    return Path(xdg_data) / "cua-bench" / "runs" / run_id


def _parse_run_id(text: str) -> str | None:
    clean = _ANSI_RE.sub("", text)
    m = _RUN_ID_RE.search(clean)
    return m.group(1) if m else None


def _terminal_statuses() -> frozenset[str]:
    return frozenset({"completed", "failed", "cancelled"})


def _all_sessions_terminal(run_id: str) -> bool:
    """Return True when every session in *run_id* has reached a terminal state."""
    from cua_bench.sessions.manager import list_sessions

    sessions = [s for s in list_sessions() if s.get("run_id") == run_id]
    if not sessions:
        return False
    return all(s.get("status") in _terminal_statuses() for s in sessions)


def _run_cb(cmd: list[str], env: dict[str, str], timeout: float) -> tuple[str, str, int]:
    """Run ``cb`` and return (stdout, stderr, exit code); stop it if it exceeds ``timeout``.

    ``cb`` runs the whole dataset in the foreground and releases its sandboxes on
    SIGTERM, so it gets time to do that before it is killed.
    """
    proc = subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace", env=env
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
        return stdout, stderr, proc.returncode
    except BaseException as exc:
        proc.terminate()
        try:
            proc.communicate(timeout=STOP_GRACE_SECONDS)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()
        if isinstance(exc, subprocess.TimeoutExpired):
            raise TimeoutError(
                f"`{' '.join(cmd[:3])}` did not finish within {timeout:g}s and was stopped. "
                "Consider increasing the timeout or checking for stuck sandboxes."
            ) from exc
        raise


def _run_single_rollout(
    tasks_path: str | Path,
    agent: str,
    model: str,
    max_steps: int,
    *,
    timeout: int = 3600,
    extra_env: dict[str, str] | None = None,
) -> tuple[str, Path]:
    """Run a single ``cb run task`` invocation and block until it finishes."""
    env = {**os.environ, **(extra_env or {})}

    cmd = [
        "cb",
        "run",
        "dataset",
        str(tasks_path),
        "--agent",
        agent,
        "--model",
        model,
        "--max-steps",
        str(max_steps),
        "--with",
        "libs/python/agent/agent",
    ]

    print(f"[rollout] Launching: {' '.join(cmd)}")
    stdout, stderr, returncode = _run_cb(cmd, env, timeout)

    run_id = _parse_run_id(stdout + stderr)

    if run_id is None:
        raise RuntimeError(
            f"Could not parse run_id from cb output.\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        )

    # `cb` runs the sessions itself, so none of them can still finish once it has exited.
    # Its exit code alone does not tell: it is also 1 when a task failed.
    if not _all_sessions_terminal(run_id):
        raise RuntimeError(
            f"cb exited with code {returncode} before run {run_id} finished.\n"
            f"STDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        )

    print(f"[rollout] Run {run_id} complete.")

    run_dir = _get_run_output_dir(run_id)
    if not run_dir.exists():
        raise FileNotFoundError(
            f"Expected run output directory not found: {run_dir}. "
            "The run may have used a custom output path."
        )

    return run_id, run_dir


# ---------------------------------------------------------------------------
# Public API
# ---------------------------------------------------------------------------


def run_rollouts(
    tasks_path: str | Path,
    agent: str,
    model: str,
    max_steps: int,
    *,
    num_rollouts: int = 1,
    timeout: int = 3600,
    extra_env: dict[str, str] | None = None,
) -> list[tuple[str, Path]]:
    """Run cua-bench rollouts and block until all sessions finish."""
    results: list[tuple[str, Path]] = []
    for i in range(num_rollouts):
        if num_rollouts > 1:
            print(f"[rollout] === Rollout {i + 1}/{num_rollouts} ===")
        run_id, run_dir = _run_single_rollout(
            tasks_path=tasks_path,
            agent=agent,
            model=model,
            max_steps=max_steps,
            timeout=timeout,
            extra_env=extra_env,
        )
        results.append((run_id, run_dir))
    return results
