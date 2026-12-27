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
QEMU the caller runs: :func:`open_port` dials it on this host's loopback only,
unless the caller names another host. An entry that cannot be trusted is an
error, never a TCP port. No client sends anything before the peer has sent the
QMP greeting.

Windows: QEMU 7.2 and later listen on UNIX sockets there, but Python has no
``socket.AF_UNIX`` on Windows, so :func:`connect` calls Winsock itself. If
either side cannot do it, the launch or the connection fails; nothing falls
back to TCP.
"""

from __future__ import annotations

import asyncio
import errno
import json
import logging
import os
import re
import select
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

#: How many numbers :func:`allocate` tries.
_ALLOCATE_ATTEMPTS = 64
_DIAL_TIMEOUT = 5.0
_LOOPBACK = ("localhost", "127.0.0.1", "::1")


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
        directory = None
        try:
            if os.name == "posix":
                # QEMU gets the path that was checked, not a symlink someone may move.
                base = base.resolve()
            if len(os.fsencode(base)) + _SUFFIX_BYTES >= SUN_PATH_BYTES:
                raise OSError("too long for a UNIX socket path")
            guard_write(base)
            base.mkdir(mode=0o700, parents=True, exist_ok=True)
            if not _is_safe_base(base):
                raise OSError("other users can replace what is in it")
            directory = Path(tempfile.mkdtemp(prefix=_DIR_PREFIX, dir=base))
            if not _is_private(directory):
                raise OSError("does not keep directories private")
            path = directory / _SOCKET_NAME
            if len(os.fsencode(path)) >= SUN_PATH_BYTES:
                raise OSError("too long for a UNIX socket path")
            return path
        except (OSError, RuntimeError) as exc:  # RuntimeError: resolve() on a symlink loop
            errors.append(f"{base}: {exc}")
            if directory is not None:
                try:
                    directory.rmdir()
                except OSError as error:
                    logger.warning(f"Could not remove {directory}: {error}")
    raise RuntimeError(f"No directory for the QEMU control socket ({'; '.join(errors)})")


def _is_safe_base(base: Path) -> bool:
    """Whether other users cannot rename or replace a directory of ours in ``base``."""
    if os.name != "posix":
        return True  # Access comes from the parent, which is in the user's profile.
    info = base.lstat()
    if not stat.S_ISDIR(info.st_mode):
        return False
    if info.st_uid == os.getuid() and not info.st_mode & 0o022:
        return True
    return info.st_uid == 0 and bool(info.st_mode & stat.S_ISVTX)  # /tmp


def _is_private(directory: Path) -> bool:
    return _is_private_dir(directory.lstat())


def _is_private_dir(info: os.stat_result) -> bool:
    """A real directory that, on POSIX, only this user can open."""
    if not stat.S_ISDIR(info.st_mode) or _is_link(info):
        return False
    if os.name != "posix":
        return True  # Access comes from the parent, which is in the user's profile.
    return info.st_uid == os.getuid() and stat.S_IMODE(info.st_mode) == 0o700


def _is_link(info: os.stat_result) -> bool:
    """A symlink or, on Windows, any reparse point that leads elsewhere (a junction).

    Those have the name-surrogate bit in their tag. Windows' UNIX sockets are
    reparse points too, without it.
    """
    return stat.S_ISLNK(info.st_mode) or bool(getattr(info, "st_reparse_tag", 0) & 0x20000000)


def remove_socket(path: str | Path) -> None:
    """Remove a socket and its directory from :func:`create_socket_path`.

    ``ValueError``, and nothing is removed, when they are anything else.
    """
    path = Path(path)
    if not _is_socket_path(str(path)):
        raise ValueError(f"not a QEMU control socket: {path}")
    try:
        if os.name == "posix":
            _unlink_socket(path)
        else:
            _unlink_socket_windows(path)
        path.parent.rmdir()  # never follows a symlink
    except FileNotFoundError:
        pass
    except OSError as exc:
        logger.warning(f"Could not remove {path.parent}: {exc}")


def _is_socket_path(path: str) -> bool:
    """Whether ``path`` looks like one from :func:`create_socket_path`."""
    parsed = Path(path)
    return (
        "\0" not in path
        and parsed.is_absolute()
        and parsed.name == _SOCKET_NAME
        and parsed.parent.name.startswith(_DIR_PREFIX)
    )


def _unlink_socket(path: Path) -> None:
    try:
        fd = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.ENOTDIR):
            raise ValueError(f"not a directory: {path.parent}") from exc
        raise
    try:
        if not _is_private_dir(os.fstat(fd)):
            raise ValueError(f"not a private directory: {path.parent}")
        try:
            info = os.lstat(_SOCKET_NAME, dir_fd=fd)
        except FileNotFoundError:
            return  # QEMU removes its socket when it exits.
        if not stat.S_ISSOCK(info.st_mode):
            raise ValueError(f"not a socket: {path}")
        os.unlink(_SOCKET_NAME, dir_fd=fd)
    finally:
        os.close(fd)


def _unlink_socket_windows(path: Path) -> None:
    if not _is_private_dir(path.parent.lstat()):
        raise ValueError(f"not a directory: {path.parent}")
    try:
        info = path.lstat()
    except FileNotFoundError:
        return
    if _is_link(info) or stat.S_ISDIR(info.st_mode):
        raise ValueError(f"not a socket: {path}")
    path.unlink()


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


def _has_registry() -> bool:
    """Whether the registry exists. ``ConnectionError`` when others could have written it."""
    try:
        info = _registry().lstat()
    except FileNotFoundError:
        return False
    if not _is_private_dir(info):
        raise ConnectionError(f"{_registry()} is not a private directory of this user")
    return True


def _read(entry: Path) -> Optional[dict]:
    """What a regular file ``entry`` holds; ``socket`` is ``None`` unless it is one of ours."""
    try:
        info = entry.lstat()
        if not stat.S_ISREG(info.st_mode) or _is_link(info):
            return None
        fd = os.open(entry, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0))
        with open(fd, encoding="utf-8") as file:
            data = json.load(file)
    except (OSError, ValueError, RecursionError):
        return None
    if not isinstance(data, dict):
        return None
    path = data.get("socket")
    valid = isinstance(path, str) and _is_socket_path(path)
    return {"name": data.get("name"), "socket": path if valid else None}


def _create(entry: Path, text: str) -> None:
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    fd = os.open(entry, flags, 0o600)
    try:
        with open(fd, "w", encoding="utf-8") as file:
            file.write(text)
    except BaseException:
        entry.unlink(missing_ok=True)
        raise


def allocate(name: str, find_port: Callable[[], int]) -> tuple[int, Path]:
    """A new socket path for sandbox ``name`` and the number that names it.

    ``find_port`` returns an unused TCP port, so the number is never that of
    something else that listens on this host.
    """
    path = create_socket_path()
    try:
        guard_write(_registry())
        _registry().mkdir(mode=0o700, parents=True, exist_ok=True)
        _has_registry()
        entry = json.dumps({"name": name, "socket": str(path)})
        for _ in range(_ALLOCATE_ATTEMPTS):
            port = find_port()
            try:
                _create(_entry(port), entry)
                return port, path
            except FileExistsError:
                continue
        raise RuntimeError(f"No free number for the QEMU control socket in {_registry()}")
    except BaseException:
        remove_socket(path)
        raise


def socket_of_port(port: Optional[int]) -> Optional[str]:
    """The socket ``port`` names, or ``None`` when it is a real TCP port.

    ``ConnectionError`` when there is an entry but it cannot be trusted.
    """
    if not port or not _has_registry() or not os.path.lexists(_entry(port)):
        return None
    path = (_read(_entry(port)) or {}).get("socket")
    if path is None:
        raise ConnectionError(f"{_entry(port)} names no QEMU control socket")
    return path


def port_of_sandbox(name: str) -> Optional[int]:
    """The number of the latest launch of sandbox ``name``."""
    launches = []
    for port in _ports(name):
        try:
            launches.append((_entry(port).lstat().st_mtime_ns, port))
        except FileNotFoundError:
            continue  # released meanwhile
    return max(launches)[1] if launches else None


def _ports(name: str) -> list[int]:
    if not _has_registry():
        return []
    return [
        int(entry.stem)
        for entry in _registry().glob("*.json")
        if re.fullmatch(r"[1-9][0-9]{0,4}", entry.stem) and (_read(entry) or {}).get("name") == name
    ]


def release(port: int) -> None:
    """Remove the socket ``port`` names, and the entry, whatever the entry holds."""
    try:
        if not _has_registry():
            return
        path = (_read(_entry(port)) or {}).get("socket")
        if path is not None:
            remove_socket(path)
    except ConnectionError as exc:
        logger.warning(f"Not removing QEMU control socket {port}: {exc}")
        return
    except ValueError as exc:
        logger.warning(f"Kept what QEMU control socket {port} names: {exc}")
    try:
        _entry(port).unlink(missing_ok=True)  # of a symlink, the link itself
    except OSError as exc:
        logger.warning(f"Could not remove {_entry(port)}: {exc}")


def release_sandbox(name: str) -> None:
    """Remove the sockets of every launch of ``name``. Its QEMUs have ended."""
    try:
        ports = _ports(name)
    except ConnectionError as exc:
        logger.warning(f"Not removing the QEMU control sockets of {name}: {exc}")
        return
    for port in ports:
        release(port)


# -- Clients -------------------------------------------------------------------


def connect(path: str | Path, timeout: Optional[float] = None) -> socket.socket:
    """A blocking connection to the UNIX socket ``path``; ``timeout`` covers connecting too."""
    unix = hasattr(socket, "AF_UNIX")
    sock = socket.socket(socket.AF_UNIX if unix else 1, socket.SOCK_STREAM)  # 1: Winsock's AF_UNIX
    try:
        if unix:
            sock.settimeout(timeout)
            sock.connect(str(path))
        else:
            _dial_winsock(sock, str(path), timeout)
        return sock
    except BaseException:
        sock.close()
        raise


def _dial_winsock(sock: socket.socket, path: str, timeout: Optional[float]) -> None:
    if timeout is None:
        _winsock_connect(sock, path)
        return
    sock.setblocking(False)
    try:
        _winsock_connect(sock, path)
    except BlockingIOError:  # WSAEWOULDBLOCK
        # Winsock reports a connection that failed in the third set.
        _, done, failed = select.select([], [sock], [sock], timeout)
        if not done and not failed:
            raise TimeoutError(f"Could not connect to {path} in {timeout}s") from None
        error = sock.getsockopt(socket.SOL_SOCKET, socket.SO_ERROR)
        if error or failed:
            raise ConnectionError(error, f"Could not connect to {path}") from None
    sock.settimeout(timeout)


def _winsock_connect(sock: socket.socket, path: str) -> None:
    """``sock.connect(path)``, which Python lacks for UNIX sockets on Windows."""
    import ctypes

    address = _sockaddr_un(path)
    winsock = ctypes.WinDLL("ws2_32", use_last_error=True)
    winsock.connect.argtypes = [ctypes.c_size_t, ctypes.c_void_p, ctypes.c_int]
    winsock.connect.restype = ctypes.c_int
    if winsock.connect(sock.fileno(), address, len(address)) != 0:
        raise ctypes.WinError(ctypes.get_last_error())


def _sockaddr_un(path: str) -> bytes:
    """Winsock's ``SOCKADDR_UN``: a 16-bit family and a 108-byte path."""
    raw = path.encode("utf-8")
    if b"\0" in raw:
        raise OSError(f"NUL in AF_UNIX path: {path!r}")
    if len(raw) >= 108:
        raise OSError(f"AF_UNIX path too long: {path}")
    return (1).to_bytes(2, "little") + raw.ljust(108, b"\0")


async def open_connection(
    path: str | Path,
) -> tuple[asyncio.StreamReader, asyncio.StreamWriter]:
    """:func:`asyncio.open_connection` for the UNIX socket ``path``."""
    # In a thread: Winsock's connect() can block.
    dial = asyncio.ensure_future(asyncio.to_thread(connect, path, _DIAL_TIMEOUT))
    try:
        sock = await asyncio.shield(dial)
    except asyncio.CancelledError:
        dial.add_done_callback(_close_dialled)  # The thread goes on without us.
        raise
    try:
        return await asyncio.open_connection(sock=sock)
    except BaseException:
        sock.close()
        raise


def _close_dialled(dial: asyncio.Future[socket.socket]) -> None:
    if not dial.cancelled() and dial.exception() is None:
        dial.result().close()


def local_socket(host: str, port: Optional[int]) -> Optional[str]:
    """:func:`socket_of_port` when ``host`` is this one."""
    return socket_of_port(port) if host.lower() in _LOOPBACK else None


async def open_port(
    host: str, port: int, *, remote: bool = False
) -> tuple[asyncio.StreamReader, asyncio.StreamWriter]:
    """Connect to the QMP that ``qmp_port`` of a sandbox on ``host`` stands for.

    ``remote``: the caller chose ``host``, which may be another machine.
    """
    path = local_socket(host, port)
    if path is not None:
        return await open_connection(path)
    if not remote and host.lower() not in _LOOPBACK:
        raise ConnectionError(f"Refusing QMP over TCP to another host: {host}")
    return await asyncio.open_connection(host, port)


async def read_greeting(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, timeout: float
) -> None:
    """Read the QMP greeting of a new connection, or close it and raise.

    Call it before writing: without a greeting the peer is not QEMU.
    """
    try:
        check_greeting(await asyncio.wait_for(reader.readline(), timeout))
    except BaseException:
        writer.close()
        raise


def check_greeting(line: bytes) -> None:
    """``ConnectionError`` unless ``line`` is the greeting QMP starts with."""
    # Also sent to a Python inside WSL as source, like exchange().
    try:
        greeting = json.loads(line)
    except (ValueError, RecursionError):
        greeting = None
    if not isinstance(greeting, dict) or "QMP" not in greeting:
        raise ConnectionError("The peer sent no QMP greeting; it is not a QEMU control socket")


def exchange(sock: socket.socket, request: dict) -> dict:
    """Negotiate QMP on a new connection, run one command, return the reply."""
    # Also sent to a Python inside WSL as source: only `json`, builtins and check_greeting here.
    with sock, sock.makefile("rwb") as stream:

        def reply() -> dict:
            while True:
                line = stream.readline()
                if not line:
                    raise ConnectionError("QMP connection closed")
                message = json.loads(line)
                if "event" not in message:
                    return message

        check_greeting(stream.readline())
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
