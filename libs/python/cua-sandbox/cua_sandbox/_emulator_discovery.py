"""Find a running Android emulator's gRPC endpoint and access token.

Every emulator advertises itself in ``<root>/avd/running/pid_<pid>.ini``, a
``key=value`` file readable only by its owner. ``grpc.port`` is the port it
really listens on and ``grpc.token`` the bearer token it generated at launch.
The directory rules mirror ``ConfigDirs::getDiscoveryDirectory`` in the
emulator source.
"""

from __future__ import annotations

import os
import platform
import re
import stat
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Mapping, Optional

_PID_FILE = re.compile(r"pid_(\d+)\.ini")


@dataclass(frozen=True)
class EmulatorEndpoint:
    """The advertised gRPC endpoint of one running emulator."""

    pid: int
    console_port: int
    grpc_port: int
    token: str = field(repr=False)


def discovery_dirs(env: Optional[Mapping[str, str]] = None) -> list[Path]:
    """The directories an emulator started with ``env`` may advertise in."""
    env = os.environ if env is None else env
    system = platform.system()
    home = env.get("HOME") or env.get("USERPROFILE") or str(Path.home())
    roots: list[Path] = []
    if system == "Windows" and env.get("LOCALAPPDATA"):
        roots.append(Path(env["LOCALAPPDATA"]) / "Temp")
    elif system == "Darwin":
        roots.append(Path(home) / "Library" / "Caches" / "TemporaryItems")
    elif system == "Linux":
        if env.get("XDG_RUNTIME_DIR"):
            roots.append(Path(env["XDG_RUNTIME_DIR"]))
        roots.append(Path("/run/user") / str(os.getuid()))
    # The emulator's own user directory is its fallback on every platform.
    if env.get("ANDROID_EMULATOR_HOME"):
        roots.append(Path(env["ANDROID_EMULATOR_HOME"]))
    for key in ("ANDROID_PREFS_ROOT", "ANDROID_SDK_HOME"):
        if env.get(key):
            roots += [Path(env[key]) / ".android", Path(env[key])]
    roots.append(Path(home) / ".android")
    return list(dict.fromkeys(root / "avd" / "running" for root in roots))


def _pid_alive(pid: int) -> bool:
    if os.name == "nt":
        return True  # os.kill(pid, 0) is not a harmless probe on Windows
    try:
        os.kill(pid, 0)
    except (ProcessLookupError, PermissionError):
        return False  # a process of another user is not our emulator
    return True


def _read_owned_file(path: Path, not_before: float) -> Optional[tuple[float, str]]:
    """``(mtime, text)`` of a regular file of this user, or None.

    Everything is checked on the open descriptor, so the file cannot be swapped
    between the check and the read. Links are not followed, and a FIFO does not
    block the open.
    """
    if os.name == "nt":  # no O_NOFOLLOW, no uid
        if path.is_symlink() or not stat.S_ISREG(path.lstat().st_mode):
            return None
        flags = os.O_RDONLY
    else:
        flags = os.O_RDONLY | os.O_NOFOLLOW | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_mtime < not_before:
            return None
        if os.name != "nt" and info.st_uid != os.getuid():
            return None
        with os.fdopen(fd, encoding="utf-8", errors="replace", closefd=False) as file:
            return info.st_mtime, file.read()
    finally:
        os.close(fd)


def _live_entries(
    env: Optional[Mapping[str, str]] = None, not_before: float = 0.0
) -> Iterator[tuple[float, int, dict[str, str]]]:
    """``(mtime, pid, properties)`` of each running emulator of this user."""
    for directory in discovery_dirs(env):
        try:
            entries = list(directory.iterdir())
        except OSError:
            continue
        for path in entries:
            match = _PID_FILE.fullmatch(path.name)
            if not match:
                continue
            pid = int(match.group(1))
            try:
                content = _read_owned_file(path, not_before) if _pid_alive(pid) else None
            except OSError:
                continue
            if content is None:
                continue
            mtime, text = content
            # The file is not written atomically: a last line without its newline
            # may hold a truncated port or token.
            lines = text[: text.rfind("\n") + 1].splitlines()
            yield mtime, pid, dict(line.split("=", 1) for line in lines if "=" in line)


def _parse_endpoint(props: Mapping[str, str], pid: int) -> Optional[EmulatorEndpoint]:
    try:
        console_port = int(props["port.serial"])
        grpc_port = int(props["grpc.port"])
    except (KeyError, ValueError):
        return None
    token = props.get("grpc.token", "").strip()
    if not token or not 0 < grpc_port < 65536:
        return None
    return EmulatorEndpoint(pid, console_port, grpc_port, token)


def find_endpoint(
    console_port: int,
    *,
    env: Optional[Mapping[str, str]] = None,
    not_before: float = 0.0,
) -> Optional[EmulatorEndpoint]:
    """The token-protected endpoint of the emulator on ``console_port``.

    Files older than ``not_before`` (epoch seconds), of dead processes or owned
    by another user are ignored, as is anything but a regular file. The newest
    match wins.
    """
    found: list[tuple[float, EmulatorEndpoint]] = []
    for mtime, pid, props in _live_entries(env, not_before):
        endpoint = _parse_endpoint(props, pid)
        if endpoint and endpoint.console_port == console_port:
            found.append((mtime, endpoint))
    return max(found, key=lambda item: item[0])[1] if found else None


def running_avds(env: Optional[Mapping[str, str]] = None) -> dict[int, Path]:
    """The AVD directory of each running emulator, by console port."""
    found: dict[int, tuple[float, Path]] = {}
    for mtime, _pid, props in _live_entries(env):
        port, directory = props.get("port.serial", ""), props.get("avd.dir", "").strip()
        if not port.isdecimal() or not directory:
            continue
        if int(port) not in found or found[int(port)][0] < mtime:
            found[int(port)] = (mtime, Path(directory))
    return {port: directory for port, (_, directory) in found.items()}
