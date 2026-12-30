"""Access rules shared by the worker server, its client and its manager.

A worker runs task code (``main.py``) on request, so every request must prove it
comes from the worker's owner:

* a bearer token, random per worker unless ``OSGYM_WORKER_TOKEN`` sets one;
* a ``Host`` header naming this machine or a configured host, which stops DNS rebinding;
* a task folder inside one of the configured task roots.

A running worker stores its token in a file only its owner can read, named after the
port (the pattern Jupyter uses). Clients on the same machine find it there, so local
training needs no token setup.
"""

import hmac
import ipaddress
import os
import secrets
import tempfile
from pathlib import Path
from typing import Iterable, List, Optional
from urllib.parse import urlsplit

TOKEN_ENV = "OSGYM_WORKER_TOKEN"
PORT_ENV = "OSGYM_WORKER_PORT"
ALLOWED_IPS_ENV = "OSGYM_ALLOWED_IPS"
ALLOWED_HOSTS_ENV = "OSGYM_ALLOWED_HOSTS"
TASK_ROOTS_ENV = "OSGYM_TASK_ROOTS"
RUNTIME_DIR_ENV = "OSGYM_RUNTIME_DIR"

MIN_TOKEN_LENGTH = 16


class TaskPathError(ValueError):
    """The requested task folder is outside the allowed task roots."""


def split_list(value: str, separator: str = ",") -> List[str]:
    return [item.strip() for item in value.split(separator) if item.strip()]


# --- Token ---
def generate_token() -> str:
    return secrets.token_urlsafe(32)


def check_token_strength(token: str) -> str:
    """Return ``token``, or raise ValueError if it is unusable as a bearer token."""
    if len(token) < MIN_TOKEN_LENGTH:
        raise ValueError(f"The worker token must have at least {MIN_TOKEN_LENGTH} characters")
    if not token.isascii() or not token.isprintable() or " " in token:
        raise ValueError("The worker token must be printable ASCII without spaces")
    return token


def is_authorized(authorization: Optional[str], token: Optional[str]) -> bool:
    """Check an ``Authorization`` header. Without a configured token nothing passes."""
    if not token or not authorization:
        return False
    scheme, _, presented = authorization.partition(" ")
    if scheme.lower() != "bearer":
        return False
    return hmac.compare_digest(presented.strip().encode("utf-8"), token.encode("utf-8"))


def _token_file(port: int) -> Path:
    runtime_dir = os.environ.get(RUNTIME_DIR_ENV)
    base = Path(runtime_dir) if runtime_dir else Path.home() / ".cua-bench-rl" / "workers"
    return base / f"worker-{port}.token"


def store_token(port: int, token: str) -> Path:
    """Write the token of the worker on ``port`` to its owner-only file."""
    path = _token_file(port)
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    # mkstemp creates the file with mode 0600; the rename makes the update atomic.
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=path.name)
    try:
        with os.fdopen(fd, "w") as stream:
            stream.write(token)
        os.replace(tmp, path)
    except BaseException:
        os.unlink(tmp)
        raise
    return path


def remove_token(port: int, token: str) -> None:
    """Remove the token file of ``port`` unless another worker has replaced it."""
    path = _token_file(port)
    try:
        if path.read_text() == token:
            path.unlink()
    except FileNotFoundError:
        pass


def find_token(server_url: str) -> Optional[str]:
    """Find the token for ``server_url``: the environment, then the local worker's file."""
    token = os.environ.get(TOKEN_ENV)
    if token:
        return token
    url = urlsplit(server_url)
    if url.hostname is None or not is_loopback(url.hostname):
        return None
    try:
        return _token_file(url.port or 80).read_text().strip() or None
    except (OSError, RuntimeError):
        return None


# --- Hosts ---
def is_loopback(host: str) -> bool:
    if host.lower() == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def canonical_ip(host: str) -> str:
    """One spelling per client: loopback is 127.0.0.1, an IPv4 client of an IPv6 socket is IPv4."""
    if is_loopback(host):
        return "127.0.0.1"
    try:
        ip = ipaddress.ip_address(host)
    except ValueError:
        return host
    return str(getattr(ip, "ipv4_mapped", None) or ip)


def is_wildcard(host: str) -> bool:
    try:
        return ipaddress.ip_address(host).is_unspecified
    except ValueError:
        return host == ""


def check_bind_host(host: str, allow_remote: bool) -> None:
    """Refuse a bind address other machines can reach unless the caller opted in."""
    if not allow_remote and not is_loopback(host):
        raise ValueError(
            f"Binding to {host!r} makes the worker reachable from other machines. "
            "Opt in with --allow-remote (allow_remote=True in create_workers)."
        )


def is_allowed_host(header: str, allowed_hosts: Iterable[str]) -> bool:
    """Check a ``Host`` header against loopback names and ``allowed_hosts``."""
    try:
        parts = urlsplit(f"//{header}")
        hostname, _ = parts.hostname, parts.port  # .port raises if it is malformed
    except ValueError:
        return False
    if hostname is None or parts.netloc != header or parts.username is not None:
        return False
    return is_loopback(hostname) or hostname in {host.lower() for host in allowed_hosts}


# --- Task roots ---
def resolve_task_roots(roots: Iterable[str | os.PathLike]) -> List[Path]:
    """Resolve task roots to real directories, refusing a whole filesystem."""
    resolved = []
    for root in roots:
        path = Path(root).expanduser().resolve()
        if not path.is_dir():
            raise ValueError(f"Task root is not a directory: {root}")
        if path == Path(path.anchor):
            raise ValueError(f"Task root must not be a filesystem root: {root}")
        if os.pathsep in str(path):
            raise ValueError(f"Task root must not contain {os.pathsep!r}: {root}")
        resolved.append(path)
    if not resolved:
        raise ValueError("At least one task root is required")
    return resolved


def task_roots_from_env() -> List[Path]:
    """The roots in ``OSGYM_TASK_ROOTS``, or the working directory when it is unset."""
    return resolve_task_roots(split_list(os.environ.get(TASK_ROOTS_ENV, ""), os.pathsep) or ["."])


def resolve_task_dir(env_path: str, roots: Iterable[Path]) -> Path:
    """Resolve ``env_path`` and check that its ``main.py`` is inside a task root.

    Symlinks and ``..`` are resolved first, for the folder and for ``main.py``, so
    neither can lead out of the roots.
    """
    roots = list(roots)
    try:
        task_dir = Path(env_path).resolve()
        main_file = (task_dir / "main.py").resolve()
    except (OSError, RuntimeError, ValueError) as e:
        raise TaskPathError("env_path is not a valid path") from e
    for path in (task_dir, main_file):
        if not any(path.is_relative_to(root) for root in roots):
            raise TaskPathError(
                "env_path is outside the allowed task roots. Add its folder with "
                f"--task-root or {TASK_ROOTS_ENV} (task_roots in create_workers)."
            )
    return task_dir
