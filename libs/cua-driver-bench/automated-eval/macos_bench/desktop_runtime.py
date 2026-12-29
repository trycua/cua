# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any, Callable, Literal, Mapping, Sequence

Platform = Literal["macos", "linux"]
HERE = Path(__file__).resolve().parent
SESSION_KEYS = (
    "DISPLAY",
    "XAUTHORITY",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_DATA_DIRS",
    "AT_SPI_BUS_ADDRESS",
    "GTK_MODULES",
    "QT_ACCESSIBILITY",
    "QT_LINUX_ACCESSIBILITY_ALWAYS_ON",
    "NO_AT_BRIDGE",
)
LINUX_BROWSER_ENV = "CDB_BROWSER_BIN"
LINUX_BROWSER_CANDIDATES = (
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
)
LINUX_PASSWORD_STORE_FLAG = "--password-store=basic"


@dataclass(frozen=True)
class Check:
    name: str
    status: Literal["pass", "fail", "skip"]
    detail: str


def detect_platform(system: str | None = None) -> Platform:
    name = system if system is not None else platform.system()
    if name == "Darwin":
        return "macos"
    if name == "Linux":
        return "linux"
    raise ValueError(f"unsupported-platform: {name}")


def tool(name: str) -> str:
    found = shutil.which(name)
    if found:
        return found
    if detect_platform() == "macos":
        fallback = Path("/opt/homebrew/bin") / name
        if fallback.is_file():
            return str(fallback)
    raise FileNotFoundError(f"Install {name} and add it to PATH")


def desktop_env(home: Path, extra: Mapping[str, str] | None = None) -> dict[str, str]:
    linux = detect_platform() == "linux"
    env = {
        "HOME": str(home),
        "TMPDIR": str(home / "tmp")
        if (home / "tmp").is_dir()
        else os.environ.get("TMPDIR", "/tmp"),
        "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin")
        if linux
        else "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        "USER": os.environ.get("USER", ""),
        "LANG": os.environ.get("LANG", "C.UTF-8") if linux else "en_US.UTF-8",
        "CUA_DRIVER_RS_TELEMETRY_ENABLED": "false",
        "DO_NOT_TRACK": "1",
    }
    if linux:
        env.update({key: os.environ[key] for key in SESSION_KEYS if key in os.environ})
        # HOME is private per trial; keep the session's default X authority reachable.
        authority = Path(os.path.expanduser("~")) / ".Xauthority"
        if "XAUTHORITY" not in env and authority.is_file():
            env["XAUTHORITY"] = str(authority)
    env.update(extra or {})
    return env


def bench_app_argv(name: str, build_dir: Path | None = None) -> list[str]:
    name = name.removesuffix(".app")
    if name not in ("BenchLab", "BenchSentinel"):
        raise ValueError(f"unknown bench app: {name}")
    if detect_platform() == "linux":
        script = HERE / "linux" / ("benchlab.py" if name == "BenchLab" else "sentinel.py")
        if not script.is_file():
            raise FileNotFoundError(script)
        return ["/usr/bin/python3", str(script)]
    if build_dir is None:
        raise ValueError("--build-dir is required on macOS")
    exes = sorted((build_dir / f"{name}.app" / "Contents/MacOS").iterdir())
    return [str(next(p for p in exes if p.is_file() and os.access(p, os.X_OK)))]


def is_linux_chromium(command: str) -> bool:
    return Path(command).name in LINUX_BROWSER_CANDIDATES


def is_linux_electron(argv: Sequence[str]) -> bool:
    if not argv:
        return False
    if Path(argv[0]).name == "electron":
        return True
    return any(
        Path(argv[i]).name == "npx" and argv[i + 1] == "electron" for i in range(len(argv) - 1)
    )


def _has_flag(
    args: Sequence[str],
    flag: str,
    *,
    aliases: Sequence[str] = (),
    value_prefixes: Sequence[str] = (),
) -> bool:
    for arg in args:
        if arg == flag or arg in aliases:
            return True
        if any(arg == prefix.rstrip("=") or arg.startswith(prefix) for prefix in value_prefixes):
            return True
    return False


def with_linux_password_store(argv: Sequence[str], *, append: bool = False) -> list[str]:
    """Use Chromium's basic password store so a headless Linux session never prompts for a keyring."""
    items = list(argv)
    if not items or _has_flag(
        items[1:], LINUX_PASSWORD_STORE_FLAG, value_prefixes=("--password-store=",)
    ):
        return items
    if append:
        return [*items, LINUX_PASSWORD_STORE_FLAG]
    return [items[0], LINUX_PASSWORD_STORE_FLAG, *items[1:]]


def resolve_linux_browser_or_reason(
    configured: str | None = None,
    *,
    path: str | None = None,
    allow_env: bool = True,
) -> tuple[str | None, str]:
    """Resolve a Linux Chromium-family browser binary, honoring `CDB_BROWSER_BIN` when allowed."""
    if allow_env:
        override = os.environ.get(LINUX_BROWSER_ENV, "").strip()
        if override:
            found = shutil.which(os.path.expanduser(override), path=path)
            if found:
                return found, ""
            return None, f"{LINUX_BROWSER_ENV} not found or not executable: {override}"
    else:
        if configured is None:
            return None, "no browser executable configured"
        found = shutil.which(os.path.expanduser(configured), path=path)
        if found:
            return found, ""
        return None, f"browser executable not found or not executable: {configured}"
    if configured is not None and not is_linux_chromium(configured):
        found = shutil.which(os.path.expanduser(configured), path=path)
        if found:
            return found, ""
        return None, f"browser executable not found: {configured}"
    candidates: list[str] = []
    for name in ([configured] if configured else []) + list(LINUX_BROWSER_CANDIDATES):
        if name not in candidates:
            candidates.append(name)
    for name in candidates:
        found = shutil.which(name, path=path)
        if found:
            return found, ""
    return (
        None,
        f"no Chromium-family browser found (tried {', '.join(candidates)}; set {LINUX_BROWSER_ENV})",
    )


def resolve_linux_browser(
    configured: str | None = None,
    *,
    path: str | None = None,
    allow_env: bool = True,
) -> str | None:
    return resolve_linux_browser_or_reason(configured, path=path, allow_env=allow_env)[0]


def linux_browser_argv(argv: Sequence[str], *, path: str | None = None) -> list[str]:
    """Resolve the Linux browser binary and add non-prompting headless-X11 Chromium flags."""
    if not argv:
        return []
    head, rest = str(argv[0]), [str(part) for part in argv[1:]]
    override = os.environ.get(LINUX_BROWSER_ENV, "").strip()
    resolved, reason = resolve_linux_browser_or_reason(head, path=path)
    if resolved is None:
        raise FileNotFoundError(reason)
    if not (is_linux_chromium(head) or is_linux_chromium(resolved) or override):
        return [resolved, *rest]
    extra: list[str] = []
    if not _has_flag(rest, LINUX_PASSWORD_STORE_FLAG, value_prefixes=("--password-store=",)):
        extra.append(LINUX_PASSWORD_STORE_FLAG)
    if not _has_flag(rest, "--no-default-browser-check"):
        extra.append("--no-default-browser-check")
    if not _has_flag(
        rest, "--disable-gpu", aliases=("--enable-gpu",), value_prefixes=("--use-gl=",)
    ):
        extra.append("--disable-gpu")
    return [resolved, *extra, *rest]


def linux_browser_facts(
    configured: str | None = None,
    *,
    path: str | None = None,
    allow_env: bool = True,
    strict_override: bool = False,
) -> dict[str, Any] | None:
    """Identity and version of the resolved Linux browser, or None when none is installed."""
    resolved, reason = resolve_linux_browser_or_reason(configured, path=path, allow_env=allow_env)
    if resolved is None:
        if strict_override and allow_env and os.environ.get(LINUX_BROWSER_ENV, "").strip():
            raise FileNotFoundError(reason)
        return None
    version: str | None = None
    try:
        done = subprocess.run([resolved, "--version"], capture_output=True, text=True, timeout=10)
        if done.returncode == 0:
            lines = [
                line.strip() for line in (done.stdout or done.stderr).splitlines() if line.strip()
            ]
            version = lines[0] if lines else None
    except (OSError, subprocess.SubprocessError):
        version = None
    return {
        "name": Path(resolved).name,
        "path": resolved,
        "resolved_path": str(Path(resolved).resolve()),
        "version": version,
    }


class _CancelScope:
    """Cancellation state of one doctor invocation."""

    defer = 0
    pending: int | None = None


# SIGTERM cancels a doctor run, but never between creating a daemon and owning it.
# The scope exists only while `main` runs a doctor; elsewhere these helpers do nothing.
_scope: _CancelScope | None = None


def check_cancel() -> None:
    """Raise the cancellation deferred by `deferred_cancel`, at a point where cleanup owns everything."""
    if _scope is not None and _scope.pending is not None:
        raise SystemExit(_scope.pending)


@contextlib.contextmanager
def deferred_cancel():
    scope = _scope
    if scope is not None:
        scope.defer += 1
    try:
        yield
    finally:
        if scope is not None:
            scope.defer -= 1


def stop_group(pid: int) -> None:
    if pid <= 1 or pid == os.getpgrp():
        return
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(pid, sig)
        except OSError:
            return
        if sig == signal.SIGTERM:
            time.sleep(0.3)


def proc_start(pid: int) -> int | None:
    """Kernel start time of a process (Linux), which tells a recycled pid from the original."""
    try:
        return int(Path(f"/proc/{pid}/stat").read_text("utf-8").rsplit(")", 1)[1].split()[19])
    except (OSError, IndexError, ValueError):
        return None


def record_pid(pid: int, role: str) -> None:
    """Append a created process group to the launcher's ledger (Linux, when CDB_BENCH_PID_LOG is set)."""
    path = os.environ.get("CDB_BENCH_PID_LOG")
    if not path or detect_platform() != "linux":
        return
    try:
        pgid: int | None = os.getpgid(pid)
    except OSError:
        pgid = None
    # An enabled ledger that cannot be written must fail the caller: the cleanup proof
    # would otherwise certify an incomplete ownership record.
    with open(path, "a", encoding="utf-8") as handle:
        entry = {"pid": pid, "pgid": pgid, "role": role, "start": proc_start(pid)}
        handle.write(json.dumps(entry) + "\n")


def record_or_reap(proc: subprocess.Popen, role: str) -> None:
    """Record a new process group; on any failure stop and reap it, then re-raise."""
    try:
        record_pid(proc.pid, role)
    except BaseException:
        stop_group(proc.pid)
        with contextlib.suppress(OSError):
            proc.wait()
        raise


def stop_on_error(proc: subprocess.Popen) -> Callable[..., None]:
    """For `contextlib.ExitStack.push`: an exception that ends the block (the runner was interrupted, or the
    prompt could not be sent) stops and reaps the process group, so no agent keeps driving the desktop."""

    def leave(kind: Any, error: Any, traceback: Any) -> None:
        if kind is not None:
            stop_group(proc.pid)
            proc.wait()

    return leave


def start_app(
    argv: Sequence[str], home: Path, log: Path, *, env: Mapping[str, str] | None = None
) -> subprocess.Popen:
    log.parent.mkdir(parents=True, exist_ok=True)
    (home / "tmp").mkdir(parents=True, exist_ok=True)
    with log.open("ab") as output:
        proc = subprocess.Popen(
            list(argv),
            env=desktop_env(home, env),
            stdin=subprocess.DEVNULL,
            stdout=output,
            stderr=output,
            start_new_session=True,
        )
    try:
        record_pid(proc.pid, Path(argv[0]).name)
        time.sleep(0.15)
        if proc.poll() is not None:
            raise RuntimeError(f"{argv[0]} exited ({proc.returncode}); see {log}")
    except BaseException:
        stop_group(proc.pid)
        proc.wait()
        raise
    return proc


def start_driver(
    binary: Path,
    socket: str,
    state: Path,
    *,
    overlay: bool = True,
    log_name: str = "daemon.log",
    env_extra: Mapping[str, str] | None = None,
) -> subprocess.Popen:
    Path(socket).unlink(missing_ok=True)
    args = [str(binary), "serve", "--socket", socket, "--dangerously-bypass-approvals"]
    if not overlay:
        args.append("--no-overlay")
    proc = start_app(args, state / "home", state / log_name, env=env_extra)
    try:
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            check_cancel()
            if proc.poll() is not None:
                raise RuntimeError(f"driver exited ({proc.returncode}); see {state / log_name}")
            done = subprocess.run(
                [str(binary), "status", "--socket", socket],
                env=desktop_env(state / "home", env_extra),
                capture_output=True,
                timeout=5,
            )
            if done.returncode == 0:
                return proc
            time.sleep(0.3)
        raise TimeoutError(f"driver not ready; see {state / log_name}")
    except BaseException:
        stop_group(proc.pid)
        proc.wait(timeout=5)
        raise


def cua_health(binary: Path, socket: str, home: Path) -> dict:
    try:
        done = subprocess.run(
            [str(binary), "call", "--socket", socket, "health_report", "{}"],
            env=desktop_env(home),
            capture_output=True,
            text=True,
            timeout=30,
        )
        data = json.loads(done.stdout[done.stdout.index("{") :])
        return {
            "ok": done.returncode == 0,
            "build": data.get("build", {}),
            "checks": {c.get("name"): c.get("status") for c in data.get("checks", [])},
        }
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        return {"ok": False, "error": f"{type(error).__name__}: {error}"}


def capabilities_ok(health: dict) -> bool:
    keys = (
        ("ax_capability", "screen_capture_capability")
        if detect_platform() == "linux"
        else ("tcc_accessibility", "tcc_screen_recording")
    )
    return bool(health.get("ok")) and all(
        health.get("checks", {}).get(key) == "pass" for key in keys
    )


def doctor(binary: Path, socket: str, home: Path) -> list[Check]:
    checks = []
    if detect_platform() == "linux":
        probes = {
            "display": (
                ["xdpyinfo", "-display", os.environ.get("DISPLAY", "")],
                "Start Xvfb/X11 and set DISPLAY",
            ),
            "at-spi": (
                [
                    "/usr/bin/python3",
                    "-c",
                    "import gi; gi.require_version('Atspi', '2.0'); from gi.repository import Atspi, Gio; bus=Gio.bus_get_sync(Gio.BusType.SESSION, None); address=bus.call_sync('org.a11y.Bus', '/org/a11y/bus', 'org.a11y.Bus', 'GetAddress', None, None, Gio.DBusCallFlags.NONE, 3000, None).unpack()[0]; ax=Gio.DBusConnection.new_for_address_sync(address, Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION, None, None); ax.call_sync('org.a11y.atspi.Registry', '/org/a11y/atspi/registry', 'org.freedesktop.DBus.Introspectable', 'Introspect', None, None, Gio.DBusCallFlags.NONE, 3000, None); d=Atspi.get_desktop(0); assert d is not None; d.get_child_count()",
                ],
                "Start dbus-run-session with at-spi2-core installed",
            ),
            "ffmpeg": (
                ["ffmpeg", "-hide_banner", "-devices"],
                "Install ffmpeg with x11grab support",
            ),
        }
        for name, (argv, remedy) in probes.items():
            try:
                done = subprocess.run(
                    argv, env=desktop_env(home), capture_output=True, text=True, timeout=10
                )
                ok = done.returncode == 0 and (
                    name != "ffmpeg" or "x11grab" in done.stdout + done.stderr
                )
                checks.append(Check(name, "pass" if ok else "fail", "usable" if ok else remedy))
            except (OSError, subprocess.TimeoutExpired) as error:
                checks.append(Check(name, "fail", f"{remedy}: {error}"))
    health = cua_health(binary, socket, home)
    checks.append(
        Check("driver", "pass" if capabilities_ok(health) else "fail", json.dumps(health))
    )
    return checks


def capture_screenshot(display: str, destination: Path) -> Path:
    destination.parent.mkdir(parents=True, exist_ok=True)
    if detect_platform() == "macos":
        subprocess.run(["/usr/sbin/screencapture", "-x", str(destination)], check=True, timeout=20)
        return destination
    info = subprocess.run(
        [tool("xdpyinfo"), "-display", display],
        capture_output=True,
        text=True,
        check=True,
        timeout=5,
    )
    dimensions = re.search(r"dimensions:\s+(\d+x\d+)", info.stdout)
    if dimensions is None:
        raise RuntimeError(f"cannot determine X11 display dimensions: {display}")
    with destination.with_suffix(".stderr").open("ab") as log:
        subprocess.run(
            [
                tool("ffmpeg"),
                "-nostdin",
                "-y",
                "-f",
                "x11grab",
                "-video_size",
                dimensions[1],
                "-i",
                display,
                "-frames:v",
                "1",
                str(destination),
            ],
            stdout=subprocess.DEVNULL,
            stderr=log,
            check=True,
            timeout=20,
        )
    return destination


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _at_spi_address() -> str | None:
    try:
        done = subprocess.run(
            [
                "gdbus",
                "call",
                "--session",
                "--dest",
                "org.a11y.Bus",
                "--object-path",
                "/org/a11y/bus",
                "--method",
                "org.a11y.Bus.GetAddress",
            ],
            capture_output=True,
            text=True,
            timeout=10,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    return done.stdout.strip() if done.returncode == 0 and done.stdout.strip() else None


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="desktop_runtime.py")
    sub = parser.add_subparsers(dest="command", required=True)
    doc = sub.add_parser("doctor", help="run the desktop doctor without a full preflight")
    doc.add_argument("--cua-bin", type=Path, required=True)
    doc.add_argument("--socket", default=None)
    doc.add_argument("--out", type=Path, default=Path.cwd())
    doc.add_argument("--json", action="store_true")
    args = parser.parse_args(argv)

    global _scope
    fired = False
    scope = _CancelScope()
    outer = _scope

    def terminate(signum: int, _frame: object) -> None:
        # Only the first signal unwinds; later ones must not interrupt teardown.
        nonlocal fired
        if fired:
            return
        if scope.defer:
            scope.pending = 128 + signum
            return
        fired = True
        raise SystemExit(128 + signum)

    # SIGTERM must unwind through the cleanup below instead of killing the process outright.
    _scope = scope
    previous = signal.signal(signal.SIGTERM, terminate)
    try:
        return _doctor(args)
    finally:
        signal.signal(signal.SIGTERM, previous)
        _scope = outer


def _doctor(args: argparse.Namespace) -> int:
    binary = args.cua_bin
    args.out.mkdir(parents=True, exist_ok=True)
    state = Path(tempfile.mkdtemp(prefix="cdb-doctor-"))
    (state / "home").mkdir()
    proc: subprocess.Popen | None = None
    checks: list[Check] = []
    health: dict = {}
    mode = "existing" if args.socket else "private"
    try:
        socket = args.socket or str(state / "d.sock")
        if not args.socket:
            try:
                with deferred_cancel():
                    proc = start_driver(binary, socket, state, overlay=False, log_name="driver.log")
            except (OSError, RuntimeError, TimeoutError, subprocess.SubprocessError) as error:
                checks.append(Check("driver-start", "fail", f"{type(error).__name__}: {error}"))
            check_cancel()
        if not checks:
            checks = doctor(binary, socket, state / "home")
            health = cua_health(binary, socket, state / "home")
        try:
            version = subprocess.run(
                [str(binary), "--version"], capture_output=True, text=True, timeout=10
            ).stdout.strip()
        except (OSError, subprocess.SubprocessError):
            version = ""
        try:
            digest = _sha256_file(binary)
        except OSError:
            digest = None
        report = {
            "schema": 1,
            "platform": detect_platform(),
            "display": os.environ.get("DISPLAY", ""),
            "driver_version": version,
            "driver_sha256": digest,
            "build": health.get("build", {}),
            "at_spi_address": _at_spi_address(),
            "daemon": mode,
            "daemon_pid": proc.pid if proc else None,
            "checks": [asdict(c) for c in checks],
            "ok": bool(checks) and all(c.status != "fail" for c in checks),
        }
    finally:
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if proc is not None:
            stop_group(proc.pid)
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                pass
        log = state / "driver.log"
        if log.is_file():
            shutil.copy2(log, args.out / "driver.log")
        shutil.rmtree(state, ignore_errors=True)
    (args.out / "doctor.json").write_text(json.dumps(report, indent=2) + "\n", "utf-8")
    if args.json:
        print(json.dumps(report, indent=2))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
