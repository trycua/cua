"""Contract tests for the GitHub-hosted macOS E2E lane.

Maintainers dispatch it for pull request evidence, and the stable Cua Driver
tag run calls it as an automatic release gate.
"""

import io
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import yaml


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
    assert "uses: ./.github/actions/rust-cache-save" in workflow
    assert "Swatinem/rust-cache" not in workflow
    # The two parallel producers own the existing release and debug families.
    assert "part: [driver, tests]" in workflow
    assert workflow.count("shared-key: cua-driver-macos-e2e-") == 1
    assert (
        "shared-key: cua-driver-macos-e2e-"
        "${{ matrix.part == 'driver' && 'browser' || 'desktop' }}"
    ) in workflow
    assert (
        "save-if: ${{ github.ref == 'refs/heads/main' && inputs.source_sha == github.sha"
        " && !inputs.quick }}"
    ) in workflow
    assert "inputs.mode != 'live' && inputs.source_sha == github.sha" in workflow


def test_macos_release_driver_seed_comes_only_from_main_nightly(tmp_path):
    workflow = yaml.safe_load(read(".github/workflows/e2e-rust-macos.yml"))
    build = workflow["jobs"]["build"]
    steps = build["steps"]
    cache = next(step for step in steps if step.get("id") == "rust-cache")
    assert cache["env"] == {"BASH_ENV": "${{ github.workspace }}/scripts/ci/macos/cache-timeout.sh"}
    assert cache["with"]["seed-workflow"] == (
        "${{ matrix.part == 'driver' && !inputs.quick && 'nightly-cua-driver.yml' || '' }}"
    )
    assert cache["with"]["size"] == "${{ matrix.part == 'driver' && !inputs.quick && '768M' || '4G' }}"
    assert cache["with"]["save-always"] == "true"
    seed, save = steps[-2:]
    assert save["uses"] == "./.github/actions/rust-cache-save"
    assert save["if"] == "${{ always() && steps.rust-cache.outputs.save == 'true' }}"
    assert save["with"] == {k: "${{ steps.rust-cache.outputs." + k + " }}" for k in ("key", "dir", "exact-hit")}
    assert seed["if"] == (
        "success() && matrix.part == 'driver' && github.event_name == 'schedule' && "
        "github.ref == 'refs/heads/main' && inputs.source_sha == github.sha && !inputs.quick && "
        "github.workflow_ref == format('{0}/.github/workflows/nightly-cua-driver.yml@refs/heads/main', github.repository) && "
        "steps.rust-cache.outputs.save == 'true' && env.SCCACHE_DIR != ''"
    )
    assert seed["uses"].startswith("actions/upload-artifact@") and seed["continue-on-error"] is True
    assert seed["with"] == {"name": "${{ steps.rust-cache.outputs.seed-name }}",
                            "path": "${{ steps.rust-cache.outputs.dir }}",
                            "compression-level": 0, "retention-days": 2, "overwrite": True}
    action = yaml.safe_load(read(".github/actions/rust-cache/action.yml"))
    plan = next(step for step in action["runs"]["steps"] if step.get("id") == "plan")
    restore = next(step for step in action["runs"]["steps"] if step.get("id") == "restore")
    assert restore["with"]["restore-keys"] == "${{ steps.plan.outputs.prefix }}"
    for event, ref, quick, save_if in [
        ("schedule", "refs/heads/main", False, True), ("push", "refs/heads/main", False, True),
        ("workflow_dispatch", "refs/heads/pr", True, False), ("workflow_dispatch", "refs/heads/main", True, False),
    ]:
        out = tmp_path / "plan"
        env = dict(os.environ, SHARED="cua-driver-macos-e2e-browser", EVENT=event, REF=ref,
                   PR_SAVE="false", SAVE_IF=str(save_if).lower(), FAST_LINK=str(quick).lower(),
                   RUNNER_OS="macOS", RUNNER_ARCH="ARM64", RUNNER_TEMP=str(tmp_path),
                   GITHUB_OUTPUT=str(out), PRELOAD="false")
        subprocess.run(["bash", "-ec", plan["run"]], env=env, check=True)
        values = dict(row.split("=", 1) for row in out.read_text().splitlines())
        assert values["dir"] == f"{tmp_path}/sccache"
        assert values["prefix"] == "sccache-v2-macOS-ARM64-cua-driver-macos-e2e-browser_"
        assert re.fullmatch(values["prefix"] + r"\d{8}", values["key"])
        assert values["save"] == str(save_if).lower()


def test_hosted_macos_full_matrix_shards_browser_and_shared_lanes_in_parallel() -> None:
    workflow = read(".github/workflows/e2e-rust-macos.yml")
    for shard in (
        '"name":"shared-electron-wkwebview"',
        '"name":"shared-tauri"',
        '"name":"native"',
        '"name":"capture"',
        '"name":"browser-chrome-first"',
        '"name":"browser-edge-first"',
        '"name":"browser-helium"',
    ):
        assert shard in workflow
    assert "if: matrix.shard.browser_product == 'helium'" in workflow


RUN_RUST_E2E = REPO_ROOT / "scripts/ci/macos/run-rust-e2e.sh"
CROSS_PLATFORM_TEST = (
    REPO_ROOT / "libs/cua-driver/rust/crates/cua-driver-e2e/tests/cross_platform_behavior_test.rs"
)


def _matrix_shards() -> dict[str, list[dict[str, str]]]:
    """The live, quick, and full shard lists of the hosted matrix's fromJSON expression."""
    workflow = read(".github/workflows/e2e-rust-macos.yml")
    line = next(line for line in workflow.splitlines() if line.strip().startswith("shard: ${{ fromJSON("))
    literals = re.findall(r"'(\[.*?\])'", line)
    assert len(literals) == 3, line
    live, quick, full = (json.loads(literal) for literal in literals)
    assert "inputs.mode == 'live' &&" in line and "|| inputs.quick &&" in line
    return {"live": live, "quick": quick, "full": full}


def _certify_list(field: str, quick: bool) -> list[str]:
    workflow = read(".github/workflows/e2e-rust-macos.yml")
    match = re.search(
        rf'{field}: \(if \$quick == "true" then (\[[^\]]*\])\s*else (\[[^\]]*\]) end\)', workflow
    )
    assert match, f"certify must record {field} for quick and full runs"
    return json.loads(match.group(1 if quick else 2))


def _macos_shared_hosts() -> set[str]:
    source = CROSS_PLATFORM_TEST.read_text()
    body = source.split("fn host_specs() -> Vec<HostSpec> {", 1)[1].split(
        "retain_selected_hosts(&mut hosts);", 1
    )[0]
    macos = body.split('#[cfg(target_os = "macos")]', 1)[1].split("#[cfg(", 1)[0]
    hosts = set(re.findall(r'name: "([a-z0-9]+)"', macos))
    assert hosts, "host_specs() must declare macOS shared hosts"
    known = re.search(
        r'#\[cfg\(target_os = "macos"\)\]\nconst KNOWN_HARNESS_HOSTS: &\[&str\] = &\[([^\]]*)\];',
        source,
    )
    assert known, "the e2e test must list the macOS harness hosts it accepts"
    assert set(re.findall(r'"([a-z0-9]+)"', known.group(1))) == hosts
    return hosts


def _filter_tokens(shard: dict[str, str]) -> list[str]:
    return [token.strip() for token in shard["harness_filter"].split(",") if token.strip()]


def test_hosted_macos_full_shared_shards_cover_every_macos_host_once() -> None:
    full = _matrix_shards()["full"]
    shared = [shard for shard in full if shard["lane"] == "shared"]
    tokens = [token for shard in shared for token in _filter_tokens(shard)]
    assert all(_filter_tokens(shard) for shard in shared), "a full shared shard must name its hosts"
    assert len(tokens) == len(set(tokens)), "a host must not run in two shared shards"
    assert set(tokens) == _macos_shared_hosts()
    for shard in full:
        if shard["lane"] != "shared":
            assert shard["harness_filter"] == ""


@pytest.mark.parametrize("quick", [False, True], ids=["full", "quick"])
def test_hosted_macos_shard_names_are_unique_and_match_certify(quick: bool) -> None:
    shards = _matrix_shards()["quick" if quick else "full"]
    names = [shard["name"] for shard in shards]
    assert len(names) == len(set(names))
    assert names == _certify_list("shards", quick)
    assert sorted({shard["lane"] for shard in shards}) == sorted(_certify_list("lanes", quick))


def _min_cells(harness_filter: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [
            "bash",
            "-c",
            'source "$1"; shared_min_cells_for_harness_filter "$2"',
            "_",
            str(RUN_RUST_E2E),
            harness_filter,
        ],
        capture_output=True,
        text=True,
        env={"PATH": os.environ["PATH"], "CUA_E2E_RUNNER_LIB_ONLY": "1"},
        check=False,
    )


def test_hosted_macos_shared_shards_keep_the_full_minimum_cell_gate() -> None:
    unfiltered = _min_cells("")
    assert unfiltered.returncode == 0, unfiltered.stderr
    assert int(unfiltered.stdout) == 120

    total = 0
    for shard in _matrix_shards()["full"]:
        if shard["lane"] != "shared":
            continue
        completed = _min_cells(shard["harness_filter"])
        assert completed.returncode == 0, completed.stderr
        assert int(completed.stdout) == 40 * len(set(_filter_tokens(shard)))
        total += int(completed.stdout)
    assert total == int(unfiltered.stdout)

    quick_shared = next(shard for shard in _matrix_shards()["quick"] if shard["lane"] == "shared")
    assert int(_min_cells(quick_shared["harness_filter"]).stdout) == 80

    runner = RUN_RUST_E2E.read_text()
    assert (
        'if [[ ("${SUITE}" == shared || "${SUITE}" == all) && -z "${CUA_E2E_CELL_FILTER:-}" ]]; then\n'
        '  if ! CUA_E2E_EXPECTED_MIN_CELLS="$(shared_min_cells_for_harness_filter '
        '"${CUA_E2E_HARNESS_FILTER:-}")"; then'
    ) in runner


@pytest.mark.parametrize("harness_filter", ["electron,", "appkit", "Tauri", " , ", "electron,wkwebvew"])
def test_hosted_macos_minimum_cell_gate_rejects_unknown_or_empty_hosts(harness_filter: str) -> None:
    completed = _min_cells(harness_filter)
    assert completed.returncode != 0
    assert completed.stdout == ""
    assert "CUA_E2E_HARNESS_FILTER" in completed.stderr


def test_direct_lume_registration_is_manual_and_not_pr_event_chained() -> None:
    text = read(".github/workflows/e2e-rust-macos.yml")
    workflow = yaml.safe_load(text)
    triggers = workflow[True]
    assert set(triggers) == {"workflow_dispatch", "workflow_call"}
    # The release-gate call exposes only the hosted source SHA and the rebuild flag; direct Lume
    # registration stays a manual dispatch.
    assert set(triggers["workflow_call"]["inputs"]) == {"source_sha", "rebuild_of_released_source"}
    assert workflow["jobs"]["register-lume"]["if"] == "inputs.mode == 'lume'"
    callers = sorted(
        path.name
        for path in (REPO_ROOT / ".github/workflows").glob("*.yml")
        if "uses: ./.github/workflows/e2e-rust-macos.yml" in path.read_text(encoding="utf-8")
    )
    assert callers == ["cd-rust-cua-driver.yml", "e2e-cua-driver-release-gate.yml"]
    assert "pull_request:" not in text and "pull_request_target" not in text
    assert "live-jev-perception" not in workflow["jobs"]
    assert "authorized-live-jev-macos-evidence.yml" not in text
