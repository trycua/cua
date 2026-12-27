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
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


def _read_endpoint(path: Path, pid: int) -> Optional[EmulatorEndpoint]:
    text = path.read_text(encoding="utf-8", errors="replace")
    # The file is not written atomically: a last line without its newline may
    # hold a truncated port or token.
    lines = text[: text.rfind("\n") + 1].splitlines()
    props = dict(line.split("=", 1) for line in lines if "=" in line)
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
    by another user are ignored. The newest match wins.
    """
    found: list[tuple[float, EmulatorEndpoint]] = []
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
                stat = path.stat()
                if os.name != "nt" and stat.st_uid != os.getuid():
                    continue
                if stat.st_mtime < not_before or not _pid_alive(pid):
                    continue
                endpoint = _read_endpoint(path, pid)
            except OSError:
                continue
            if endpoint and endpoint.console_port == console_port:
                found.append((stat.st_mtime, endpoint))
    return max(found, key=lambda item: item[0])[1] if found else None
