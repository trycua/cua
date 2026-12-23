#!/usr/bin/env python3
"""Identify a metadata-only cua-driver-rs Release Please change for CI and desktop E2E.

A cua-driver-rs Release Please PR only bumps versions, changelogs and lockfiles.
The merge queue requires a full green certification on main before tagging.
CD independently checks the release commit and that certification, falling
back to every desktop lane on the exact tag when either cannot be verified.
ci-driver-release-pr.yml uses the same checks on pull requests to avoid
unrelated builds triggered by workspace manifests and lockfiles.

The skip is granted only when every check below passes; anything else, an API
error or an answer that cannot be read in full included, runs the lanes:

  provenance  the PR was opened by the release bot from this repository's exact
              cua-driver-rs release branch into main, is not a draft, carries no
              `e2e-gate` or hold label and carries `autorelease: pending`
              (`autorelease: tagged` is also accepted after merge).
  scope       every changed file is one of the release files Release Please and
              release-please.yml write for cua-driver-rs (RELEASE_FILES), and
              the version file is among them. The list must be complete: empty,
              300 files or more, or a count that disagrees with the API, runs.
  identity    pull_request: the PR head is the commit being gated.
              merge_group: the queue ref names exactly one PR and the queue
              commit is one commit on top of main.
              push: the push is one commit, and exactly one PR is associated
              with it, merged into main with that commit as its merge commit.

Reads the event from the environment the decide step sets (EVENT, REPO,
PR_NUMBER, PR_HEAD_SHA, QUEUE_REF, QUEUE_BASE, QUEUE_HEAD, PUSH_BEFORE,
PUSH_AFTER) and prints one line: `skip: <reason>` or `run: <reason>`. Only
an exact `skip:` line lets the workflow skip the lanes.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Callable, Mapping

RELEASE_BOT = "cua-release-bot[bot]"
RELEASE_BRANCH = "release-please--branches--main--components--cua-driver-rs"
BASE_BRANCH = "main"
GATE_LABEL = "e2e-gate"
PENDING = "autorelease: pending"
TAGGED = "autorelease: tagged"
HOLD_LABELS = ("release-hold", "hold")
VERSION_FILE = "libs/cua-driver/rust/VERSION"

# What a cua-driver-rs release changes, and nothing else. Release Please writes
# the manifest, the version file, the changelog and the `extra-files` of the
# `libs/cua-driver` package in release-please-config.json; release-please.yml
# then synchronizes the driver workspace lockfile and the cua-spacesd lockfiles
# that lock the driver crates by path. test_cua_driver_e2e_quick_lane.py keeps
# this list equal to what those two files declare.
RELEASE_FILES = frozenset({
    ".release-please-manifest.json",
    "libs/cua-driver/rust/VERSION",
    "libs/cua-driver/rust/CHANGELOG.md",
    "libs/cua-driver/rust/Cargo.toml",
    "libs/cua-driver/rust/Cargo.lock",
    "libs/cua-driver/rust/Skills/cua-driver/SKILL.md",
    "libs/cua-driver/python/pyproject.toml",
    "libs/cua-driver/python/src/cua_driver/__init__.py",
    "libs/cua-driver/typescript/package.json",
    "libs/cua-driver/typescript/package-lock.json",
    "libs/cua-spacesd/Cargo.lock",
    "libs/cua-spacesd/tests/spaces-e2e/Cargo.lock",
    "libs/cua-spacesd/tests/teleport-e2e/Cargo.lock",
})

# The compare API lists at most 300 files; treat that many as a cut-off list.
MAX_FILES = 300
PAGE = 100
QUEUE_REF = re.compile(r"^refs/heads/gh-readonly-queue/main/pr-([0-9]+)-[0-9a-f]+$")

Api = Callable[[str], object]


class Refuse(Exception):
    """The change does not qualify for the skip; the message says why."""


class NotFound(Refuse):
    """A requested file or ref is missing."""


def commit_sha(value: object) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{40}", value) or value == "0" * 40:
        raise Refuse("expected a full commit SHA")
    return value


def gh_api(path: str, *, token: str | None = None) -> object:
    """GET one REST path with the gh CLI and parse the JSON body."""
    try:
        env = dict(os.environ, GH_TOKEN=token) if token else None
        res = subprocess.run(["gh", "api", path], capture_output=True, text=True, timeout=120, env=env)
    except (OSError, subprocess.SubprocessError) as exc:
        raise Refuse(f"GitHub API call failed ({path}): {exc}") from exc
    if res.returncode != 0:
        if "HTTP 404" in res.stderr:
            raise NotFound(f"GitHub API could not find {path}")
        raise Refuse(f"GitHub API call failed ({path}): {res.stderr.strip()[:200]}")
    try:
        return json.loads(res.stdout)
    except json.JSONDecodeError as exc:
        raise Refuse(f"GitHub API returned unreadable JSON ({path})") from exc


def _dict(value: object, what: str) -> dict:
    if not isinstance(value, dict):
        raise Refuse(f"{what} is not an object")
    return value


def _get(obj: object, *keys: str) -> object:
    for key in keys:
        if not isinstance(obj, dict):
            return None
        obj = obj.get(key)
    return obj


def check_provenance(pr: object, repo: str, labels_allowed: frozenset[str]) -> int:
    """Refuse unless `pr` is the release bot's cua-driver-rs release PR into main."""
    pr = _dict(pr, "pull request")
    number = pr.get("number")
    if not isinstance(number, int) or isinstance(number, bool):
        raise Refuse("pull request has no number")
    if _get(pr, "user", "login") != RELEASE_BOT:
        raise Refuse(f"#{number} author is {_get(pr, 'user', 'login')!r}, not {RELEASE_BOT}")
    if _get(pr, "base", "ref") != BASE_BRANCH:
        raise Refuse(f"#{number} base is {_get(pr, 'base', 'ref')!r}, not {BASE_BRANCH}")
    if pr.get("draft") is not False:
        raise Refuse(f"#{number} is a draft or its draft state is unknown")
    if _get(pr, "head", "repo", "full_name") != repo:
        raise Refuse(f"#{number} head repository is {_get(pr, 'head', 'repo', 'full_name')!r}, not {repo}")
    if _get(pr, "head", "ref") != RELEASE_BRANCH:
        raise Refuse(f"#{number} head branch is {_get(pr, 'head', 'ref')!r}, not {RELEASE_BRANCH}")
    labels = pr.get("labels")
    if not isinstance(labels, list) or not all(isinstance(_get(label, "name"), str) for label in labels):
        raise Refuse(f"#{number} labels are unreadable")
    names = {label["name"] for label in labels}
    if names.intersection(HOLD_LABELS):
        raise Refuse(f"#{number} is on hold")
    if GATE_LABEL in names:
        raise Refuse(f"#{number} has the {GATE_LABEL} label")
    if not names & labels_allowed:
        raise Refuse(f"#{number} has none of the labels {sorted(labels_allowed)}")
    return number


def check_scope(files: list[str]) -> None:
    """Refuse unless the full changed-file list is a cua-driver-rs release and nothing else."""
    if not files:
        raise Refuse("changed-file list is empty")
    if len(files) >= MAX_FILES:
        raise Refuse(f"{len(files)} changed files; the list may be cut off")
    if len(files) != len(set(files)):
        raise Refuse("duplicate entries in changed-file list")
    outside = sorted(set(files) - RELEASE_FILES)
    if outside:
        raise Refuse(f"changes a non-release file: {outside[0]}")
    if VERSION_FILE not in files:
        raise Refuse(f"does not bump {VERSION_FILE}")


def _filenames(entries: object, what: str) -> list[str]:
    if not isinstance(entries, list):
        raise Refuse(f"{what} is not a list")
    if any(_get(e, "previous_filename") or _get(e, "status") == "renamed" for e in entries):
        raise Refuse(f"{what} contains a rename")
    names = [_get(e, "filename") for e in entries]
    if not all(isinstance(n, str) and n for n in names):
        raise Refuse(f"{what} has an entry without a filename")
    return names


def pr_files(api: Api, repo: str, number: int, expected: object) -> list[str]:
    """Every file a PR changes, page by page; refuses when the list may be partial."""
    files: list[str] = []
    for page in range(1, MAX_FILES // PAGE + 2):
        batch = _filenames(api(f"repos/{repo}/pulls/{number}/files?per_page={PAGE}&page={page}"), "PR file page")
        files += batch
        if len(batch) < PAGE or len(files) >= MAX_FILES:
            break
    if not isinstance(expected, int) or isinstance(expected, bool) or expected != len(files):
        raise Refuse(f"#{number} lists {len(files)} files but reports {expected!r} changed")
    return files


def compare_one_commit(api: Api, repo: str, base: str, head: str) -> list[str]:
    """The files of a comparison that is exactly one commit ahead of its base."""
    commit_sha(base)
    commit_sha(head)
    cmp = _dict(api(f"repos/{repo}/compare/{base}...{head}"), "comparison")
    commits = cmp.get("commits")
    if (base == head or cmp.get("status") != "ahead"
            or _get(cmp, "base_commit", "sha") != base or _get(cmp, "merge_base_commit", "sha") != base
            or not isinstance(commits, list) or len(commits) != 1 or _get(commits[0], "sha") != head
            or cmp.get("total_commits") != 1 or cmp.get("ahead_by") != 1 or cmp.get("behind_by") != 0):
        raise Refuse(
            f"{base[:12]}...{head[:12]} is not one commit ahead "
            f"(status={cmp.get('status')!r}, commits={cmp.get('total_commits')!r})"
        )
    return _filenames(cmp.get("files"), "comparison files")


def metadata_parent(api: Api, repo: str, head: str) -> str:
    """Read the immutable PR commit, including its complete delta from its only parent."""
    commit = _dict(api(f"repos/{repo}/commits/{commit_sha(head)}"), "release commit")
    parents = commit.get("parents")
    if commit.get("sha") != head or not isinstance(parents, list) or len(parents) != 1:
        raise Refuse("expected exactly one release parent")
    check_scope(_filenames(commit.get("files"), "release commit files"))
    return commit_sha(parents[0]["sha"])


def local_metadata_parent(head: str, target: str, *, cwd: Path = Path(".")) -> str:
    """Verify the same one-commit shape in a full checkout, including ancestry."""
    def git(*args: str) -> str:
        return subprocess.check_output(["git", *args], cwd=cwd, text=True)

    parents = git("rev-list", "--parents", "-n", "1", commit_sha(head)).split()
    if len(parents) != 2 or parents[0] != head:
        raise Refuse("expected exactly one release parent")
    parent = commit_sha(parents[1])
    if subprocess.run(["git", "merge-base", "--is-ancestor", parent, target], cwd=cwd).returncode:
        raise Refuse(f"release parent {parent} is not on {target}")
    files = git("diff", "--no-renames", "--name-only", "-z", parent, head)
    check_scope(files.removesuffix("\0").split("\0"))
    return parent


def merged_release_head(api: Api, repo: str, head: str) -> int:
    """CD builds the merged PR's original head. Its squash on main has another SHA."""
    pulls = api(f"repos/{repo}/commits/{commit_sha(head)}/pulls")
    if not isinstance(pulls, list) or len(pulls) != 1 or type(_get(pulls[0], "number")) is not int:
        raise Refuse(f"cannot identify one release PR for head {head}")
    number = pulls[0]["number"]
    pr = _dict(api(f"repos/{repo}/pulls/{number}"), "pull request")
    if (check_provenance(pr, repo, frozenset({PENDING, TAGGED})) != number
            or pr.get("merged") is not True or pr.get("state") != "closed"
            or _get(pr, "head", "sha") != head):
        raise Refuse(f"#{number} is not a merged release with head {head}")
    return number


def merged_release_pr(api: Api, repo: str, after: str) -> int:
    """Verify the unique Release Please PR merged at this exact commit."""
    pulls = api(f"repos/{repo}/commits/{after}/pulls")
    if not isinstance(pulls, list) or len(pulls) != 1:
        count = len(pulls) if isinstance(pulls, list) else "unreadable"
        raise Refuse(f"{after[:12]} is associated with {count} pull requests, not exactly one")
    number = _get(pulls[0], "number")
    if not isinstance(number, int) or isinstance(number, bool):
        raise Refuse("associated pull request has no number")
    pr = _dict(api(f"repos/{repo}/pulls/{number}"), "pull request")
    check_provenance(pr, repo, frozenset({PENDING, TAGGED}))
    if pr.get("number") != number or pr.get("merged") is not True or pr.get("state") != "closed":
        raise Refuse(f"#{number} is not merged")
    if pr.get("merge_commit_sha") != after:
        raise Refuse(f"#{number} merge commit is {pr.get('merge_commit_sha')!r}, not {after}")
    return number


def queued_release_pr(env: Mapping[str, str], api: Api, repo: str) -> dict:
    """Verify the queue delta as well as the PR the queue ref identifies."""
    m = QUEUE_REF.fullmatch(env.get("QUEUE_REF", ""))
    if not m:
        raise Refuse(f"queue ref {env.get('QUEUE_REF', '')!r} does not name one PR queued into main")
    number = int(m.group(1))
    files = compare_one_commit(api, repo, env.get("QUEUE_BASE", ""), env.get("QUEUE_HEAD", ""))
    pr = _dict(api(f"repos/{repo}/pulls/{number}"), "pull request")
    check_provenance(pr, repo, frozenset({PENDING}))
    if pr.get("number") != number or pr.get("state") != "open":
        raise Refuse(f"#{number} is not the open queued pull request")
    check_scope(files)
    return pr


def decide(env: Mapping[str, str], api: Api = gh_api) -> str:
    """Return the reason the lanes may be skipped; raise Refuse otherwise."""
    event = env.get("EVENT", "")
    repo = env.get("REPO", "")
    if not re.match(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$", repo):
        raise Refuse(f"repository {repo!r} is unusable")

    if event == "pull_request":
        number = env.get("PR_NUMBER", "")
        if not number.isdigit():
            raise Refuse(f"PR number {number!r} is unusable")
        head_sha = env.get("PR_HEAD_SHA", "")

        def read_head() -> dict:
            pr = _dict(api(f"repos/{repo}/pulls/{number}"), "pull request")
            check_provenance(pr, repo, frozenset({PENDING}))
            if pr.get("number") != int(number) or pr.get("state") != "open":
                raise Refuse(f"#{number} is not the open pull request")
            if not head_sha or _get(pr, "head", "sha") != head_sha:
                raise Refuse(f"#{number} head moved past the commit being gated")
            return pr

        # /files follows the live PR. A Release Please refresh with the same
        # number of files must not authorize a skip for the previous head.
        before = read_head()
        check_scope(pr_files(api, repo, int(number), before.get("changed_files")))
        after = read_head()
        if (before.get("changed_files") != after.get("changed_files")
                or _get(before, "base", "sha") != _get(after, "base", "sha")):
            raise Refuse(f"#{number} changed while reading files")
        return f"cua-driver-rs release PR #{number} changes only release metadata"

    if event == "merge_group":
        number = queued_release_pr(env, api, repo)["number"]
        return f"cua-driver-rs release PR #{number} in the merge queue"

    if event == "push":
        after = env.get("PUSH_AFTER", "")
        files = compare_one_commit(api, repo, env.get("PUSH_BEFORE", ""), after)
        number = merged_release_pr(api, repo, after)
        check_scope(files)
        return f"cua-driver-rs release commit of #{number}"

    raise Refuse(f"event {event!r} never skips")


def main() -> int:
    try:
        print(f"skip: {decide(os.environ)}")
    except Refuse as exc:
        print(f"run: {exc}")
    except Exception as exc:  # noqa: BLE001 - any surprise runs the lanes
        print(f"run: release check failed ({type(exc).__name__}: {exc})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
