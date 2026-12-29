# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Exercise the queue verifier and the actual decision and result steps."""

import copy
import json
import os
import subprocess

import pytest
import yaml

import cua_driver_pr_gate as gate
from .test_cua_driver_certification import BASE, HEAD, OTHER, REPO, answers, comparison, jobs_path, run
from .test_cua_driver_e2e_quick_lane import GATE, run_decide

PR = f"repos/{REPO}/pulls/42"
MERGE, TREE = "d" * 40, "e" * 40
COMMITS = f"repos/{REPO}/git/commits"
RUNS = f"repos/{REPO}/actions/workflows/{gate.WORKFLOW}/runs?event=pull_request&head_sha={OTHER}&per_page=100"
ENV = dict(REPO=REPO, QUEUE_REF=f"refs/heads/gh-readonly-queue/main/pr-42-{BASE}",
           QUEUE_BASE=BASE, QUEUE_HEAD=HEAD, DRIVER_PROOF="true")
JOBS = yaml.safe_load(GATE)["jobs"]


def queued(*, size="desktop", platform="all", proof="true", fork=False):
    head_repo = "contributor/fork" if fork else REPO
    r = run(OTHER, event="pull_request", head_branch="feature", head_repository={"full_name": head_repo})
    data = answers(r)
    data[RUNS] = {"total_count": 1, "workflow_runs": [r]}
    data[PR] = dict(number=42, state="open", draft=False, user={"login": "contributor"},
                    base=dict(ref="main", repo={"full_name": REPO}),
                    head=dict(ref="feature", sha=OTHER, repo={"full_name": head_repo}), merge_commit_sha=MERGE)
    data[f"{COMMITS}/{HEAD}"] = dict(sha=HEAD, parents=[{"sha": BASE}], tree={"sha": TREE})
    data[f"{COMMITS}/{MERGE}"] = dict(sha=MERGE, parents=[{"sha": BASE}, {"sha": OTHER}], tree={"sha": TREE})
    data[f"repos/{REPO}/compare/{BASE}...{HEAD}"] = comparison("libs/cua-driver/rust/Cargo.toml", base=BASE, head=HEAD)
    result = data[jobs_path(r)]["jobs"][0]
    result["head_branch"] = r["head_branch"]
    result["steps"][-1]["conclusion"] = "skipped"
    # Render the actual PR step name to catch workflow / verifier drift.
    marker = JOBS["result"]["steps"][1]["name"]
    for expression, value in (("github.event.pull_request.number", "42"), ("needs.decide.outputs.lanes", size),
                              ("needs.decide.outputs.platform", platform), ("needs.quick.outputs.driver_proof", proof)):
        marker = marker.replace("${{ " + expression + " }}", value)
    result["steps"].insert(1, dict(name=marker, status="completed", conclusion="success"))
    return data


def evaluate(decision, decide_status="success"):
    env = dict(os.environ, RUN=decision.get("run", ""), DECIDE=decide_status,
               REASON=decision.get("reason", ""), LANES_SIZE=decision.get("lanes", ""),
               PLATFORM=decision.get("platform", ""), EVENT="merge_group", GITHUB_STEP_SUMMARY=os.devnull,
               LANES=json.dumps({"quick": {"result": "success"}}))
    return subprocess.run(["bash", "-ec", JOBS["result"]["steps"][0]["run"]],
                          capture_output=True, text=True, env=env)


@pytest.mark.parametrize("fork", [True, False])
def test_queue_reuses_successful_desktops_for_the_pr_head_only(fork):
    data = queued(fork=fork)
    skipped = run(OTHER, number=124, event="pull_request", conclusion="skipped")
    data[RUNS]["workflow_runs"].append(skipped)
    data[RUNS]["total_count"] += 1
    out = run_decide("merge_group", data, **ENV)
    assert (out["run"], out["lanes"]) == ("false", "reused")
    assert f"PR #42 at {OTHER}" in out["reason"]
    assert "actions/runs/123 attempt 2" in out["reason"]
    result = evaluate(out)
    assert result.returncode == 0 and OTHER in result.stdout
    assert evaluate(out, "failure").returncode != 0
    assert evaluate({**out, "lanes": ""}).returncode != 0


@pytest.mark.parametrize("change", [
    {"status": "in_progress", "conclusion": None}, {"status": "queued", "conclusion": None},
    {"conclusion": "failure"}, {"conclusion": "cancelled"}, {"conclusion": "neutral"},
    {"head_sha": BASE}, {"head_sha": HEAD}, {"head_sha": MERGE}, {"event": "merge_group"},
    {"path": ".github/workflows/other.yml"}, {"repository": {"full_name": "fork/repo"}},
    {"head_repository": {"full_name": "fork/repo"}}, {"head_branch": "another"}, {"run_attempt": 0},
])
def test_newest_wrong_red_or_pending_run_cannot_fall_through_to_an_older_success(change):
    data = queued()
    bad = dict(data[RUNS]["workflow_runs"][0], id=124, **change)
    data[RUNS]["workflow_runs"].append(bad)
    data[RUNS]["total_count"] += 1
    with pytest.raises(gate.Refuse):
        gate.verify(data.__getitem__, ENV, "desktop", "all")


@pytest.mark.parametrize("problem", ["no-run", "red", "pending", "jobs", "attempt", "wrong-pr", "draft", "closed"])
def test_queue_decision_blocks_on_missing_or_invalid_pr_evidence(problem):
    data = queued()
    r = data[RUNS]["workflow_runs"][0]
    job = data[jobs_path(r)]["jobs"][0]
    if problem == "no-run":
        data[RUNS] = {"total_count": 0, "workflow_runs": []}
    elif problem == "red":
        r["conclusion"] = "failure"
    elif problem == "pending":
        r.update(status="in_progress", conclusion=None)
    elif problem == "jobs":
        data[jobs_path(r)]["total_count"] += 1
    elif problem == "attempt":
        data[f"repos/{REPO}/actions/runs/123"]["run_attempt"] += 1
    elif problem == "wrong-pr":
        job["steps"][1]["name"] = job["steps"][1]["name"].replace("#42", "#43")
    elif problem == "draft":
        data[PR]["draft"] = True
    else:
        data[PR]["state"] = "closed"
    assert "Cannot verify PR desktop checks" in run_decide("merge_group", data, **ENV, expect_failure=True)


def test_cannot_race_a_changed_pr_head():
    data = queued()
    updated = copy.deepcopy(data[PR])
    updated["head"]["sha"] = HEAD
    reads = iter((data[PR], updated))

    def api(path):
        return next(reads) if path == PR else data[path]

    with pytest.raises(gate.Refuse, match="PR changed"):
        gate.verify(api, ENV, "desktop", "linux")


@pytest.mark.parametrize("cause", ["batch", "wrong-parent", "missing-merge", "tree", "old", "draft-quick", "proof"])
def test_unproven_mapping_or_coverage_runs_the_original_queue_lanes(cause):
    data = queued(proof="false" if cause == "proof" else "true")
    marker = data[jobs_path(run())]["jobs"][0]["steps"]
    if cause == "batch":
        data[f"{COMMITS}/{HEAD}"]["parents"] = [{"sha": OTHER}]
    elif cause == "wrong-parent":
        data[f"{COMMITS}/{MERGE}"]["parents"][1]["sha"] = HEAD
    elif cause == "missing-merge":
        data[PR]["merge_commit_sha"] = None
    elif cause == "tree":
        data[f"{COMMITS}/{MERGE}"]["tree"]["sha"] = OTHER
    elif cause == "old":
        marker.pop(1)
    elif cause == "draft-quick":
        marker[1]["conclusion"] = "skipped"
    out = run_decide("merge_group", data, **ENV)
    assert (out["run"], out["lanes"], out["platform"]) == ("true", "desktop", "all")
    assert evaluate(out).returncode != 0  # required lanes missing


@pytest.mark.parametrize("size,scope,lanes,platform,ok", [
    ("desktop", "linux", "desktop", "linux", True),
    ("desktop", "linux", "desktop", "windows", False),
    ("desktop", "windows", "desktop", "all", False),
    ("desktop", "windows", "desktop", "windows", True),
    ("desktop", "all", "desktop", "windows", True),
    ("expanded", "all", "desktop", "all", True),
    ("verify", "linux", "verify", "linux", True),
    ("quick", "all", "desktop", "all", False),
    ("verify", "linux", "desktop", "linux", False),
])
def test_only_matching_or_broader_coverage_can_be_reused(size, scope, lanes, platform, ok):
    data = queued(size=size, platform=scope, proof="false" if scope == "windows" else "true")
    env = dict(ENV, DRIVER_PROOF="false" if platform == "windows" else "true")
    if ok:
        assert OTHER in gate.verify(data.__getitem__, env, lanes, platform)
    else:
        with pytest.raises(gate.RunLanes):
            gate.verify(data.__getitem__, env, lanes, platform)


@pytest.mark.parametrize("index,field,value", [
    (0, "conclusion", "skipped"), (0, "conclusion", "failure"), (1, "status", "queued"),
    (1, "conclusion", "cancelled"), (1, "name", "Evaluate lanes"),
    (1, "name", "PR #42 desktop checks: desktop/windows/proof=true"),
])
def test_malformed_or_contradictory_evidence_blocks(index, field, value):
    data = queued()
    data[jobs_path(run())]["jobs"][0]["steps"][index][field] = value
    with pytest.raises(gate.Refuse):
        gate.verify(data.__getitem__, ENV, "desktop", "all")


@pytest.mark.parametrize("ref", [
    f"refs/heads/gh-readonly-queue/main/pr-42-{OTHER}",
    f"refs/heads/gh-readonly-queue/release/pr-42-{BASE}",
    f"refs/heads/gh-readonly-queue/main/pr-42-43-{BASE}",
])
def test_cannot_treat_a_branch_suffix_as_pr_proof(ref):
    with pytest.raises(gate.RunLanes, match="queue ref"):
        gate.verify({}.__getitem__, dict(ENV, QUEUE_REF=ref), "desktop", "linux")
