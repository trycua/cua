"""Decide whether ci-gate may accept a CI: Quick run as the sign-off of a Cua Spaces bundled cua PR.

Every pull request from a branch of this repository needs a `local-ci` commit status, set
on our Mac runner or with `bin/ci --quick --signoff`. One automated pull request is opened by
release-spaces-bundle-cua.yml when `libs/cua/VERSION` advances on `main`: it records the new
version in `apps/cua-spaces-macos/BUNDLED_CUA_VERSION` on a branch named
`chore/cua-spaces-bundle-cua-<x.y.z>`. Nobody signs it off on a Mac, so ci-gate accepts a
successful CI: Quick run (`bin/ci --quick` in GitHub Actions, the same sign-off a fork gets)
for it instead.

That exception holds only when every check below passes. ci-gate runs this file from the
base commit (never from the pull request), so a pull request cannot change these rules.

- the head branch matches `chore/cua-spaces-bundle-cua-<x.y.z>` in this repository,
  the base is `main`
- the pull request was opened by the release App (`cua-release-bot[bot]`, a Bot account)
- it is open and not a draft
- pull_request event: its head is the exact commit being gated (`--head-sha`)
- merge_group event: the queue ref is main's queue ref for this pull request
- it changes only `apps/cua-spaces-macos/BUNDLED_CUA_VERSION`, with status `modified`
  (no `previous_filename`, rename, copy, add or delete), and the full file list was read:
  its length equals the pull request's `changed_files`

Prints `spaces-bundle-cua` when every check passes, otherwise `local`, with the reason on
stderr. Any error (API, JSON, a missing field) prints `local`: the strict sign-off, never a
looser one.

    ci_gate_spaces_bundle_cua.py --repository OWNER/REPO --pr N --pr-json FILE
                                 [--head-sha SHA] [--queue-ref REF]
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import time
from typing import Callable

BRANCH_RE = re.compile(r"^chore/cua-spaces-bundle-cua-(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)$")
BASE = "main"
OPENER = "cua-release-bot[bot]"
MARKER = "apps/cua-spaces-macos/BUNDLED_CUA_VERSION"
ALLOWED = frozenset({MARKER})
QUEUE_REF = re.compile(r"refs/heads/gh-readonly-queue/main/pr-(?P<pr>[0-9]+)-[0-9a-f]+")
SHA = re.compile(r"[0-9a-f]{40}")
PER_PAGE = 100
MAX_PAGES = 3  # the allowlist has one file; a longer listing is refused, not read

ACCEPT = "spaces-bundle-cua"
REFUSE = "local"


class Refused(Exception):
    pass


def check_pull_request(pr: object, *, repository: str, number: int, head_sha: str, queue_ref: str) -> None:
    """Raise Refused unless the pull request payload qualifies."""
    if not isinstance(repository, str) or not repository:
        raise Refused("no repository was given")
    if not isinstance(pr, dict):
        raise Refused("the pull request payload is not an object")
    pr_number = pr.get("number")
    if isinstance(pr_number, bool) or pr_number != number:
        raise Refused(f"the payload is for pull request {pr_number!r}, not #{number}")
    head = pr.get("head")
    base = pr.get("base")
    if not isinstance(head, dict):
        raise Refused("the pull request head is missing")
    if not isinstance(base, dict):
        raise Refused("the pull request base is missing")
    head_repo = head.get("repo")
    if not isinstance(head_repo, dict) or head_repo.get("full_name") != repository:
        raise Refused("the head branch is not a branch of this repository")
    head_ref = head.get("ref")
    if not isinstance(head_ref, str) or BRANCH_RE.fullmatch(head_ref) is None:
        raise Refused(f"the head branch {head_ref!r} is not a Cua Spaces bundled cua branch")
    if base.get("ref") != BASE:
        raise Refused(f"the base branch is {base.get('ref')!r}, not {BASE}")
    base_repo = base.get("repo")
    if not isinstance(base_repo, dict) or base_repo.get("full_name") != repository:
        raise Refused("the base branch is not in this repository")
    user = pr.get("user")
    login = user.get("login") if isinstance(user, dict) else None
    if not isinstance(user, dict) or login != OPENER or user.get("type") != "Bot":
        raise Refused(f"opened by {login!r}, not {OPENER}")
    if pr.get("state") != "open":
        raise Refused(f"the pull request is {pr.get('state')!r}, not open")
    if pr.get("draft") is not False:
        raise Refused("the pull request is a draft")
    if queue_ref:
        match = QUEUE_REF.fullmatch(queue_ref)
        if match is None or int(match["pr"]) != number:
            raise Refused(f"{queue_ref!r} is not main's merge queue ref for #{number}")
    else:
        if not isinstance(head_sha, str) or not SHA.fullmatch(head_sha):
            raise Refused("no head commit to gate was given")
        if head.get("sha") != head_sha:
            raise Refused("the pull request head moved away from the commit being gated")


def check_files(files: list, changed_files: object) -> None:
    """Raise Refused unless the listing is complete and matches the exact allowlist."""
    if not isinstance(changed_files, int) or isinstance(changed_files, bool):
        raise Refused("the pull request has no changed_files count")
    if not files:
        raise Refused("the pull request changes no files")
    if len(files) != changed_files:
        raise Refused(f"read {len(files)} files, the pull request reports {changed_files}")
    names: set[str] = set()
    for entry in files:
        if not isinstance(entry, dict):
            raise Refused("a file entry is not an object")
        name = entry.get("filename")
        if entry.get("status") != "modified":
            raise Refused(f"{name!r} is {entry.get('status')!r}; only modified files are allowed")
        if "previous_filename" in entry:
            raise Refused(f"{name!r} carries previous_filename; only in-place modifications are allowed")
        if not isinstance(name, str) or name not in ALLOWED:
            raise Refused(f"{name!r} is not owned by the Cua Spaces bundled cua workflow")
        names.add(name)
    if len(names) != len(files):
        raise Refused("the file listing repeats a file")
    if names != ALLOWED:
        missing = sorted(ALLOWED - names)
        raise Refused(f"missing required bundled cua file(s): {', '.join(missing)}")


Fetch = Callable[[str], object]


def list_files(fetch: Fetch, repository: str, number: int) -> list:
    files: list = []
    for page in range(1, MAX_PAGES + 1):
        batch = fetch(f"repos/{repository}/pulls/{number}/files?per_page={PER_PAGE}&page={page}")
        if not isinstance(batch, list):
            raise Refused("the files listing is not a list")
        files.extend(batch)
        if len(batch) < PER_PAGE:
            return files
    raise Refused(f"the pull request changes {MAX_PAGES * PER_PAGE} files or more")


def decide(pr: object, fetch: Fetch, *, repository: str, number: int, head_sha: str, queue_ref: str) -> tuple[str, str]:
    try:
        check_pull_request(pr, repository=repository, number=number, head_sha=head_sha, queue_ref=queue_ref)
        assert isinstance(pr, dict)
        check_files(list_files(fetch, repository, number), pr.get("changed_files"))
    except Refused as why:
        return REFUSE, str(why)
    except Exception as error:  # noqa: BLE001 - every error means the strict sign-off
        return REFUSE, f"error: {type(error).__name__}: {error}"
    return ACCEPT, "automated Cua Spaces bundled cua version pull request"


def gh_fetch(path: str) -> object:
    last = ""
    for attempt in range(3):
        done = subprocess.run(["gh", "api", path], capture_output=True, text=True, timeout=60)
        if done.returncode == 0:
            return json.loads(done.stdout)
        last = done.stderr.strip()
        if attempt < 2:
            time.sleep(10)
    raise Refused(f"gh api {path} failed: {last}")


def main(argv: list[str] | None = None, fetch: Fetch = gh_fetch) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--repository", required=True)
    parser.add_argument("--pr", type=int, required=True)
    parser.add_argument("--pr-json", type=Path, required=True)
    parser.add_argument("--head-sha", default="")
    parser.add_argument("--queue-ref", default="")
    args = parser.parse_args(argv)
    try:
        pr = json.loads(args.pr_json.read_text())
    except (OSError, ValueError) as error:
        verdict, why = REFUSE, f"cannot read the pull request: {error}"
    else:
        verdict, why = decide(
            pr,
            fetch,
            repository=args.repository,
            number=args.pr,
            head_sha=args.head_sha,
            queue_ref=args.queue_ref,
        )
    print(verdict)
    print(f"spaces-bundle-cua sign-off: {verdict} ({why})", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
