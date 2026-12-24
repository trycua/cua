"""Tests for ci_reuse_pr_result.py and its wiring in the three workflows that use it."""

import json
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pytest
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_reuse_pr_result as reuse  # noqa: E402

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"

REPO = "trycua/cua"
SHA = "a" * 40
HEAD = "b" * 40
TREE = "c" * 40
OTHER_TREE = "d" * 40
FP = "1" * 16
OTHER_FP = "2" * 16
NOW = datetime(2026, 10, 24, 3, 0, tzinfo=timezone.utc)
RUN_AT = "2026-10-24T01:00:00Z"  # two hours before NOW
STAMP_JOB = "contract clients / changes"
PUSH = {
    "GITHUB_EVENT_NAME": "push",
    "GITHUB_REF": "refs/heads/main",
    "GITHUB_SHA": SHA,
    "GITHUB_REPOSITORY": REPO,
    "GITHUB_RUN_ID": "900",
}


def world(*, tree=TREE, parents=1, prs=None, runs=None, jobs=None, notes=None):
    """A fake GitHub: path -> response for the calls find_reusable makes."""
    prs = [{"number": 7, "merge_commit_sha": SHA, "merged_at": "t", "base": {"ref": "main"}, "head": {"sha": HEAD}}] if prs is None else prs
    runs = [{"id": 11, "created_at": RUN_AT}] if runs is None else runs
    jobs = {
        11: [
            {"id": 1, "name": STAMP_JOB, "conclusion": "success"},
            {"id": 2, "name": "Portable contract parity (ubuntu-latest)", "conclusion": "success"},
            {"id": 3, "name": "Portable contract parity (macos-latest)", "conclusion": "skipped"},
            {"id": 4, "name": "Generated contract and SDK bindings", "conclusion": "success"},
        ]
    } if jobs is None else jobs
    notes = {1: [{"message": f"ci-reuse tree={TREE} fp={FP}"}]} if notes is None else notes
    calls = []

    def api(path):
        calls.append(path)
        if path == f"repos/{REPO}/commits/{SHA}":
            return {"parents": [{"sha": "p"}] * parents}
        if path == f"repos/{REPO}/commits/{SHA}/pulls":
            return prs
        if path == f"repos/{REPO}/actions/runs/900":
            return {"workflow_id": 55}
        if path.startswith(f"repos/{REPO}/actions/workflows/55/runs?"):
            assert f"head_sha={HEAD}" in path and "event=pull_request" in path and "status=success" in path
            return {"workflow_runs": runs}
        m = re.fullmatch(rf"repos/{REPO}/check-runs/(\d+)/annotations", path)
        if m:
            return notes.get(int(m.group(1)), [])
        raise AssertionError(f"unexpected api call {path}")

    def jobs_of(path):
        m = re.fullmatch(rf"repos/{REPO}/actions/runs/(\d+)/jobs\?filter=latest&per_page=100", path)
        assert m, path
        return jobs[int(m.group(1))]

    return api, jobs_of, calls


def decide(env=None, subsets=None, tree=TREE, fp=FP, now=NOW, **kw):
    api, jobs_of, calls = world(**kw)
    out = reuse.decide(
        {**PUSH, **(env or {})}, subsets or {}, STAMP_JOB, api=api, jobs_of=jobs_of, tree_fn=lambda sha: tree,
        fp_fn=lambda: fp, now=now,
    )
    return (*out, calls)


def test_reuses_the_jobs_that_passed_on_the_same_tree():
    reused, flags, why, note, _ = decide(subsets={"all": ["Portable contract parity (ubuntu-latest)", "Generated contract and SDK bindings"]})
    assert reused == [STAMP_JOB, "Portable contract parity (ubuntu-latest)", "Generated contract and SDK bindings"]
    assert flags == {"all": True}
    assert "PR #7" in why and note is None


def test_skipped_jobs_are_never_reused():
    reused, flags, *_ = decide(subsets={"mac": ["Portable contract parity (macos-latest)"]})
    assert "Portable contract parity (macos-latest)" not in reused
    assert flags == {"mac": False}


def test_subset_is_all_or_nothing():
    reused, flags, *_ = decide(subsets={"s": ["Generated contract and SDK bindings", "never ran on the PR"]})
    assert "Generated contract and SDK bindings" in reused
    assert flags == {"s": False}


def test_empty_subset_is_never_true():
    assert decide(subsets={"s": []})[1] == {"s": False}


def test_a_different_tree_reuses_nothing():
    # Main moved between the pull request run and the merge: the squash commit
    # is a tree nobody tested, so every job runs.
    reused, flags, why, *_ = decide(tree=OTHER_TREE, subsets={"s": ["Generated contract and SDK bindings"]})
    assert reused == [] and flags == {"s": False}
    assert "different tree" in why


def test_unstamped_run_reuses_nothing():
    reused, _, why, *_ = decide(notes={})
    assert reused == [] and "no tree stamp" in why
    assert decide(notes={1: [{"message": "something else"}]})[0] == []
    # A stamp from before fingerprints existed has no fp and is not trusted.
    assert decide(notes={1: [{"message": f"ci-reuse tree={TREE}"}]})[0] == []
    assert decide(jobs={11: [{"id": 2, "name": "Generated contract and SDK bindings", "conclusion": "success"}]})[0] == []


def test_stamp_on_another_job_is_ignored():
    assert decide(notes={4: [{"message": f"ci-reuse tree={TREE}"}]})[0] == []


def test_no_green_run_reuses_nothing():
    reused, _, why, *_ = decide(runs=[])
    assert reused == [] and "no successful run" in why


def test_only_the_squash_commit_of_one_merged_pr_counts():
    base = {"number": 7, "merged_at": "t", "base": {"ref": "main"}, "head": {"sha": HEAD}}
    assert decide(prs=[])[0] == []
    assert decide(prs=[{**base, "merge_commit_sha": "e" * 40}])[0] == []  # not the commit pushed
    assert decide(prs=[{**base, "merge_commit_sha": SHA, "merged_at": None}])[0] == []
    assert decide(prs=[{**base, "merge_commit_sha": SHA, "base": {"ref": "release"}}])[0] == []
    two = [{**base, "merge_commit_sha": SHA}, {**base, "number": 8, "merge_commit_sha": SHA}]
    assert decide(prs=two)[0] == []


@pytest.mark.parametrize("parents", [0, 2])
def test_merge_commits_and_root_commits_reuse_nothing(parents):
    assert decide(parents=parents)[0] == []


def test_a_lookup_error_runs_everything():
    def boom(path):
        raise RuntimeError("rate limited")

    reused, flags, why, *_ = reuse.decide(PUSH, {"s": ["x"]}, STAMP_JOB, api=boom, jobs_of=None, tree_fn=lambda s: TREE)
    assert reused == [] and flags == {"s": False} and "running everything" in why


def test_runs_that_are_not_a_push_to_main_are_never_reduced():
    for env in (
        {"GITHUB_EVENT_NAME": "schedule"},
        {"GITHUB_EVENT_NAME": "workflow_dispatch"},
        {"GITHUB_REF": "refs/heads/feature"},
    ):
        _, _, _, _, calls = decide(env=env)
        assert decide(env=env)[0] == [] and calls == []


def test_pull_request_run_writes_a_stamp():
    reused, flags, _, note, calls = decide(env={"GITHUB_EVENT_NAME": "pull_request", "GITHUB_REF": "refs/pull/7/merge"}, subsets={"s": ["x"]})
    assert reused == [] and flags == {"s": False} and calls == []
    assert note == f"::notice title=ci-reuse::ci-reuse tree={TREE} fp={FP}"
    assert reuse.STAMP_RE.match(note.split("::")[-1])


def test_modes():
    subsets = {"s": ["Generated contract and SDK bindings"]}
    reused, flags, why, *_ = decide(env={"REUSE_MODE": "shadow"}, subsets=subsets)
    assert reused == [] and flags == {"s": False} and why.startswith("shadow: would reuse 3 jobs")
    off = decide(env={"REUSE_MODE": "off"}, subsets=subsets)
    assert off[0] == [] and off[4] == []
    stamp_off = decide(env={"REUSE_MODE": "off", "GITHUB_EVENT_NAME": "pull_request"})
    assert stamp_off[3] is None


@pytest.mark.parametrize("raw", [None, "", "on", "ON", " on ", "On\n"])
def test_valid_modes_that_enforce(raw):
    env = {} if raw is None else {"REUSE_MODE": raw}
    assert decide(env=env, subsets={"s": ["Generated contract and SDK bindings"]})[1] == {"s": True}


@pytest.mark.parametrize("raw", ["shadow", " Shadow "])
def test_shadow_is_case_and_space_insensitive(raw):
    assert decide(env={"REUSE_MODE": raw}, subsets={"s": ["Generated contract and SDK bindings"]})[1] == {"s": False}


@pytest.mark.parametrize("raw", ["disabled", " ", "   ", "\t", "false", "0", "1", "true", "enabled", "off-", "o n", "yes", "no", "none"])
def test_unknown_modes_mean_no_reuse_and_no_stamp(raw):
    # Only the allowlisted words enable anything; a typo or a stray space must not
    # silently turn skipping on.
    reused, flags, why, note, calls = decide(env={"REUSE_MODE": raw}, subsets={"s": ["Generated contract and SDK bindings"]})
    assert reused == [] and flags == {"s": False} and calls == []
    assert "is not one of on, shadow, off" in why
    stamp = decide(env={"REUSE_MODE": raw, "GITHUB_EVENT_NAME": "pull_request"})
    assert stamp[3] is None


def test_parse_mode():
    assert reuse.parse_mode(None) == "on" and reuse.parse_mode("") == "on"
    assert [reuse.parse_mode(x) for x in ("on", "SHADOW", " off ")] == ["on", "shadow", "off"]
    assert all(reuse.parse_mode(x) is None for x in (" ", "disabled", "onn"))


# ---- fingerprint: the tree is the same, the inputs may not be --------------------


def test_a_new_toolchain_since_the_pr_run_reuses_nothing():
    # dtolnay/rust-toolchain@stable moved between the PR run and the merge.
    reused, flags, why, *_ = decide(fp=OTHER_FP, subsets={"s": ["Generated contract and SDK bindings"]})
    assert reused == [] and flags == {"s": False}
    assert "runner image or a floating tool version changed" in why


@pytest.mark.parametrize("stamped,current", [("none", FP), (FP, "none"), ("none", "none")])
def test_an_unresolved_fingerprint_never_matches(stamped, current):
    notes = {1: [{"message": f"ci-reuse tree={TREE} fp={stamped}"}]}
    assert decide(fp=current, notes=notes)[0] == []


def test_a_run_older_than_the_cap_is_not_reused():
    just_inside = (NOW - reuse.MAX_AGE + timedelta(minutes=1)).strftime("%Y-%m-%dT%H:%M:%SZ")
    just_outside = (NOW - reuse.MAX_AGE - timedelta(minutes=1)).strftime("%Y-%m-%dT%H:%M:%SZ")
    assert decide(runs=[{"id": 11, "created_at": just_inside}])[0] != []
    reused, _, why, *_ = decide(runs=[{"id": 11, "created_at": just_outside}])
    assert reused == [] and "hours ago" in why


def test_fingerprint_is_only_resolved_when_a_stamp_matches_the_tree():
    calls = []

    def fp():
        calls.append(1)
        return FP

    api, jobs_of, _ = world(tree=OTHER_TREE)
    reuse.decide(PUSH, {}, STAMP_JOB, api=api, jobs_of=jobs_of, tree_fn=lambda s: OTHER_TREE, fp_fn=fp, now=NOW)
    assert calls == []


def resolvers(**override):
    base = {"rust-stable": lambda: "r1", "node-22": lambda: "n1"}
    return {**base, **override}


def test_fingerprint_changes_with_each_input():
    env = {"ImageOS": "ubuntu24", "ImageVersion": "20260101.1.0"}
    base = reuse.fingerprint(env, ["rust-stable", "node-22"], resolvers())
    assert re.fullmatch(r"[0-9a-f]{16}", base)
    assert reuse.fingerprint(env, ["node-22", "rust-stable"], resolvers()) == base  # order does not matter
    assert reuse.fingerprint(env, ["rust-stable", "node-22"], resolvers(**{"rust-stable": lambda: "r2"})) != base
    assert reuse.fingerprint(env, ["rust-stable", "node-22"], resolvers(**{"node-22": lambda: "n2"})) != base
    assert reuse.fingerprint({**env, "ImageVersion": "20260108.1.0"}, ["rust-stable", "node-22"], resolvers()) != base
    assert reuse.fingerprint(env, ["rust-stable"], resolvers()) != base  # another set of floats


def test_fingerprint_is_none_when_anything_cannot_be_resolved():
    env = {"ImageOS": "ubuntu24", "ImageVersion": "20260101.1.0"}

    def down():
        raise OSError("network down")

    assert reuse.fingerprint(env, ["rust-stable"], resolvers(**{"rust-stable": down})) == "none"
    assert reuse.fingerprint(env, ["unknown-tool"], resolvers()) == "none"
    assert reuse.fingerprint({}, ["rust-stable"], resolvers()) == "none"  # not a GitHub-hosted image


def test_every_float_the_workflows_use_has_a_resolver():
    assert {"rust-stable", "node-22", "python-3.12", "uv", "python-standalone"} == set(reuse.FLOATS)


# ---- the lookup never outlives its budget ----------------------------------------


def test_a_spent_budget_runs_everything(monkeypatch):
    reuse.set_budget(0)
    try:
        with pytest.raises(TimeoutError):
            reuse.time_left()
        reused, flags, why, *_ = reuse.decide(
            PUSH, {"s": ["x"]}, STAMP_JOB, api=lambda p: reuse.gh_api(p), tree_fn=lambda s: TREE, fp_fn=lambda: FP
        )
        assert reused == [] and flags == {"s": False} and "running everything" in why
    finally:
        reuse.set_budget(None)


def test_each_call_gets_what_is_left_of_the_budget():
    reuse.set_budget(100)
    try:
        assert reuse.time_left() == reuse.CALL_SECONDS
    finally:
        reuse.set_budget(3)
    try:
        assert 0 < reuse.time_left() <= 3
    finally:
        reuse.set_budget(None)
    assert reuse.time_left() == reuse.CALL_SECONDS


def test_a_slow_lookup_is_cut_off_and_runs_everything():
    def slow(path):
        raise TimeoutError("gh api took too long")

    reused, _, why, *_ = reuse.decide(PUSH, {"s": ["x"]}, STAMP_JOB, api=slow, tree_fn=lambda s: TREE, fp_fn=lambda: FP)
    assert reused == [] and "running everything" in why


def test_newest_matching_runs_all_contribute():
    runs = [{"id": 11, "created_at": "2026-10-24T01:00:00Z"}, {"id": 12, "created_at": "2026-10-24T02:00:00Z"}]
    jobs = {
        11: [{"id": 1, "name": STAMP_JOB, "conclusion": "success"}, {"id": 2, "name": "a", "conclusion": "success"}],
        12: [{"id": 5, "name": STAMP_JOB, "conclusion": "success"}, {"id": 6, "name": "b", "conclusion": "success"}],
    }
    notes = {1: [{"message": f"ci-reuse tree={OTHER_TREE} fp={FP}"}], 5: [{"message": f"ci-reuse tree={TREE} fp={FP}"}]}
    reused = decide(runs=runs, jobs=jobs, notes=notes)[0]
    assert reused == [STAMP_JOB, "b"]  # run 11 tested another tree


def test_remaining_legs():
    reused = ["fmt, test (ubuntu-latest)", "clippy (windows-latest)"]
    legs = ["ubuntu-latest", "macos-26", "windows-latest"]
    assert reuse.remaining_legs(legs, "fmt, test ({os})", reused) == ["macos-26", "windows-latest"]
    assert reuse.remaining_legs(legs, "clippy ({os})", reused) == ["ubuntu-latest", "macos-26"]
    assert reuse.remaining_legs(legs, "other ({os})", reused) == legs
    assert reuse.remaining_legs(["ubuntu-latest"], "fmt, test ({os})", reused) == []


def test_cli_writes_outputs_and_legs(tmp_path, monkeypatch, capsys):
    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(tmp_path / "sum"))
    monkeypatch.setenv("REUSED", json.dumps(["t (ubuntu-latest)"]))
    monkeypatch.setenv("LEGS", json.dumps(["ubuntu-latest", "macos-26"]))
    assert reuse.main(["legs", "--template", "t ({os})", "--output", "legs"]) == 0
    assert out.read_text() == 'legs=["macos-26"]\n'
    out.write_text("")
    for var in PUSH:
        monkeypatch.delenv(var, raising=False)
    monkeypatch.setenv("GITHUB_EVENT_NAME", "schedule")
    assert reuse.main(["run", "--stamp-job", "x", "--subset", "s=a|b"]) == 0
    assert out.read_text().splitlines() == ["reused=[]", "s=false"]


# ---- wiring in the workflows --------------------------------------------------


def load(name):
    return yaml.safe_load((WORKFLOWS / name).read_text())


def test_spacesd_reuses_test_and_clippy_independently_for_each_scoped_os():
    jobs = load("ci-cua-spacesd.yml")["jobs"]
    changes = jobs["changes"]
    for name in ("test", "clippy"):
        job = jobs[name]
        output = f"legs_{name}"
        step = next(s for s in changes["steps"] if s.get("id") == output)
        template = job["name"].replace("${{ matrix.os }}", "{os}")
        assert f'--template "{template}" --output legs' in step["run"]
        assert step["env"]["LEGS"] == "${{ steps.scope.outputs.matrix }}"
        assert changes["outputs"][output] == "${{ steps." + output + ".outputs.legs || steps.scope.outputs.matrix }}"
        assert f"needs.changes.outputs.{output} != '[]'" in job["if"]
        assert job["strategy"]["matrix"]["os"] == "${{ fromJSON(needs.changes.outputs." + output + ") }}"
        assert job["runs-on"] == "${{ matrix.os }}"
        assert job["needs"] == ["quick", "changes"]
        assert name in jobs["result"]["needs"]


def job_names(workflow, expand_os=()):
    """Every job name the workflow can produce (matrix.os expanded)."""
    names = set()
    for job in workflow["jobs"].values():
        name = job.get("name")
        if not name:
            continue
        if "matrix.os" in name:
            for os_ in expand_os:
                names.add(name.replace("${{ matrix.os }}", os_))
        else:
            names.add(name)
    return names


def reuse_run_command(workflow):
    steps = workflow["jobs"]["reuse"]["steps"]
    return next(s["run"] for s in steps if s.get("id") == "reuse")


def test_cua_sdk_subset_names_are_real_jobs_with_the_pull_request_legs():
    wf = load("ci-cua-sdk.yml")
    command = reuse_run_command(wf)
    names = re.search(r'--subset "pr_subset=([^"]+)"', command).group(1).split("|")
    assert len(names) == len(set(names))
    assert '--stamp-job "reuse PR results"' in command
    assert wf["jobs"]["reuse"]["name"] == "reuse PR results"
    assert set(names) <= job_names(wf, expand_os=("ubuntu-latest", "macos-26", "windows-latest"))


def literals(expr):
    return [json.loads(x) for x in re.findall(r"'(\[[^']*\])'", expr)]


MATRIX_JOBS = {
    # job id: legs a pull request runs and which of them are in the reused subset
    "rust-lint": ["ubuntu-latest", "macos-26", "windows-latest"],
    "spaces-e2e": ["ubuntu-latest"],
    "bindings": ["ubuntu-latest"],
    "python": ["ubuntu-latest"],
    "node": ["ubuntu-latest"],
}


@pytest.mark.parametrize("job_id", MATRIX_JOBS)
def test_cua_sdk_matrix_on_main_is_the_full_matrix_minus_the_pull_request_legs(job_id):
    wf = load("ci-cua-sdk.yml")
    job = wf["jobs"][job_id]
    assert "reuse" in (job["needs"] if isinstance(job["needs"], list) else [job["needs"]])
    main_only, full, pr = literals(job["strategy"]["matrix"]["os"])
    assert pr == MATRIX_JOBS[job_id]
    expected_main_only = [leg for leg in full if leg not in pr]
    if job_id == "rust-lint":
        # Pull requests now run every lint leg, so nothing is left for main; a matrix
        # cannot be empty, so main keeps the macOS leg as its backstop.
        expected_main_only = ["macos-26"]
    assert main_only == expected_main_only
    # Every dropped leg is one the subset covers, and none is dropped when it is not.
    subset = re.search(r'--subset "pr_subset=([^"]+)"', reuse_run_command(wf)).group(1).split("|")
    prefix = job["name"].split("(")[0].replace("${{ matrix.os }}", "").strip()
    for leg in pr:
        assert f"{prefix} ({leg})" in subset


def test_cua_sdk_pool_model_checks_leave_pull_requests_but_run_on_main_and_nightly():
    text = (ROOT / ".github/workflows/ci-cua-sdk.yml").read_text()
    wf = load("ci-cua-sdk.yml")
    assert "schedule" in (wf.get("on") or wf[True])
    run = next(s["run"] for s in wf["jobs"]["rust-linux"]["steps"] if "cargo nextest run" in s.get("run", ""))
    # Excluded only on pull requests without `ci:full`; main, the nightly schedule and `ci:full` run them.
    assert "github.event_name == 'pull_request' && !contains(github.event.pull_request.labels.*.name, 'ci:full')" in run
    for name in ("pool_protocol_is_safe", "mutation_no_epoch_check_breaks_single_writer", "finding_stale_holder_cancels_current_attempt"):
        assert f"test(={name})" in run
        assert f"fn {name}()" in (ROOT / "libs/cua/crates/cua-spaces-cluster/tests/pool_model.rs").read_text()
    assert "pool_model" in text


def test_cua_sdk_reuse_job_cannot_block_the_run():
    wf = load("ci-cua-sdk.yml")
    step = next(s for s in wf["jobs"]["reuse"]["steps"] if s.get("id") == "reuse")
    assert step["continue-on-error"] is True
    assert step["timeout-minutes"] == 1  # inside the job's 5 minutes, with room to spare
    assert wf["jobs"]["reuse"]["timeout-minutes"] == 5
    assert step["env"]["REUSE_MODE"] == "${{ vars.CI_REUSE_PR_RESULTS }}"
    assert wf["jobs"]["reuse"]["permissions"] == {
        "contents": "read", "actions": "read", "checks": "read", "pull-requests": "read",
    }


# What each workflow's jobs install from a floating spec: the stamp must cover it.
FLOATING = {
    "ci-cua-spacesd.yml": set(),
    "ci-cua-driver-contract-clients.yml": {"node-22", "python-3.12"},
    "ci-cua-sdk.yml": {"node-22", "uv", "python-standalone"},
}


@pytest.mark.parametrize("filename", FLOATING)
def test_floating_inputs_are_fingerprinted(filename):
    text = (WORKFLOWS / filename).read_text()
    flags = set(re.findall(r"--float ([\w.\-]+)", text))
    assert flags == FLOATING[filename]
    assert flags <= set(reuse.FLOATS)
    # Anything the workflow installs from a moving spec has to be in the list.
    if "dtolnay/rust-toolchain@stable" in text:
        assert "rust-stable" in flags
    if 'node-version: "22"' in text:
        assert "node-22" in flags
    if 'python-version: "3.12"' in text:
        assert "python-3.12" in flags
    if "astral-sh/setup-uv" in text:
        assert {"uv", "python-standalone"} <= flags
