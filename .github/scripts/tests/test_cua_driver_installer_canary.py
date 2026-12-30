"""The canonical-installer canary runs what users run and files one issue on failure."""

from __future__ import annotations

import os
from pathlib import Path
import subprocess
import textwrap

import pytest
import yaml


REPO_ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = REPO_ROOT / ".github/workflows/monitor-branded-installers.yml"


@pytest.fixture(scope="module")
def workflow() -> dict:
    return yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))


def step(job: dict, name: str) -> dict:
    matches = [entry for entry in job["steps"] if entry.get("name") == name]
    assert len(matches) == 1, name
    return matches[0]


def test_canary_never_runs_untrusted_code_and_has_least_privilege(workflow: dict) -> None:
    triggers = workflow[True]  # PyYAML parses `on` as True
    assert "pull_request" not in triggers and "pull_request_target" not in triggers
    assert workflow["permissions"] == {"contents": "read", "issues": "write"}
    # Only the report job files issues; the job that runs the installers cannot.
    assert workflow["jobs"]["canary"]["permissions"] == {"contents": "read"}


def test_canary_uses_default_resolution_on_every_platform(workflow: dict) -> None:
    canary = workflow["jobs"]["canary"]
    assert canary["env"]["CUA_DRIVER_RS_TELEMETRY_ENABLED"] == "false"
    # The only pin is the manual diagnostics input; scheduled runs never pin.
    assert canary["env"]["CANARY_PIN"] == "${{ inputs.version }}"

    unix = step(canary, "Run the canonical macOS/Linux installer with default resolution")["run"]
    assert '/bin/bash -c "$(cat branded-installers/install.sh)"' in unix
    assert "unset CUA_DRIVER_RS_VERSION GH_TOKEN GITHUB_TOKEN" in unix
    assert unix.index("unset CUA_DRIVER_RS_VERSION") < unix.index('export CUA_DRIVER_RS_VERSION="$CANARY_PIN"')
    for isolation in ('export HOME="$CANARY/home"', 'export CUA_DRIVER_RS_HOME=', 'export CUA_DRIVER_RS_INSTALL_DIR="$CANARY/bin"'):
        assert isolation in unix
    assert 'grep -Fqx "source=Notarized Developer ID"' in unix
    assert "\\(YCK386LBJ7\\)$" in unix
    assert "codesign --verify --deep --strict" in unix
    assert unix.index('xcrun stapler validate "$APP"') < unix.index('spctl -a -vvv -t exec "$APP"')

    windows = step(canary, "Run the canonical Windows installer with default resolution")["run"]
    assert "[scriptblock]::Create((Get-Content -Raw -LiteralPath branded-installers/install.ps1))) -NoAutoStart -NoPathUpdate" in windows
    assert "Get-AuthenticodeSignature" in windows


def test_canary_checks_the_branded_installers_before_running_them(workflow: dict) -> None:
    steps = workflow["jobs"]["canary"]["steps"]
    names = [entry.get("name") for entry in steps]
    fetch = step(workflow["jobs"]["canary"], "Download the branded installers and match them to main")
    assert fetch["if"] == "env.INSTALLER_SOURCE == 'cua.ai'"
    assert fetch["run"] == "bash .github/scripts/fetch_branded_installers.sh branded-installers"
    for platform in ("macOS/Linux", "Windows"):
        assert steps.index(fetch) < names.index(f"Run the canonical {platform} installer with default resolution")


INSTALLER_FILES = ("install.sh", "install.ps1", "_install-rust.sh", "_install-common.sh", "_install-common.psm1")


@pytest.mark.parametrize("served", ["current", "previous", "tampered"])
def test_fetch_accepts_only_installers_that_were_on_main(tmp_path: Path, served: str) -> None:
    def git(*args: str) -> None:
        subprocess.run(
            ["git", "-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false",
             "-c", "core.hooksPath=/dev/null", *args],
            check=True, capture_output=True, cwd=upstream,
        )

    upstream = tmp_path / "upstream"
    scripts = upstream / "libs/cua-driver/scripts"
    scripts.mkdir(parents=True)
    endpoint = tmp_path / "endpoint"
    endpoint.mkdir()
    git("init", "-q", "-b", "main")
    for version in ("previous", "current"):
        for name in INSTALLER_FILES:
            (scripts / name).write_bytes(f"{version} {name}\r\n".encode())
            if version == served or (served == "tampered" and version == "current"):
                (endpoint / name).write_bytes(f"{version} {name}\r\n".encode())
        git("add", ".")
        git("commit", "-q", "-m", version)
    if served == "tampered":
        (endpoint / "_install-rust.sh").write_text("something else\n")

    checkout = tmp_path / "checkout"
    subprocess.run(["git", "clone", "-q", "--depth=1", upstream.as_uri(), str(checkout)], check=True, capture_output=True)
    result = subprocess.run(
        ["bash", str(REPO_ROOT / ".github/scripts/fetch_branded_installers.sh"), "out"],
        cwd=checkout, capture_output=True, text=True,
        env={**os.environ, "CUA_BRANDED_BASE_URL": endpoint.as_uri()},
    )
    kept = {path.name for path in (checkout / "out").iterdir()}
    if served == "tampered":
        assert result.returncode != 0
        assert "::error::" in result.stderr and "_install-rust.sh" in result.stderr
        assert kept == set(INSTALLER_FILES) - {"_install-rust.sh"}
    else:
        assert result.returncode == 0, result.stderr
        assert kept == set(INSTALLER_FILES)


def test_failures_open_one_bug_issue_per_canary(workflow: dict) -> None:
    report = workflow["jobs"]["report"]
    assert set(report["needs"]) == {"check", "canary"}
    assert report["if"] == "always() && (needs.check.result == 'failure' || needs.canary.result == 'failure')"


def _run_report(
    tmp_path: Path, workflow: dict, *, open_issues: str, env: dict[str, str]
) -> tuple[list[list[str]], str]:
    run = step(workflow["jobs"]["report"], "Open or update monitoring issues")["run"]
    calls = tmp_path / "gh-calls"
    script = tmp_path / "report.sh"
    script.write_text(
        textwrap.dedent(
            f"""\
            gh() {{
              printf '%s\\037' "$@" >> "{calls.as_posix()}"
              printf '\\036' >> "{calls.as_posix()}"
              if [[ "$1 $2" == "issue list" ]]; then
                printf '%s' "$OPEN_ISSUE"
              fi
            }}
            """
        )
        + run,
        encoding="utf-8",
    )
    result = subprocess.run(
        ["bash", str(script)],
        capture_output=True,
        text=True,
        env={
            "PATH": os.environ["PATH"],
            "GITHUB_REPOSITORY": "trycua/cua",
            "GITHUB_RUN_ID": "42",
            "GITHUB_SHA": "abc123",
            "TRIGGER": "schedule",
            "DRY_RUN": "false",
            "ENDPOINT_RESULT": "success",
            "ENDPOINT_FAILURES": "",
            "CANARY_RESULT": "success",
            "OPEN_ISSUE": open_issues,
            **env,
        },
    )
    assert result.returncode == 0, result.stderr
    records = calls.read_text().split("\x1e") if calls.exists() else []
    return [record.strip("\x1f").split("\x1f") for record in records if record], result.stdout


def test_report_creates_then_comments_instead_of_duplicating(tmp_path: Path, workflow: dict) -> None:
    calls, _ = _run_report(tmp_path, workflow, open_issues="", env={"CANARY_RESULT": "failure"})
    assert calls[0][:5] == ["issue", "list", "--repo", "trycua/cua", "--state"]
    assert calls[1][:8] == [
        "issue", "create", "--repo", "trycua/cua",
        "--title", "Cua Driver canonical installer canary is failing",
        "--label", "bug",
    ]
    assert calls[1][8] == "--body"
    assert "Workflow run: https://github.com/trycua/cua/actions/runs/42" in calls[1][9]
    assert len(calls) == 2

    (tmp_path / "gh-calls").unlink()
    calls, _ = _run_report(tmp_path, workflow, open_issues="4200", env={"CANARY_RESULT": "failure"})
    assert [call[:3] for call in calls if call[1] != "list"] == [["issue", "comment", "4200"]]


def test_report_dry_run_files_nothing(tmp_path: Path, workflow: dict) -> None:
    calls, stdout = _run_report(
        tmp_path,
        workflow,
        open_issues="",
        env={"CANARY_RESULT": "failure", "ENDPOINT_RESULT": "failure", "ENDPOINT_FAILURES": "x returned HTTP 500", "DRY_RUN": "true"},
    )
    assert calls == []
    assert 'would open or update the issue titled "Cua Driver canonical installer canary is failing"' in stdout
    assert 'would open or update the issue titled "Branded installer endpoint check is failing"' in stdout
    assert "x returned HTTP 500" in stdout


VALID_SPCTL_OUTPUT = (
    "/Applications/CuaDriver.app: accepted\n"
    "source=Notarized Developer ID\n"
    "origin=Developer ID Application: Cua AI, Inc. (YCK386LBJ7)\n"
)


def _extract_macos_gatekeeper_block(workflow: dict) -> str:
    unix = step(
        workflow["jobs"]["canary"],
        "Run the canonical macOS/Linux installer with default resolution",
    )["run"]
    marker = 'codesign --verify --deep --strict --verbose=2 "$APP"\n'
    start = unix.index(marker) + len(marker)
    lines: list[str] = []
    for line in unix[start:].splitlines():
        if line == "fi":
            break
        lines.append(line)
    else:
        raise AssertionError("could not find closing `fi` for macOS verification block")
    return textwrap.dedent("\n".join(lines)) + "\n"


def _run_macos_gatekeeper(
    tmp_path: Path,
    workflow: dict,
    *,
    stapler: tuple[int, str, str] = (
        0,
        "Processing: /Applications/CuaDriver.app\nThe validate action worked!\n",
        "",
    ),
    spctl_responses: list[tuple[int, str, str]] | None = None,
) -> tuple[int, str, list[list[str]]]:
    block = _extract_macos_gatekeeper_block(workflow)
    calls = tmp_path / "calls.log"
    count_file = tmp_path / "spctl-count"
    responses_dir = tmp_path / "responses"
    responses_dir.mkdir(exist_ok=True)
    if calls.exists():
        calls.unlink()
    count_file.write_text("0", encoding="utf-8")

    stapler_rc, stapler_out, stapler_err = stapler
    (responses_dir / "stapler.rc").write_text(str(stapler_rc), encoding="utf-8")
    (responses_dir / "stapler.out").write_text(stapler_out, encoding="utf-8")
    (responses_dir / "stapler.err").write_text(stapler_err, encoding="utf-8")

    responses = spctl_responses or [(0, VALID_SPCTL_OUTPUT, "")]
    for idx, (rc, out, err) in enumerate(responses, start=1):
        (responses_dir / f"spctl-{idx}.rc").write_text(str(rc), encoding="utf-8")
        (responses_dir / f"spctl-{idx}.out").write_text(out, encoding="utf-8")
        (responses_dir / f"spctl-{idx}.err").write_text(err, encoding="utf-8")

    script = tmp_path / "gatekeeper.sh"
    script.write_text(
        textwrap.dedent(
            f"""\
            set -euo pipefail
            APP=/Applications/CuaDriver.app
            _record() {{
              printf '%s\\037' "$@" >> "{calls.as_posix()}"
              printf '\\036' >> "{calls.as_posix()}"
            }}
            xcrun() {{
              _record xcrun "$@"
              cat "{(responses_dir / 'stapler.out').as_posix()}"
              cat "{(responses_dir / 'stapler.err').as_posix()}" >&2
              return "$(cat "{(responses_dir / 'stapler.rc').as_posix()}")"
            }}
            spctl() {{
              _record spctl "$@"
              local n
              n=$(cat "{count_file.as_posix()}")
              n=$((n + 1))
              printf '%s' "$n" > "{count_file.as_posix()}"
              local prefix="{responses_dir.as_posix()}/spctl-${{n}}"
              if [[ ! -f "${{prefix}}.rc" ]]; then
                prefix="{responses_dir.as_posix()}/spctl-{len(responses)}"
              fi
              cat "${{prefix}}.out"
              cat "${{prefix}}.err" >&2
              return "$(cat "${{prefix}}.rc")"
            }}
            sleep() {{
              _record sleep "$@"
            }}
            """
        )
        + block,
        encoding="utf-8",
    )
    result = subprocess.run(
        ["bash", str(script)],
        capture_output=True,
        text=True,
        env={"PATH": os.environ["PATH"]},
    )
    assert result.stderr == "", result.stderr
    records = calls.read_text(encoding="utf-8").split("\x1e") if calls.exists() else []
    parsed_calls = [record.strip("\x1f").split("\x1f") for record in records if record]
    return result.returncode, result.stdout, parsed_calls


def test_workflow_bash_steps_pass_syntax_check(workflow: dict) -> None:
    assert isinstance(workflow, dict)
    checked = 0
    for job_name, job in workflow["jobs"].items():
        for entry in job["steps"]:
            if entry.get("shell") == "bash" and "run" in entry:
                result = subprocess.run(
                    ["bash", "-n"],
                    input=entry["run"],
                    capture_output=True,
                    text=True,
                )
                assert result.returncode == 0, f"{job_name} / {entry.get('name')}: {result.stderr}"
                checked += 1
    assert checked >= 3


def test_macos_gatekeeper_invalid_staple_fails_immediately_without_spctl(
    tmp_path: Path, workflow: dict
) -> None:
    rc, output, calls = _run_macos_gatekeeper(
        tmp_path,
        workflow,
        stapler=(
            65,
            "Processing: /Applications/CuaDriver.app\n",
            "Could not validate ticket for /Applications/CuaDriver.app\n"
            "The staple and validate action failed! Error 65.\n",
        ),
    )
    assert rc != 0
    assert calls == [["xcrun", "stapler", "validate", "/Applications/CuaDriver.app"]]
    assert "Processing: /Applications/CuaDriver.app" in output
    assert "Could not validate ticket for /Applications/CuaDriver.app" in output
    assert "Error 65." in output
    assert "::error::" in output
    assert "::warning::" not in output


def test_macos_gatekeeper_accepts_on_first_attempt(tmp_path: Path, workflow: dict) -> None:
    rc, output, calls = _run_macos_gatekeeper(tmp_path, workflow)
    assert rc == 0, output
    assert calls == [
        ["xcrun", "stapler", "validate", "/Applications/CuaDriver.app"],
        ["spctl", "-a", "-vvv", "-t", "exec", "/Applications/CuaDriver.app"],
    ]
    assert "The validate action worked!" in output
    assert "source=Notarized Developer ID" in output
    assert "origin=Developer ID Application: Cua AI, Inc. (YCK386LBJ7)" in output
    assert "::warning::" not in output
    assert "::error::" not in output


def test_macos_gatekeeper_retries_transient_denials_then_passes(
    tmp_path: Path, workflow: dict
) -> None:
    rc, output, calls = _run_macos_gatekeeper(
        tmp_path,
        workflow,
        spctl_responses=[
            (
                3,
                "",
                "/Applications/CuaDriver.app: rejected\n"
                "source=Unnotarized Developer ID\n"
                "origin=Developer ID Application: Cua AI, Inc. (YCK386LBJ7)\n",
            ),
            (
                3,
                "/Applications/CuaDriver.app: rejected\n",
                "(transient syspolicyd denial)\n",
            ),
            (0, VALID_SPCTL_OUTPUT, ""),
        ],
    )
    assert rc == 0, output
    assert [call[0] for call in calls] == ["xcrun", "spctl", "sleep", "spctl", "sleep", "spctl"]
    assert [call[1] for call in calls if call[0] == "sleep"] == ["15", "30"]
    assert output.count("::warning::") == 2
    assert "::error::" not in output
    assert "source=Unnotarized Developer ID" in output
    assert "(transient syspolicyd denial)" in output
    assert "source=Notarized Developer ID" in output


def test_macos_gatekeeper_fails_after_exhausting_transient_denials(
    tmp_path: Path, workflow: dict
) -> None:
    rc, output, calls = _run_macos_gatekeeper(
        tmp_path,
        workflow,
        spctl_responses=[
            (
                3,
                f"/Applications/CuaDriver.app: rejected (try {attempt})\n",
                f"reason=persistent-denial-{attempt}\n",
            )
            for attempt in range(1, 5)
        ],
    )
    assert rc != 0
    assert [call[0] for call in calls] == [
        "xcrun",
        "spctl",
        "sleep",
        "spctl",
        "sleep",
        "spctl",
        "sleep",
        "spctl",
    ]
    assert [call[1] for call in calls if call[0] == "sleep"] == ["15", "30", "45"]
    assert output.count("::warning::") == 3
    assert "::error::" in output
    for attempt in range(1, 5):
        assert f"rejected (try {attempt})" in output
        assert f"reason=persistent-denial-{attempt}" in output


@pytest.mark.parametrize(
    ("label", "response"),
    [
        (
            "wrong_origin_on_accept",
            (
                0,
                "/Applications/CuaDriver.app: accepted\n"
                "source=Notarized Developer ID\n"
                "origin=Developer ID Application: Other Corp (OTHER12345)\n",
                "",
            ),
        ),
        (
            "missing_notarized_source",
            (
                0,
                "/Applications/CuaDriver.app: accepted\n"
                "source=Developer ID\n"
                "origin=Developer ID Application: Cua AI, Inc. (YCK386LBJ7)\n",
                "",
            ),
        ),
        (
            "wrong_origin_on_denial",
            (
                3,
                "",
                "/Applications/CuaDriver.app: rejected\n"
                "origin=Developer ID Application: Other Corp (OTHER12345)\n",
            ),
        ),
        (
            "non_transient_exit_code",
            (
                2,
                "",
                "spctl: invalid assessment target\n",
            ),
        ),
    ],
)
def test_macos_gatekeeper_does_not_retry_non_transient_failures(
    tmp_path: Path, workflow: dict, label: str, response: tuple[int, str, str]
) -> None:
    rc, output, calls = _run_macos_gatekeeper(
        tmp_path,
        workflow,
        spctl_responses=[response],
    )
    assert rc != 0, label
    assert calls == [
        ["xcrun", "stapler", "validate", "/Applications/CuaDriver.app"],
        ["spctl", "-a", "-vvv", "-t", "exec", "/Applications/CuaDriver.app"],
    ], label
    assert "::error::" in output, label
    assert "::warning::" not in output, label
    expected_text = (response[1] + response[2]).strip()
    assert expected_text in output, label
