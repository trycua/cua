"""Tracking and stopping the QEMU processes the launchers start.

Every launch gets its own pidfile (``-pidfile``) under a random name. A process
is signalled only while its command line still names that pidfile and that
sandbox, so a reused PID or a similarly named VM is never touched.
"""

from __future__ import annotations

import logging
import os
import platform
import re
import secrets
import signal
import subprocess
import time
from collections.abc import Callable
from pathlib import Path, PurePosixPath
from typing import Optional

from cua_sandbox._names import validate_sandbox_name

logger = logging.getLogger(__name__)

_PIDFILE = re.compile(r"qemu-[0-9a-f]{16}\.pid")


class QemuProcessUnverified(RuntimeError):
    """A QEMU process may still run, but it could not be identified or stopped."""


class QemuProcesses:
    """The QEMU processes of this host, by the pidfiles in ``root/<name>/``."""

    poll_seconds = 0.1

    def __init__(self, root: Path) -> None:
        self._root = root

    # -- What a host has to provide -----------------------------------------

    def _dir(self, name: str) -> str:
        return os.path.abspath(self._root / name)

    def _make_dir(self, path: str) -> None:
        os.makedirs(path, mode=0o700, exist_ok=True)

    def _list_dir(self, path: str) -> list[str]:
        try:
            return os.listdir(path)
        except FileNotFoundError:
            return []

    def _read(self, path: str) -> Optional[str]:
        try:
            return Path(path).read_text()
        except FileNotFoundError:
            return None

    def _remove(self, path: str) -> None:
        Path(path).unlink(missing_ok=True)

    def _command(self, pid: int) -> list[str] | str | None:
        """The command line of ``pid``: its arguments, or one string where the
        host has only that. ``None`` when there is no such process."""
        if os.path.exists("/proc/self/cmdline"):
            try:
                raw = Path(f"/proc/{pid}/cmdline").read_bytes()
            except (FileNotFoundError, ProcessLookupError):
                return None
            return os.fsdecode(raw).rstrip("\0").split("\0") if raw else None
        if platform.system() == "Windows":
            query = f"(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine"
            command = ["powershell", "-NoProfile", "-NonInteractive", "-Command", query]
        else:
            command = ["ps", "-ww", "-o", "command=", "-p", str(pid)]
        result = subprocess.run(command, capture_output=True, text=True, timeout=30)
        text = (result.stdout or "").strip()
        if not text and (result.stderr or "").strip():
            raise QemuProcessUnverified(f"cannot inspect process {pid}: {result.stderr.strip()}")
        return text or None

    def _signal(self, pid: int, force: bool) -> None:
        # Windows has no SIGKILL; there SIGTERM already ends the process.
        sig = getattr(signal, "SIGKILL", signal.SIGTERM) if force else signal.SIGTERM
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass

    # -- Shared logic ---------------------------------------------------------

    def new_pidfile(self, name: str) -> str:
        """A fresh pidfile path for one launch of sandbox ``name``."""
        directory = self._dir(validate_sandbox_name(name))
        self._make_dir(directory)
        return f"{directory}/qemu-{secrets.token_hex(8)}.pid"

    def alive(self, name: str) -> bool:
        """Whether a QEMU this package launched for ``name`` still runs."""
        return any(
            self._guard(lambda p=pidfile: self._verified_pid(name, p)) is not None
            for pidfile in self._pidfiles(name)
        )

    def stop(self, name: str) -> None:
        """Stop every launch of ``name``."""
        for pidfile in self._pidfiles(name):
            self.stop_launch(name, pidfile)

    def stop_launch(self, name: str, pidfile: str, *, finished: bool = True) -> None:
        """Stop the QEMU that wrote ``pidfile``. ``finished`` is false when its
        launch was cut short, so that it may have yet to write it.

        Raises :class:`QemuProcessUnverified` rather than signal a process that
        is not certain to be it, and when it does not exit.
        """
        self._guard(lambda: self._stop_launch(validate_sandbox_name(name), pidfile, finished))

    @staticmethod
    def _guard(action: Callable):
        try:
            return action()
        except QemuProcessUnverified:
            raise
        except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
            raise QemuProcessUnverified(f"cannot check or stop QEMU: {exc}") from exc

    def _pidfiles(self, name: str) -> list[str]:
        validate_sandbox_name(name)
        directory = self._guard(lambda: self._dir(name))
        entries = self._guard(lambda: self._list_dir(directory))
        return [f"{directory}/{entry}" for entry in sorted(entries) if _PIDFILE.fullmatch(entry)]

    def _verified_pid(self, name: str, pidfile: str) -> Optional[int]:
        """The PID in ``pidfile`` while it is that launch's QEMU; ``None`` once
        that QEMU is gone (even if something else has its PID now)."""
        text = self._read(pidfile)
        if text is None:
            return None
        if not re.fullmatch(r"[0-9]{1,10}", text.strip()) or int(text) <= 1:
            raise QemuProcessUnverified(f"{pidfile} does not hold a process id")
        pid = int(text)
        command = self._command(pid)
        if command is None:
            return None
        if not _is_launch(command, name, pidfile):
            logger.warning("Process %s is not the QEMU of sandbox %s; leaving it alone", pid, name)
            return None
        return pid

    def _stop_launch(self, name: str, pidfile: str, finished: bool) -> None:
        if not finished and self._read(pidfile) is None:
            raise QemuProcessUnverified(f"the launch was cut short and there is no {pidfile} yet")
        for force, wait_seconds in ((False, 10), (True, 5)):
            pid = self._verified_pid(name, pidfile)
            if pid is None:
                break
            self._signal(pid, force)
            deadline = time.monotonic() + wait_seconds
            while self._verified_pid(name, pidfile) is not None and time.monotonic() < deadline:
                time.sleep(self.poll_seconds)
        else:
            if self._verified_pid(name, pidfile) is not None:
                raise QemuProcessUnverified(f"QEMU of sandbox {name} did not exit")
        self._remove(pidfile)


class WslQemuProcesses(QemuProcesses):
    """The same for QEMU inside WSL. ``run`` executes one argument list there
    and returns its output."""

    poll_seconds = 0.5

    def __init__(self, run: Callable[[list[str]], str]) -> None:
        super().__init__(Path())
        self._run = run

    def _dir(self, name: str) -> str:
        return f"{wsl_home(self._run)}/.cua/cua-sandbox/qemu-storage/{name}"

    def _make_dir(self, path: str) -> None:
        self._run(["mkdir", "-p", "-m", "700", "--", path])

    def _read_command(self, args: list[str]) -> Optional[str]:
        """Output of ``args``, or ``None`` when the file it reads is missing."""
        try:
            return self._run(["env", "LC_ALL=C", *args])
        except RuntimeError as exc:
            if "No such file" in str(exc) or "No such process" in str(exc):
                return None
            raise QemuProcessUnverified(str(exc)) from exc

    def _list_dir(self, path: str) -> list[str]:
        return (self._read_command(["ls", "-1", "--", path]) or "").splitlines()

    def _read(self, path: str) -> Optional[str]:
        return self._read_command(["cat", "--", path])

    def _remove(self, path: str) -> None:
        self._run(["rm", "-f", "--", path])

    def _command(self, pid: int) -> list[str] | str | None:
        raw = self._read(f"/proc/{pid}/cmdline")
        return raw.rstrip("\0").split("\0") if raw else None

    def _signal(self, pid: int, force: bool) -> None:
        self._read_command(["kill", "-KILL" if force else "-TERM", str(pid)])


def wsl_home(run: Callable[[list[str]], str]) -> str:
    """The home directory of the default WSL user."""
    home = run(["printenv", "HOME"]).strip()
    if not PurePosixPath(home).is_absolute():
        raise RuntimeError(f"WSL has no usable home directory (HOME={home!r})")
    return home.rstrip("/")


def _is_launch(command: list[str] | str, name: str, pidfile: str) -> bool:
    if isinstance(command, str):
        # One string, without argument boundaries. The pidfile path has a
        # random part, so finding it in full is as good as an exact match.
        return "qemu" in command and pidfile in command and f"-name {name} " in f"{command} "
    pairs = list(zip(command, command[1:]))
    return (
        os.path.basename(command[0]).startswith("qemu")
        and ("-pidfile", pidfile) in pairs
        and ("-name", name) in pairs
    )
