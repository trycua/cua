"""After installing, the macOS installer opens the permission guide.

Agent setup belongs to `cua connect setup --cua-driver`, so no installer
connects agents itself.
"""

from __future__ import annotations

from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]


def test_permission_guide_needs_a_macos_terminal_outside_ci() -> None:
    source = (SCRIPTS / "_install-rust.sh").read_text(encoding="utf-8")
    call = source.index('"$BIN_LINK" permissions grant ||')
    guard = source[source.rindex("\nif ", 0, call) : call].splitlines()[1]
    for needle in (
        '"$NO_PERMISSIONS" != "1"',
        '"$(uname -s)" == "Darwin"',
        "-t 0",
        "-t 1",
        '-z "${CI:-}"',
    ):
        assert needle in guard


def test_post_install_hints_lead_with_connect() -> None:
    hints = (SCRIPTS / "post-install-hints.txt").read_text(encoding="utf-8")
    assert hints.index("cua connect setup --cua-driver") < hints.index("{{BINARY}} permissions grant")


def test_no_installer_calls_a_removed_command() -> None:
    for name in (
        "_install-rust.sh",
        "_install-local-rust.sh",
        "install.sh",
        "install.ps1",
        "install-local.ps1",
        "post-install-hints.txt",
    ):
        source = (SCRIPTS / name).read_text(encoding="utf-8-sig")
        for binary in ("$BIN_LINK", "$INSTALLED_BIN", "$installedBinary", "{{BINARY}}"):
            for command in ("connect", "skills", "mcp-config", "test", "update", "channel"):
                assert f"{binary} {command}" not in source, (name, command)
                assert f'"{binary}" {command}' not in source, (name, command)
