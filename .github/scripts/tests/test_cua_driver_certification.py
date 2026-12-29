"""Offline tests for full main evidence, the release queue and actual git tag checkouts."""

import datetime as dt
import json
import os
from pathlib import Path
import shutil
import subprocess

import pytest
import yaml

import cua_driver_certification as gate
import cua_driver_release_pr_skip as release

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
REPO = "example/repo"
BASE, HEAD, OTHER = "a" * 40, "b" * 40, "c" * 40
TAG = "cua-driver-rs-v1.2.3"
RUNS = f"repos/{REPO}/actions/workflows/{gate.WORKFLOW}/runs?branch=main&per_page=100"
NOW = dt.datetime.now(dt.timezone.utc)


def run(sha=BASE, number=123, **changes):
    return {
        "id": number, "head_sha": sha, "head_branch": "main", "event": "push",
        "repository": {"full_name": REPO}, "head_repository": {"full_name": REPO},
        "path": f".github/workflows/{gate.WORKFLOW}", "run_attempt": 2,
        "created_at": (NOW - dt.timedelta(hours=1)).isoformat(),
        "html_url": f"https://github.com/{REPO}/actions/runs/{number}",
        "status": "completed", "conclusion": "success", **changes,
    }


def result(r):
    return {
        "name": "E2E gate / result", "run_id": r["id"], "head_sha": r["head_sha"],
        "run_attempt": r["run_attempt"], "head_branch": "main",
        "status": "completed", "conclusion": "success",
        "steps": [{"name": name, "status": "completed", "conclusion": "success"}
                  for name in ("Evaluate lanes", gate.FULL_STEP)],
    }


def jobs_path(r):
    return f"repos/{REPO}/actions/runs/{r['id']}/attempts/{r['run_attempt']}/jobs?per_page=100"


def answers(*runs):
    return {
        RUNS: {"total_count": len(runs), "workflow_runs": list(runs)},
        **{f"repos/{REPO}/actions/runs/{r['id']}": r.copy() for r in runs},
        **{jobs_path(r): {"total_count": 1, "jobs": [result(r)]} for r in runs},
    }


def find(data):
    return gate.find(data.__getitem__, REPO, BASE, NOW)


@pytest.mark.parametrize("event", ["push", "schedule", "workflow_dispatch"])
def test_full_gate_cites_exact_attempt(event):
    evidence = find(answers(run(event=event)))
    assert f"[Full gate 123](https://github.com/{REPO}/actions/runs/123) attempt 2" in evidence
    assert BASE in evidence


@pytest.mark.parametrize("event", ["pull_request", "pull_request_target", "merge_group", "workflow_call"])
def test_only_main_full_events_qualify(event):
    assert find(answers(run(event=event))) is None


@pytest.mark.parametrize("change", [
    {"head_branch": "release"}, {"head_repository": {"full_name": "fork/repo"}},
    {"repository": {"full_name": "different/repo"}}, {"path": ".github/workflows/other.yml"},
    {"html_url": "https://github.com/example/repo/actions/runs/456"},
    {"head_sha": BASE[:7]}, {"head_sha": "0" * 40}, {"id": True}, {"run_attempt": 0},
    {"status": None, "conclusion": None}, {"status": "unknown", "conclusion": None},
    {"status": "in_progress"}, {"conclusion": "failure"}, {"conclusion": "timed_out"},
    {"conclusion": "action_required"}, {"conclusion": "startup_failure"},
    {"conclusion": "skipped"}, {"conclusion": "neutral"}, {"conclusion": None},
    {"created_at": (NOW + dt.timedelta(minutes=1)).isoformat()},
])
def test_untrusted_or_red_run_never_falls_through_to_older_green(change):
    with pytest.raises(gate.Refuse):
        find(answers(run(number=122), run(**change)))


@pytest.mark.parametrize("status,conclusion", [
    ("requested", None), ("pending", None), ("queued", None), ("waiting", None), ("in_progress", None),
    ("completed", "cancelled"),
])
def test_redundant_gate_can_only_yield_to_a_full_success_on_unchanged_inputs(status, conclusion):
    latest = run(event="schedule", status=status, conclusion=conclusion)
    with pytest.raises(gate.Refuse, match=f"full gate {conclusion or status} at {latest['html_url']}"):
        find(answers(latest))
    assert "Full gate 122" in find(answers(run(number=122), latest))
    # Identical inputs on another SHA cannot certify the pin itself.
    with pytest.raises(gate.Refuse, match="full gate"):
        find(answers(run(OTHER, number=122), latest))


def test_pending_and_cancelled_runs_cannot_hide_a_failure():
    failed = run(number=121, conclusion="failure")
    with pytest.raises(gate.Refuse, match=f"full gate failure at {failed['html_url']}"):
        find(answers(run(number=120), failed, run(number=122, conclusion="cancelled"),
                     run(status="in_progress", conclusion=None)))


def test_a_gate_that_finishes_red_during_the_lookback_blocks_reuse():
    data = answers(run(number=122), run(status="queued", conclusion=None))
    current = data[f"repos/{REPO}/actions/runs/123"]
    current.update(status="in_progress")
    assert "Full gate 122" in find(data)
    current.update(status="completed", conclusion="failure")
    with pytest.raises(gate.Refuse, match="gate changed"):
        find(data)


def test_stop_at_changed_inputs_and_remember_the_newest_unfinished_gate():
    latest = run(status="queued", conclusion=None)
    data = answers(latest, run(number=122, conclusion="cancelled"), run(OTHER, number=121),
                   run(HEAD, number=120))
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("libs/cua-driver/rust/Cargo.lock")
    # Even if a still older diff would look clean, the changed input ends the search.
    with pytest.raises(gate.Refuse, match=f"full gate queued at {latest['html_url']}"):
        find(data)


def test_missing_or_expired_needs_a_new_run():
    assert find(answers()) is None
    assert find(answers(run(created_at=(NOW - dt.timedelta(days=14)).isoformat()))) is None
    assert find(answers(run(created_at=(NOW - dt.timedelta(days=13)).isoformat())))


@pytest.mark.parametrize("change", [
    {"head_sha": OTHER}, {"head_branch": "release"}, {"run_id": 456}, {"run_attempt": 1},
    {"name": "quick"}, {"status": "in_progress"}, {"conclusion": "failure"},
    {"conclusion": "skipped"}, {"steps": []},
])
def test_require_result_from_this_run_and_attempt(change):
    r = run()
    data = answers(r)
    data[jobs_path(r)]["jobs"][0].update(change)
    with pytest.raises(gate.Refuse):
        find(data)


@pytest.mark.parametrize("change", [
    {"run_attempt": 3}, {"status": "in_progress"}, {"conclusion": "cancelled"}, {"head_sha": OTHER},
])
def test_old_attempt_is_refused_when_the_gate_changes_during_verification(change):
    data = answers(run())
    data[f"repos/{REPO}/actions/runs/123"].update(change)
    with pytest.raises(gate.Refuse, match="gate changed"):
        find(data)


def test_partial_or_ambiguous_pages_are_not_evidence():
    r = run()
    for key in (RUNS, jobs_path(r)):
        data = answers(r)
        data[key]["total_count"] += 1
        with pytest.raises(gate.Refuse):
            find(data)
        data[key]["total_count"] = True
        with pytest.raises(gate.Refuse):
            find(data)
    data = answers(r)
    data[jobs_path(r)] = {"total_count": 2, "jobs": [result(r), result(r)]}
    with pytest.raises(gate.Refuse):
        find(data)


@pytest.mark.parametrize("status,conclusion", [
    ("completed", "failure"), ("completed", "cancelled"), ("queued", None),
])
def test_contradictory_job_results_cannot_be_reused(status, conclusion):
    r = run()
    data = answers(r)
    jobs = data[jobs_path(r)]
    jobs["total_count"] = 2
    jobs["jobs"].append({"name": "gate / Linux E2E", "status": status, "conclusion": conclusion})
    with pytest.raises(gate.Refuse):
        find(data)


@pytest.mark.parametrize("index,field,value", [
    (0, "conclusion", "skipped"), (1, "conclusion", "failure"), (1, "status", "queued"),
    (1, "name", "Evaluate lanes"),
])
def test_full_step_must_follow_successful_evaluation(index, field, value):
    r = run()
    data = answers(r)
    data[jobs_path(r)]["jobs"][0]["steps"][index][field] = value
    with pytest.raises(gate.Refuse):
        find(data)


def test_green_noop_push_cannot_certify_or_hide_an_actual_run():
    r = run()
    data = answers(r)
    data[jobs_path(r)]["jobs"][0]["steps"][1]["conclusion"] = "skipped"
    assert find(data) is None
    earlier = run(number=122, event="schedule")
    data = {**answers(r, earlier), jobs_path(r): data[jobs_path(r)]}
    assert "Full gate 122" in find(data)
    earlier["conclusion"] = "failure"
    with pytest.raises(gate.Refuse):
        find(data)


def comparison(*paths, base=OTHER, head=BASE):
    return {
        "status": "ahead", "base_commit": {"sha": base}, "merge_base_commit": {"sha": base},
        "commits": [{"sha": head}], "total_commits": 1, "ahead_by": 1, "behind_by": 0,
        "files": [{"filename": p, "status": "modified"} for p in paths],
    }


def pin_checks(parent=OTHER, target=BASE):
    def file(path, blob):
        return {"path": path, "type": "file", "sha": blob}
    return {
        f"repos/{REPO}/compare/{parent}...{target}": comparison(
            "libs/cua-driver/rust/crates/driver/src/main.rs", base=parent, head=target),
        f"repos/{REPO}/contents/{gate.PIN_MARKER}?ref={parent}": file(gate.PIN_MARKER, HEAD),
        f"repos/{REPO}/contents/{release.VERSION_FILE}?ref={parent}": file(release.VERSION_FILE, OTHER),
        f"repos/{REPO}/contents/{release.VERSION_FILE}?ref={target}": file(release.VERSION_FILE, OTHER),
    }


def newest(data):
    return gate.newest_certified(data.__getitem__, REPO, BASE, NOW)


def test_newest_main_pass_skips_noops_and_ignores_red_unshipped_driver_code():
    noop = run(number=125)
    failed = run(number=124, conclusion="failure")
    data = {**answers(noop, failed, run(OTHER)), **pin_checks(), **pin_checks(BASE, BASE)}
    data[jobs_path(noop)]["jobs"][0]["steps"][1]["conclusion"] = "skipped"
    assert newest(data) == OTHER
    assert "Full gate 123" in gate.find(data.__getitem__, REPO, OTHER, NOW)
    data[jobs_path(noop)]["jobs"][0]["steps"][1]["conclusion"] = "success"
    assert newest(data) == BASE


@pytest.mark.parametrize("failed_sha", [OTHER, BASE])
def test_newer_failure_on_identical_inputs_invalidates_pin(failed_sha):
    data = {**answers(run(failed_sha, number=124, conclusion="failure"), run(OTHER)), **pin_checks()}
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("libs/lume/Foo.swift", "docs/notes.md")
    assert newest(data) is None
    with pytest.raises(gate.Refuse, match="full gate failure"):
        gate.find(data.__getitem__, REPO, OTHER, NOW)


def test_failed_repeat_can_only_fall_back_to_a_pin_with_different_inputs():
    data = {**answers(run(number=125, conclusion="failure"), run(number=124), run(OTHER)),
            **pin_checks(), **pin_checks(BASE, BASE)}
    assert newest(data) == OTHER
    with pytest.raises(gate.Refuse, match="full gate failure"):
        find(data)


def test_green_ancestor_does_not_certify_an_untested_parent_even_with_identical_inputs():
    data = {**answers(run(OTHER)), **pin_checks()}
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("docs/notes.md")
    assert newest(data) == OTHER
    assert find(data) is None


def test_pin_requires_main_ancestry_previous_release_sync_and_rollout_marker():
    data = {**answers(run(OTHER)), **pin_checks()}
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"]["status"] = "diverged"
    assert newest(data) is None
    data.update(pin_checks())
    data[f"repos/{REPO}/contents/{release.VERSION_FILE}?ref={BASE}"]["sha"] = HEAD
    assert newest(data) is None
    data.update(pin_checks())

    def pre_rollout(path):
        if gate.PIN_MARKER in path:
            raise release.NotFound("not rolled out")
        return data[path]

    assert gate.newest_certified(pre_rollout, REPO, BASE, NOW) is None


def test_only_complete_forward_comparisons_establish_matching_inputs():
    diff = comparison("libs/lume/Foo.swift", "docs/notes.md")
    assert gate.same_inputs(lambda _: diff, REPO, OTHER, BASE)
    diff["files"][0].update(status="renamed", previous_filename="libs/cua-driver/rust/crates/lib.rs")
    assert not gate.same_inputs(lambda _: diff, REPO, OTHER, BASE)
    diff["files"][0].update(previous_filename="libs/cua-driver/docs/readme.md")
    assert gate.same_inputs(lambda _: diff, REPO, OTHER, BASE)
    data = {f"repos/{REPO}/compare/{BASE}...{OTHER}": {
        "status": "behind", "merge_base_commit": {"sha": OTHER},
        "base_commit": {"sha": BASE}, "ahead_by": 0, "behind_by": 1},
        f"repos/{REPO}/compare/{OTHER}...{BASE}": comparison("docs/notes.md")}
    assert gate.same_inputs(data.__getitem__, REPO, BASE, OTHER)


@pytest.mark.parametrize("path", [
    "libs/cua-driver/rust/crates/mac/src/lib.rs", "libs/cua-driver/rust/Cargo.lock",
    "libs/cua-driver/rust/Cargo.toml", "libs/cua-driver/scripts/install-local.sh",
    "scripts/ci/macos/run-hosted-rust-e2e.sh", "scripts/ci/summarize-flaky-cases.sh",
    ".github/actions/rust-cache/action.yml",
    ".github/scripts/cua_driver_certification.py", ".github/scripts/cua_driver_pr_gate.py",
    ".github/workflows/e2e-rust-macos.yml",
])
def test_stop_at_a_changed_gate_input(path):
    assert not gate.same_inputs(lambda _: comparison(path), REPO, OTHER, BASE)


def test_desktop_action_inputs_match_the_workflows_and_push_trigger():
    workflows = [WORKFLOWS / gate.WORKFLOW, *WORKFLOWS.glob("e2e-rust-*.yml"),
                 *WORKFLOWS.glob("cd-cua-driver*.yml"), WORKFLOWS / "cd-rust-cua-driver.yml"]
    actions = set()

    def collect(steps):
        for step in steps:
            uses = step.get("uses", "")
            if not uses.startswith("./.github/actions/"):
                continue
            action = uses.removeprefix("./").rstrip("/") + "/"
            if action not in actions:
                actions.add(action)
                # A composite action can itself call another local action.
                collect(yaml.safe_load((ROOT / action / "action.yml").read_text())["runs"].get("steps", []))

    for path in workflows:
        for job in yaml.safe_load(path.read_text())["jobs"].values():
            # CD's publication jobs (e.g. the CDN upload) run outside desktop E2E.
            if path.name == "cd-rust-cua-driver.yml" and not job.get("name", "").startswith("release gate /"):
                continue
            collect(job.get("steps", []))

    push = yaml.safe_load((WORKFLOWS / gate.WORKFLOW).read_text())[True]["push"]
    assert {p for p in push["paths"] if p.startswith(".github/actions/")} == {a + "**" for a in actions}
    assert set(gate.DESKTOP_ACTIONS) == actions
    for action in actions | {".github/actions/spaces-native/", ".github/actions/spaces-rust-slice/"}:
        for file in ("action.yml", "lib/helper.sh"):
            diff = comparison(action + file)
            for push_mode in (False, True):
                verdict = gate.compare_inputs(lambda _: diff, REPO, OTHER, BASE, for_push=push_mode)
                assert verdict == ("changed" if action in actions else "same"), (action, file, push_mode)


def test_main_gate_serializes_full_runs_and_only_cancels_superseded_pr_runs():
    workflow = yaml.safe_load((WORKFLOWS / gate.WORKFLOW).read_text())
    assert workflow["concurrency"] == {
        "group": (
            "e2e-gate-${{ (github.event_name == 'push' || github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') && "
            "github.ref == 'refs/heads/main' && 'main' || "
            "format('{0}-{1}-{2}', github.event_name, github.event.pull_request.number || github.ref, "
            "(github.event.action == 'labeled' || github.event.action == 'unlabeled') && "
            "github.event.label.name != 'e2e-gate' && github.run_id || 'main') }}"
        ),
        "cancel-in-progress": "${{ github.event_name == 'pull_request' }}",
    }


@pytest.mark.parametrize("failed_event", ["push", "schedule", "workflow_dispatch"])
def test_mixed_main_events_preserve_the_newest_failure_and_only_certification(failed_event):
    # Run IDs order the proof, independently of the event type or API order.
    passed = run(number=120)
    failed = run(number=121, event=failed_event, conclusion="failure")
    replaced = run(number=122, event="schedule", conclusion="cancelled")
    pending = run(number=123, event="workflow_dispatch", status="queued", conclusion=None)
    data = answers(passed, pending, replaced, failed)
    with pytest.raises(gate.Refuse, match="full gate failure"):
        find(data)
    assert gate.certified_run(data.__getitem__, REPO, NOW) is None
    # A queued dispatch cannot certify the pin itself. It can only yield to
    # an already verified pass, and only while no newer failure bars reuse.
    with pytest.raises(gate.Refuse, match="full gate queued"):
        find(answers(pending, replaced))
    assert "Full gate 120" in find(answers(pending, replaced, passed))
    assert "Full gate 124" in find(answers(failed, passed, run(number=124, event="schedule")))


@pytest.mark.parametrize("change", [
    {"files": []}, {"files": [dict(filename="docs/a.md", status="modified")] * 300},
    {"files": [dict(filename="", status="removed")]},
    {"files": [dict(filename="docs/a.md", status="renamed")]},
    {"files": [dict(filename="docs/a.md", status="unknown")]},
    {"merge_base_commit": {"sha": HEAD}}, {"commits": [{"sha": HEAD}]},
    {"status": "diverged"}, {"behind_by": 1}, {"total_commits": 2},
])
def test_unproven_ancestry_or_diff_is_refused(change):
    with pytest.raises(gate.Refuse):
        gate.same_inputs(lambda _: {**comparison("docs/a.md"), **change}, REPO, OTHER, BASE)


def test_gate_marker_and_queue_checks_are_on_existing_trusted_jobs():
    jobs = yaml.safe_load((WORKFLOWS / gate.WORKFLOW).read_text())["jobs"]
    result_job = jobs["result"]
    assert result_job["name"] == "E2E gate / result"
    evaluate, pr_marker, marker = result_job["steps"]
    assert "PR #${{ github.event.pull_request.number }} desktop checks:" in pr_marker["name"]
    assert "github.event_name == 'pull_request'" in pr_marker["if"]
    assert "github.event.pull_request.draft == false" in pr_marker["if"]
    assert "needs.decide.outputs.run == 'true'" in pr_marker["if"]
    assert evaluate["name"] == "Evaluate lanes" and not evaluate.get("continue-on-error")
    assert "required=(linux windows macos browsers)" in evaluate["run"]
    assert marker["name"] == gate.FULL_STEP and not marker.get("continue-on-error")
    assert marker["if"] == (
        "success() && github.ref == 'refs/heads/main' && needs.decide.outputs.run == 'true' && "
        "needs.decide.outputs.lanes == 'full' && needs.decide.outputs.platform == 'all'"
    )
    steps = yaml.safe_load((WORKFLOWS / "ci-gate.yml").read_text())["jobs"]["ci-gate"]["steps"]
    base = next(s["with"] for s in steps if s.get("with", {}).get("path") == "base")
    assert "github.event.merge_group.base_sha" in base["ref"]
    for script in ("certification", "e2e_gate_paths", "release_pr_skip"):
        assert f"/.github/scripts/cua_driver_{script}.py" in base["sparse-checkout"]
    identify = next(s for s in steps if s.get("id") == "release_queue")
    assert release.RELEASE_BRANCH in identify["run"] and "driver=true" in identify["run"]
    queue = next(s for s in steps if "cua_driver_certification.py queue" in s.get("run", ""))
    assert queue["if"] == "steps.release_queue.outputs.driver == 'true'"
    assert queue["run"] == "python3 base/.github/scripts/cua_driver_certification.py queue"
    assert not queue.get("continue-on-error")
    assert queue["env"]["QUEUE_BASE"] == "${{ github.event.merge_group.base_sha }}"
    assert queue["env"]["QUEUE_HEAD"] == "${{ github.event.merge_group.head_sha }}"


def release_pr():
    return {
        "number": 42, "user": {"login": release.RELEASE_BOT}, "base": {"ref": "main"},
        "head": {"ref": release.RELEASE_BRANCH, "repo": {"full_name": REPO}},
        "labels": [{"name": release.PENDING}], "draft": False, "state": "open",
    }


def test_queue_certifies_the_pr_parent_even_after_a_red_driver_merge(monkeypatch, tmp_path):
    for k, v in dict(GITHUB_REPOSITORY=REPO, QUEUE_BASE=BASE, QUEUE_HEAD=HEAD,
                     QUEUE_REF=f"refs/heads/gh-readonly-queue/main/pr-42-{HEAD}",
                     GITHUB_OUTPUT=str(tmp_path / "output"),
                     GITHUB_STEP_SUMMARY=str(tmp_path / "summary")).items():
        monkeypatch.setenv(k, v)
    pr = release_pr()
    release_head = "d" * 40
    pr["head"]["sha"] = release_head
    diff = comparison(release.VERSION_FILE, base=BASE, head=HEAD)
    data = {**answers(run(BASE, number=124, conclusion="failure"), run(OTHER)), **pin_checks(),
            f"repos/{REPO}/compare/{BASE}...{HEAD}": diff, f"repos/{REPO}/pulls/42": pr,
            f"repos/{REPO}/commits/{release_head}": {
                "sha": release_head, "parents": [{"sha": OTHER}], "files": [{"filename": release.VERSION_FILE}],
            }}
    monkeypatch.setattr(release, "gh_api", data.__getitem__)
    gate.main("queue")
    assert "Full gate 123" in (tmp_path / "summary").read_text()
    assert (tmp_path / "output").read_text() == f"release_head={release_head}\n"
    diff["files"].append({"filename": "source.rs"})
    with pytest.raises(gate.Refuse, match="non-release"):
        gate.main("queue")
    diff["files"].pop()
    for hold in release.HOLD_LABELS:
        pr["labels"].append({"name": hold})
        with pytest.raises(gate.Refuse, match="on hold"):
            gate.main("queue")
        pr["labels"].pop()
    data[RUNS] = answers()[RUNS]
    with pytest.raises(gate.Refuse, match="no current"):
        gate.main("queue")


@pytest.mark.parametrize("problem", ["two-parents", "two-commits", "extra-code", "wrong-sha", "rename"])
def test_malformed_metadata_head_refused(problem):
    commit = {"sha": HEAD, "parents": [{"sha": OTHER}], "files": [{"filename": release.VERSION_FILE}]}
    data = {**pin_checks(), f"repos/{REPO}/commits/{HEAD}": commit}
    if problem == "two-parents":
        commit["parents"].append({"sha": BASE})
    elif problem == "two-commits":
        data[f"repos/{REPO}/compare/{OTHER}...{BASE}"]["status"] = "diverged"
    elif problem == "extra-code":
        commit["files"].append({"filename": "libs/cua-driver/rust/src/main.rs"})
    elif problem == "wrong-sha":
        commit["sha"] = OTHER
    else:
        commit["files"][0]["previous_filename"] = "other"
    with pytest.raises(gate.Refuse):
        gate.pinned_parent(data.__getitem__, REPO, HEAD, BASE)


def tag_step():
    jobs = yaml.safe_load((WORKFLOWS / "cd-rust-cua-driver.yml").read_text())["jobs"]
    preflight = jobs["release-attribution-preflight"]
    assert preflight["permissions"]["actions"] == "read"
    assert preflight["outputs"]["certified"] == "${{ steps.certification.outputs.certified }}"
    step = preflight["steps"][-1]
    assert step["id"] == "certification"
    assert preflight["steps"][0]["env"]["CAN_PUBLISH"] == "${{ " + step["if"] + " }}"
    assert f" && {step['if']} && " in jobs["release"]["if"]
    assert "release-control/.github/scripts/cua_driver_certification.py tag" in step["run"]
    return step["run"]


@pytest.fixture(name="checkout")
def release_checkout(tmp_path, request):
    """Run the actual CD step against an immutable local tag with GitHub as the only stub."""
    def git(*args):
        return subprocess.check_output(["git", "-c", "user.name=CI", "-c", "user.email=ci@example.org",
                                        "-c", "commit.gpgsign=false", *args], cwd=tmp_path, text=True).strip()

    git("init", "-q", "-b", "main")
    version = tmp_path / release.VERSION_FILE
    version.parent.mkdir(parents=True)
    version.write_text("1.2.2\n")
    marker = tmp_path / gate.PIN_MARKER
    marker.parent.mkdir(parents=True)
    marker.write_text("# pinned release support\n")
    manifest = tmp_path / ".release-please-manifest.json"
    manifest.write_text(json.dumps({"libs/cua-driver": "1.2.2"}))
    git("add", ".")
    git("commit", "-qm", "main")
    parent = git("rev-parse", "HEAD")
    git("switch", "-qc", "release")
    if getattr(request, "param", "") == "two-commits":
        git("commit", "-qm", "intermediate", "--allow-empty")
    version.write_text("1.2.3\n")
    manifest.write_text(json.dumps({"libs/cua-driver": "1.2.3"}))
    if getattr(request, "param", "") == "mixed":
        (tmp_path / "outside\nfile.rs").write_text("code")
    git("add", ".")
    git("commit", "-qm", "release")
    head = git("rev-parse", "HEAD")
    if getattr(request, "param", "") == "merge":
        tree = git("rev-parse", "HEAD^{tree}")
        head = git("commit-tree", tree, "-p", parent, "-p", head, "-m", "merge")
        git("checkout", "-q", "--detach", head)
    git("tag", TAG)
    git("update-ref", "refs/pull/42/head", head)
    git("switch", "-q", "main")
    (version.parent / "later.rs").write_text("unshipped code")
    git("add", ".")
    git("commit", "-qm", "fix(cua-driver): later driver change")
    git("merge", "--squash", "-q", head)
    git("commit", "-qm", "chore(main): release cua-driver-rs 1.2.3 (#42)")
    squash = git("rev-parse", "HEAD")
    git("update-ref", "refs/remotes/origin/main", squash)
    git("remote", "add", "origin", ".")
    git("checkout", "-q", "--detach", head)
    scripts = tmp_path / "release-control/.github/scripts"
    scripts.mkdir(parents=True)
    for name in ("certification", "e2e_gate_paths", "release_pr_skip"):
        shutil.copy(ROOT / f".github/scripts/cua_driver_{name}.py", scripts)
    gh = tmp_path / "gh"
    gh.write_text("""#!/usr/bin/env python3
import json, sys
assert sys.argv[1] == "api"
with open("answers") as f:
    data = json.load(f)
if sys.argv[2] not in data:
    sys.exit("API unavailable")
print(json.dumps(data[sys.argv[2]]))
""")
    gh.chmod(0o755)
    data = {
        **answers(run(parent)),
        f"repos/{REPO}/commits/{head}/pulls": [{"number": 42}],
        f"repos/{REPO}/pulls/42": dict(release_pr(), merged=True, state="closed", merge_commit_sha=squash,
                                     head=dict(release_pr()["head"], sha=head), labels=[{"name": release.TAGGED}]),
        f"repos/{REPO}/releases?per_page=100": [
            {"tag_name": TAG, "author": {"login": release.RELEASE_BOT}, "target_commitish": head, "draft": True},
        ],
    }
    ref = "refs/tags/" + TAG
    env = dict(os.environ, GITHUB_REPOSITORY=REPO, GITHUB_EVENT_NAME="push", GITHUB_SHA=head,
               GITHUB_REF=ref, GITHUB_ACTOR=release.RELEASE_BOT, RELEASE_REF=ref, CERTIFIED_SHA=head,
               GITHUB_OUTPUT=str(tmp_path / "output"), GITHUB_STEP_SUMMARY=str(tmp_path / "summary"),
               PATH=str(tmp_path) + os.pathsep + os.environ["PATH"])
    return tmp_path, data, env, parent


def test_local_pin_selection_requires_on_main_parent_with_matching_version_and_tooling(checkout, monkeypatch):
    workspace, data, env, parent = checkout
    monkeypatch.chdir(workspace)
    before, squash = subprocess.check_output(
        ["git", "rev-parse", "main^", "main"], text=True,
    ).splitlines()

    def select(target):
        return gate.newest_certified(data.__getitem__, REPO, target, NOW, checkout=True)

    assert select(before) == parent
    assert select(squash) is None  # the previous sync advanced VERSION
    data.update(answers(run(env["CERTIFIED_SHA"])))
    assert select(squash) is None  # R has matching VERSION but is off main
    data.update(answers(run(before)))
    monkeypatch.setattr(gate, "PIN_MARKER", ".github/scripts/not-yet-merged.py")
    assert select(before) is None


def preflight(checkout, expected, rebuild=False):
    workspace, data, env, parent = checkout
    (workspace / "answers").write_text(json.dumps(data))
    if rebuild:
        env.update(GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main",
                   GITHUB_ACTOR="maintainer", GITHUB_SHA=OTHER)
    script = tag_step()
    if not shutil.which("timeout"):
        # The step runs on Ubuntu. macOS lacks GNU timeout and the outer
        # subprocess already imposes a shorter deadline on the test.
        script = 'timeout() { shift; "$@"; }\n' + script
    result = subprocess.run(["bash", "-ec", script], cwd=workspace, env=env,
                            capture_output=True, text=True, timeout=15)
    assert result.returncode == 0, result.stderr
    assert (workspace / "output").read_text() == f"certified={str(expected).lower()}\n", result.stderr
    summary = (workspace / "summary").read_text()
    if expected:
        assert f"[Full gate 123](https://github.com/{REPO}/actions/runs/123)" in summary
        assert parent in summary and TAG in summary and env["CERTIFIED_SHA"] in summary
    else:
        assert f"Running all desktop lanes at {env['CERTIFIED_SHA']}" in summary
        assert "Full gate 123" not in summary


@pytest.mark.parametrize("rebuild", [False, True])
def test_off_main_tag_and_rebuild_use_the_pr_head_even_after_main_advances(checkout, rebuild):
    preflight(checkout, True, rebuild)


def test_release_push_in_progress_does_not_replace_the_parent_certification(checkout):
    _, data, env, parent = checkout
    squash = data[f"repos/{REPO}/pulls/42"]["merge_commit_sha"]
    pushed = run(squash, number=124, status="in_progress", conclusion=None)
    data.update(answers(pushed, run(parent)))
    data[f"repos/{REPO}/compare/{parent}...{squash}"] = comparison(release.VERSION_FILE, base=parent, head=squash)
    preflight(checkout, True)


@pytest.mark.parametrize("checkout", ["mixed", "merge", "two-commits"], indirect=True)
@pytest.mark.parametrize("rebuild", [False, True])
def test_malformed_head_runs_the_entire_matrix_even_with_green_parent(checkout, rebuild):
    preflight(checkout, False, rebuild)


@pytest.mark.parametrize("problem", [
    "manual", "other-version", "not-stable", "wrong-sha", "moved-tag", "missing-api", "jobs-api",
    "wrong-head", "unmerged", "wrong-author", "two-prs", "failed", "expired", "missing", "noop",
    "rebuild-wrong-draft", "rebuild-other-author", "rebuild-no-draft", "rebuild-red",
])
def test_unverified_stable_candidates_fall_back_to_all_lanes(checkout, problem):
    workspace, data, env, parent = checkout
    head = env["CERTIFIED_SHA"]
    pr = data[f"repos/{REPO}/pulls/42"]
    drafts = data[f"repos/{REPO}/releases?per_page=100"]
    r = data[RUNS]["workflow_runs"][0]
    if problem == "manual":
        env["GITHUB_ACTOR"] = "maintainer"
    elif problem == "other-version":
        tag = "cua-driver-rs-v1.2.4"
        subprocess.run(["git", "tag", tag], cwd=workspace, check=True)
        env["GITHUB_REF"] = env["RELEASE_REF"] = "refs/tags/" + tag
    elif problem == "not-stable":
        env["GITHUB_REF"] = env["RELEASE_REF"] = env["RELEASE_REF"] + "-rc.1"
    elif problem == "wrong-sha":
        env["GITHUB_SHA"] = OTHER
    elif problem == "moved-tag":
        subprocess.run(["git", "tag", "-f", TAG, parent], cwd=workspace, check=True)
    elif problem == "missing-api":
        del data[RUNS]
    elif problem == "jobs-api":
        del data[jobs_path(r)]
    elif problem == "wrong-head":
        pr["head"]["sha"] = OTHER
    elif problem == "unmerged":
        pr["merged"] = False
    elif problem == "wrong-author":
        pr["user"]["login"] = "other"
    elif problem == "two-prs":
        data[f"repos/{REPO}/commits/{head}/pulls"].append({"number": 43})
    elif problem in ("failed", "rebuild-red"):
        r["conclusion"] = "failure"
    elif problem == "expired":
        r["created_at"] = (NOW - dt.timedelta(days=15)).isoformat()
    elif problem == "missing":
        data[RUNS] = answers()[RUNS]
    elif problem == "noop":
        data[jobs_path(r)]["jobs"][0]["steps"][1]["conclusion"] = "skipped"
    elif problem == "rebuild-wrong-draft":
        drafts[0]["target_commitish"] = OTHER
    elif problem == "rebuild-other-author":
        drafts[0]["author"]["login"] = "maintainer"
    elif problem == "rebuild-no-draft":
        drafts.clear()
    else:
        pytest.fail(problem)
    preflight(checkout, False, problem.startswith("rebuild-"))


def test_push_looks_past_replaced_pending_and_green_noop_runs_to_full_main():
    from .test_cua_driver_e2e_quick_lane import run_decide

    current = run(HEAD, number=130, status="in_progress", conclusion=None)
    replaced = run(BASE, number=129, conclusion="cancelled")
    noop = run(BASE, number=128)
    certified = run(OTHER, number=127, event="schedule")
    data = answers(current, replaced, noop, certified)
    data[jobs_path(noop)]["jobs"][0]["steps"][1]["conclusion"] = "skipped"
    env = dict(REPO=REPO, GITHUB_REPOSITORY=REPO, GITHUB_RUN_ID="130", PUSH_BEFORE=BASE, PUSH_AFTER=HEAD)
    # Only the pending push that was replaced contained the driver edit.
    data[f"repos/{REPO}/compare/{BASE}...{HEAD}"] = comparison("docs/a.md", base=BASE, head=HEAD)
    data[f"repos/{REPO}/compare/{HEAD}...{BASE}"] = {
        "status": "behind", "base_commit": {"sha": HEAD}, "merge_base_commit": {"sha": BASE},
        "ahead_by": 0, "behind_by": 1,
    }
    delta = comparison("docs/a.md", "libs/cua-driver/rust/crates/cua-driver/src/main.rs", base=OTHER, head=HEAD)
    delta.update(commits=[{"sha": BASE}, {"sha": HEAD}], total_commits=2, ahead_by=2)
    data[f"repos/{REPO}/compare/{OTHER}...{HEAD}"] = delta
    assert run_decide("push", data, **env)["run"] == "true"
    # The pending, no-op and cancelled runs cannot cover the driver edit.
    with pytest.raises(gate.Refuse, match="full gate in_progress"):
        gate.find(data.__getitem__, REPO, HEAD, NOW)
    delta["files"].pop()
    out = run_decide("push", data, **env)
    assert out["run"] == "false" and OTHER in out["reason"]
    # A skipped push cannot substitute for a full run at the actual release pin.
    with pytest.raises(gate.Refuse, match="full gate in_progress"):
        gate.find(data.__getitem__, REPO, HEAD, NOW)


def test_metadata_skip_cannot_cover_an_uncertified_change_before_the_push():
    from .test_cua_driver_e2e_quick_lane import run_decide

    env = dict(REPO=REPO, GITHUB_REPOSITORY=REPO, GITHUB_RUN_ID="126", PUSH_BEFORE=BASE, PUSH_AFTER=HEAD)
    data = answers(run(OTHER), run(BASE, number=124, conclusion="cancelled"))
    data[f"repos/{REPO}/compare/{BASE}...{HEAD}"] = comparison(release.VERSION_FILE, base=BASE, head=HEAD)
    data[f"repos/{REPO}/compare/{OTHER}...{HEAD}"] = comparison(release.VERSION_FILE, base=OTHER, head=HEAD)
    data[f"repos/{REPO}/commits/{HEAD}/pulls"] = [{"number": 42}]
    data[f"repos/{REPO}/pulls/42"] = dict(release_pr(), merged=True, state="closed", merge_commit_sha=HEAD)
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("libs/cua-driver/rust/Cargo.toml")
    assert run_decide("push", data, **env)["run"] == "true"
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("docs/notes.md")
    out = run_decide("push", data, **env)
    assert out["run"] == "false" and "#42" in out["reason"]


def test_push_preserves_narrow_selection_without_weakening_tag_certification():
    data = answers(run(OTHER))
    data[f"repos/{REPO}/compare/{OTHER}...{BASE}"] = comparison("libs/cua-driver/rust/README.md", "scripts/ci/README.md")
    env = dict(GITHUB_RUN_ID="124", PUSH_BEFORE=OTHER, PUSH_AFTER=BASE)
    assert OTHER in gate.push_skip(data.__getitem__, REPO, env, NOW)
    assert find(data) is None


@pytest.mark.parametrize("change", [
    {"status": "in_progress", "conclusion": None}, {"conclusion": "failure"},
    {"event": "pull_request"}, {"event": "merge_group"}, {"head_branch": "feature"},
    {"created_at": (NOW - gate.MAX_AGE).isoformat()},
])
def test_no_valid_push_baseline_means_full_desktop_checks(change):
    data = answers(run(OTHER, **change))
    env = dict(GITHUB_RUN_ID="124", PUSH_BEFORE=OTHER, PUSH_AFTER=BASE)
    with pytest.raises(gate.Refuse):
        gate.push_skip(data.__getitem__, REPO, env, NOW)


def test_local_checkout_compare_handles_more_than_300_files_without_compare_api(tmp_path, monkeypatch):
    def git(*args):
        return subprocess.check_output(
            ["git", "-c", "user.name=CI", "-c", "user.email=ci@example.org",
             "-c", "commit.gpgsign=false", *args],
            cwd=tmp_path, text=True,
        ).strip()

    def no_compare_api(path):
        raise AssertionError(f"unexpected GitHub API call: {path}")

    git("init", "-q", "-b", "main")
    version = tmp_path / release.VERSION_FILE
    version.parent.mkdir(parents=True)
    version.write_text("1.2.2\n")
    marker = tmp_path / gate.PIN_MARKER
    marker.parent.mkdir(parents=True)
    marker.write_text("# marker\n")
    driver_file = tmp_path / "libs/cua-driver/rust/crates/driver/src/lib.rs"
    driver_file.parent.mkdir(parents=True)
    driver_file.write_text("pub fn v1() {}\n")
    git("add", ".")
    git("commit", "-qm", "base")
    base_sha = git("rev-parse", "HEAD")

    # 350 unrelated docs files exceed GitHub's 300-file Compare API cap.
    docs_dir = tmp_path / "a-docs"
    docs_dir.mkdir()
    for i in range(350):
        (docs_dir / f"file-{i:03d}.md").write_text(f"doc {i}\n")
    git("add", ".")
    git("commit", "-qm", "docs: add 350 files")
    docs_sha = git("rev-parse", "HEAD")

    # Add a driver change past index 300 in sorted diff order.
    driver_file.write_text("pub fn v2() {}\n")
    git("add", ".")
    git("commit", "-qm", "fix(cua-driver): update after 350 docs")
    driver_sha = git("rev-parse", "HEAD")

    # Empty commit keeps the exact same tree.
    git("commit", "-qm", "empty", "--allow-empty")
    empty_sha = git("rev-parse", "HEAD")

    # Rename a driver file to an unrelated path; --no-renames still catches it.
    moved = tmp_path / "docs/moved.txt"
    moved.parent.mkdir(parents=True)
    git("mv", "libs/cua-driver/rust/crates/driver/src/lib.rs", "docs/moved.txt")
    git("commit", "-qm", "refactor: move driver file")
    rename_sha = git("rev-parse", "HEAD")

    # Diverged branch from base.
    git("switch", "-qc", "side", base_sha)
    (tmp_path / "side.md").write_text("side\n")
    git("add", ".")
    git("commit", "-qm", "side")
    side_sha = git("rev-parse", "HEAD")

    monkeypatch.chdir(tmp_path)
    assert gate.compare_inputs(no_compare_api, REPO, base_sha, docs_sha, checkout=True) == "same"
    assert gate.compare_inputs(no_compare_api, REPO, docs_sha, base_sha, checkout=True) == "newer"
    assert gate.same_inputs(no_compare_api, REPO, docs_sha, base_sha, checkout=True)
    assert gate.compare_inputs(no_compare_api, REPO, base_sha, driver_sha, checkout=True) == "changed"
    assert not gate.same_inputs(no_compare_api, REPO, base_sha, driver_sha, checkout=True)
    assert gate.compare_inputs(no_compare_api, REPO, driver_sha, empty_sha, checkout=True) == "same"
    assert gate.compare_inputs(no_compare_api, REPO, empty_sha, rename_sha, checkout=True) == "changed"

    # End-to-end newest_certified(..., checkout=True) with >300-file diffs and no compare stubs.
    data_same = answers(run(docs_sha, number=124, conclusion="failure"), run(base_sha, number=123))
    assert gate.newest_certified(data_same.__getitem__, REPO, docs_sha, NOW, checkout=True) is None
    data_changed = answers(run(driver_sha, number=124, conclusion="failure"), run(base_sha, number=123))
    assert gate.newest_certified(data_changed.__getitem__, REPO, driver_sha, NOW, checkout=True) == base_sha

    # Fail closed on missing local commits and diverged history.
    with pytest.raises(gate.Refuse, match="unverified main history"):
        gate.compare_inputs(no_compare_api, REPO, base_sha, OTHER, checkout=True)
    with pytest.raises(gate.Refuse, match="unverified main history"):
        gate.compare_inputs(no_compare_api, REPO, docs_sha, side_sha, checkout=True)


@pytest.mark.parametrize("failure", ["merge-base-128", "diff-128", "oserror", "no-nul", "empty-for-diff"])
def test_local_checkout_compare_fails_closed_on_git_errors(checkout, monkeypatch, failure):
    workspace, _, _, parent = checkout
    monkeypatch.chdir(workspace)
    later = subprocess.check_output(["git", "rev-parse", "main"], text=True).strip()
    real_run = subprocess.run

    def fake_run(cmd, *args, **kwargs):
        if failure == "oserror" and cmd[:2] == ["git", "diff"]:
            raise OSError("git missing")
        if failure == "merge-base-128" and cmd[:2] == ["git", "merge-base"]:
            return subprocess.CompletedProcess(cmd, 128, b"", b"fatal")
        if failure == "diff-128" and cmd[:2] == ["git", "diff"]:
            return subprocess.CompletedProcess(cmd, 128, b"", b"fatal")
        if failure == "no-nul" and cmd[:2] == ["git", "diff"]:
            return subprocess.CompletedProcess(cmd, 0, b"docs/a.md", b"")
        if failure == "empty-for-diff" and cmd[:2] == ["git", "diff"]:
            return subprocess.CompletedProcess(cmd, 0, b"", b"")
        return real_run(cmd, *args, **kwargs)

    monkeypatch.setattr(subprocess, "run", fake_run)
    with pytest.raises(gate.Refuse):
        gate.compare_inputs(lambda path: pytest.fail(path), REPO, parent, later, checkout=True)
