"""Run/session bookkeeping for ``cb run`` (``$XDG_STATE_HOME/cua-bench/runs.json``).

Parallel variants and detached runs update the same file, so every
read-modify-write holds an exclusive lock and replaces the file atomically.
A file that cannot be read raises :class:`SessionStateError`; it is never
treated as empty, because the next save would then erase every session.
"""

import contextlib
import errno
import json
import os
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List, Optional, TypeVar

try:
    import fcntl
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]
    import msvcrt

T = TypeVar("T")


class SessionStateError(RuntimeError):
    """The session state file exists but cannot be read, or is damaged."""


def _get_state_dir() -> Path:
    """Get XDG state directory for cua-bench."""
    xdg_state = os.environ.get("XDG_STATE_HOME", os.path.expanduser("~/.local/state"))
    return Path(xdg_state) / "cua-bench"


# Session storage path
RUNS_FILE = _get_state_dir() / "runs.json"


def _share_retry(action: Callable[[], T]) -> T:
    """Run ``action``; on Windows, retry while another process has the file open."""
    deadline = time.monotonic() + 2
    while True:
        try:
            return action()
        except PermissionError:
            if os.name != "nt" or time.monotonic() >= deadline:
                raise
            time.sleep(0.02)


def _load_runs() -> Dict[str, Any]:
    """Load runs from the storage file; only a missing file means no runs."""
    try:
        runs = json.loads(_share_retry(RUNS_FILE.read_bytes))
    except FileNotFoundError:
        return {}
    except OSError as error:
        raise SessionStateError(f"cannot read the session state {RUNS_FILE}: {error}") from error
    except ValueError as error:
        raise SessionStateError(
            f"the session state {RUNS_FILE} is damaged ({error}); "
            "repair it, or move it away to start with no sessions"
        ) from error
    if not isinstance(runs, dict) or not all(isinstance(s, dict) for s in runs.values()):
        raise SessionStateError(
            f"the session state {RUNS_FILE} is damaged (not an object of sessions); "
            "repair it, or move it away to start with no sessions"
        )
    return runs


def _save_runs(runs: Dict[str, Any]) -> None:
    """Save runs to the storage file: durable, atomic and readable by the owner only."""
    RUNS_FILE.parent.mkdir(parents=True, exist_ok=True)
    # mkstemp creates the file with mode 0600.
    fd, tmp = tempfile.mkstemp(dir=RUNS_FILE.parent, prefix=f".{RUNS_FILE.name}.", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(runs, f, indent=2)
            f.flush()
            os.fsync(f.fileno())
        _share_retry(lambda: os.replace(tmp, RUNS_FILE))
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(tmp)
        raise


def _acquire(fd: int) -> None:
    if fcntl is not None:
        fcntl.flock(fd, fcntl.LOCK_EX)
        return
    while True:
        os.lseek(fd, 0, os.SEEK_SET)
        try:
            msvcrt.locking(fd, msvcrt.LK_NBLCK, 1)
            return
        except OSError as error:
            if error.errno not in (errno.EACCES, errno.EDEADLK):
                raise
            time.sleep(0.05)


def _release(fd: int) -> None:
    if fcntl is not None:
        fcntl.flock(fd, fcntl.LOCK_UN)
        return
    os.lseek(fd, 0, os.SEEK_SET)
    msvcrt.locking(fd, msvcrt.LK_UNLCK, 1)


@contextlib.contextmanager
def exclusive_lock(path: Path) -> Iterator[None]:
    """Hold an exclusive lock on ``path`` (created if missing) across threads and processes."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o666)
    try:
        _acquire(fd)
        try:
            yield
        finally:
            _release(fd)
    finally:
        os.close(fd)


def _locked() -> contextlib.AbstractContextManager[None]:
    return exclusive_lock(RUNS_FILE.with_suffix(".lock"))


def add_session(session_data: Dict[str, Any]) -> None:
    """Add a new session to the storage.

    Args:
        session_data: Session metadata dict
    """
    session_id = session_data["session_id"]

    # Add timestamp if not present
    if "created_at" not in session_data:
        session_data["created_at"] = time.time()
    # Later commands read this from any directory, not only the one the run started in.
    if session_data.get("output_dir"):
        session_data["output_dir"] = os.path.abspath(session_data["output_dir"])

    with _locked():
        runs = _load_runs()
        runs[session_id] = session_data
        _save_runs(runs)


def remove_session(session_id: str) -> None:
    """Remove a session from storage.

    Args:
        session_id: Session identifier
    """
    with _locked():
        runs = _load_runs()
        if session_id in runs:
            del runs[session_id]
            _save_runs(runs)


def prune_sessions(keep: Callable[[Dict[str, Any]], bool]) -> int:
    """Remove every session ``keep`` returns False for; returns how many.

    ``keep`` runs under the lock, so a run registered meanwhile is not lost.
    """
    with _locked():
        runs = _load_runs()
        kept = {sid: session for sid, session in runs.items() if keep(session)}
        if kept:
            _save_runs(kept)
        else:
            RUNS_FILE.unlink(missing_ok=True)
        return len(runs) - len(kept)


def update_session(session_id: str, updates: Dict[str, Any]) -> None:
    """Update session metadata.

    Args:
        session_id: Session identifier
        updates: Dict of fields to update
    """
    with _locked():
        runs = _load_runs()
        if session_id in runs:
            runs[session_id].update(updates)
            _save_runs(runs)


def list_sessions(provider: Optional[str] = None) -> List[Dict[str, Any]]:
    """List all stored sessions.

    Args:
        provider: Optional provider filter ("docker", etc.)

    Returns:
        List of session metadata dicts
    """
    runs = _load_runs()
    session_list = list(runs.values())

    # Filter by provider if specified
    if provider:
        session_list = [s for s in session_list if s.get("provider") == provider]

    # Sort by creation time (newest first)
    session_list.sort(key=lambda s: s.get("created_at", 0), reverse=True)

    return session_list


def get_session(session_id: str) -> Optional[Dict[str, Any]]:
    """Get session metadata by ID.

    Args:
        session_id: Session identifier

    Returns:
        Session metadata dict or None if not found
    """
    runs = _load_runs()
    return runs.get(session_id)
