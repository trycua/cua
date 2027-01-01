"""The `cua` console command: runs the Rust CLI that the `cua-cli` wheel (a
dependency of `cua`) installs at cua_cli/bin/cua[.exe]."""

from __future__ import annotations

import logging
import os
import signal
import subprocess
import sys
import threading
from importlib import metadata
from pathlib import Path

# The static Linux cua-spacesd and network gateway every `cua` wheel ships
# (cua/bin/, where the in-process SDK finds them); the CLI lives in another
# package, so it is told.
CLI_ENV = "CUA_BIN"
SPACESD_ENV = "CUA_SPACESD_STATIC"
NETGW_ENV = "CUA_NETGW"
NETGW_EXE = "cua-netgw.exe" if os.name == "nt" else "cua-netgw"


class OverrideError(RuntimeError):
    """`CUA_CLI_BINARY` names no file."""


def binary() -> Path | None:
    """Path of the `cua` executable the `cua-cli` wheel provides, if any.

    The PyPI `cua-cli` wheel is thin: its first use downloads the signed CLI
    of the same release and checks its SHA-256 (cua_cli.fetch), which can
    raise cua_cli.FetchError. Raises OverrideError when CUA_CLI_BINARY is set
    to something that is not a file."""
    try:
        import cua_cli
    except ImportError:
        return None
    exe = cua_cli.binary()
    if exe.is_file():
        return exe
    if os.environ.get(cua_cli.BINARY_ENV):
        raise OverrideError(
            f"{cua_cli.BINARY_ENV} is set to {exe}, which is not a file. "
            "Set it to a cua binary, or unset it to use the CLI of the cua-cli package."
        )
    return None


def installed() -> Path | None:
    """`binary()`, or None when it would have to be downloaded first."""
    try:
        import cua_cli
    except ImportError:
        return None
    exe = cua_cli.installed()
    return exe if exe is not None and exe.is_file() else None


def spacesd() -> Path | None:
    """The static cua-spacesd in this wheel, if any."""
    for p in sorted((Path(__file__).resolve().parent / "bin").glob("cua-spacesd-linux-*")):
        if p.is_file():
            return p
    return None


def netgw() -> Path | None:
    """The cua-netgw network gateway in this wheel, if any."""
    p = Path(__file__).resolve().parent / "bin" / NETGW_EXE
    return p if p.is_file() else None


def _hand_over(exe: Path) -> None:
    """Tell the CLI at `exe` where this wheel keeps the helpers it lacks."""
    sd = spacesd()
    if sd is not None and not os.environ.get(SPACESD_ENV):
        os.environ[SPACESD_ENV] = str(sd)
    gw = netgw()
    if gw is not None and not os.environ.get(NETGW_ENV) and not (exe.parent / gw.name).is_file():
        os.environ[NETGW_ENV] = str(gw)


def _use(exe: Path | None) -> None:
    """The SDK starts the cua daemon with `exe`."""
    if exe is not None and not os.environ.get(CLI_ENV):
        _hand_over(exe)
        os.environ[CLI_ENV] = str(exe)


def use_installed() -> None:
    """Point the SDK at the CLI already on this machine; no network."""
    if not os.environ.get(CLI_ENV):
        _use(installed())


def wants_cli() -> bool:
    return not os.environ.get(CLI_ENV)


def autostart() -> bool:
    """Whether the SDK may start a daemon (`CUA_DAEMON_AUTOSTART`)."""
    value = os.environ.get("CUA_DAEMON_AUTOSTART", "").strip().lower()
    return value not in ("0", "false", "off", "no")


_fetching = threading.Lock()


def fetch_for_sdk() -> None:
    """Point the SDK at the CLI, downloading it if needed. A failure is
    logged: the SDK then looks for `cua` on PATH, or says it found none."""
    with _fetching:
        if not wants_cli():
            return
        try:
            _use(binary())
        except (OverrideError, _fetch_error()) as err:
            logging.getLogger("cua").warning("the cua CLI is not available: %s", err)


def install_hint() -> str:
    try:
        pin = f"cua-cli=={metadata.version('cua')}"
    except metadata.PackageNotFoundError:
        pin = "cua-cli"
    return (
        "cua: the cua CLI is not installed (the cua-cli package). "
        f'Install it with `pip install "{pin}"`.\n'
    )


def fetch_failed(err: Exception) -> str:
    return (
        f"cua: {err}\n"
        "Retry when online, point CUA_CLI_DOWNLOAD_BASE at a mirror of the release "
        "archives, or set CUA_CLI_BINARY to a cua binary "
        "(https://cua.ai/install.sh installs one without Python).\n"
    )


def _fetch_error() -> type[Exception]:
    try:
        from cua_cli import FetchError
    except ImportError:  # no cua-cli, or one with the binary inside
        return RuntimeError
    return FetchError


def main() -> int:
    try:
        exe = binary()
    except OverrideError as err:
        sys.stderr.write(f"cua: {err}\n")
        return 127
    except _fetch_error() as err:
        sys.stderr.write(fetch_failed(err))
        return 1
    if exe is None:
        sys.stderr.write(install_hint())
        return 127
    _hand_over(exe)
    argv = [str(exe), *sys.argv[1:]]
    try:
        if os.name == "nt":
            # Ctrl-C and Ctrl-Break reach the CLI too, which decides what they
            # do. Handled here, subprocess.call would kill it mid-cleanup.
            for name in ("SIGINT", "SIGBREAK"):
                if hasattr(signal, name):
                    signal.signal(getattr(signal, name), signal.SIG_IGN)
            return subprocess.call(argv)
        os.execv(argv[0], argv)
    except OSError as err:
        sys.stderr.write(f"cua: cannot run {exe}: {err.strerror or err}\n")
        return 126
    return 0  # unreachable


if __name__ == "__main__":
    raise SystemExit(main())
