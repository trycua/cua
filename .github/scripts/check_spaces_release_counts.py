#!/usr/bin/env python3
"""Fail when a merged fix/feat PR under the Cua Spaces paths is missing from
both the open cua-spaces release PR and apps/cua-spaces-macos/CHANGELOG.md.

Release Please only counts conventional-commit titles, and only under the
package path and additional-paths. A miss means Spaces silently stops shipping.
Commits that are already ancestors of the latest stable cua-spaces release tag
have already shipped in that release even if a stale release PR omitted them
from CHANGELOG.md, so the check scans from that tag to --ref (falling back to
--since when no stable tag is reachable, such as in a shallow clone).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.parse

COMPONENT = "cua-spaces"
BASE_BRANCH = "main"
TAG_PREFIX = f"{COMPONENT}-v"
STABLE_TAG_RE = re.compile(rf"^{re.escape(TAG_PREFIX)}(\d+)\.(\d+)\.(\d+)$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
SPACES_PATHS = ["apps/cua-spaces-macos", "apps/cua-spaces-desktop", "apps/cua-spaces-web", "libs/cua"]
RELEASABLE = re.compile(r"^(feat|fix|perf)(\([^)]*\))?!?: ")
PR_NUMBER = re.compile(r"\(#(\d+)\)\s*$")
_UNSET = object()


def release_branch_name(base_branch: str = BASE_BRANCH) -> str:
    return f"release-please--branches--{base_branch}--components--{COMPONENT}"


RELEASE_BRANCH = release_branch_name()


def is_spaces_release_branch(ref: str, base_branch: str = BASE_BRANCH) -> bool:
    return ref == release_branch_name(base_branch)


def validate_repo(repo: str) -> str:
    if not isinstance(repo, str) or not REPO_RE.fullmatch(repo):
        raise ValueError(f"invalid repository name: {repo!r}")
    owner, name = repo.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."}:
        raise ValueError(f"invalid repository name: {repo!r}")
    return repo


def run(*cmd: str, cwd: str | os.PathLike[str] | None = None) -> str:
    return subprocess.run(cmd, check=True, capture_output=True, text=True, cwd=cwd).stdout


def latest_release_tag(ref: str = "HEAD", *, cwd: str | os.PathLike[str] | None = None) -> str | None:
    out = run("git", "tag", f"--merged={ref}", "--list", f"{TAG_PREFIX}*", cwd=cwd)
    best: tuple[tuple[int, int, int], str] | None = None
    for line in out.splitlines():
        tag = line.strip()
        match = STABLE_TAG_RE.match(tag)
        if not match:
            continue
        version = (int(match.group(1)), int(match.group(2)), int(match.group(3)))
        if best is None or version > best[0]:
            best = (version, tag)
    return best[1] if best is not None else None


def merged_spaces_commits(
    since: str,
    until: str,
    base_tag: str | None | object = _UNSET,
    *,
    cwd: str | os.PathLike[str] | None = None,
):
    resolved_tag = latest_release_tag(until, cwd=cwd) if base_tag is _UNSET else base_tag
    if resolved_tag:
        cmd = [
            "git",
            "log",
            "--first-parent",
            "--format=%H%x09%s",
            "--end-of-options",
            f"refs/tags/{resolved_tag}..{until}",
            "--",
            *SPACES_PATHS,
        ]
    else:
        cmd = [
            "git",
            "log",
            "--first-parent",
            f"--since={since}",
            "--format=%H%x09%s",
            "--end-of-options",
            until,
            "--",
            *SPACES_PATHS,
        ]
    out = run(*cmd, cwd=cwd)
    for line in out.splitlines():
        _, _, subject = line.partition("\t")
        m = PR_NUMBER.search(subject)
        if m and RELEASABLE.match(subject):
            yield int(m.group(1)), subject


def open_release_prs(repo: str, base_branch: str = BASE_BRANCH) -> list[dict]:
    repo = validate_repo(repo)
    owner = repo.split("/", 1)[0]
    branch = release_branch_name(base_branch)
    query = urllib.parse.urlencode(
        {
            "state": "open",
            "base": base_branch,
            "head": f"{owner}:{branch}",
            "per_page": "100",
        },
        safe=":",
    )
    return json.loads(run("gh", "api", f"repos/{repo}/pulls?{query}"))


def release_pr_text(prs: list[dict], base_branch: str = BASE_BRANCH, repo: str | None = None) -> str:
    bodies = []
    for pr in prs:
        head = pr.get("head") or {}
        if not is_spaces_release_branch(head.get("ref") or "", base_branch):
            continue
        if repo is not None:
            head_repo = head.get("repo")
            if not isinstance(head_repo, dict) or head_repo.get("full_name") != repo:
                continue
        bodies.append(pr.get("body") or "")
    return "\n".join(bodies)


def main(argv: list[str] | None = None, *, cwd: str | os.PathLike[str] | None = None) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--since", default="3 days ago")
    ap.add_argument("--ref", default="HEAD")
    ap.add_argument("--repo", required=True)
    args = ap.parse_args(argv)
    repo = validate_repo(args.repo)

    base_tag = latest_release_tag(args.ref, cwd=cwd)
    if base_tag:
        scope = base_tag
    else:
        scope = args.since
        print(
            f"::warning::no {TAG_PREFIX}* release tag is reachable from {args.ref}; "
            f"falling back to --since={args.since}"
        )

    prs = open_release_prs(repo)
    release_text = release_pr_text(prs, repo=repo)
    changelog = run("git", "show", f"{args.ref}:apps/cua-spaces-macos/CHANGELOG.md", cwd=cwd)
    seen = release_text + "\n" + changelog

    missing = [
        (n, s)
        for n, s in merged_spaces_commits(args.since, args.ref, base_tag=base_tag, cwd=cwd)
        if not re.search(rf"(?:/{n}\)|#{n}(?!\d))", seen)
    ]
    for n, s in missing:
        print(f"::error::#{n} is a releasable Spaces change but is in neither the cua-spaces release PR nor its CHANGELOG: {s}")
    if missing:
        return 1
    print(f"every releasable Spaces change is counted (since {scope})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
