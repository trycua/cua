"""Cua Driver LaunchAgent generators must set ProcessType=Interactive.

launchd applies light resource limits to a job that does not set ProcessType,
throttling cua-driver so list_windows takes seconds under CPU load
(trycua/cua#10449).
"""

from __future__ import annotations

import os
import plistlib
import re
import shutil
import subprocess
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[4]
INSTALL_LOCAL = REPO_ROOT / "libs/cua-driver/scripts/_install-local-rust.sh"
GOLDEN_AGENT_STACK = REPO_ROOT / "apps/cua-spaces/scripts/golden/install-agent-stack.sh"


def _write_executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!/bin/sh\n{body}", encoding="utf-8")
    path.chmod(0o755)


def _load_plist(path: Path) -> dict:
    assert path.is_file(), f"missing LaunchAgent plist: {path}"
    if shutil.which("plutil"):
        lint = subprocess.run(["plutil", "-lint", str(path)], capture_output=True, text=True)
        assert lint.returncode == 0, lint.stderr
    return plistlib.loads(path.read_bytes())


def _local_autostart_block() -> str:
    source = INSTALL_LOCAL.read_text(encoding="utf-8")
    start = source.index("# --- Autostart (optional) ---")
    end = source.index("# --- Done ---", start)
    return source[start:end]


def test_local_installer_autostart_launch_agent_is_interactive(tmp_path: Path) -> None:
    home = tmp_path / "home"
    home_dir = tmp_path / "local-home"
    fake_bin = tmp_path / "fake-bin"
    calls = tmp_path / "launchctl.log"
    _write_executable(
        fake_bin / "launchctl",
        f'printf "%s\\n" "$*" >> "{calls}"\nexit 0\n',
    )
    installed_bin = "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local"
    env = {
        **os.environ,
        "HOME": str(home),
        "HOME_DIR": str(home_dir),
        "INSTALLED_BIN": installed_bin,
        "OS": "Darwin",
        "INSTALL_AUTOSTART": "true",
        "BOLD": "",
        "NORMAL": "",
        "GREEN": "",
        "YELLOW": "",
        "PATH": f"{fake_bin}:/usr/bin:/bin",
    }

    result = subprocess.run(
        ["/bin/bash", "-c", f"set -euo pipefail\n{_local_autostart_block()}"],
        env=env,
        capture_output=True,
        text=True,
    )

    assert result.returncode == 0, result.stderr
    plist_path = home / "Library/LaunchAgents/com.trycua.cua-driver-local.plist"
    assert _load_plist(plist_path) == {
        "Label": "com.trycua.cua-driver-local",
        "ProgramArguments": [installed_bin, "serve"],
        "RunAtLoad": True,
        "KeepAlive": True,
        "ProcessType": "Interactive",
        "StandardOutPath": f"{home_dir}/serve.out.log",
        "StandardErrorPath": f"{home_dir}/serve.err.log",
    }
    assert calls.read_text(encoding="utf-8").splitlines() == [
        f"unload {plist_path}",
        f"load {plist_path}",
    ]


def _golden_agent_stack_parts() -> tuple[str, list[str]]:
    source = GOLDEN_AGENT_STACK.read_text(encoding="utf-8")
    function = re.search(r"(?ms)^write_agent\(\) \{.*?^\}\n", source)
    assert function, "write_agent not found in install-agent-stack.sh"
    calls = [
        line
        for line in source.splitlines()
        if line.startswith("write_agent com.trycua.cua-driver-local")
        or line.startswith("write_agent com.trycua.spacesd")
    ]
    assert len(calls) == 2, calls
    return function.group(0), calls


def test_golden_agent_stack_driver_launch_agent_is_interactive(tmp_path: Path) -> None:
    function, calls = _golden_agent_stack_parts()
    agents = tmp_path / "LaunchAgents"
    srv = tmp_path / "cua-server"
    driver_app = Path("/Applications/CuaDriverLocal.app")
    harness = f"""set -euo pipefail
AGENTS="{agents}"
SRV="{srv}"
DRIVER_APP="{driver_app}"
mkdir -p "$AGENTS" "$SRV"
{function}
{calls[0]}
{calls[1]}
"""
    result = subprocess.run(["/bin/bash", "-c", harness], capture_output=True, text=True)
    assert result.returncode == 0, result.stderr

    driver = _load_plist(agents / "com.trycua.cua-driver-local.plist")
    assert driver == {
        "Label": "com.trycua.cua-driver-local",
        "ProgramArguments": [
            "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local",
            "serve",
        ],
        "RunAtLoad": True,
        "KeepAlive": True,
        "ProcessType": "Interactive",
        "StandardOutPath": f"{srv}/com.trycua.cua-driver-local.out.log",
        "StandardErrorPath": f"{srv}/com.trycua.cua-driver-local.err.log",
    }

    # The sibling spacesd agent is out of scope for this change and keeps its
    # existing plist.
    spacesd = _load_plist(agents / "com.trycua.spacesd.plist")
    assert spacesd == {
        "Label": "com.trycua.spacesd",
        "ProgramArguments": ["/bin/bash", f"{srv}/start_spacesd.sh"],
        "RunAtLoad": True,
        "KeepAlive": True,
        "StandardOutPath": f"{srv}/com.trycua.spacesd.out.log",
        "StandardErrorPath": f"{srv}/com.trycua.spacesd.err.log",
    }
