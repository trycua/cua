"""Contract tests for the GitHub-hosted macOS E2E lane.

Maintainers dispatch it for pull request evidence, and the stable Cua Driver
tag run calls it as an automatic release gate.
"""

import io
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest


REPO_ROOT = Path(__file__).resolve().parents[3]
PROBE = REPO_ROOT / "scripts/ci/macos/probe-hosted-runner.sh"
HOSTED_RUNNER = REPO_ROOT / "scripts/ci/macos/run-hosted-rust-e2e.sh"
SOURCE_SHA = "a" * 40


def read(relative_path: str) -> str:
    return (REPO_ROOT / relative_path).read_text()


@pytest.mark.skipif(os.name != "posix", reason="select on a pipe requires POSIX")
def test_live_client_reads_a_frame_larger_than_the_pipe_buffer(monkeypatch):
    monkeypatch.syspath_prepend(str(REPO_ROOT / "scripts/ci/cua-driver-live-smoke"))
    from macos import Client

    # Use the same raw FileIO as the LaunchServices pipe, and force multiple
    # reads even when the OS has space to buffer the entire response.
    reply = """
import json, sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"id": request["id"], "result": "A" * 150000}))
"""
    with subprocess.Popen(
        [sys.executable, "-c", reply], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0
    ) as proc:
        with io.TextIOWrapper(proc.stdin, encoding="utf-8") as writer:
            result = Client(writer, proc.stdout).request("resources/read", {})
        assert result == {"id": 1, "result": "A" * 150000}
        assert proc.wait(timeout=5) == 0


def _write_executable(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(f"#!/bin/sh\n{body}\n", encoding="utf-8")
    path.chmod(0o755)


def _hosted_env(tmp_path: Path, **overrides: str) -> dict[str, str]:
    """A fresh environment that satisfies every hosted-runner identity gate."""
    env = {
        "PATH": os.environ["PATH"],
        "HOME": str(tmp_path / "home"),
        "RUNNER_TEMP": str(tmp_path / "runner-temp"),
        "GITHUB_ACTIONS": "true",
        "CI": "true",
        "GITHUB_EVENT_NAME": "workflow_dispatch",
        "RUNNER_ENVIRONMENT": "github-hosted",
        "RUNNER_OS": "macOS",
        "ImageOS": "macos26",
        "CUA_E2E_SOURCE_SHA": SOURCE_SHA,
        "CUA_E2E_INTERNAL_LANE": "shared",
    }
    env.update(overrides)
    return {key: value for key, value in env.items() if value}


PROBE_REFUSALS = [
    ({"GITHUB_ACTIONS": ""}, "GITHUB_ACTIONS must be true"),
    ({"RUNNER_ENVIRONMENT": "self-hosted"}, "runner must be GitHub-hosted"),
    ({"CI": ""}, "CI must be true"),
    ({"GITHUB_EVENT_NAME": "schedule", "GITHUB_REF": "refs/heads/feature"}, "probe must be manually dispatched, run by a stable cua-driver-rs tag release gate, run by the nightly schedule on main, or the post-merge push to main"),
    ({"GITHUB_EVENT_NAME": "pull_request"}, "probe must be manually dispatched, run by a stable cua-driver-rs tag release gate, run by the nightly schedule on main, or the post-merge push to main"),
    (
        {"GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/lume-v0.3.0"},
        "probe must be manually dispatched, run by a stable cua-driver-rs tag release gate, run by the nightly schedule on main, or the post-merge push to main",
    ),
    ({"CUA_E2E_SOURCE_SHA": "main"}, "source SHA must contain 40 hexadecimal characters"),
    (
        {"SSH_CONNECTION": "192.0.2.1 50000 192.0.2.2 22"},
        "SSH sessions cannot seed or certify hosted TCC state",
    ),
]


def _run_probe(tmp_path: Path, env: dict[str, str]) -> tuple[subprocess.CompletedProcess[str], Path]:
    artifact_dir = tmp_path / "probe"
    env = {**env, "CUA_MACOS_HOSTED_PROBE_DIR": str(artifact_dir)}
    completed = subprocess.run(
        ["bash", str(PROBE)], capture_output=True, text=True, env=env, check=False
    )
    return completed, artifact_dir


def _refusal_id(row: tuple[dict[str, str], str]) -> str:
    return ",".join(f"{key}={value or 'unset'}" for key, value in row[0].items())


@pytest.mark.parametrize(
    ("overrides", "message"), PROBE_REFUSALS, ids=[_refusal_id(row) for row in PROBE_REFUSALS]
)
def test_hosted_macos_probe_refuses_outside_a_dispatched_hosted_run(
    tmp_path: Path, overrides: dict[str, str], message: str
) -> None:
    completed, artifact_dir = _run_probe(tmp_path, _hosted_env(tmp_path, **overrides))

    assert completed.returncode == 1
    assert completed.stderr.strip() == message
    environment = json.loads((artifact_dir / "environment.json").read_text())
    assert environment["status"] == "failed"
    assert environment["message"] == message
    # Refusal happens before any system inventory or GUI capture.
    assert sorted(path.name for path in artifact_dir.iterdir()) == ["environment.json"]


@pytest.mark.parametrize(
    "event",
    [
        {"GITHUB_EVENT_NAME": "workflow_dispatch"},
        {"GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/cua-driver-rs-v0.29.0"},
        {"GITHUB_EVENT_NAME": "schedule", "GITHUB_REF": "refs/heads/main"},
        {"GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main"},
    ],
    ids=["workflow_dispatch", "stable-tag-push", "nightly-schedule-on-main", "post-merge-push-on-main"],
)
def test_hosted_macos_probe_identity_gates_pass_for_a_dispatched_hosted_run(
    tmp_path: Path, event: dict[str, str]
) -> None:
    """Control: the refusal rows fail only because of their one override."""
    completed, _ = _run_probe(tmp_path, _hosted_env(tmp_path, **event))

    assert completed.returncode != 0
    for _, message in PROBE_REFUSALS:
        assert message not in completed.stderr


HOSTED_RUNNER_REFUSALS = [
    (
        {"GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/main", "CUA_E2E_INTERNAL_LANE": "live"},
        "live smoke requires a manual dispatch",
    ),
    ({"GITHUB_ACTIONS": ""}, "requires GitHub Actions"),
    ({"GITHUB_EVENT_NAME": "schedule", "GITHUB_REF": "refs/heads/feature"}, "runs only from workflow_dispatch, a stable cua-driver-rs tag release gate, the nightly schedule on main, or the post-merge push to main"),
    ({"GITHUB_EVENT_NAME": "pull_request"}, "runs only from workflow_dispatch, a stable cua-driver-rs tag release gate, the nightly schedule on main, or the post-merge push to main"),
    (
        {"GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/tags/lume-v0.3.0"},
        "runs only from workflow_dispatch, a stable cua-driver-rs tag release gate, the nightly schedule on main, or the post-merge push to main",
    ),
    ({"RUNNER_ENVIRONMENT": "self-hosted"}, "requires a GitHub-hosted runner"),
    ({"RUNNER_OS": "Linux"}, "requires RUNNER_OS=macOS"),
    ({"ImageOS": "macos15"}, "requires the macos-26 runner image"),
    ({"SSH_TTY": "/dev/ttys001"}, "SSH sessions cannot seed or certify hosted TCC state"),
    (
        {"CUA_E2E_INTERNAL_LANE": "all"},
        "CUA_E2E_INTERNAL_LANE must be shared, native, capture, browser, or live",
    ),
    (
        {"CUA_E2E_INTERNAL_LANE": "shared", "CUA_E2E_BROWSER_PRODUCT": "chrome"},
        "CUA_E2E_BROWSER_PRODUCT is valid only for the browser lane",
    ),
    (
        {"CUA_E2E_INTERNAL_LANE": "browser", "CUA_E2E_BROWSER_PRODUCT": "safari"},
        "CUA_E2E_BROWSER_PRODUCT must be chrome, edge, or helium",
    ),
    (
        {"CUA_E2E_INTERNAL_LANE": "browser", "CUA_E2E_BROWSER_PRODUCT": "helium"},
        "CUA_E2E_BROWSER_PRODUCT=helium requires CUA_E2E_INCLUDE_HELIUM=1",
    ),
]


def _run_hosted_runner(
    tmp_path: Path, overrides: dict[str, str]
) -> tuple[subprocess.CompletedProcess[str], Path, Path]:
    """Run a copy whose repository root is tmp_path, with privileged tools recorded."""
    checkout = tmp_path / "checkout"
    script = checkout / "scripts/ci/macos" / HOSTED_RUNNER.name
    script.parent.mkdir(parents=True)
    shutil.copy2(HOSTED_RUNNER, script)
    fake_bin = tmp_path / "bin"
    privileged = tmp_path / "privileged-calls"
    _write_executable(fake_bin / "uname", "echo Darwin")
    for tool in ("security", "sudo", "codesign", "tccutil"):
        _write_executable(fake_bin / tool, f'echo "{tool} $*" >> "{privileged}"')
    env = _hosted_env(tmp_path, **overrides)
    env["PATH"] = f"{fake_bin}:{env['PATH']}"
    completed = subprocess.run(
        ["bash", str(script)], capture_output=True, text=True, env=env, check=False
    )
    return completed, checkout / "artifacts/cua-driver/macos-hosted-bootstrap", privileged


@pytest.mark.skipif(
    os.uname().sysname == "Darwin",
    reason="the refusal path's diagnostics trap reads the real macOS unified log",
)
@pytest.mark.parametrize(
    ("overrides", "message"),
    HOSTED_RUNNER_REFUSALS,
    ids=[_refusal_id(row) for row in HOSTED_RUNNER_REFUSALS],
)
def test_hosted_macos_runner_refuses_before_touching_signing_state(
    tmp_path: Path, overrides: dict[str, str], message: str
) -> None:
    completed, bootstrap, privileged = _run_hosted_runner(tmp_path, overrides)

    assert completed.returncode == 2
    assert completed.stderr.strip() == f"hosted-macos-e2e: {message}"
    assert (bootstrap / "exit-status.txt").read_text() == "2\n"
    assert not privileged.exists(), privileged.read_text()
    assert not (tmp_path / "runner-temp/cua-driver-hosted-signing.keychain-db").exists()


def test_hosted_macos_probe_is_manual_exact_sha_and_least_privilege() -> None:
    workflow = read(".github/workflows/e2e-rust-macos.yml")

    trigger = workflow.split("permissions:", 1)[0]
    assert "pull_request:" not in trigger
    assert "push:" not in trigger
    assert "permissions:\n  actions: read\n  contents: read\n  pull-requests: read\n" in workflow
    assert "id-token: write" not in workflow
    assert "secrets." not in workflow
    assert "source_sha must match the selected workflow ref tip" in workflow
    assert "persist-credentials: false" in workflow
    assert "secrets: inherit" not in workflow

    for action in ("actions/checkout", "actions/upload-artifact"):
        line = next(line for line in workflow.splitlines() if f"uses: {action}@" in line)
        revision = line.split("@", 1)[1].split()[0]
        assert len(revision) == 40
        assert all(character in "0123456789abcdef" for character in revision)


def test_hosted_macos_lanes_use_in_repo_sccache_without_pr_writes() -> None:
    workflow = read(".github/workflows/e2e-rust-macos.yml")
    assert "uses: ./.github/actions/rust-cache" in workflow
    assert "shared-key: cua-driver-macos-e2e" in workflow
    assert "uses: ./.github/actions/rust-cache-save" in workflow
    assert "save-if: ${{ github.ref == 'refs/heads/main' && inputs.source_sha == github.sha }}" in workflow
    assert "Swatinem/rust-cache" not in workflow


def test_hosted_macos_full_matrix_shards_browser_and_shared_lanes_in_parallel() -> None:
    workflow = read(".github/workflows/e2e-rust-macos.yml")
    for shard in (
        '"name":"shared-electron-wkwebview"',
        '"name":"shared-tauri"',
        '"name":"native"',
        '"name":"capture"',
        '"name":"browser-chrome"',
        '"name":"browser-edge"',
        '"name":"browser-helium"',
    ):
        assert shard in workflow
    assert "if: matrix.shard.browser_product == 'helium'" in workflow
