# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Offline replay of the two races between the CD run and the cloud status."""

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import subprocess

import pytest
import yaml

import cua_driver_staging as staging
from .test_cua_driver_release_safety_wiring import TAG_PUSH, require_all_success

WORKFLOWS = Path(__file__).resolve().parents[2] / "workflows"
CD = yaml.safe_load((WORKFLOWS / "cd-rust-cua-driver.yml").read_text())["jobs"]
GATE = CD["staging-gate"]
SHA, MAIN, TAG = "a" * 40, "b" * 40, "cua-driver-rs-v0.85.1"
DIGEST = "sha256:" + "c" * 64
START = 1780000000
NOW = START + 35 * 60
RUN = f"{staging.ROOT}/actions/runs/71"
HISTORY = f"{staging.ROOT}/commits/{SHA}/statuses?per_page=100&page=1"
STATUS = dict(id=102, sha=SHA, context=staging.CONTEXT, state="success")
COMPLETED = {"workflow_run": dict(id=71, run_attempt=1)}


def iso(seconds):
    return datetime.fromtimestamp(seconds, timezone.utc).isoformat().replace("+00:00", "Z")


def creator(identity):
    return dict(login=identity[0], id=identity[1])


class GitHub:
    def __init__(self):
        self.repo = {"full_name": staging.REPO}
        self.tag = dict(type="commit", sha=SHA)
        self.run = dict(id=71, run_attempt=1, path=staging.WORKFLOW, event="push", head_branch=TAG,
                        head_sha=SHA, repository=self.repo, head_repository=self.repo,
                        status="completed", conclusion="success")
        self.history = []
        self.request_id = staging.begin(self, SHA, TAG, 71, 1)
        marker = GATE["steps"][-1]["name"]
        for expression, value in (("needs.request-staging-smoke.outputs.request", "101"),
                                  ("env.RELEASE_REF", "refs/tags/" + TAG), ("env.CERTIFIED_SHA", SHA)):
            marker = marker.replace("${{ " + expression + " }}", value)
        self.marker = dict(name=marker, conclusion="success")
        self.job = dict(id=88, name=GATE["name"], run_id=71, run_attempt=1, head_sha=SHA,
                        completed_at=iso(START + 900), conclusion="success", steps=[self.marker])
        self.release = dict(name="release", conclusion="skipped")
        self.jobs = dict(total_count=2, jobs=[self.job, self.release])
        self.receipt = dict(name=staging.RECEIPT, created_at=iso(START + 900), expired=False, workflow_run={"id": 71})
        self.reads = []

    def get(self, path):
        if path == f"{staging.ROOT}/git/ref/tags/{TAG}":
            return {"object": self.tag}
        self.reads.append(path)
        return {HISTORY: self.history, RUN: self.run,
                RUN + "/attempts/1/jobs?per_page=100": self.jobs,
                f"{staging.ROOT}/actions/artifacts?name={staging.RECEIPT}&per_page=100&page=1":
                    dict(total_count=1, artifacts=[self.receipt]),
                f"{staging.ROOT}/collaborators/maintainer/permission": {"permission": "admin"}}[path]

    def post(self, path, data):
        assert path == f"{staging.ROOT}/statuses/{SHA}"
        assert data == dict(context=staging.CONTEXT, state="pending", description=f"Awaiting cloud smoke for {TAG}",
                            target_url=f"https://github.com/{staging.REPO}/actions/runs/71/attempts/1")
        pending = dict(data, id=101, created_at=iso(START), creator=creator(staging.ACTIONS))
        self.history.insert(0, pending)
        return pending

    def green(self):
        row = dict(STATUS, created_at=iso(NOW), description=f"{DIGEST} staging smoke success",
                   creator=creator(staging.CLOUD), target_url="https://github.com/trycua/cloud/actions/runs/54321")
        self.history.insert(0, row)
        return row


def check(api, attempt=1, **kw):
    return staging.check(api, SHA, TAG, 71, attempt, api.request_id, NOW, **kw)


def test_immediate_receipt_cannot_use_a_previous_green_or_publish_while_pending():
    api = GitHub()
    assert api.request_id == 101
    api.green().update(created_at=iso(START - 1))
    api.history.reverse()
    assert check(api) == ""
    assert staging.resume(api, COMPLETED, NOW) is None
    with pytest.raises(staging.ReleaseError):
        check(api, expected="")
    api.green()
    assert check(api) == f"102@{DIGEST}"


@pytest.mark.parametrize("rebuild", [True, False])
def test_event_before_completion_and_after_completion_resume_only_the_original_gate(rebuild):
    api = GitHub()
    if rebuild:
        api.run.update(event="workflow_dispatch", head_branch="main", head_sha=MAIN)
        api.job.update(head_sha=MAIN)
    api.green()
    api.run.update(status="in_progress", conclusion=None)
    assert staging.resume(api, STATUS, NOW) is None
    api.run.update(status="completed", conclusion="success")
    assert staging.resume(api, COMPLETED, NOW) == 88
    assert staging.resume(api, STATUS, NOW) == 88
    api.run.update(run_attempt=2)
    assert staging.resume(api, STATUS, NOW) is None
    assert staging.resume(api, COMPLETED, NOW) is None
    proof = check(api, 2)
    assert proof == f"102@{DIGEST}"
    assert check(api, 2, expected=proof) == proof


@pytest.mark.parametrize("change", [
    {"state": "error"}, {"state": "failure"}, {"state": "unknown"}, {"description": "sha256:abc"},
    {"description": f"sha256:{'0' * 63} ok"}, {"description": f"{DIGEST}a extra"},
    {"description": f"digest: {DIGEST}"}, {"description": None}, {"target_url": "https://example.com"},
    {"creator": {"login": staging.CLOUD[0], "id": 123}}, {"creator": {"login": "other", "id": staging.CLOUD[1]}},
    {"created_at": iso(START - 1)}, {"created_at": iso(NOW + 10)},
])
def test_neither_the_listener_nor_the_gate_accept_invalid_evidence(change):
    api = GitHub()
    api.green().update(change)
    with pytest.raises(staging.ReleaseError):
        staging.resume(api, STATUS, NOW)
    with pytest.raises(staging.ReleaseError):
        check(api)


@pytest.mark.parametrize("change", [
    "missing", "foreign", "unexpected-path", "fork", "wrong-event", "wrong-sha", "wrong-tag", "wrong-branch",
    "wrong-attempt", "incomplete", "cancelled", "failed", "release-ran", "release-missing", "no-marker",
    "old-marker", "wrong-marker", "skipped-marker", "other-job", "wrong-job-attempt", "job-sha", "duplicate",
    "old-status", "old-completed", "superseded", "moved-tag", "changed-during-check", "non-staging",
])
def test_no_other_attempt_or_job_can_be_resumed(change):
    api = GitHub()
    api.green()
    event = STATUS
    if change == "missing":
        api.history.pop()
    elif change == "foreign":
        api.run.update(repository={"full_name": "foreign/repo"})
    elif change == "unexpected-path":
        api.run.update(path="other.yml")
    elif change == "fork":
        api.run.update(head_repository={"full_name": "contributor/fork"})
    elif change == "wrong-event":
        api.run.update(event="pull_request")
    elif change == "wrong-sha":
        api.run.update(head_sha=MAIN)
        api.job.update(head_sha=MAIN)
    elif change == "wrong-tag":
        api.run.update(head_branch="cua-driver-rs-v0.85.0")
    elif change == "wrong-branch":
        api.run.update(event="workflow_dispatch", head_branch="topic")
    elif change == "wrong-attempt":
        api.run.update(run_attempt=2)
    elif change == "incomplete":
        api.jobs.update(total_count=3)
    elif change == "cancelled":
        api.run.update(conclusion="cancelled")
    elif change == "failed":
        api.run.update(conclusion="failure")
    elif change == "release-ran":
        api.release.update(conclusion="success")
    elif change == "release-missing":
        api.release.update(name="different")
    elif change == "no-marker":
        api.job.update(steps=[])
    elif change == "old-marker":
        api.marker.update(name=api.marker["name"].replace("101", "100"))
    elif change == "wrong-marker":
        api.marker.update(name=api.marker["name"].replace(SHA, MAIN))
    elif change == "skipped-marker":
        api.marker.update(conclusion="skipped")
    elif change == "other-job":
        api.job.update(name="other")
    elif change == "wrong-job-attempt":
        api.job.update(run_attempt=2)
    elif change == "job-sha":
        api.job.update(head_sha=MAIN)
    elif change == "duplicate":
        api.job["steps"].append(api.marker)
    elif change == "old-status":
        event = dict(STATUS, id=100)
    elif change == "old-completed":
        event = dict(workflow_run=dict(id=71, run_attempt=2))
    elif change == "superseded":
        api.history.insert(0, dict(api.history[-1], id=103, created_at=iso(NOW)))
    elif change == "moved-tag":
        api.tag.update(sha=MAIN)
    elif change == "changed-during-check":
        get = api.get
        api.get = lambda path: dict(api.run, run_attempt=2) if path == RUN and RUN in api.reads else get(path)
    elif change == "non-staging":
        event = dict(STATUS, context="local-ci")
    if change in {"moved-tag", "incomplete"}:
        with pytest.raises(staging.ReleaseError):
            staging.resume(api, event, NOW)
    else:
        assert staging.resume(api, event, NOW) is None


@pytest.mark.parametrize("change", ["id", "digest", "tag", "failure", "pending", "new-request", "stale"])
def test_publication_rechecks_the_same_status_digest_and_source(change):
    api = GitHub()
    green = api.green()
    proof = check(api, 2)
    now = NOW
    if change == "id":
        green.update(id=120)
    elif change == "digest":
        green.update(description=f"sha256:{'0' * 64} ok")
    elif change == "tag":
        api.tag.update(sha=MAIN)
    elif change in {"failure", "pending"}:
        green.update(state=change)
    elif change == "new-request":
        api.history.insert(0, dict(api.history[-1], id=114, created_at=iso(NOW)))
    elif change == "stale":
        now += staging.MAX_AGE_SECONDS + 1
    with pytest.raises(staging.ReleaseError):
        staging.check(api, SHA, TAG, 71, 2, api.request_id, now, expected=proof)


def test_break_glass_requires_a_manual_rerun_by_the_admin_and_a_digest():
    api = GitHub()
    green = api.green()
    green.update(creator=dict(login="maintainer", id=456), description=f"{DIGEST} outage approved")
    with pytest.raises(staging.ReleaseError):
        staging.resume(api, STATUS, NOW)
    with pytest.raises(staging.ReleaseError):
        check(api, actor="maintainer")
    with pytest.raises(staging.ReleaseError):
        check(api, 2, actor="another")
    assert check(api, 2, actor="maintainer") == f"102@{DIGEST}"
    green.update(description="outage approved")
    with pytest.raises(staging.ReleaseError):
        check(api, 2, actor="maintainer")


def test_timeout_alerts_stop_after_resume_and_late_green_needs_manual_review():
    api = GitHub()
    deadline = staging.timestamp(api.job["completed_at"]) + staging.TIMEOUT_SECONDS
    assert not list(staging.timeouts(api, deadline - 1))
    alert, = staging.timeouts(api, deadline)
    assert TAG in alert and SHA in alert and "actions/runs/71/attempts/1" in alert
    api.green()
    with pytest.raises(staging.ReleaseError, match="timeout"):
        staging.resume(api, STATUS, deadline)
    api.run.update(run_attempt=2, status="in_progress")
    assert not list(staging.timeouts(api, deadline))


def test_controller_can_only_request_a_job_rerun(monkeypatch, tmp_path):
    api = GitHub()
    api.green()
    event = tmp_path / "event"
    event.write_text(json.dumps(STATUS))
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event))
    monkeypatch.setenv("GITHUB_REPOSITORY", staging.REPO)
    monkeypatch.setenv("GH_TOKEN", "test")
    monkeypatch.setattr(staging, "GitHubApi", lambda token: api)
    monkeypatch.setattr(staging.sys, "argv", ["cua_driver_staging.py", "resume"])

    class Clock(datetime):
        @staticmethod
        def now(tz):
            return datetime.fromtimestamp(NOW, tz)

    monkeypatch.setattr(staging, "datetime", Clock)
    calls = []
    monkeypatch.setattr(staging.subprocess, "run", lambda args, check: calls.append((args, check)))
    staging.main()
    assert calls == [(["gh", "api", "--method", "POST", f"{staging.ROOT}/actions/jobs/88/rerun"], True)]
    api.run["run_attempt"] += 1
    staging.main()
    assert len(calls) == 1


def test_pending_receipt_and_publish_recheck_outputs(monkeypatch, tmp_path):
    api = GitHub()
    for key, value in dict(GITHUB_REPOSITORY=staging.REPO, GH_TOKEN="test", CERTIFIED_SHA=SHA, GITHUB_RUN_ID="71",
                           RELEASE_REF="refs/tags/" + TAG, GITHUB_RUN_ATTEMPT="1", STAGING_REQUEST="101",
                           RUNNER_TEMP=tmp_path, GITHUB_OUTPUT=tmp_path / "out",
                           GITHUB_STEP_SUMMARY=tmp_path / "summary").items():
        monkeypatch.setenv(key, str(value))
    monkeypatch.setattr(staging, "GitHubApi", lambda token: api)
    now = int(datetime.now(timezone.utc).timestamp())
    api.history[0].update(created_at=iso(now - 1800))
    monkeypatch.setattr(staging.sys, "argv", ["cua_driver_staging.py", "gate", SHA])
    staging.main()
    assert (tmp_path / "out").read_text() == "ready=false\nevidence=\n"
    assert (tmp_path / staging.RECEIPT).read_text() == "101"
    assert "Publication deferred" in (tmp_path / "summary").read_text()
    api.green().update(created_at=iso(now - 1))
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "2")
    staging.main()
    assert (tmp_path / "out").read_text().endswith(f"ready=true\nevidence=102@{DIGEST}\n")
    monkeypatch.setattr(staging.sys, "argv", ["cua_driver_staging.py", "require", SHA])
    monkeypatch.setenv("STAGING_EVIDENCE", f"102@{DIGEST}")
    staging.main()
    api.history[0].update(state="pending")
    with pytest.raises(staging.ReleaseError):
        staging.main()


def test_no_driver_poll_or_spaces_bypass(tmp_path):
    # Exercise the actual shell entry point with a stub Python interpreter.
    python = tmp_path / "python3"
    python.write_text('#!/bin/sh\necho "$@"\nexit 42\n')
    python.chmod(0o755)
    script = WORKFLOWS.parent / "scripts/require_staging_smoke.sh"
    env = dict(os.environ, GITHUB_REPOSITORY=staging.REPO, SKIP_STAGING_GATE="true", SKIP_REASON="reason",
               PATH=f"{tmp_path}:{os.environ['PATH']}", GITHUB_STEP_SUMMARY=str(tmp_path / "summary"),
               WAIT_MINUTES="30")
    for flags, mode in [(["--defer"], "gate"), ([], "require")]:
        result = subprocess.run(["bash", script, "cua-driver", SHA, *flags], env=env,
                                timeout=3, text=True, capture_output=True)
        assert result.returncode == 42 and result.stdout.endswith(f"cua_driver_staging.py {mode} {SHA}\n")
    assert subprocess.run(["bash", script, "cua-spaces", SHA], env=env, timeout=3).returncode == 0


def test_only_verified_release_attempts_may_wait_and_then_publish():
    request = CD["request-staging-smoke"]
    assert request["if"] == TAG_PUSH and request["needs"] == "release-attribution-preflight"
    assert request["permissions"] == {"contents": "read", "statuses": "write"}
    assert request["steps"][1]["run"].endswith("cua_driver_staging.py begin")
    assert "request_staging_smoke.sh" in request["steps"][-1]["run"]
    assert "WAIT_MINUTES" not in str(GATE) and GATE["timeout-minutes"] <= 5
    assert GATE["permissions"] == {"contents": "read", "statuses": "read"}
    assert GATE["if"] == require_all_success(GATE, TAG_PUSH)
    assert {"verify-release-artifacts", "request-staging-smoke", "verify-windows-release-signatures",
            "verify-macos-release-signatures", "verify-windows-node-runtime", "verify-mcp-client-discovery",
            "build-hyprland-plugin-source"} == set(GATE["needs"])
    assert GATE["steps"][-2]["run"].endswith('cua-driver "$CERTIFIED_SHA" --defer')
    assert GATE["steps"][-1]["if"] == "steps.smoke.outputs.ready == 'false'"
    assert GATE["steps"][-1]["with"]["name"] == staging.RECEIPT
    assert GATE["outputs"]["ready"] == "${{ steps.smoke.outputs.ready }}"
    release = CD["release"]
    assert "needs.staging-gate.outputs.ready == 'true'" in release["if"]
    verify = CD["verify-release-artifacts"]
    assert verify["outputs"]["digest"] == "${{ steps.verify.outputs.digest }}"
    digest = verify["steps"][-1]["env"]["CANDIDATE_DIGEST"]
    assert digest == "${{ hashFiles('artifacts/**') }}"
    steps = release["steps"]
    candidate = next(s for s in steps if "same candidate bytes" in s.get("name", ""))
    assert candidate["env"] == {"VERIFIED": "${{ needs.verify-release-artifacts.outputs.digest }}", "DOWNLOADED": digest}
    for verified, downloaded, success in [(SHA, SHA, False), ("", "", False), ("a" * 64, "b" * 64, False),
                                          ("b" * 64, "b" * 64, True)]:
        env = dict(os.environ, DOWNLOADED=downloaded, VERIFIED=verified)
        assert (subprocess.run(["bash", "-euc", candidate["run"]], env=env).returncode == 0) == success
    publish = next(i for i, s in enumerate(steps) if "github_release.py" in s.get("run", ""))
    recheck = steps[publish - 1]
    assert recheck["run"] == 'release-control/.github/scripts/require_staging_smoke.sh cua-driver "$CERTIFIED_SHA"'
    assert recheck["env"]["STAGING_EVIDENCE"] == "${{ needs.staging-gate.outputs.evidence }}"
    assert recheck["env"]["STAGING_REQUEST"] == "${{ needs.staging-gate.outputs.request }}"
    assert "if" not in recheck and "continue-on-error" not in recheck and "--defer" not in str(release)


def test_listener_uses_trusted_workflow_code_and_existing_hourly_alert():
    wf = yaml.safe_load((WORKFLOWS / "cua-driver-staging-resume.yml").read_text())
    assert set(wf[True]) == {"workflow_run", "status"}
    assert wf[True]["workflow_run"] == {"workflows": ["CD: Cua Driver (cross-platform)"], "types": ["completed"]}
    assert wf["permissions"] == {"contents": "read", "statuses": "read", "actions": "write"}
    job = wf["jobs"]["resume"]
    assert staging.CONTEXT in job["if"] and staging.REPO in job["if"]
    checkout, execute = job["steps"]
    assert checkout["with"]["ref"] == "${{ github.workflow_sha }}"
    assert checkout["with"]["persist-credentials"] is False
    assert execute["run"] == "python3 .github/scripts/cua_driver_staging.py resume"
    guard = yaml.safe_load((WORKFLOWS / "release-pipeline-guard.yml").read_text())
    assert guard[True]["schedule"] == [{"cron": "17 * * * *"}]
    script = guard["jobs"]["guard"]["steps"][-1]["run"]
    assert "cua_driver_staging.py timeouts" in script and 'problems+="$staging"' in script
