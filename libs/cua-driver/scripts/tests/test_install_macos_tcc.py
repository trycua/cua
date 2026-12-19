from __future__ import annotations

import os
import re
import subprocess
from pathlib import Path


INSTALLER = Path(__file__).resolve().parents[1] / "_install-rust.sh"


def extract_shell_function(name: str) -> str:
    source = INSTALLER.read_text()
    match = re.search(
        rf"(?ms)^{re.escape(name)}\(\) \{{\n.*?^\}}\n",
        source,
    )
    assert match, f"could not find shell function {name}"
    return match.group(0)


def run_policy(body: str) -> subprocess.CompletedProcess[str]:
    functions = "\n".join(
        extract_shell_function(name)
        for name in (
            "macos_requirement_compatibility",
            "macos_reset_tcc_after_requirement_change",
        )
    )
    return subprocess.run(
        ["/bin/bash", "-c", f"set -euo pipefail\n{functions}\n{body}"],
        check=False,
        capture_output=True,
        text=True,
    )


def run_rollback_policy(body: str, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    function = extract_shell_function("restore_macos_app_backup_on_exit")
    return subprocess.run(
        ["/bin/bash", "-c", f"set -euo pipefail\n{function}\n{body}"],
        check=False,
        capture_output=True,
        text=True,
        env={**os.environ, **env},
    )


def test_semantically_compatible_requirement_preserves_tcc_rows() -> None:
    result = run_policy(
        r'''
        err() { printf 'error: %s\n' "$*" >&2; }
        log() { printf 'log: %s\n' "$*"; }
        codesign() {
            [[ "$1" == "--verify" ]]
            [[ "$4" == '-R' ]]
            [[ "$5" == '=identifier "com.trycua.driver" and anchor apple generic' ]]
            [[ "$6" == '/replacement.app' ]]
        }
        tccutil() { echo unexpected >&2; return 99; }
        compatibility="$(macos_requirement_compatibility \
            'identifier "com.trycua.driver" and anchor apple generic' \
            /replacement.app)"
        [[ "$compatibility" == compatible ]]
        macos_reset_tcc_after_requirement_change "$compatibility"
        '''
    )

    assert result.returncode == 0, result.stderr
    assert "unexpected" not in result.stderr


def test_incompatible_requirement_resets_only_driver_permissions() -> None:
    result = run_policy(
        r'''
        err() { printf 'error: %s\n' "$*" >&2; }
        log() { printf 'log: %s\n' "$*"; }
        codesign() { return 3; }
        calls=""
        tccutil() { calls="${calls}${1}:${2}:${3}"$'\n'; }
        compatibility="$(macos_requirement_compatibility 'old requirement' /replacement.app)"
        [[ "$compatibility" == incompatible ]]
        macos_reset_tcc_after_requirement_change "$compatibility"
        printf '%s' "$calls"
        '''
    )

    assert result.returncode == 0, result.stderr
    assert result.stdout == (
        "log: the app signing requirement changed; cleared stale Accessibility and Screen Recording rows\n"
        "log: macOS authorization is required again: cua-driver permissions grant\n"
        "reset:Accessibility:com.trycua.driver\n"
        "reset:ScreenCapture:com.trycua.driver\n"
    )


def test_unknown_previous_requirement_does_not_destroy_grants() -> None:
    result = run_policy(
        r'''
        err() { printf 'error: %s\n' "$*" >&2; }
        log() { printf 'log: %s\n' "$*"; }
        codesign() { echo unexpected >&2; return 99; }
        tccutil() { echo unexpected >&2; return 99; }
        compatibility="$(macos_requirement_compatibility '' /replacement.app)"
        [[ "$compatibility" == unknown ]]
        macos_reset_tcc_after_requirement_change "$compatibility"
        '''
    )

    assert result.returncode == 0, result.stderr
    assert "unexpected" not in result.stderr


def test_requirement_evaluation_error_does_not_destroy_grants() -> None:
    result = run_policy(
        r'''
        err() { printf 'error: %s\n' "$*" >&2; }
        log() { printf 'log: %s\n' "$*"; }
        codesign() { echo 'malformed requirement' >&2; return 1; }
        tccutil() { echo unexpected >&2; return 99; }
        compatibility="$(macos_requirement_compatibility 'malformed' /replacement.app)"
        [[ "$compatibility" == unknown ]]
        macos_reset_tcc_after_requirement_change "$compatibility"
        '''
    )

    assert result.returncode == 0, result.stderr
    assert "could not evaluate the previous code-signing requirement" in result.stderr
    assert "unexpected" not in result.stderr


def test_reset_failure_is_actionable_and_returns_failure() -> None:
    result = run_policy(
        r'''
        err() { printf 'error: %s\n' "$*" >&2; }
        log() { printf 'log: %s\n' "$*"; }
        tccutil() { [[ "$2" != ScreenCapture ]]; }
        if macos_reset_tcc_after_requirement_change incompatible; then
            exit 90
        fi
        '''
    )

    assert result.returncode == 0, result.stderr
    assert "could not reset these TCC services" in result.stderr
    assert "tccutil reset Accessibility com.trycua.driver" in result.stderr
    assert "tccutil reset ScreenCapture com.trycua.driver" in result.stderr


def test_installer_verifies_then_registers_before_any_tcc_reset() -> None:
    source = INSTALLER.read_text()
    install = source.index('if [[ "$OS" == "Darwin" && -n "$SRC_APP"')
    staged_verify = source.index('codesign --verify --deep --strict "$SRC_APP"', install)
    stop_daemon = source.index("stop_cua_driver_daemons", staged_verify)
    backup = source.index('mv "$APP_DEST" "$MACOS_APP_BACKUP"', staged_verify)
    copy = source.index('ditto "$SRC_APP" "$APP_DEST"', backup)
    installed_verify = source.index('codesign --verify --deep --strict "$APP_DEST"', copy)
    register = source.index('"$LSREGISTER" -f "$APP_DEST"', installed_verify)
    commit = source.index("MACOS_APP_INSTALL_COMMITTED=1", register)
    link = source.index('ln -sf "$APP_BINARY" "$BIN_LINK"', commit)
    reset = source.index("macos_reset_tcc_after_requirement_change", link)

    assert staged_verify < stop_daemon < backup < copy < installed_verify < register < commit < link < reset


def test_only_the_release_bundle_identity_can_trigger_a_tcc_reset() -> None:
    source = INSTALLER.read_text()

    assert 'STAGED_BUNDLE_ID' in source
    assert 'STAGED_BUNDLE_ID" != "com.trycua.driver"' in source
    assert '[[ "$PREV_BUNDLE_ID" == "com.trycua.driver" ]]' in source
    assert 'INSTALLED_BUNDLE_ID" == "$STAGED_BUNDLE_ID"' in source


def test_exit_cleanup_restores_the_previous_app(tmp_path: Path) -> None:
    app = tmp_path / "CuaDriver.app"
    backup = tmp_path / "CuaDriver.app.install-backup"
    app.mkdir()
    (app / "candidate").write_text("partial")
    backup.mkdir()
    (backup / "previous").write_text("valid")

    result = run_rollback_policy(
        "restore_macos_app_backup_on_exit",
        {
            "APP_DEST": str(app),
            "MACOS_APP_BACKUP": str(backup),
            "MACOS_APP_SWAP_STARTED": "1",
            "MACOS_APP_HAD_PREVIOUS": "1",
            "MACOS_APP_INSTALL_COMMITTED": "0",
        },
    )

    assert result.returncode == 0, result.stderr
    assert (app / "previous").read_text() == "valid"
    assert not backup.exists()


def test_exit_cleanup_removes_a_partial_first_install(tmp_path: Path) -> None:
    app = tmp_path / "CuaDriver.app"
    app.mkdir()
    (app / "candidate").write_text("partial")

    result = run_rollback_policy(
        "restore_macos_app_backup_on_exit",
        {
            "APP_DEST": str(app),
            "MACOS_APP_BACKUP": str(tmp_path / "missing-backup"),
            "MACOS_APP_SWAP_STARTED": "1",
            "MACOS_APP_HAD_PREVIOUS": "0",
            "MACOS_APP_INSTALL_COMMITTED": "0",
        },
    )

    assert result.returncode == 0, result.stderr
    assert not app.exists()


def test_exit_cleanup_leaves_a_committed_install_untouched(tmp_path: Path) -> None:
    app = tmp_path / "CuaDriver.app"
    backup = tmp_path / "CuaDriver.app.install-backup"
    app.mkdir()
    (app / "candidate").write_text("valid")
    backup.mkdir()
    (backup / "previous").write_text("old")

    result = run_rollback_policy(
        "restore_macos_app_backup_on_exit",
        {
            "APP_DEST": str(app),
            "MACOS_APP_BACKUP": str(backup),
            "MACOS_APP_SWAP_STARTED": "1",
            "MACOS_APP_HAD_PREVIOUS": "0",
            "MACOS_APP_INSTALL_COMMITTED": "1",
        },
    )

    assert result.returncode == 0, result.stderr
    assert (app / "candidate").read_text() == "valid"
    assert not backup.exists()


def test_launch_agent_follows_bundle_swap(tmp_path: Path) -> None:
    """Run the release swap and its EXIT trap with a fake macOS user session."""
    source = INSTALLER.read_text()
    setup = source[source.index("LOCK_HELD=0") : source.index("trap 'cleanup_on_exit")]
    start = source.index("    # Stop the old daemon while its verified bundle still exists")
    swap = source[start : source.index("\nelse\n    # Linux: versioned-dirs", start)]
    swap = swap.replace("/usr/libexec/PlistBuddy", "plist_buddy")
    swap = re.sub(r'LSREGISTER="/System/[^"]+"', 'LSREGISTER=/bin/true', swap)
    plist = tmp_path / "Library/LaunchAgents/com.trycua.cua-driver.plist"
    plist.parent.mkdir(parents=True)
    contents = "user-owned serve arguments and environment"
    plist.write_text(contents)
    harness = r"""
        set -euo pipefail
        APP_DEST="$HOME/CuaDriver.app"
        TMP_DIR="$HOME/stage"
        SRC_APP="$TMP_DIR/CuaDriver.app"
        BINARY_NAME=cua-driver
        BIN_LINK="$HOME/bin"
        STAGED_BUNDLE_ID=com.trycua.driver
        STAGED_REQUIREMENT=signed
        PREVIOUS_REQUIREMENT=""
        REQUIREMENT_COMPATIBILITY=unknown
        mkdir -p "$APP_DEST" "$SRC_APP/Contents/MacOS"
        echo old > "$APP_DEST/version"
        echo new > "$SRC_APP/version"
        touch "$SRC_APP/Contents/MacOS/cua-driver"
        chmod +x "$SRC_APP/Contents/MacOS/cua-driver"
        exec 3>&1
        launchctl() {
            echo "$* $(cat "$APP_DEST/version")" >&3
            case "$1" in
                print) [[ "$CASE" != unloaded ]] ;;
                bootout) [[ "$CASE" != busy ]] ;;
                bootstrap) [[ "$CASE" != failed ]] ;;
                *) exit 91 ;;
            esac
        }
        log() { :; }
        err() { echo "$*" >&2; }
        stop_cua_driver_daemons() { echo stop; }
        show_cua_driver_daemon_survivors() { :; }
        ditto() { cp -R "$1" "$2"; }
        codesign() { [[ "$CASE" != rollback ]]; }
        plist_buddy() { echo com.trycua.driver; }
        macos_designated_requirement() { echo signed; }
        unregister_other_cua_driver_copies() { :; }
        macos_reset_tcc_after_requirement_change() { :; }
    """
    service = f"gui/{os.getuid()}/com.trycua.cua-driver"
    probe = [f"print {service} old"]
    paused = [*probe, f"bootout {service} old"]
    resume = f"bootstrap gui/{os.getuid()} {plist}"
    for case, code, expected in [
        ("loaded", 0, [*paused, "stop", f"{resume} new"]),
        ("unloaded", 0, [*probe, "stop"]),
        ("rollback", 1, [*paused, "stop", f"{resume} old"]),
        ("busy", 1, paused),
        ("failed", 1, [*paused, "stop", f"{resume} new"]),
    ]:
        result = subprocess.run(
            ["/bin/bash", "-c", harness + setup + swap],
            capture_output=True,
            text=True,
            env={**os.environ, "HOME": str(tmp_path), "CASE": case},
        )
        assert result.returncode == code, (case, result.stderr)
        assert result.stdout.splitlines() == expected, case
        assert plist.read_text() == contents
