"""Tests for ci_cua_sdk_push_scope.py, ci-cua-sdk.yml scoping, and cd-cua-spaces-build.yml slice pre-check."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_cua_sdk_push_scope as scope  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]
SDK_WF = ROOT / ".github/workflows/ci-cua-sdk.yml"
CD_WF = ROOT / ".github/workflows/cd-cua-spaces-build.yml"
SLICE_ACTION = ROOT / ".github/actions/spaces-rust-slice/action.yml"
CACHE_RESTORE_PIN = "actions/cache/restore@0057852bfaa89a56745cba8c7296529d2fc39830"

REPO = "trycua/cua"
BASE = "1" * 40
SUPERSEDED = "2" * 40
HEAD = "3" * 40
PUSH_ENV = {
    "GITHUB_EVENT_NAME": "push",
    "GITHUB_REF": "refs/heads/main",
    "GITHUB_REPOSITORY": REPO,
    "GITHUB_SHA": HEAD,
    "GITHUB_RUN_ID": "200",
}


def make_api(*, workflow_id=77, runs=None, compare=None):
    if runs is None:
        runs = [
            {
                "id": 150,
                "event": "push",
                "head_branch": "main",
                "status": "completed",
                "conclusion": "success",
                "head_sha": BASE,
                "repository": {"full_name": REPO},
                "head_repository": {"full_name": REPO},
            }
        ]
    if compare is None:
        compare = {"status": "ahead", "behind_by": 0}
    calls: list[str] = []

    def api(path: str):
        calls.append(path)
        if path == f"repos/{REPO}/actions/runs/200":
            return {"workflow_id": workflow_id}
        if path == f"repos/{REPO}/actions/workflows/{workflow_id}/runs?branch=main&event=push&status=completed&per_page=100":
            return {"workflow_runs": runs}
        if path.startswith(f"repos/{REPO}/compare/") and path.endswith("?per_page=1"):
            return compare
        raise AssertionError(f"unexpected api path: {path}")

    return api, calls


def _load(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


def _step(steps: list[dict], step_id: str) -> dict:
    return next(s for s in steps if s.get("id") == step_id)


# ---- ci_cua_sdk_push_scope.py behavior -------------------------------------


@pytest.mark.parametrize(
    "override",
    [
        {"GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF": "refs/pull/42/merge"},
        {"GITHUB_EVENT_NAME": "merge_group", "GITHUB_REF": "refs/heads/gh-readonly-queue/main/pr-1"},
        {"GITHUB_EVENT_NAME": "schedule"},
        {"GITHUB_EVENT_NAME": "workflow_dispatch"},
        {"GITHUB_REF": "refs/heads/feature"},
        {"GITHUB_REF": "refs/tags/v1.0.0"},
        {"GITHUB_EVENT_NAME": ""},
    ],
)
def test_non_push_or_non_main_always_fails_open_without_api_or_git(override):
    api, calls = make_api()
    diff_calls = []

    def diff_fn(b, h):
        diff_calls.append((b, h))
        return []

    changed, _ = scope.decide({**PUSH_ENV, **override}, api=api, diff_fn=diff_fn)
    assert changed is True
    assert calls == []
    assert diff_calls == []


def test_driver_and_spacesd_only_diff_returns_false():
    api, _ = make_api()
    files = [
        "libs/cua-driver/rust/crates/cua-driver/src/lib.rs",
        "libs/cua-driver/rust/Cargo.lock",
        "libs/cua-spacesd/crates/cua-spacesd/src/main.rs",
        "libs/cua-spacesd/tests/spaces-e2e/src/lib.rs",
        "apps/cua-spaces-macos/BUNDLED_CUA_VERSION",
    ]
    changed, reason = scope.decide(PUSH_ENV, api=api, diff_fn=lambda b, h: files)
    assert changed is False
    assert "none touch SDK inputs" in reason


@pytest.mark.parametrize(
    "touched",
    [
        "libs/cua/crates/cua-sdk/src/lib.rs",
        "libs/cua/Cargo.toml",
        "libs/cua/README.md",
        "libs/spaces-sdk-swift/Sources/CuaSpaces.swift",
        "libs/cua-driver/rust/Skills/cua-driver/SKILL.md",
        "libs/cua-spacesd/VERSION",
        "libs/images/sandbox-images.json",
        "apps/cua-spaces-web/src/lib/keybindings.json",
        ".cargo/config.toml",
        "libs/.cargo/config.toml",
        ".github/workflows/ci-cua-sdk.yml",
        ".github/workflows/ci-quick.yml",
        ".github/actions/linux-rust-prep/action.yml",
        ".github/actions/setup-protoc/action.yml",
        ".github/actions/rust-cache/action.yml",
        ".github/actions/rust-cache-save/action.yml",
        ".github/actions/nextest/action.yml",
        ".github/flaky/nextest.toml",
        ".github/scripts/ci_reuse_pr_result.py",
        ".github/scripts/ci_cua_sdk_push_scope.py",
    ],
)
def test_sdk_and_embedded_or_workflow_paths_return_true(touched):
    api, _ = make_api()
    changed, reason = scope.decide(
        PUSH_ENV,
        api=api,
        diff_fn=lambda b, h: ["libs/cua-driver/rust/crates/cua-driver/src/lib.rs", touched],
    )
    assert changed is True
    assert touched in reason


@pytest.mark.parametrize(
    "touched",
    [
        ".github/scripts/flaky/flaky.sh",
        ".github/scripts/flaky/flaky.py",
        ".github/scripts/flaky/timings.py",
        ".github/actions/flaky-upload/action.yml",
        ".github/actions/apt-install/action.yml",
    ],
)
def test_gated_sdk_flaky_and_apt_install_prefixes_return_true(touched):
    api, _ = make_api()
    changed, reason = scope.decide(
        PUSH_ENV,
        api=api,
        diff_fn=lambda b, h: ["libs/cua-driver/rust/crates/cua-driver/src/lib.rs", touched],
    )
    assert scope.is_cua_path(touched) is True
    assert changed is True
    assert touched in reason


def test_superseded_cancelled_run_is_ignored_so_intermediate_cua_change_is_kept():
    runs = [
        # Current run itself and a newer run must be ignored.
        {"id": 200, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": HEAD},
        {"id": 205, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": HEAD},
        # Superseded pending / aborted runs must NOT advance the baseline.
        {"id": 190, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "cancelled", "head_sha": SUPERSEDED},
        {"id": 185, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "skipped", "head_sha": SUPERSEDED},
        {"id": 180, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "timed_out", "head_sha": SUPERSEDED},
        {"id": 175, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "startup_failure", "head_sha": SUPERSEDED},
        # Wrong repo / branch / event must be ignored.
        {"id": 170, "event": "push", "head_branch": "other", "status": "completed", "conclusion": "success", "head_sha": SUPERSEDED},
        {"id": 165, "event": "schedule", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": SUPERSEDED},
        {"id": 160, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": SUPERSEDED, "head_repository": {"full_name": "fork/cua"}},
        # Earlier executed run (failure also counts as executed).
        {"id": 150, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "failure", "head_sha": BASE},
        {"id": 100, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": "0" * 40},
    ]
    api, _ = make_api(runs=runs)
    seen_base = []

    def diff_fn(base, head):
        seen_base.append((base, head))
        # Diff from BASE to HEAD includes the superseded commit's libs/cua edit.
        return ["libs/cua/crates/cua-cli/src/main.rs", "libs/cua-driver/rust/crates/cua-driver/src/lib.rs"]

    changed, reason = scope.decide(PUSH_ENV, api=api, diff_fn=diff_fn)
    assert seen_base == [(BASE, HEAD)]
    assert changed is True
    assert "run 150" in reason


def test_completed_failure_baseline_allows_skipping_unrelated_followup_push():
    runs = [{"id": 150, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "failure", "head_sha": BASE}]
    api, _ = make_api(runs=runs)
    changed, _ = scope.decide(PUSH_ENV, api=api, diff_fn=lambda b, h: ["libs/cua-driver/rust/crates/cua-driver/src/lib.rs"])
    assert changed is False


@pytest.mark.parametrize(
    "compare",
    [
        {"status": "diverged", "behind_by": 2},
        {"status": "behind", "behind_by": 1},
        {"status": "ahead", "behind_by": 1},
        {"status": "unknown", "behind_by": 0},
        "not-a-dict",
    ],
)
def test_non_ancestor_base_fails_open(compare):
    api, _ = make_api(compare=compare)
    changed, _ = scope.decide(PUSH_ENV, api=api, diff_fn=lambda b, h: [])
    assert changed is True


def test_missing_baseline_and_errors_fail_open():
    api_empty, _ = make_api(runs=[])
    assert scope.decide(PUSH_ENV, api=api_empty, diff_fn=lambda b, h: [])[0] is True

    api_only_cancelled, _ = make_api(
        runs=[{"id": 150, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "cancelled", "head_sha": BASE}]
    )
    assert scope.decide(PUSH_ENV, api=api_only_cancelled, diff_fn=lambda b, h: [])[0] is True

    def boom_api(_path):
        raise RuntimeError("API error")

    assert scope.decide(PUSH_ENV, api=boom_api, diff_fn=lambda b, h: [])[0] is True

    api_ok, _ = make_api()

    def boom_diff(_b, _h):
        raise subprocess.CalledProcessError(128, ["git", "diff"])

    assert scope.decide(PUSH_ENV, api=api_ok, diff_fn=boom_diff)[0] is True


@pytest.mark.parametrize(
    "override",
    [
        {"GITHUB_REPOSITORY": ""},
        {"GITHUB_REPOSITORY": "not-a-repo"},
        {"GITHUB_SHA": "short"},
        {"GITHUB_SHA": "Z" * 40},
        {"GITHUB_RUN_ID": "abc"},
        {"GITHUB_RUN_ID": "0"},
        {"GITHUB_RUN_ID": "-5"},
    ],
)
def test_invalid_env_fails_open_without_calling_api(override):
    api, calls = make_api()
    assert scope.decide({**PUSH_ENV, **override}, api=api, diff_fn=lambda b, h: [])[0] is True
    assert calls == []


def test_same_base_and_head_skips_compare_and_returns_false():
    runs = [{"id": 150, "event": "push", "head_branch": "main", "status": "completed", "conclusion": "success", "head_sha": HEAD}]
    api, calls = make_api(runs=runs)
    changed, _ = scope.decide(PUSH_ENV, api=api, diff_fn=lambda b, h: [] if b == h else ["libs/cua/a"])
    assert changed is False
    assert not any("/compare/" in c for c in calls)


def test_spent_budget_fails_open():
    scope.set_budget(0)
    try:
        with pytest.raises(TimeoutError):
            scope.time_left()
        changed, reason = scope.decide(PUSH_ENV, api=lambda p: scope.gh_api(p), diff_fn=lambda b, h: [])
        assert changed is True
        assert "scope lookup failed" in reason
    finally:
        scope.set_budget(None)


def test_cli_writes_github_output_and_summary(tmp_path, monkeypatch):
    out = tmp_path / "out"
    summary = tmp_path / "summary"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary))
    monkeypatch.setenv("GITHUB_EVENT_NAME", "schedule")
    monkeypatch.setenv("GITHUB_REF", "refs/heads/main")
    assert scope.main([]) == 0
    assert out.read_text(encoding="utf-8") == "cua_changed=true\n"
    assert "cua_changed=true" in summary.read_text(encoding="utf-8")

    # Even an unexpected error in decide() exits 0 and fails open.
    out.write_text("", encoding="utf-8")
    monkeypatch.setattr(scope, "decide", lambda _env: (_ for _ in ()).throw(RuntimeError("boom")))
    assert scope.main([]) == 0
    assert out.read_text(encoding="utf-8") == "cua_changed=true\n"


def test_git_changed_files_reads_real_repo_diff(tmp_path, monkeypatch):
    repo = tmp_path / "repo"
    repo.mkdir()
    git = lambda *args: subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True, text=True).stdout.strip()
    git("init")
    git("config", "user.email", "test@example.com")
    git("config", "user.name", "Test")
    (repo / "libs/cua-driver/rust").mkdir(parents=True)
    (repo / "libs/cua-driver/rust/a.rs").write_text("fn a() {}\n")
    git("add", ".")
    git("commit", "-m", "init")
    base = git("rev-parse", "HEAD")

    (repo / "libs/cua-driver/rust/a.rs").write_text("fn a() { let _ = 1; }\n")
    (repo / "libs/cua/crates/x").mkdir(parents=True)
    (repo / "libs/cua/crates/x/file with spaces.rs").write_text("fn b() {}\n")
    git("add", ".")
    git("commit", "-m", "change")
    head = git("rev-parse", "HEAD")

    monkeypatch.chdir(repo)
    assert set(scope.git_changed_files(base, head)) == {
        "libs/cua-driver/rust/a.rs",
        "libs/cua/crates/x/file with spaces.rs",
    }
    assert scope.git_changed_files(head, head) == []


# ---- ci-cua-sdk.yml wiring -------------------------------------------------


def test_ci_cua_sdk_reuse_job_wires_cua_changed_safely():
    wf = _load(SDK_WF)
    on = wf.get("on", wf.get(True))
    assert ".github/scripts/ci_cua_sdk_push_scope.py" in on["pull_request"]["paths"]
    assert ".github/scripts/ci_cua_sdk_push_scope.py" in on["push"]["paths"]

    reuse = wf["jobs"]["reuse"]
    assert reuse["outputs"]["cua_changed"] == "${{ steps.cua_scope.outputs.cua_changed || 'true' }}"
    step = _step(reuse["steps"], "cua_scope")
    assert step["continue-on-error"] is True
    assert step["timeout-minutes"] == 1
    assert step["if"] == "github.event_name == 'push' && github.ref == 'refs/heads/main'"
    assert "python3 .github/scripts/ci_cua_sdk_push_scope.py" in step["run"]


def test_ci_cua_sdk_skips_only_sdk_only_jobs_on_push_when_unchanged():
    wf = _load(SDK_WF)
    jobs = wf["jobs"]
    gate = "!(github.event_name == 'push' && needs.reuse.outputs.cua_changed == 'false')"

    gated = {
        "rust-lint",
        "rust",
        "rust-linux-build",
        "rust-linux",
        "rust-linux-result",
        "bindings",
        "crates-dry-run",
        "kotlin",
    }
    kept = {
        "spaces-e2e",
        "build-sdk",
        "build-fixtures",
        "build-cli",
        "python",
        "node",
        "browser",
        "swift",
    }

    for job_id in gated:
        job = jobs[job_id]
        needs = [job["needs"]] if isinstance(job["needs"], str) else list(job["needs"])
        assert "reuse" in needs, job_id
        assert gate in job["if"], job_id

    for job_id in kept:
        job = jobs[job_id]
        assert "cua_changed" not in job.get("if", ""), job_id
        needs = [job["needs"]] if isinstance(job.get("needs"), str) else list(job.get("needs", []))
        assert not (set(needs) & gated), f"kept job {job_id} must not depend on gated job"


def test_ci_cua_sdk_node_guards_only_protoc_on_linux():
    """Linux node smoke still compiles cua_node_runtime.node via build-node-runtime.mjs."""
    wf = _load(SDK_WF)
    steps = wf["jobs"]["node"]["steps"]
    by_uses = {s["uses"].split("@")[0]: s for s in steps if "uses" in s}
    assert by_uses["./.github/actions/setup-protoc"].get("if") == "runner.os != 'Linux'"
    for action in (
        "dtolnay/rust-toolchain",
        "./.github/actions/rust-cache",
    ):
        assert "if" not in by_uses[action], f"{action} must stay active on Linux for build-node-runtime.mjs"


# ---- cd-cua-spaces-build.yml slice cache pre-check -------------------------


def test_cd_spaces_build_precheck_matches_slice_action_contract():
    wf = _load(CD_WF)
    action = _load(SLICE_ACTION)
    plan_steps = wf["jobs"]["plan"]["steps"]

    action_key_run = _step(action["runs"]["steps"], "key")["run"]
    action_restore = _step(action["runs"]["steps"], "cache")
    action_paths_template = [line.strip() for line in action_restore["with"]["path"].splitlines() if line.strip()]
    m = re.search(r"key=(swiftui-rust-v\d+)-\$\{TRIPLE\}-(rust[0-9.]+)-\$\{repo\}-\$\{inputs_hash\}", action_key_run)
    assert m, action_key_run
    prefix, rust_tag = m.groups()

    slice_keys = _step(plan_steps, "slice_keys")
    assert "github.event_name == 'push'" in slice_keys["if"]
    assert "steps.marker_live.outputs.skip != 'true'" in slice_keys["if"]
    assert slice_keys["continue-on-error"] is True
    assert "python3 .github/scripts/spaces_rust_slice_inputs.py key" in slice_keys["run"]

    for step_id, out_name, triple in (
        ("slice_arm64", "arm64", "aarch64-apple-darwin"),
        ("slice_x86_64", "x86_64", "x86_64-apple-darwin"),
    ):
        assert f"{out_name}={prefix}-{triple}-{rust_tag}-${{repo}}-${{inputs_hash}}" in slice_keys["run"]
        step = _step(plan_steps, step_id)
        assert step["uses"] == CACHE_RESTORE_PIN
        assert step["continue-on-error"] is True
        assert step["with"]["lookup-only"] is True
        assert step["with"]["key"] == f"${{{{ steps.slice_keys.outputs.{out_name} }}}}"
        assert "github.event_name == 'push'" in step["if"]
        assert "steps.marker_live.outputs.skip != 'true'" in step["if"]
        assert f"steps.slice_keys.outputs.{out_name} != ''" in step["if"]
        expected_paths = [p.replace("${{ inputs.triple }}", triple) for p in action_paths_template]
        actual_paths = [line.strip() for line in step["with"]["path"].splitlines() if line.strip()]
        assert actual_paths == expected_paths, (step_id, actual_paths, expected_paths)


@pytest.mark.parametrize(
    ("event", "marker_skip", "arm64_hit", "x86_64_hit", "expected_skip", "expect_msg"),
    [
        ("push", "false", "true", "true", "true", True),
        ("push", "", "true", "true", "true", True),
        ("push", "false", "true", "false", "false", False),
        ("push", "false", "false", "true", "false", False),
        ("push", "false", "", "", "false", False),
        ("push", "true", "false", "false", "true", False),
        ("workflow_dispatch", "false", "true", "true", "false", False),
        ("workflow_call", "false", "true", "true", "false", False),
    ],
)
def test_cd_spaces_build_plan_step_skip_logic(
    tmp_path, event, marker_skip, arm64_hit, x86_64_hit, expected_skip, expect_msg
):
    wf = _load(CD_WF)
    plan_run = _step(wf["jobs"]["plan"]["steps"], "plan")["run"]

    repo = tmp_path / "repo"
    (repo / "apps/cua-spaces-macos").mkdir(parents=True)
    (repo / "apps/cua-spaces-macos/VERSION").write_text("1.2.3\n")
    git = lambda *args: subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True, text=True)
    git("init")
    git("config", "user.email", "test@example.com")
    git("config", "user.name", "Test")
    git("add", ".")
    git("commit", "-m", "c1")
    (repo / "README.md").write_text("hi\n")
    git("add", ".")
    git("commit", "-m", "c2")

    out_file = tmp_path / "out"
    sum_file = tmp_path / "summary"
    env = {
        **os.environ,
        "GITHUB_EVENT_NAME": event,
        "GITHUB_RUN_NUMBER": "42",
        "GITHUB_SHA": HEAD,
        "GITHUB_OUTPUT": str(out_file),
        "GITHUB_STEP_SUMMARY": str(sum_file),
        "TREE": "deadbeef",
        "MARKER_SKIP": marker_skip,
        "MARKER_REUSE_RUN": "99" if marker_skip == "true" else "",
        "SLICE_ARM64_HIT": arm64_hit,
        "SLICE_X86_64_HIT": x86_64_hit,
        "NIGHTLY_VERSION": "",
    }
    proc = subprocess.run(["bash", "-c", plan_run], cwd=repo, env=env, check=True, capture_output=True, text=True)
    outputs = dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines())
    assert outputs["skip"] == expected_skip
    msg = "Both SwiftUI Rust slices already cached for this input tree"
    assert (msg in proc.stdout) is expect_msg
    assert (msg in sum_file.read_text(encoding="utf-8")) is expect_msg
