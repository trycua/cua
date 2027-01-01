"""SSH connections whose server is always checked against a known host key.

* A sandbox VM has a pin file of its own, in the VM's private directory. The
  first connection to a new VM stores its host key there; every later one has
  to present the same key.
* Any other server has to be in the user's ``~/.ssh/known_hosts`` already.

A key that does not match is refused before any credentials are sent.
"""

from __future__ import annotations

import ipaddress
import os
import secrets
import stat
import threading
from contextlib import suppress
from pathlib import Path
from typing import Any, Dict, Optional

import paramiko
from cua_sandbox._atomic import _fsync_dir

# The pin belongs to the VM, not to its address, which DHCP may change.
_PIN_NAME = "cua-sandbox"


class HostKeyRefused(paramiko.SSHException):
    """The SSH server is not the one that is known, or is not known at all."""


def _is_local(host: str) -> bool:
    """Whether ``host`` is this machine or on a private network, as a VM is."""
    if host == "localhost":
        return True
    try:
        address = ipaddress.ip_address(host.split("%", 1)[0])
    except ValueError:
        return False
    if isinstance(address, ipaddress.IPv6Address) and address.ipv4_mapped is not None:
        address = address.ipv4_mapped
    return address.is_loopback or address.is_private or address.is_link_local


def _read_pin(path: Path) -> Optional[paramiko.PKey]:
    """The pinned key, or None when there is no pin file yet."""
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        if os.name == "nt" and (path.is_symlink() or not stat.S_ISREG(path.lstat().st_mode)):
            raise HostKeyRefused(
                f"Cannot read the pinned SSH host key in {path}: not a regular file"
            )
        fd = os.open(path, flags)
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise HostKeyRefused(
                    f"Cannot read the pinned SSH host key in {path}: not a regular file"
                )
            with os.fdopen(fd, "r", encoding="ascii", closefd=False) as f:
                text = f.read()
        finally:
            os.close(fd)
    except FileNotFoundError:
        return None
    except HostKeyRefused:
        raise
    except (OSError, ValueError) as exc:
        raise HostKeyRefused(f"Cannot read the pinned SSH host key in {path}: {exc}") from exc
    try:
        entry = paramiko.hostkeys.HostKeyEntry.from_line(text.strip())
    except Exception as exc:  # paramiko raises many types for a damaged key
        raise HostKeyRefused(f"{path} does not hold a valid SSH host key: {exc}") from exc
    if entry is None or entry.hostnames != [_PIN_NAME] or entry.key is None:
        raise HostKeyRefused(f"{path} does not hold a pinned SSH host key")
    return entry.key


def _write_pin(path: Path, key: paramiko.PKey) -> None:
    """Pin ``key``. A concurrent first connection that pinned another one wins."""
    partial = path.with_name(f"{path.name}.{secrets.token_hex(8)}.partial")
    fd = os.open(partial, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="ascii") as f:
            f.write(f"{_PIN_NAME} {key.get_name()} {key.get_base64()}\n")
            f.flush()
            os.fsync(f.fileno())
        try:
            os.link(partial, path)  # unlike a rename, never replaces a pin
        except FileExistsError:
            if _read_pin(path) != key:
                raise HostKeyRefused(f"Another SSH host key was just pinned in {path}") from None
        else:
            _fsync_dir(path.parent)
    finally:
        partial.unlink(missing_ok=True)


class _PinFirstKey(paramiko.MissingHostKeyPolicy):
    def __init__(self, path: Path) -> None:
        self._path = path

    def missing_host_key(self, client, hostname, key) -> None:
        _write_pin(self._path, key)


class _RefuseUnknown(paramiko.MissingHostKeyPolicy):
    def __init__(self, reason: str) -> None:
        self._reason = reason

    def missing_host_key(self, client, hostname, key) -> None:
        raise HostKeyRefused(
            f"The SSH host key of {hostname} is not known "
            f"({key.get_name()} {key.fingerprint}); {self._reason}"
        )


def connect_ssh(
    host: str,
    port: int,
    username: str,
    password: Optional[str],
    key_filename: Optional[str],
    host_key_file: Optional[str],
) -> paramiko.SSHClient:
    """Connect and log in, after checking the server's host key (see above)."""
    client = paramiko.SSHClient()
    if host_key_file is None:
        client.load_system_host_keys()
        client.set_missing_host_key_policy(
            _RefuseUnknown("check it and add it to ~/.ssh/known_hosts first")
        )
    else:
        pin_path = Path(host_key_file)
        pinned = _read_pin(pin_path)
        if pinned is not None:
            # Under the name paramiko looks up, it also asks for this key type.
            name = host if port == paramiko.config.SSH_PORT else f"[{host}]:{port}"
            client.get_host_keys().add(name, pinned.get_name(), pinned)
        client.set_missing_host_key_policy(
            _PinFirstKey(pin_path)
            if pinned is None and _is_local(host)
            else _RefuseUnknown(f"only a local VM's key is pinned on first use, in {pin_path}")
        )
    try:
        client.connect(
            host,
            port=port,
            username=username,
            password=password,
            key_filename=key_filename,
            timeout=30,
            look_for_keys=False,
            allow_agent=False,
        )
    except paramiko.BadHostKeyException as exc:
        client.close()
        raise HostKeyRefused(
            f"The SSH host key of {host}:{port} is not the known one: "
            f"got {exc.key.get_name()} {exc.key.fingerprint}. "
            "Something else may be answering at this address."
        ) from exc
    except BaseException:
        client.close()
        raise
    return client


def run_command(
    client: paramiko.SSHClient, command: str, timeout: Optional[float]
) -> Dict[str, Any]:
    """Run ``command`` and return its output and exit status.

    Raises ``TimeoutError`` when it has not finished after ``timeout`` seconds
    in total, however much it prints meanwhile.
    """
    transport = client.get_transport()
    if transport is None:
        raise paramiko.SSHException("SSH session not active")
    channel = transport.open_session(timeout=timeout)
    expired = threading.Event()

    def close() -> None:
        with suppress(Exception):  # telling a server that is gone fails
            channel.close()

    def expire() -> None:
        expired.set()
        close()  # ends every blocking call below

    timer = threading.Timer(timeout, expire) if timeout is not None else None
    output: Dict[str, bytes] = {"stderr": b""}

    def read_stderr() -> None:
        output["stderr"] = channel.makefile_stderr("rb").read()

    # The server stops sending when either stream is full, so both are read at once.
    reader = threading.Thread(target=read_stderr, name="ssh-stderr", daemon=True)
    try:
        if timer:
            timer.daemon = True
            timer.start()
        try:
            channel.exec_command(command)
            reader.start()
            stdout = channel.makefile("rb").read()
            reader.join()
            returncode = channel.recv_exit_status()
        except Exception:
            if not expired.is_set():
                raise
        if expired.is_set():
            raise TimeoutError(f"The SSH command did not finish within {timeout:g}s")
    finally:
        if timer:
            timer.cancel()
        close()
    return {
        "stdout": stdout.decode(errors="replace"),
        "stderr": output["stderr"].decode(errors="replace"),
        "returncode": returncode,
    }
