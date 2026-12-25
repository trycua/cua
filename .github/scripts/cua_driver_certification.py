#!/usr/bin/env python3
"""Verify the full Cua Driver desktop gate before queueing and again at release.

Only the trusted gate's result job records a successful full matrix on main.
A green workflow alone is insufficient: a path-filtered push can skip every
desktop job and still pass. No artifact or mutable status is used as proof.
"""

from __future__ import annotations

import datetime as dt
from collections.abc import Callable, Iterator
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
    ".github/actions/windows-fast-driver/",
)
MAX_AGE = dt.timedelta(days=14)  # lifetime of the hosted desktop evidence
STABLE = re.compile(r"refs/tags/cua-driver-rs-v([0-9]+\.[0-9]+\.[0-9]+)")
PIN_MARKER = ".github/scripts/tag_driver_release.py"


def main_head(api: Api, repo: str) -> str:
    ref = api(f"repos/{repo}/git/ref/heads/main")
    if ref["ref"] != "refs/heads/main" or ref["object"]["type"] != "commit":
        raise Refuse("cannot verify main")
    return commit_sha(ref["object"]["sha"])


def usable_pin(api: Api, repo: str, parent: str, target: str) -> bool:
    """The tested commit must be on main and include the last sync and pinned CD tooling."""
    commit_sha(parent)
    commit_sha(target)
    if parent != target:
        diff = api(f"repos/{repo}/compare/{parent}...{target}")
        if (diff["status"] != "ahead" or diff["behind_by"] != 0 or diff["ahead_by"] <= 0
                or diff["base_commit"]["sha"] != parent or diff["merge_base_commit"]["sha"] != parent):
            return False

    def blob(path: str, sha: str) -> str:
        file = api(f"repos/{repo}/contents/{path}?ref={sha}")
        if file["type"] != "file" or file["path"] != path:
            raise Refuse(f"cannot verify {path} on {sha}")
        return commit_sha(file["sha"])

    try:
        blob(PIN_MARKER, parent)
    except release.NotFound:
        return False
    return parent == target or blob(release.VERSION_FILE, parent) == blob(release.VERSION_FILE, target)


def pinned_parent(api: Api, repo: str, head: str, target: str) -> str:
    parent = release.metadata_parent(api, repo, head)
    if not usable_pin(api, repo, parent, target):
        raise Refuse("release parent is not a usable pin on main")
    return parent


def _local_compare_paths(tested: str, base: str) -> tuple[str, list[str]]:
    """Read the complete forward diff from the local checkout, avoiding API caps."""
    commit_sha(tested)
    commit_sha(base)

    def run_git(*args: str) -> subprocess.CompletedProcess[bytes]:
        try:
            return subprocess.run(["git", *args], capture_output=True, timeout=60)
        except (OSError, subprocess.SubprocessError) as exc:
            raise Refuse(f"local git comparison failed: {exc}") from exc

    for sha in (tested, base):
        if run_git("cat-file", "-e", f"{sha}^{{commit}}").returncode != 0:
            raise Refuse("unverified main history")

    tested_anc = run_git("merge-base", "--is-ancestor", tested, base).returncode
    base_anc = run_git("merge-base", "--is-ancestor", base, tested).returncode
    if tested_anc not in (0, 1) or base_anc not in (0, 1):
        raise Refuse("unverified main history")
    if base_anc == 0 and tested_anc == 1:
        return "newer", []
    if not (tested_anc == 0 and base_anc == 1):
        raise Refuse("unverified main history")

    res = run_git("diff", "--no-renames", "--name-only", "-z", f"{tested}..{base}", "--")
    if res.returncode != 0:
        raise Refuse("incomplete main comparison")
    if not res.stdout:
        tested_tree = run_git("rev-parse", f"{tested}^{{tree}}")
        base_tree = run_git("rev-parse", f"{base}^{{tree}}")
        tested_tree_sha = tested_tree.stdout.strip()
        if (tested_tree.returncode != 0 or base_tree.returncode != 0
                or not tested_tree_sha or tested_tree_sha != base_tree.stdout.strip()):
            raise Refuse("incomplete main comparison")
        return "ahead", []
    if not res.stdout.endswith(b"\0"):
        raise Refuse("incomplete main comparison")
    try:
        paths = [entry.decode("utf-8") for entry in res.stdout[:-1].split(b"\0")]
    except UnicodeDecodeError as exc:
        raise Refuse("unverified file change on main") from exc
    if not all(paths):
        raise Refuse("missing filename in main comparison")
    return "ahead", paths


def compare_inputs(api: Api, repo: str, tested: str, base: str, *,
                   for_push: bool = False, checkout: bool = False) -> str:
    """Check a complete forward diff for push selection or conflicting gate evidence."""
    if tested == base:
        return "same"
    if checkout:
        relation, paths = _local_compare_paths(tested, base)
        if relation == "newer":
            return "newer"
    else:
        diff = api(f"repos/{repo}/compare/{tested}...{base}")
        if (diff["status"] == "behind" and diff["merge_base_commit"]["sha"] == base
                and diff["base_commit"]["sha"] == tested and diff["behind_by"] > 0 and diff["ahead_by"] == 0):
            return "newer"
        if (diff["status"] != "ahead" or diff["base_commit"]["sha"] != tested
                or diff["merge_base_commit"]["sha"] != tested
                or not diff["commits"] or diff["commits"][-1]["sha"] != base or diff["behind_by"] != 0
                or type(diff["total_commits"]) is not int or diff["total_commits"] != len(diff["commits"])
                or diff["ahead_by"] != diff["total_commits"]):
            raise Refuse("unverified main history")
        files = diff["files"]
        if not isinstance(files, list) or not 0 < len(files) < release.MAX_FILES:
            raise Refuse("incomplete main comparison")
        paths = []
        for entry in files:
            # An unreadable diff cannot establish that a newer failure was
            # unrelated. A rename outside the inputs leaves them identical.
            if entry.get("status") == "renamed":
                if for_push:
                    return "changed"  # keep the existing conservative push selection
                paths.append(entry.get("previous_filename"))
            elif entry.get("status") not in ("added", "modified", "removed") or entry.get("previous_filename"):
                raise Refuse("unverified file change on main")
            paths.append(entry.get("filename"))
        if not all(isinstance(path, str) and path for path in paths):
            raise Refuse("missing filename in main comparison")
    for path in paths:
        # Never ignore an arbitrary Cargo.lock or Cargo.toml change on main.
        # RELEASE_FILES is an exception only for the verified release delta.
        if gated(path) or path == release.VERSION_FILE or path.startswith(DESKTOP_ACTIONS):
            return "changed"
        # Compare the broader Driver and CI trees for conflicting evidence.
        if (not for_push and path.startswith(("libs/cua-driver/", "scripts/ci/"))
                and not path.endswith((".md", ".mdx", "/CHANGELOG"))):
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


def same_inputs(api: Api, repo: str, base: str, tested: str, *, checkout: bool = False) -> bool:
    # A failed run can be on either side of the pin (e.g. a manual rerun).
    # GitHub only returns the file delta for the forward comparison.
    inputs = compare_inputs(api, repo, base, tested, checkout=checkout)
    if inputs == "newer":
        inputs = compare_inputs(api, repo, tested, base, checkout=checkout)
        if inputs == "newer":
            raise Refuse("inconsistent gate history")
    return inputs == "same"


def certified_run(api: Api, repo: str, now: dt.datetime, *, pin: str | None = None,
                  eligible: Callable[[str], bool] | None = None, checkout: bool = False) -> dict | None:
    """Select a full pass on the exact pin, or the newest usable pin for a new PR."""
    newer = []
    for run in main_runs(api, repo, now):
        tested = run["head_sha"]
        if run["status"] != "completed" or run["conclusion"] != "success":
            if pin is None or same_inputs(api, repo, pin, tested, checkout=checkout):
                if pin is not None and not pending_or_cancelled(run):
                    raise Refuse(f"full gate {run['conclusion'] or run['status']} at {run['html_url']}")
                newer.append(run)
            continue
        if (pin is not None and tested != pin) or (eligible and not eligible(tested)):
            continue
        if not full_matrix(api, repo, run):
            continue
        # Only a failure on identical inputs invalidates this pass. A later
        # driver change stays on main for the next release, even if it is red.
        relevant = [
            r for r in newer
            if pin is not None or same_inputs(api, repo, tested, r["head_sha"], checkout=checkout)
        ]
        if any(not pending_or_cancelled(r) for r in relevant):
            continue
        for pending in relevant:
            if not pending_or_cancelled(current_attempt(api, repo, pending)):
                raise Refuse(f"gate changed while verifying earlier evidence at {pending['html_url']}")
        return run
    if pin is not None and newer:
        # Returning None would tell auto-merge to dispatch another run.
        latest = newer[0]
        raise Refuse(f"full gate {latest['conclusion'] or latest['status']} at {latest['html_url']}")
    return None


def newest_certified(api: Api, repo: str, target: str, now: dt.datetime, *, checkout: bool = False) -> str | None:
    commit_sha(target)

    def eligible(sha: str) -> bool:
        if not checkout:
            return usable_pin(api, repo, sha, target)
        # Preparation has full history. Filter old versions and pre-rollout
        # runs locally before spending API calls on their job lists.
        return all(subprocess.run(["git", *args], capture_output=True).returncode == 0 for args in (
            ("merge-base", "--is-ancestor", sha, target),
            ("cat-file", "-e", f"{sha}:{PIN_MARKER}"),
            ("diff", "--quiet", sha, target, "--", release.VERSION_FILE),
        ))

    run = certified_run(api, repo, now, eligible=eligible, checkout=checkout)
    return run["head_sha"] if run else None


def find(api: Api, repo: str, base: str, now: dt.datetime) -> str | None:
    """Cite a verified pass on C itself. An earlier ancestor cannot stand in for C."""
    run = certified_run(api, repo, now, pin=commit_sha(base))
    if run is None:
        return None
    return f"[Full gate {run['id']}]({run['html_url']}) attempt {run['run_attempt']} on main `{base}`."


def release_parent(api: Api, repo: str, env: dict) -> str:
    """Check the actual tagged PR head, independently of auto-merge and the queue."""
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
    parent = release.local_metadata_parent(head, "origin/main")
    release.merged_release_head(api, repo, head)
    return parent


def main(mode: str) -> None:
    env = dict(os.environ)
    repo = env["GITHUB_REPOSITORY"]
    api = release.gh_api
    if mode == "push":
        print(push_skip(api, repo, env, dt.datetime.now(dt.timezone.utc)))
        return
    if mode == "newest":
        pin = newest_certified(api, repo, env["MAIN_SHA"], dt.datetime.now(dt.timezone.utc), checkout=True)
        print(pin or "")
        return
    if mode == "queue":
        pr = release.queued_release_pr(env, api, repo)
        head = commit_sha(pr["head"]["sha"])
        base = pinned_parent(api, repo, head, env["QUEUE_BASE"])
    elif mode == "tag":
        base = release_parent(api, repo, env)
    else:
        raise Refuse("unknown certification request")
    evidence = find(api, repo, base, dt.datetime.now(dt.timezone.utc))
    if not evidence:
        raise Refuse("no current full main certification")
    if mode == "queue":
        # The changelog preflight must use this same immutable PR head.
        with Path(env["GITHUB_OUTPUT"]).open("a") as output:
            print(f"release_head={head}", file=output)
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
