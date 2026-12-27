"""Where QEMU's control socket (QMP) listens, and how to reach it.

QMP has no authentication and can run host commands (``migrate exec:``). QEMU's
user-mode network maps ``10.0.2.2`` in the guest to the host's loopback, so a
QMP on ``127.0.0.1`` hands the host to the guest. It listens on a UNIX socket
instead, in a fresh directory only this user can open.

State files and :class:`RuntimeInfo` keep a *number* as ``qmp_port``, because
other readers of those files (the Rust core) take nothing else. No VM started
here listens on that port: the number names an entry in
``$CUA_HOME/cua-sandbox/qmp``, which holds the path of the socket. A number
without an entry is a real TCP port, of a VM an older release started or of a
QEMU the caller runs.

Windows: QEMU 7.2 and later listen on UNIX sockets there, but Python has no
``socket.AF_UNIX`` on Windows, so :func:`connect` calls Winsock itself. If
either side cannot do it, the launch or the connection fails; nothing falls
back to TCP.
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import socket
import stat
import tempfile
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Optional

from cua_sandbox._paths import cua_home, guard_write
from cua_sandbox._qemu_args import opt_value

logger = logging.getLogger(__name__)

#: ``sun_path`` holds 104 bytes on macOS (108 on Linux and Windows), with the
#: terminating NUL.
SUN_PATH_BYTES = 104

_DIR_PREFIX = "cua-qmp-"
_SOCKET_NAME = "qmp.sock"
#: What :func:`create_socket_path` adds to its base directory (mkdtemp: 8 characters).
_SUFFIX_BYTES = len(f"/{_DIR_PREFIX}12345678/{_SOCKET_NAME}")


def qmp_args(path: str | Path) -> list[str]:
    """The QEMU arguments for QMP on the UNIX socket ``path``."""
    return ["-qmp", f"unix:{opt_value(path)},server=on,wait=off"]


# -- The socket ----------------------------------------------------------------


def _base_dirs() -> Iterator[Path]:
    # First choice: nothing cleans it up while a VM runs, unlike a temporary directory.
    yield Path(os.path.abspath(cua_home() / "run"))
    yield Path(os.path.abspath(tempfile.gettempdir()))
    if os.name == "posix":
        yield Path("/tmp")


def create_socket_path() -> Path:
    """A path for a new socket, in a new directory with mode 0700.

    The caller removes it with :func:`remove_socket`.
    """
    errors = []
    for base in _base_dirs():
        if len(os.fsencode(base)) + _SUFFIX_BYTES >= SUN_PATH_BYTES:
            errors.append(f"{base}: too long for a UNIX socket path")
            continue
        try:
            guard_write(base)
            base.mkdir(mode=0o700, parents=True, exist_ok=True)
            directory = Path(tempfile.mkdtemp(prefix=_DIR_PREFIX, dir=base))
        except OSError as exc:
            errors.append(f"{base}: {exc}")
            continue
        if _is_private(directory):
            return directory / _SOCKET_NAME
        directory.rmdir()
        errors.append(f"{base}: does not keep directories private")
    raise RuntimeError(f"No directory for the QEMU control socket ({'; '.join(errors)})")


def _is_private(directory: Path) -> bool:
    if os.name != "posix":
        return True  # Access comes from the parent, which is in the user's profile.
    info = directory.lstat()
    return (
        stat.S_ISDIR(info.st_mode)
        and info.st_uid == os.getuid()
        and stat.S_IMODE(info.st_mode) == 0o700
    )


def remove_socket(path: str | Path) -> None:
    """Remove a socket and its directory from :func:`create_socket_path`."""
    path = Path(path)
    if path.name != _SOCKET_NAME or not path.parent.name.startswith(_DIR_PREFIX):
        raise ValueError(f"not a QEMU control socket: {path}")
    try:
        path.unlink(missing_ok=True)
        path.parent.rmdir()
    except FileNotFoundError:
        pass
    except OSError as exc:
        logger.warning(f"Could not remove {path.parent}: {exc}")


@contextmanager
def private_socket() -> Iterator[Path]:
    """A path from :func:`create_socket_path`, removed at the end."""
    path = create_socket_path()
    try:
        yield path
    finally:
        remove_socket(path)


# -- The number that names it --------------------------------------------------


def _registry() -> Path:
    return cua_home() / "cua-sandbox" / "qmp"


def _entry(port: int) -> Path:
    return _registry() / f"{int(port)}.json"


def _read(entry: Path) -> Optional[dict]:
    try:
        data = json.loads(entry.read_text())
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) and isinstance(data.get("socket"), str) else None


def allocate(name: str, find_port: Callable[[], int]) -> tuple[int, Path]:
    """A new socket path for sandbox ``name`` and the number that names it.

    ``find_port`` returns an unused TCP port, so the number is never that of
    something else that listens on this host.
    """
    path = create_socket_path()
    try:
        guard_write(_registry())
        _registry().mkdir(mode=0o700, parents=True, exist_ok=True)
        entry = json.dumps({"name": name, "socket": str(path)})
        while True:
            port = find_port()
            try:
                with open(_entry(port), "x") as file:
                    file.write(entry)
                return port, path
            except FileExistsError:
                continue
    except BaseException:
        remove_socket(path)
        raise


def socket_of_port(port: Optional[int]) -> Optional[str]:
    """The socket ``port`` names, or ``None`` when it is a real TCP port."""
    data = _read(_entry(port)) if port else None
    return data["socket"] if data else None


def port_of_sandbox(name: str) -> Optional[int]:
    """The number of the latest launch of sandbox ``name``."""
    ports = _ports(name)
    return max(ports, key=lambda port: _entry(port).stat().st_mtime_ns) if ports else None


def _ports(name: str) -> list[int]:
    return [
        int(entry.stem)
        for entry in _registry().glob("*.json")
        if entry.stem.isdigit() and (_read(entry) or {}).get("name") == name
    ]


def release(port: int) -> None:
    """Remove the socket ``port`` names, and the entry."""
    path = socket_of_port(port)
    if path is not None:
        remove_socket(path)
        _entry(port).unlink(missing_ok=True)


def release_sandbox(name: str) -> None:
    """Remove the sockets of every launch of ``name``. Its QEMUs have ended."""
    for port in _ports(name):
        release(port)


# -- Clients -------------------------------------------------------------------


def connect(path: str | Path, timeout: Optional[float] = None) -> socket.socket:
    """A blocking connection to the UNIX socket ``path``."""
    if hasattr(socket, "AF_UNIX"):
        family, dial = socket.AF_UNIX, socket.socket.connect
    else:
        family, dial = 1, _winsock_connect  # Winsock's AF_UNIX
    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        dial(sock, str(path))
        sock.settimeout(timeout)
        return sock
    except BaseException:
        sock.close()
        raise


def _winsock_connect(sock: socket.socket, path: str) -> None:
    """``sock.connect(path)``, which Python lacks for UNIX sockets on Windows."""
    import ctypes

    address = _sockaddr_un(path)
    winsock = ctypes.WinDLL("ws2_32", use_last_error=True)
    winsock.connect.argtypes = [ctypes.c_size_t, ctypes.c_char_p, ctypes.c_int]
    if winsock.connect(sock.fileno(), address, len(address)) != 0:
        raise ctypes.WinError(ctypes.get_last_error())


def _sockaddr_un(path: str) -> bytes:
    """Winsock's ``SOCKADDR_UN``: a 16-bit family and a 108-byte path."""
    raw = path.encode("utf-8")
    if len(raw) >= 108:
        raise OSError(f"AF_UNIX path too long: {path}")
    return (1).to_bytes(2, "little") + raw.ljust(108, b"\0")


async def open_connection(
    path: str | Path,
) -> tuple[asyncio.StreamReader, asyncio.StreamWriter]:
    """:func:`asyncio.open_connection` for the UNIX socket ``path``."""
    if hasattr(asyncio, "open_unix_connection"):
        return await asyncio.open_unix_connection(str(path))
    return await asyncio.open_connection(sock=connect(path))


async def open_port(host: str, port: int) -> tuple[asyncio.StreamReader, asyncio.StreamWriter]:
    """Connect to the QMP that ``qmp_port`` of a sandbox on ``host`` stands for."""
    path = socket_of_port(port) if host in ("localhost", "127.0.0.1", "::1") else None
    if path is not None:
        return await open_connection(path)
    return await asyncio.open_connection(host, port)


def exchange(sock: socket.socket, request: dict) -> dict:
    """Negotiate QMP on a new connection, run one command, return the reply."""
    # Also sent to a Python inside WSL as source: only `json` and builtins here.
    with sock, sock.makefile("rwb") as stream:

        def reply() -> dict:
            while True:
                line = stream.readline()
                if not line:
                    raise ConnectionError("QMP connection closed")
                message = json.loads(line)
                if "event" not in message:
                    return message

        reply()  # the greeting
        for command in ({"execute": "qmp_capabilities"}, request):
            stream.write(json.dumps(command).encode() + b"\n")
            stream.flush()
            answer = reply()
            if "error" in answer:
                raise RuntimeError(f"QMP error: {answer['error']}")
        return answer


def execute(path: str | Path, command: str, arguments: Optional[dict[str, Any]] = None) -> dict:
    """Run one QMP command on the UNIX socket ``path``, blocking."""
    request: dict[str, Any] = {"execute": command}
    if arguments:
        request["arguments"] = arguments
    return exchange(connect(path, timeout=3), request)
