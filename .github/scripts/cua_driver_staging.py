# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Hand a pending Driver release back to its original, verified Actions run.

A GitHub-issued pending status ID identifies one dispatch. An immutable job
step records which attempt finished verification but deferred publication.
The default-branch listener reads only GitHub metadata. It cannot publish,
choose new release inputs or download code from the triggering run.
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from github_release import GitHubApi, ReleaseError, tag_commit_sha

REPO = "trycua/cua"
ROOT = f"repos/{REPO}"
WORKFLOW = ".github/workflows/cd-rust-cua-driver.yml"
CONTEXT = "staging-smoke/cua-driver"
CLOUD = ("cua-staging-smoke[bot]", 345133677)
ACTIONS = ("github-actions[bot]", 41898282)
TAG = r"cua-driver-rs-v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?"
SHA = r"[0-9a-f]{40}"
RECEIPT = "cua-driver-staging-pending"
TIMEOUT_SECONDS = 2 * 3600
MAX_AGE_SECONDS = 336 * 3600


def timestamp(value):
    return int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp())


def author(row):
    return row["creator"]["login"], row["creator"]["id"]


@dataclass(frozen=True)
class Request:
    sha: str
    tag: str
    run: int
    attempt: int
    id: int

    @property
    def url(self):
        return f"https://github.com/{REPO}/actions/runs/{self.run}/attempts/{self.attempt}"


def begin(api, sha, tag, run, attempt):
    if not re.fullmatch(TAG, tag) or not re.fullmatch(SHA, sha) or tag_commit_sha(api, REPO, tag) != sha:
        raise ReleaseError("Refusing to request staging for a different tag or commit")
    request = Request(sha, tag, run, attempt, 0)
    row = api.post(f"{ROOT}/statuses/{sha}", {
        "state": "pending", "context": CONTEXT, "description": f"Awaiting cloud smoke for {tag}",
        "target_url": request.url,
    })
    if author(row) != ACTIONS or row["state"] != "pending" or not isinstance(row["id"], int):
        raise ReleaseError("Cannot verify pending staging acknowledgement")
    return row["id"]


def latest(api, sha):
    """Read newest first, including our receipt even after cloud replaces it."""
    if not re.fullmatch(SHA, sha):
        raise ReleaseError("Expected an exact Driver SHA")
    current = None
    for page in range(1, 11):
        rows = api.get(f"{ROOT}/commits/{sha}/statuses?per_page=100&page={page}")
        for row in rows:
            if row["context"] != CONTEXT:
                continue
            current = current or row
            if row["state"] != "pending" or author(row) != ACTIONS:
                continue
            tag = re.fullmatch(f"Awaiting cloud smoke for ({TAG})", row["description"] or "")
            run = re.fullmatch(rf"https://github\.com/{REPO}/actions/runs/([0-9]+)/attempts/([0-9]+)",
                               row["target_url"] or "")
            if not tag or not run or timestamp(current["created_at"]) < timestamp(row["created_at"]):
                raise ReleaseError("Invalid Driver staging receipt or status order")
            return Request(sha, tag[1], int(run[1]), int(run[2]), row["id"]), current
        if len(rows) < 100:
            return None, current
    raise ReleaseError("Incomplete Driver status history")


def evidence(api, status, now, *, manual_actor=""):
    """Return a pinned status ID and cloud artifact digest, or an explicit wait."""
    age = now - timestamp(status["created_at"])
    if not 0 <= age <= MAX_AGE_SECONDS:
        raise ReleaseError("Staging status is stale or in the future")
    if status["state"] == "pending":
        return ""
    if status["state"] != "success":
        raise ReleaseError("Staging smoke failed or errored")
    digest = re.fullmatch(r"(sha256:[0-9a-f]{64})\s+(.+)", status["description"] or "")
    if not digest or not digest[2].strip():
        raise ReleaseError("Staging success needs a full SHA-256 digest and description")
    if author(status) == CLOUD:
        if not re.fullmatch(r"https://github\.com/trycua/cloud/actions/runs/[0-9]+", status["target_url"] or ""):
            raise ReleaseError("Staging result does not link to the cloud workflow")
    else:
        # Existing break-glass path: the admin who posted the digest and
        # reason must also explicitly rerun the gate. Never auto-resume it.
        if (not manual_actor or author(status)[0] != manual_actor
                or not re.fullmatch(r"[A-Za-z0-9-]+", manual_actor)
                or api.get(f"{ROOT}/collaborators/{manual_actor}/permission")["permission"] != "admin"):
            raise ReleaseError("Unverified staging status author")
        print(f"::warning::Manual staging acknowledgement by {manual_actor}, status {status['id']}")
    return f"{status['id']}@{digest[1]}"


def check(api, sha, tag, run, attempt, request_id, now, *, expected=None, actor=""):
    request, status = latest(api, sha)
    if (not request or request.id != request_id or request.tag != tag or request.run != run
            or request.attempt > attempt or tag_commit_sha(api, REPO, tag) != sha):
        raise ReleaseError("Missing, superseded or mismatched staging request")
    proof = evidence(api, status, now, manual_actor=actor if attempt > request.attempt else "")
    if expected is not None and (not proof or proof != expected):
        raise ReleaseError("Staging status or digest changed before publication")
    if not proof and attempt != request.attempt:
        raise ReleaseError("Staging is still pending on the retried gate")
    return proof


def waiting(api, run):
    """Only a successful pending step and skipped publication authorize a retry."""
    if (run["repository"]["full_name"] != REPO or run["head_repository"]["full_name"] != REPO
            or run["path"] != WORKFLOW or run["status"] != "completed" or run["conclusion"] != "success"
            or run["event"] not in ("push", "workflow_dispatch")):
        return None
    run_id, attempt = run["id"], run["run_attempt"]
    page = api.get(f"{ROOT}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100")
    jobs = page["jobs"]
    if len(jobs) != page["total_count"]:
        raise ReleaseError("Incomplete Driver job list")
    if [j["conclusion"] for j in jobs if j["name"] == "release"] != ["skipped"]:
        return None
    gates = [j for j in jobs if j["name"] == "Driver staging decision"]
    if len(gates) != 1:
        return None
    job = gates[0]
    if (job["conclusion"] != "success" or job["run_id"] != run_id or job["run_attempt"] != attempt
            or job["head_sha"] != run["head_sha"]):
        return None
    markers = [re.fullmatch(rf"Waiting for staging ([0-9]+) refs/tags/({TAG}) ({SHA})", s["name"])
               for s in job["steps"] if s["conclusion"] == "success"]
    matches = list(filter(None, markers))
    if len(matches) != 1:
        return None
    receipt, tag, sha = matches[0].groups()
    if run["event"] == "push":
        if (run["head_branch"], run["head_sha"]) != (tag, sha):
            return None
    elif run["head_branch"] != "main":
        return None
    return Request(sha, tag, run_id, attempt, int(receipt)), job


def resume(api, event, now):
    # The status can arrive while the CD run is finishing. Its completed
    # event closes that race, using exactly the same two independent proofs.
    if "workflow_run" in event:
        sent = event["workflow_run"]
        run_id, attempt = sent["id"], sent["run_attempt"]
    else:
        if event["context"] != CONTEXT or event["state"] == "pending":
            return None
        request, status = latest(api, event["sha"])
        if not request or status["id"] != event["id"]:
            return None
        run_id, attempt = request.run, request.attempt
    path = f"{ROOT}/actions/runs/{run_id}"
    run = api.get(path)
    if run["id"] != run_id or run["run_attempt"] != attempt:
        return None
    deferred = waiting(api, run)
    if not deferred:
        return None
    marker, job = deferred
    request, status = latest(api, marker.sha)
    if request != marker or ("workflow_run" not in event and status["id"] != event["id"]):
        return None
    if not evidence(api, status, now):
        return None
    if not 0 <= now - timestamp(job["completed_at"]) < TIMEOUT_SECONDS:
        raise ReleaseError(f"Staging timeout for {marker.tag}. Review and rerun the original gate manually.")
    if tag_commit_sha(api, REPO, marker.tag) != marker.sha:
        raise ReleaseError("The release tag moved")
    # A duplicate delivery, new attempt or cancellation must never select
    # another job. Its own gate and the publisher both reread the status.
    current = api.get(path)
    if current["run_attempt"] != attempt or current["status"] != "completed" or current["conclusion"] != "success":
        return None
    return job["id"]


def timeouts(api, now):
    # A tiny same-run artifact indexes deferred releases. Never download
    # its contents or use it to authorize a rerun.
    for page in range(1, 11):
        data = api.get(f"{ROOT}/actions/artifacts?name={RECEIPT}&per_page=100&page={page}")
        for item in data["artifacts"]:
            if item["name"] != RECEIPT or item["expired"] or now - timestamp(item["created_at"]) < TIMEOUT_SECONDS:
                continue
            run = api.get(f"{ROOT}/actions/runs/{item['workflow_run']['id']}")
            deferred = waiting(api, run)
            if not deferred:
                continue
            marker, job = deferred
            if now - timestamp(job["completed_at"]) >= TIMEOUT_SECONDS:
                request, _ = latest(api, marker.sha)
                if request == marker:
                    yield (f"- Driver staging smoke timeout for `{marker.tag}` at `{marker.sha}`. "
                           f"Check trycua/cloud and rerun [Driver staging decision]({marker.url}) after a green smoke.")
        if page * 100 >= data["total_count"]:
            return
    raise ReleaseError("Incomplete pending staging inventory")


def main():
    env = os.environ
    if env["GITHUB_REPOSITORY"] != REPO:
        raise ReleaseError("Driver staging is restricted to the canonical repository")
    api = GitHubApi(env["GH_TOKEN"])
    now = int(datetime.now(timezone.utc).timestamp())
    mode = sys.argv[1]
    if mode == "timeouts":
        for problem in timeouts(api, now):
            print(problem)
        return
    if mode == "resume":
        event = json.loads(Path(env["GITHUB_EVENT_PATH"]).read_text())
        job_id = resume(api, event, now)
        if job_id:
            print(f"Resuming Driver staging job {job_id} and its dependents")
            subprocess.run(["gh", "api", "--method", "POST", f"{ROOT}/actions/jobs/{job_id}/rerun"], check=True)
        return
    sha = env["CERTIFIED_SHA"]
    tag = env["RELEASE_REF"].removeprefix("refs/tags/")
    run, attempt = int(env["GITHUB_RUN_ID"]), int(env["GITHUB_RUN_ATTEMPT"])
    if mode == "begin":
        request_id = begin(api, sha, tag, run, attempt)
        message = f"Staging smoke pending for {tag} at {sha} (request {request_id})."
        with open(env["GITHUB_OUTPUT"], "a") as out:
            print(f"request={request_id}", file=out)
    elif mode in ("gate", "require") and sys.argv[2] == sha:
        request_id = int(env["STAGING_REQUEST"])
        proof = check(api, sha, tag, run, attempt, request_id, now, actor=env.get("GITHUB_TRIGGERING_ACTOR", ""),
                      expected=env["STAGING_EVIDENCE"] if mode == "require" else None)
        if mode == "gate":
            with open(env["GITHUB_OUTPUT"], "a") as out:
                print(f"ready={str(bool(proof)).lower()}\nevidence={proof}", file=out)
        if proof:
            message = f"Verified staging for {tag} at {sha} ({proof})."
        else:
            Path(env["RUNNER_TEMP"], RECEIPT).write_text(str(request_id))
            message = f"Staging pending for {tag} at {sha}. Publication deferred until cloud confirms the smoke."
    else:
        raise ReleaseError("Invalid Driver staging command or source SHA")
    print(f"::notice::{message}")
    with open(env["GITHUB_STEP_SUMMARY"], "a") as summary:
        print(message, file=summary)


if __name__ == "__main__":
    try:
        main()
    except ReleaseError as exc:
        sys.exit(f"::error title=Driver staging::{exc}")
