#!/usr/bin/env python3
"""Verify the full Cua Driver desktop gate before queueing and again at release.

Only the trusted gate's result job records a successful full matrix on main.
A green workflow alone is insufficient: a path-filtered push can skip every
desktop job and still pass. No artifact or mutable status is used as proof.
"""

from __future__ import annotations

import datetime as dt
from collections.abc import Iterator
import os
from pathlib import Path
import re
import subprocess
import sys

import cua_driver_release_pr_skip as release
from cua_driver_e2e_gate_paths import gated
from cua_driver_release_pr_skip import Api, Refuse, commit_sha

WORKFLOW = "e2e-cua-driver-release-gate.yml"
FULL_STEP = "Certify full desktop matrix on main"
# Local actions used by the desktop lanes. Keep these in the gate's push paths too.
DESKTOP_ACTIONS = (
    ".github/actions/apt-install/",
    ".github/actions/download-fresh-artifact/",
    ".github/actions/rust-cache/",
    ".github/actions/rust-cache-save/",
)
MAX_AGE = dt.timedelta(days=14)  # lifetime of the hosted desktop evidence
STABLE = re.compile(r"refs/tags/cua-driver-rs-v([0-9]+\.[0-9]+\.[0-9]+)")


def require_main(api: Api, repo: str, base: str) -> None:
    ref = api(f"repos/{repo}/git/ref/heads/main")
    if ref["ref"] != "refs/heads/main" or ref["object"]["type"] != "commit":
        raise Refuse("cannot verify main")
    if ref["object"]["sha"] != commit_sha(base):
        raise Refuse("main moved during certification")


def compare_inputs(api: Api, repo: str, tested: str, base: str, *, for_push: bool = False) -> str:
    """Check a complete forward diff. Release reuse is stricter than push selection."""
    if tested == base:
        return "same"
    diff = api(f"repos/{repo}/compare/{tested}...{base}")
    if (diff["status"] == "behind" and diff["merge_base_commit"]["sha"] == base
            and diff["base_commit"]["sha"] == tested and diff["behind_by"] > 0 and diff["ahead_by"] == 0):
        return "newer"  # never use a run *after* a rebuilt tag
    if (diff["status"] != "ahead" or diff["base_commit"]["sha"] != tested
            or diff["merge_base_commit"]["sha"] != tested
            or not diff["commits"] or diff["commits"][-1]["sha"] != base or diff["behind_by"] != 0
            or type(diff["total_commits"]) is not int or diff["total_commits"] != len(diff["commits"])
            or diff["ahead_by"] != diff["total_commits"]):
        raise Refuse("unverified main history")
    files = diff["files"]
    if not isinstance(files, list) or not 0 < len(files) < release.MAX_FILES:
        raise Refuse("incomplete main comparison")
    for entry in files:
        # Never ignore an arbitrary Cargo.lock or Cargo.toml change on main.
        # RELEASE_FILES is an exception only for the verified release delta.
        if entry["status"] not in ("added", "modified", "removed") or entry.get("previous_filename"):
            return "changed"
        path = entry["filename"]
        if not path or gated(path) or path == release.VERSION_FILE or path.startswith(DESKTOP_ACTIONS):
            return "changed"
        # The push trigger includes documentation and other unrelated files.
        # Preserve its narrow selection without weakening release certification.
        if not for_push and path.startswith(("libs/cua-driver/", "scripts/ci/")):
            return "changed"
    return "same"


def current_attempt(api: Api, repo: str, run: dict) -> dict:
    current = api(f"repos/{repo}/actions/runs/{run['id']}")
    if any(current[k] != run[k] for k in ("id", "head_sha", "run_attempt")):
        raise Refuse("gate changed while verifying the run attempt")
    return current


def result_steps(api: Api, repo: str, run: dict) -> list[dict]:
    """Read the unique successful result of this run attempt, including on a PR."""
    jobs = api(f"repos/{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}/jobs?per_page=100")
    if (not isinstance(jobs["jobs"], list) or type(jobs["total_count"]) is not int
            or jobs["total_count"] != len(jobs["jobs"])):
        raise Refuse("incomplete gate job list")
    if any(j["status"] != "completed" or j["conclusion"] not in ("success", "skipped") for j in jobs["jobs"]):
        raise Refuse("gate has unsuccessful or unfinished jobs")
    results = [j for j in jobs["jobs"] if j["name"] == "E2E gate / result"]
    if len(results) != 1:
        raise Refuse("missing or ambiguous gate result")
    result = results[0]
    if (result["run_id"] != run["id"] or result["run_attempt"] != run["run_attempt"]
            or result["head_sha"] != run["head_sha"] or result["head_branch"] != run["head_branch"]
            or result["status"] != "completed" or result["conclusion"] != "success"):
        raise Refuse("gate result does not certify this run attempt")
    # A rerun can start between the workflow list and the attempt-specific
    # job request. The old attempt's successful jobs remain readable.
    current = current_attempt(api, repo, run)
    if any(current[k] != run[k] for k in ("status", "conclusion")):
        raise Refuse("gate changed while verifying the run attempt")
    return result["steps"]


def full_matrix(api: Api, repo: str, run: dict) -> bool:
    """A successful, explicitly certified main matrix is the only release evidence."""
    if run["event"] not in ("push", "schedule", "workflow_dispatch") or run["head_branch"] != "main":
        raise Refuse("not a main gate run")
    steps = [s for s in result_steps(api, repo, run) if s["name"] in ("Evaluate lanes", FULL_STEP)]
    if ([s["name"] for s in steps] != ["Evaluate lanes", FULL_STEP]
            or any(s["status"] != "completed" for s in steps) or steps[0]["conclusion"] != "success"):
        raise Refuse("missing full-matrix verdict")
    if steps[1]["conclusion"] == "skipped" and run["event"] == "push":
        return False
    if steps[1]["conclusion"] != "success":
        raise Refuse("full matrix did not succeed")
    return True


def gate_runs(api: Api, repo: str, query: str) -> list[dict]:
    page = api(f"repos/{repo}/actions/workflows/{WORKFLOW}/runs?{query}&per_page=100")
    runs = page["workflow_runs"]
    if (not isinstance(runs, list) or type(page["total_count"]) is not int
            or len(runs) != min(100, page["total_count"])):
        raise Refuse("incomplete release gate run list")
    if (any(type(run["id"]) is not int or run["id"] <= 0 for run in runs)
            or len({run["id"] for run in runs}) != len(runs)):
        raise Refuse("ambiguous release gate run IDs")
    return sorted(runs, key=lambda r: r["id"], reverse=True)


def main_runs(api: Api, repo: str, now: dt.datetime) -> Iterator[dict]:
    for run in gate_runs(api, repo, "branch=main"):
        if run["event"] not in ("push", "schedule", "workflow_dispatch"):
            continue
        if (run["path"] != f".github/workflows/{WORKFLOW}" or run["head_branch"] != "main"
                or run["repository"]["full_name"] != repo or run["head_repository"]["full_name"] != repo
                or type(run["run_attempt"]) is not int or run["run_attempt"] <= 0):
            raise Refuse("untrusted gate run")
        created = dt.datetime.fromisoformat(run["created_at"].replace("Z", "+00:00"))
        if created > now:
            raise Refuse("gate run is in the future")
        if now - created >= MAX_AGE:
            break
        commit_sha(run["head_sha"])
        if run["html_url"] != f"https://github.com/{repo}/actions/runs/{run['id']}":
            raise Refuse("unexpected gate URL")
        yield run


def push_skip(api: Api, repo: str, env: dict, now: dt.datetime) -> str:
    """Only plan work here. Never use this lookback to authorize a release."""
    before = commit_sha(env["PUSH_BEFORE"])
    after = commit_sha(env["PUSH_AFTER"])
    run_id = int(env["GITHUB_RUN_ID"])
    for run in main_runs(api, repo, now):
        # Pending pushes can supersede each other. Neither a cancelled push
        # nor a green no-op advances the last tested point on main.
        if run["id"] >= run_id or run["status"] != "completed" or run["conclusion"] != "success":
            continue
        if not full_matrix(api, repo, run):
            continue
        tested = run["head_sha"]
        inputs = compare_inputs(api, repo, tested, after, for_push=True)
        if inputs == "newer":
            raise Refuse("full gate is ahead of this push")
        if inputs == "same":
            return f"no changed desktop inputs since full gate {run['id']} on {tested}"
        # Only the last verified metadata commit can be excluded. An
        # untested driver change leading up to it still needs a full run.
        reason = release.decide(env, api)
        if compare_inputs(api, repo, tested, before, for_push=True) == "same":
            return reason
        raise Refuse("uncertified changes before the release commit")
    raise Refuse("no recent full main certification")


def pending_or_cancelled(run: dict) -> bool:
    if run["status"] == "completed":
        return run["conclusion"] == "cancelled"
    return run["status"] in ("requested", "queued", "pending", "waiting", "in_progress") and run["conclusion"] is None


def find(api: Api, repo: str, base: str, now: dt.datetime) -> str | None:
    """Cite a verified pass, return None to request a missing gate, or refuse to proceed."""
    commit_sha(base)
    deferred = []
    for run in main_runs(api, repo, now):
        tested = run["head_sha"]
        inputs = compare_inputs(api, repo, tested, base)
        if inputs == "newer":
            continue
        if inputs != "same":
            # This run predates a change to the gated tree. Stop here rather
            # than walking every older (and equally stale) run on main.
            break
        url = run["html_url"]
        if pending_or_cancelled(run):
            deferred.append(run)
            continue
        if run["status"] != "completed" or run["conclusion"] != "success":
            raise Refuse(f"full gate {run['conclusion'] or run['status']} at {url}")
        if full_matrix(api, repo, run):
            # A pending run may have turned red while we checked the older pass.
            for newer in deferred:
                if not pending_or_cancelled(current_attempt(api, repo, newer)):
                    raise Refuse(f"gate changed while verifying earlier evidence at {newer['html_url']}")
            return f"[Full gate {run['id']}]({url}) attempt {run['run_attempt']} on `{tested}` covers main `{base}`."
    if deferred:
        # Returning None would tell auto-merge to dispatch another run.
        newest = deferred[0]
        raise Refuse(f"full gate {newest['conclusion'] or newest['status']} at {newest['html_url']}")
    return None


def release_parent(api: Api, repo: str, env: dict) -> str:
    """Check the actual tagged squash commit, independently of auto-merge and the queue."""
    ref = env["RELEASE_REF"]
    match = STABLE.fullmatch(ref)
    if not match:
        raise Refuse("not a stable driver tag")
    tag = ref.removeprefix("refs/tags/")
    head = commit_sha(env["CERTIFIED_SHA"])
    if env["GITHUB_EVENT_NAME"] == "push":
        if env["GITHUB_ACTOR"] != release.RELEASE_BOT or env["GITHUB_REF"] != ref or env["GITHUB_SHA"] != head:
            raise Refuse("not a Release Please tag push")
    elif env["GITHUB_EVENT_NAME"] == "workflow_dispatch" and env["GITHUB_REF"] == "refs/heads/main":
        # The rebuild guard has already checked the tag and draft. Only the
        # original bot's draft for this commit qualifies for reuse.
        drafts = [r for r in api(f"repos/{repo}/releases?per_page=100") if r["tag_name"] == tag]
        if (len(drafts) != 1 or drafts[0]["draft"] is not True
                or drafts[0]["author"]["login"] != release.RELEASE_BOT or drafts[0]["target_commitish"] != head):
            raise Refuse("no matching Release Please draft")
    else:
        raise Refuse("not a stable release or rebuild")

    def git(*args: str) -> str:
        return subprocess.check_output(["git", *args], text=True)

    if git("rev-parse", "HEAD", f"{ref}^{{commit}}").splitlines() != [head, head]:
        raise Refuse("tag or checkout differs from the candidate")
    if git("show", f"{head}:{release.VERSION_FILE}").strip() != match[1]:
        raise Refuse("tag does not match the released version")
    commit, parent = git("rev-list", "--parents", "-n", "1", head).split()
    if commit != head:
        raise Refuse("unexpected release commit")
    files = git("diff", "--no-renames", "--name-only", "-z", commit_sha(parent), head)
    release.check_scope(files.removesuffix("\0").split("\0"))
    release.merged_release_pr(api, repo, head)
    return parent


def main(mode: str) -> None:
    env = dict(os.environ)
    repo = env["GITHUB_REPOSITORY"]
    api = release.gh_api
    if mode == "push":
        print(push_skip(api, repo, env, dt.datetime.now(dt.timezone.utc)))
        return
    if mode == "queue":
        release.decide(dict(env, EVENT="merge_group", REPO=repo), api)
        base = commit_sha(env["QUEUE_BASE"])
    elif mode == "tag":
        base = release_parent(api, repo, env)
    else:
        raise Refuse("unknown certification request")
    evidence = find(api, repo, base, dt.datetime.now(dt.timezone.utc))
    if not evidence:
        raise Refuse("no current full main certification")
    if mode == "queue":
        require_main(api, repo, base)
    else:
        evidence = f"Reusing desktop evidence for `{env['RELEASE_REF']}` at `{env['CERTIFIED_SHA']}`. {evidence}"
    print(evidence)
    with Path(env["GITHUB_STEP_SUMMARY"]).open("a") as summary:
        print(evidence, file=summary)
    if mode == "tag":
        with Path(env["GITHUB_OUTPUT"]).open("a") as output:
            print("certified=true", file=output)


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except Exception as exc:
        sys.exit(f"Cannot reuse the Cua Driver release gate: {exc}")
