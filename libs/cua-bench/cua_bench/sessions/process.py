"""Which process runs a ``cb run``, and whether it is still that process.

A run directory holds ``run.pid`` (the pid alone) and ``run.process.json``
(the pid with the process's start time and command line). A pid by itself
proves nothing: a crash leaves ``run.pid`` behind and the OS hands the number
to an unrelated process. Only a process that matches all three is the run.

``cb run stop`` signals a run only when it is :attr:`State.RUNNING`.
Everything that deletes run data keeps a run that is :func:`active`, which
includes one whose process cannot be told apart from the run.
"""

from __future__ import annotations

import enum
import json
import os
import subprocess
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Optional

PID_FILE = "run.pid"
PROCESS_FILE = "run.process.json"

_CLI_MODULE = "cua_bench.cli.main"


class CannotInspect(RuntimeError):
    """The process table could not be read, so nothing is known about a pid."""


class State(enum.Enum):
    #: No usable ``run.pid``: the run ended (or never started).
    ABSENT = "absent"
    #: The pid is free, or now belongs to a process started at another time.
    GONE = "gone"
    #: The live process is the one that was recorded.
    RUNNING = "running"
    #: A process has the pid, but nothing proves that it is, or is not, the run.
    UNVERIFIED = "unverified"


@dataclass(frozen=True)
class RunProcess:
    pid: int
    #: When the process started, in a form only compared for equality.
    started: Optional[str] = None
    command: Optional[str] = None


def _signature(command: str) -> str:
    """The part of a command line that is stable for the process's lifetime.

    The macOS framework Python replaces its own executable path right after a
    detached run starts; the module and its arguments do not change.
    """
    at = command.find(_CLI_MODULE)
    return command[at:] if at >= 0 else command


def _output(argv: list[str]) -> subprocess.CompletedProcess:
    env = {**os.environ, "LC_ALL": "C", "TZ": "UTC"}
    try:
        return subprocess.run(
            argv, capture_output=True, text=True, errors="replace", env=env, timeout=30
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise CannotInspect(str(error)) from error


def _identify_linux(pid: int) -> Optional[RunProcess]:
    try:
        stat = Path(f"/proc/{pid}/stat").read_text(errors="replace")
        command = Path(f"/proc/{pid}/cmdline").read_bytes()
        boot = Path("/proc/sys/kernel/random/boot_id").read_text().strip()
    except (FileNotFoundError, ProcessLookupError):
        if not Path("/proc/self/stat").exists():
            raise CannotInspect("/proc is not mounted") from None
        return None
    except OSError as error:
        raise CannotInspect(str(error)) from error
    # The process name (field 2) may hold spaces and parentheses.
    fields = stat.rpartition(")")[2].split()
    if fields[0] in ("Z", "X"):
        return None
    text = command.rstrip(b"\0").replace(b"\0", b" ").decode(errors="replace")
    # Clock ticks since boot (field 22) repeat across boots; the boot id does not.
    return RunProcess(pid, f"{boot}:{fields[19]}", text)


def _identify_windows(pid: int) -> Optional[RunProcess]:
    query = (
        f"$p = Get-CimInstance Win32_Process -Filter 'ProcessId={pid}' -ErrorAction Stop; "
        "if ($p) { @{started = $p.CreationDate.ToFileTimeUtc().ToString(); "
        "command = $p.CommandLine} | ConvertTo-Json -Compress }"
    )
    done = _output(["powershell", "-NoProfile", "-NonInteractive", "-Command", query])
    if done.returncode != 0:
        raise CannotInspect(done.stderr.strip() or "powershell failed")
    if not done.stdout.strip():
        return None
    try:
        info = json.loads(done.stdout)
        return RunProcess(pid, info["started"], info["command"] or "")
    except (ValueError, KeyError, TypeError) as error:
        raise CannotInspect(f"unexpected powershell output: {done.stdout!r}") from error


def _identify_ps(pid: int) -> Optional[RunProcess]:
    done = _output(["ps", "-ww", "-o", "lstart=,stat=,command=", "-p", str(pid)])
    line = done.stdout.strip()
    if not line:
        if done.stderr.strip():
            raise CannotInspect(done.stderr.strip())
        return None
    # "Sat Dec 27 10:11:12 2026 S+ /usr/bin/python3 ..."
    fields = line.split(None, 6)
    if len(fields) < 6:
        raise CannotInspect(f"unexpected ps output: {line!r}")
    if fields[5].startswith("Z"):
        return None
    return RunProcess(pid, " ".join(fields[:5]), fields[6] if len(fields) > 6 else "")


def identify(pid: int) -> Optional[RunProcess]:
    """The live process ``pid``; None when there is none (or only a zombie).

    Raises :class:`CannotInspect` when the process table cannot be read.
    """
    if pid <= 0:
        return None
    if sys.platform.startswith("linux"):
        return _identify_linux(pid)
    if sys.platform == "win32":
        return _identify_windows(pid)
    return _identify_ps(pid)


def _write(path: Path, text: str) -> None:
    """Atomically, so a reader never sees a truncated record."""
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)


def record(run_dir: Path, pid: Optional[int] = None) -> None:
    """Record ``pid`` (default: this process) as the one running ``run_dir``."""
    pid = os.getpid() if pid is None else pid
    try:
        process = identify(pid)
    except CannotInspect:
        process = None
    process = process or RunProcess(pid)
    _write(Path(run_dir) / PROCESS_FILE, json.dumps(asdict(process)))
    _write(Path(run_dir) / PID_FILE, str(pid))


def clear(run_dir: Path) -> None:
    """Forget the run's process: the run is over."""
    (Path(run_dir) / PID_FILE).unlink(missing_ok=True)
    (Path(run_dir) / PROCESS_FILE).unlink(missing_ok=True)


def _recorded(run_dir: Path) -> Optional[RunProcess]:
    try:
        pid = int((Path(run_dir) / PID_FILE).read_text().strip())
    except (OSError, ValueError):
        return None
    if pid <= 0:
        return None
    try:
        data = json.loads((Path(run_dir) / PROCESS_FILE).read_text(encoding="utf-8"))
        process = RunProcess(data["pid"], data["started"], data["command"])
    except (OSError, ValueError, KeyError, TypeError):
        return RunProcess(pid)  # written by cua-bench 0.4.51 or older
    return process if process.pid == pid else RunProcess(pid)


def compare(recorded: RunProcess) -> State:
    """Whether the live process ``recorded.pid`` is ``recorded``."""
    try:
        live = identify(recorded.pid)
    except CannotInspect:
        return State.UNVERIFIED
    if live is None:
        return State.GONE
    if not recorded.started or not recorded.command:
        return State.UNVERIFIED
    if live.started != recorded.started:
        return State.GONE
    if _signature(live.command or "") != _signature(recorded.command):
        return State.UNVERIFIED
    return State.RUNNING


def check(run_dir: Path) -> tuple[State, Optional[RunProcess]]:
    """The state of the process recorded in ``run_dir``, and that process."""
    recorded = _recorded(run_dir)
    if recorded is None:
        return State.ABSENT, None
    return compare(recorded), recorded


def active(run_dir: Path) -> bool:
    """Whether ``run_dir`` must be kept: its run is, or may be, still going."""
    return check(run_dir)[0] in (State.RUNNING, State.UNVERIFIED)
