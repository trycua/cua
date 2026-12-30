from __future__ import annotations

import json
from pathlib import Path
import subprocess
import textwrap

import pytest


ROOT = Path(__file__).resolve().parents[3]
LUME_INSTALLER = ROOT / "libs/lume/scripts/install.sh"


def shell_function(source: str, name: str) -> str:
    start = source.index(f"{name}() {{")
    depth = 0
    for index in range(start, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[start : index + 1]
    raise AssertionError(f"could not find end of {name}")


def run_lume_resolver(
    tmp_path: Path,
    version: str,
    baked: str = "",
    channel: str = "stable",
    releases: list[dict] | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run the installer's tag resolver. `curl` is stubbed: it records each URL
    in `curl.log` and serves `releases` as the GitHub releases list."""
    source = LUME_INSTALLER.read_text()
    prefix = {"stable": "lume-v", "nightly": "nightly-lume-v"}[channel]
    (tmp_path / "releases.json").write_text(json.dumps(releases or [], indent=2))
    script = tmp_path / "lume-resolver.sh"
    script.write_text(
        textwrap.dedent(
            f"""\
            set -e
            RED=""
            NORMAL=""
            BOLD=""
            GITHUB_REPO="trycua/cua"
            LUME_VERSION="{version}"
            LUME_BAKED_VERSION="{baked}"
            LUME_CHANNEL="{channel}"
            LUME_TAG_PREFIX="{prefix}"
            curl() {{
              printf '%s\\n' "${{@: -1}}" >> "{tmp_path}/curl.log"
              cat "{tmp_path}/releases.json"
            }}
            {shell_function(source, "get_latest_lume_tag")}
            get_latest_lume_tag
            """
        )
    )
    return subprocess.run(["bash", str(script)], capture_output=True, text=True)


def curl_urls(tmp_path: Path) -> list[str]:
    log = tmp_path / "curl.log"
    return log.read_text().splitlines() if log.exists() else []


def release(tag: str, draft: bool = False, prerelease: bool = False) -> dict:
    return {"tag_name": tag, "draft": draft, "prerelease": prerelease}


# A monorepo release list where the repo-wide Latest is another component and
# drafts carry the highest Lume versions. The expected picks (1.10.0 over
# 1.9.0, build 10 over build 3) differ from lexical ordering.
MONOREPO_RELEASES = [
    release("cua-driver-rs-v9.0.0"),
    release("lume-v1.11.0", draft=True),
    release("nightly-lume-v1.12.0-nightly.20261101.3", prerelease=True),
    release("nightly-lume-v1.12.0-nightly.20261101.10", prerelease=True),
    release("nightly-lume-v1.12.0-nightly.20261031.20", prerelease=True),
    release("nightly-lume-v1.13.0-nightly.20261102.1", draft=True, prerelease=True),
    release("lume-v1.9.0"),
    release("lume-v1.10.0"),
    release("lume-v1.10.0-rc.1"),
    release("cua-spaces-v20.0.0"),
]


def test_lume_baked_version_resolves_its_exact_tag_without_the_api(tmp_path: Path):
    result = run_lume_resolver(tmp_path, "", baked="1.2.3", releases=MONOREPO_RELEASES)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "lume-v1.2.3"
    assert curl_urls(tmp_path) == []


def test_lume_version_override_wins_over_the_baked_version(tmp_path: Path):
    result = run_lume_resolver(tmp_path, "1.4.0", baked="1.2.3")
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == "lume-v1.4.0"
    assert curl_urls(tmp_path) == []


@pytest.mark.parametrize(
    ("channel", "expected"),
    [
        ("stable", "lume-v1.10.0"),
        ("nightly", "nightly-lume-v1.12.0-nightly.20261101.10"),
    ],
)
def test_lume_api_fallback_picks_the_highest_lume_release_not_repo_latest(
    tmp_path: Path, channel: str, expected: str
):
    result = run_lume_resolver(tmp_path, "", channel=channel, releases=MONOREPO_RELEASES)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == expected
    urls = curl_urls(tmp_path)
    assert urls, "the fallback should list releases"
    for url in urls:
        assert url.startswith("https://api.github.com/repos/trycua/cua/releases?"), url
        assert "releases/latest" not in url


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ("1.2.3", "lume-v1.2.3"),
        ("lume-v1.2.3", "lume-v1.2.3"),
        (
            "1.2.4-nightly.20260812.42",
            "nightly-lume-v1.2.4-nightly.20260812.42",
        ),
        (
            "nightly-lume-v1.2.4-nightly.20260812.42",
            "nightly-lume-v1.2.4-nightly.20260812.42",
        ),
    ],
)
def test_lume_exact_pin_selects_only_its_stable_or_nightly_namespace(
    tmp_path: Path, value: str, expected: str
):
    result = run_lume_resolver(tmp_path, value)
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == expected


@pytest.mark.parametrize(
    "value",
    [
        "nightly-cua-driver-rs-v1.2.4-nightly.20260812.42",
        "lume-v1.2.4-nightly.20260812.42",
        "nightly-lume-v1.2.4-rc.1",
        "1.2",
    ],
)
def test_lume_exact_pin_rejects_cross_component_and_malformed_tags(
    tmp_path: Path, value: str
):
    result = run_lume_resolver(tmp_path, value)
    assert result.returncode != 0
    assert "exact x.y.z stable version or canonical nightly tag" in result.stderr


def run_lume_daemon_loader(
    tmp_path: Path,
    refuse: bool,
    loaded: bool = False,
    bootout_removes: bool = True,
) -> subprocess.CompletedProcess[str]:
    """Run the installer's LaunchAgent loader. `launchctl` is stubbed: it
    records each call in `launchctl.log`, and `print` finds the service once a
    `bootstrap` loaded it. With `refuse`, `bootstrap` fails as launchd does
    for a caller outside the GUI session (over SSH). `loaded` starts with an
    older copy of the service loaded; set `bootout_removes=False` to keep that
    older copy registered after `bootout`."""
    if loaded:
        (tmp_path / "loaded").touch()
    bootout_action = f'rm -f "{tmp_path}/loaded"' if bootout_removes else ":"
    script = tmp_path / "lume-daemon-loader.sh"
    script.write_text(
        textwrap.dedent(
            f"""\
            set -e
            RED=""
            NORMAL=""
            SERVICE_NAME="com.trycua.lume_daemon"
            PLIST_PATH="{tmp_path}/com.trycua.lume_daemon.plist"
            id() {{ echo 501; }}
            sleep() {{ :; }}
            launchctl() {{
              echo "$*" >> "{tmp_path}/launchctl.log"
              case "$1" in
                bootstrap)
                  if [ "{str(refuse).lower()}" = true ]; then
                    echo "Bootstrap failed: 5: Input/output error" >&2
                    return 5
                  fi
                  touch "{tmp_path}/loaded" ;;
                bootout) {bootout_action} ;;
                print) [ -f "{tmp_path}/loaded" ] || return 113 ;;
              esac
            }}
            {shell_function(LUME_INSTALLER.read_text(), "load_lume_daemon")}
            load_lume_daemon
            echo "the installer goes on"
            """
        )
    )
    return subprocess.run(["bash", str(script)], capture_output=True, text=True)


def test_lume_daemon_is_bootstrapped_into_the_gui_session_and_checked(tmp_path: Path):
    result = run_lume_daemon_loader(tmp_path, refuse=False, loaded=True)
    assert result.returncode == 0, result.stdout + result.stderr
    assert "the installer goes on" in result.stdout
    target = "gui/501/com.trycua.lume_daemon"
    assert (tmp_path / "launchctl.log").read_text().splitlines() == [
        f"bootout {target}",
        f"print {target}",
        f"enable {target}",
        f"bootstrap gui/501 {tmp_path}/com.trycua.lume_daemon.plist",
        f"print {target}",
    ]
    installer = LUME_INSTALLER.read_text()
    main = shell_function(installer, "main")
    assert "\n    load_lume_daemon\n" in main
    assert "launchctl load" not in main
    assert "launchctl unload" not in main
    updater_cleanup = shell_function(installer, "cleanup_deprecated_auto_updater")
    assert 'launchctl bootout "gui/$(id -u)/$UPDATER_SERVICE_NAME"' in updater_cleanup
    assert "launchctl unload" not in updater_cleanup


def test_lume_daemon_logs_are_private_to_the_user(tmp_path: Path):
    source = LUME_INSTALLER.read_text()
    logs = tmp_path / "Library" / "Logs" / "lume"
    logs.mkdir(parents=True)
    (logs / "lume_daemon.log").write_text("old\n")
    (logs / "lume_daemon.log").chmod(0o644)
    script = f"""
        set -eu
        LOG_DIR="{logs}"
        rm() {{ echo "rm $*"; }}
        {shell_function(source, "prepare_daemon_logs")}
        prepare_daemon_logs
    """
    result = subprocess.run(["/bin/bash", "-c", script], capture_output=True, text=True, check=True)
    # The world-readable logs of earlier versions go.
    assert result.stdout.splitlines() == [
        "rm -f /tmp/lume_daemon.log",
        "rm -f /tmp/lume_daemon.error.log",
    ]
    assert logs.stat().st_mode & 0o777 == 0o700
    for name in ("lume_daemon.log", "lume_daemon.error.log"):
        assert (logs / name).stat().st_mode & 0o777 == 0o600
        assert f'<string>$(xml_escape "$LOG_DIR")/{name}</string>' in source
    assert 'LOG_DIR="$HOME/Library/Logs/lume"' in source
    assert "<string>/tmp/" not in source


def test_lume_daemon_logs_use_umask_077_and_reject_symlinks(tmp_path: Path):
    source = LUME_INSTALLER.read_text()
    logs = tmp_path / "Library" / "Logs" / "lume"
    # Even under umask 000, mkdir and file creation start private before chmod runs.
    script = f"""
        set -eu
        umask 000
        LOG_DIR="{logs}"
        rm() {{ :; }}
        chmod() {{
          /bin/chmod "$@"
        }}
        {shell_function(source, "prepare_daemon_logs")}
        prepare_daemon_logs
    """
    subprocess.run(["/bin/bash", "-c", script], capture_output=True, text=True, check=True)
    assert "(umask 077 &&" in shell_function(source, "prepare_daemon_logs")
    assert logs.stat().st_mode & 0o777 == 0o700
    assert (logs / "lume_daemon.log").stat().st_mode & 0o777 == 0o600
    assert (logs / "lume_daemon.error.log").stat().st_mode & 0o777 == 0o600

    # Verify creation mode without chmod by replacing chmod with a no-op under umask 000.
    fresh = tmp_path / "fresh" / "lume"
    no_chmod = f"""
        set -eu
        umask 000
        LOG_DIR="{fresh}"
        rm() {{ :; }}
        chmod() {{ :; }}
        {shell_function(source, "prepare_daemon_logs")}
        prepare_daemon_logs
    """
    subprocess.run(["/bin/bash", "-c", no_chmod], capture_output=True, text=True, check=True)
    assert fresh.stat().st_mode & 0o777 == 0o700
    assert (fresh / "lume_daemon.log").stat().st_mode & 0o777 == 0o600
    assert (fresh / "lume_daemon.error.log").stat().st_mode & 0o777 == 0o600

    victim_dir = tmp_path / "victim-dir"
    victim_dir.mkdir()
    victim_dir.chmod(0o755)
    victim_file = tmp_path / "victim-file"
    victim_file.write_text("keep\n")
    victim_file.chmod(0o644)

    for case in ("dir", "dir-slash", "dangling-dir", "log", "error-log", "dangling-log"):
        case_root = tmp_path / f"case-{case}"
        case_logs = case_root / "lume"
        log_dir_arg = str(case_logs)
        if case == "dir":
            case_root.mkdir()
            case_logs.symlink_to(victim_dir)
        elif case == "dir-slash":
            case_root.mkdir()
            case_logs.symlink_to(victim_dir)
            log_dir_arg = f"{case_logs}/"
        elif case == "dangling-dir":
            case_root.mkdir()
            case_logs.symlink_to(tmp_path / "missing")
        elif case == "log":
            case_logs.mkdir(parents=True)
            (case_logs / "lume_daemon.log").symlink_to(victim_file)
        elif case == "error-log":
            case_logs.mkdir(parents=True)
            (case_logs / "lume_daemon.error.log").symlink_to(victim_file)
        elif case == "dangling-log":
            case_logs.mkdir(parents=True)
            (case_logs / "lume_daemon.log").symlink_to(tmp_path / "missing")

        refuse_script = f"""
            set -eu
            LOG_DIR="{log_dir_arg}"
            rm() {{ :; }}
            {shell_function(source, "prepare_daemon_logs")}
            prepare_daemon_logs
        """
        res = subprocess.run(["/bin/bash", "-c", refuse_script], capture_output=True, text=True)
        assert res.returncode != 0, case
        assert "symlink" in res.stderr, case

    assert victim_dir.stat().st_mode & 0o777 == 0o755
    assert list(victim_dir.iterdir()) == []
    assert victim_file.read_text() == "keep\n"
    assert victim_file.stat().st_mode & 0o777 == 0o644


def test_lume_no_background_service_cleans_legacy_tmp_logs():
    source = LUME_INSTALLER.read_text()
    main = shell_function(source, "main")
    no_bg = main.split('if [ "$INSTALL_BACKGROUND_SERVICE" = true ]; then', 1)[1].split(
        "\n  else\n", 1
    )[1].split("\n  fi\n", 1)[0]
    assert "rm -f /tmp/lume_daemon.log" in no_bg
    assert "rm -f /tmp/lume_daemon.error.log" in no_bg


def test_lume_daemon_launchd_refuses_fails_the_install(tmp_path: Path):
    result = run_lume_daemon_loader(tmp_path, refuse=True)
    assert result.returncode == 1
    assert "the installer goes on" not in result.stdout
    assert "Error: launchd did not load the Lume daemon LaunchAgent into gui/501." in result.stdout
    assert "launchctl: Bootstrap failed: 5: Input/output error" in result.stdout
    assert f'launchctl bootstrap gui/501 "{tmp_path}/com.trycua.lume_daemon.plist"' in result.stdout


def test_lume_daemon_stale_bootout_does_not_mask_bootstrap_failure(tmp_path: Path):
    result = run_lume_daemon_loader(
        tmp_path, refuse=True, loaded=True, bootout_removes=False
    )
    assert result.returncode == 1
    assert "the installer goes on" not in result.stdout
    assert "Error: launchd did not load the Lume daemon LaunchAgent into gui/501." in result.stdout
    assert "launchctl: Bootstrap failed: 5: Input/output error" in result.stdout
    assert f'launchctl bootstrap gui/501 "{tmp_path}/com.trycua.lume_daemon.plist"' in result.stdout
    target = "gui/501/com.trycua.lume_daemon"
    assert (tmp_path / "launchctl.log").read_text().splitlines() == [
        f"bootout {target}",
        *([f"print {target}"] * 10),
        f"enable {target}",
        f"bootstrap gui/501 {tmp_path}/com.trycua.lume_daemon.plist",
    ]
    assert (tmp_path / "loaded").exists()
