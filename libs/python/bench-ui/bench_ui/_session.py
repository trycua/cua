"""How other processes of this user find and authenticate to a window's control server.

``launch_window`` and the later control calls often run in different processes,
so each window has a small record with its port and token. Records live in a
directory that only this user can open.
"""

import json
import os
import stat
import sys
import tempfile
from pathlib import Path
from typing import NamedTuple, Optional

import psutil


class Session(NamedTuple):
    port: int
    token: str


def sessions_dir() -> Path:
    """The directory of the records, created with mode 0700.

    ``RuntimeError`` when another user could read or replace what is in it.
    """
    home = os.environ.get("CUA_HOME")
    directory = (Path(home) if home else Path.home() / ".cua") / "bench-ui"
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if os.name == "posix":  # On Windows, access comes from the user's profile.
        info = directory.lstat()
        if (
            not stat.S_ISDIR(info.st_mode)
            or info.st_uid != os.getuid()
            or stat.S_IMODE(info.st_mode) & 0o077
        ):
            raise RuntimeError(f"{directory} is not a private directory of this user")
    return directory


def _start_time(pid: int) -> Optional[float]:
    if sys.platform.startswith("linux"):
        # Clock ticks since boot. psutil's create_time() moves with the wall
        # clock, which can jump when a VM resumes.
        try:
            stat_line = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
        except OSError:
            return None
        return float(stat_line.rpartition(")")[2].split()[19])
    try:
        return psutil.Process(pid).create_time()
    except psutil.Error:
        return None


def _read(path: Path) -> Optional[dict]:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) else None


def _is_live(pid: int, record: Optional[dict]) -> bool:
    """Whether ``record`` is of the process that has ``pid`` now, not of an earlier one."""
    started = _start_time(pid)
    recorded = (record or {}).get("started")
    return (
        started is not None and isinstance(recorded, (int, float)) and abs(started - recorded) < 1.0
    )


def save(pid: int, session: Session) -> None:
    """Record the window ``pid``, and drop the records of windows that have closed."""
    directory = sessions_dir()
    for path in directory.glob("*.json"):
        if path.stem.isdecimal() and not _is_live(int(path.stem), _read(path)):
            path.unlink(missing_ok=True)

    record = {"port": session.port, "token": session.token, "started": _start_time(pid)}
    fd, temporary = tempfile.mkstemp(dir=directory, suffix=".tmp")  # mode 0600
    try:
        with open(fd, "w", encoding="utf-8") as file:
            json.dump(record, file)
        os.replace(temporary, directory / f"{pid}.json")
    except BaseException:
        os.unlink(temporary)
        raise


def load(pid: int) -> Session:
    """The control server of window ``pid``; ``RuntimeError`` when there is none."""
    record = _read(sessions_dir() / f"{int(pid)}.json")
    if record is None or not _is_live(int(pid), record):
        raise RuntimeError(f"No bench-ui window of this user has pid {pid}")
    return Session(int(record["port"]), str(record["token"]))
