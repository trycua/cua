"""The installers say when the driver a user runs is not the one they expect.

Two cases looked like a broken update: another cua-driver (a Python package's
copy) that comes first on PATH, and a stable pin older than the installed
version. Both are allowed, so the installers must name them. These tests run
the real installer functions against stub drivers.
"""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest

SCRIPTS = Path(__file__).resolve().parents[1]
POWERSHELL = shutil.which("powershell") or shutil.which("pwsh")
requires_powershell = pytest.mark.skipif(POWERSHELL is None, reason="requires PowerShell")
requires_posix_bash = pytest.mark.skipif(
    os.name != "posix" or shutil.which("bash") is None, reason="requires a posix host with bash"
)

# installed version, resolved version, version source, channel, warns
DOWNGRADE_CASES = [
    ("0.76.3", "0.73.7", "baked", "stable", True),
    ("0.100.0", "0.99.0", "api", "stable", True),
    ("0.73.7", "0.73.7", "baked", "stable", False),
    ("0.28.2", "0.73.7", "baked", "stable", False),
    ("0.76.3", "0.73.7", "pin", "stable", False),
    ("0.76.3", "0.73.7", "api", "nightly", False),
    # Leaving a withdrawn release is the fix, not a surprise.
    ("0.28.3", "0.28.2", "baked", "stable", False),
    ("unknown", "0.73.7", "baked", "stable", False),
]


def _unix_function(name: str) -> str:
    source = (SCRIPTS / "_install-rust.sh").read_text(encoding="utf-8")
    start = source.index(f"\n{name}() {{") + 1
    return source[start : source.index("\n}\n", start) + 3]


def _windows_function(name: str) -> str:
    source = (SCRIPTS / "install.ps1").read_text(encoding="utf-8-sig")
    start = source.index(f"\nfunction {name}") + 1
    return source[start : source.index("\n}\n", start) + 3]


def _stub_driver(directory: Path, version: str = "0.28.2") -> Path:
    directory.mkdir(parents=True)
    if os.name == "nt":
        driver = directory / "cua-driver.cmd"
        driver.write_text(f"@echo cua-driver {version}\n", encoding="ascii")
        return driver
    driver = directory / "cua-driver"
    driver.write_text(f"#!/bin/sh\necho 'cua-driver {version}'\n", encoding="utf-8")
    driver.chmod(0o755)
    return driver


def _bash(tmp_path: Path, body: str, path: str | None = None) -> str:
    script = tmp_path / "harness.sh"
    script.write_text("set -euo pipefail\n" + body, encoding="utf-8")
    env = {**os.environ, "PATH": path or os.environ["PATH"]}
    result = subprocess.run([shutil.which("bash"), str(script)], capture_output=True, text=True, env=env)
    assert result.returncode == 0, result.stderr
    return result.stderr


def _powershell(tmp_path: Path, body: str) -> str:
    script = tmp_path / "harness.ps1"
    script.write_text(
        "$ErrorActionPreference = 'Stop'\nSet-StrictMode -Version Latest\n" + body, encoding="utf-8"
    )
    result = subprocess.run(
        [POWERSHELL, "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", str(script)],
        capture_output=True,
        text=True,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    return result.stdout


@requires_posix_bash
@pytest.mark.parametrize("installed,version,source,channel,warns", DOWNGRADE_CASES)
def test_unix_names_a_downgrade(
    tmp_path: Path, installed: str, version: str, source: str, channel: str, warns: bool
) -> None:
    driver = _stub_driver(tmp_path / "bin", installed)
    stderr = _bash(
        tmp_path,
        f'BIN_LINK="{driver}"\nVERSION="{version}"\nVERSION_SOURCE="{source}"\n'
        f'SELECTED_CHANNEL="{channel}"\nCUA_DRIVER_RS_WITHDRAWN_VERSIONS="0.28.3"\n'
        + _unix_function("is_withdrawn_version")
        + _unix_function("version_is_at_least")
        + _unix_function("print_downgrade_notice")
        + "print_downgrade_notice\n",
    )
    if warns:
        assert f"replacing cua-driver {installed} with {version}" in stderr
        assert f"CUA_DRIVER_RS_VERSION={installed} bash" in stderr
    else:
        assert stderr == ""


@requires_posix_bash
@pytest.mark.parametrize("other_first", [True, False])
def test_unix_names_the_copy_that_shadows_the_install(tmp_path: Path, other_first: bool) -> None:
    ours = _stub_driver(tmp_path / "ours")
    other = _stub_driver(tmp_path / "conda")
    dirs = [other.parent, ours.parent] if other_first else [ours.parent, other.parent]
    stderr = _bash(
        tmp_path,
        f'BINARY_NAME=cua-driver\nBIN_DIR="{ours.parent}"\nBIN_LINK="{ours}"\n'
        + _unix_function("print_shadow_warning")
        + "print_shadow_warning\n",
        path=os.pathsep.join([*map(str, dirs), os.environ["PATH"]]),
    )
    if other_first:
        assert f"comes first on your PATH: {other}\n" in stderr
        assert f"or run {ours}\n" in stderr
    else:
        assert stderr == ""


@requires_powershell
@pytest.mark.parametrize("installed,version,source,channel,warns", DOWNGRADE_CASES)
def test_windows_names_a_downgrade(
    tmp_path: Path, installed: str, version: str, source: str, channel: str, warns: bool
) -> None:
    driver = _stub_driver(tmp_path / "bin", installed)
    source = {"pin": "env"}.get(source, source)
    stdout = _powershell(
        tmp_path,
        f"$Script:CuaDriverRsSelectedChannel = '{channel}'\n"
        f"$Script:CuaDriverRsVersionSource = '{source}'\n"
        "$Script:CuaDriverRsWithdrawnVersions = @('0.28.3')\n"
        "function Write-WarningStep($message) { Write-Output $message }\n"
        + _windows_function("Test-WithdrawnVersion")
        + _windows_function("Write-DowngradeNotice")
        + f"Write-DowngradeNotice '{driver}' '{version}'\n",
    )
    if warns:
        assert f"replacing cua-driver {installed} with {version}" in stdout
        assert f"$env:CUA_DRIVER_RS_VERSION='{installed}'; irm" in stdout
    else:
        assert stdout == ""


@requires_powershell
@pytest.mark.parametrize(
    "order,shadowed",
    [
        (["conda", "ours"], True),
        (["ours", "conda"], False),
        # First install: ours is not on PATH yet and will be appended.
        (["conda"], True),
        ([], False),
    ],
)
def test_windows_finds_the_copy_that_shadows_the_install(
    tmp_path: Path, order: list[str], shadowed: bool
) -> None:
    drivers = {name: _stub_driver(tmp_path / name) for name in ("conda", "ours")}
    path = os.pathsep.join(str(tmp_path / name) for name in order)
    stdout = _powershell(
        tmp_path,
        f"$env:PATH = '{path}'\n"
        + _windows_function("Get-ShadowingDriver")
        + f"Get-ShadowingDriver '{tmp_path / 'ours'}'\n",
    )
    assert stdout.strip() == (str(drivers["conda"]) if shadowed else "")
