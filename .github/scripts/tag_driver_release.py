#!/usr/bin/env python3
"""Tag a merged Driver PR's certified head and leave its draft for CD.

The squash on main synchronizes metadata. Its source tree may already include
the next release's changes. Only the PR head is a release candidate.
"""

from __future__ import annotations

import datetime as dt
from functools import partial
import json
import os
import re
import subprocess
import sys

import cua_driver_certification as gate
import cua_driver_release_pr_skip as release
from cua_driver_release_pr_skip import Refuse, commit_sha
from mark_perception_release_prs_tagged import remote_tag, SEMVER


def git(*args: str) -> str:
    return subprocess.check_output(["git", *args], text=True).strip()


def release_notes(pr: dict, version: str) -> str:
    """Take the single-component notes between Release Please's delimiters verbatim."""
    if pr["title"] != f"chore(main): release cua-driver-rs {version}":
        raise Refuse("Driver release title and VERSION disagree")
    body = pr["body"]
    separators = list(re.finditer(r"^---\r?$", body, re.MULTILINE))
    if len(separators) < 2:
        raise Refuse("missing Release Please notes block")
    notes = body[separators[0].end():separators[-1].start()].strip()
    headings = list(re.finditer(r"^## \[?([0-9]+\.[0-9]+\.[0-9]+)(?=\]|\s|$)", notes, re.MULTILINE))
    if len(headings) != 1 or headings[0].start() != 0 or headings[0][1] != version:
        raise Refuse("Driver release notes and VERSION disagree")
    return notes


def merged_pr(repo: str, number: int) -> dict:
    pr = release.gh_api(f"repos/{repo}/pulls/{number}")
    if (release.check_provenance(pr, repo, frozenset({release.PENDING})) != number
            or pr["state"] != "closed" or pr["merged"] is not True):
        raise Refuse(f"#{number} is not a merged Driver release")
    return pr


def verify(repo: str, pr: dict) -> tuple[str, str, str]:
    head = commit_sha(pr["head"]["sha"])
    squash = commit_sha(pr["merge_commit_sha"])
    # The bot branch can already be deleted or reused. Fetch the PR ref,
    # then read only the immutable SHAs reported by the merged PR.
    git("fetch", "--quiet", "origin", f"refs/pull/{pr['number']}/head",
        "+refs/heads/main:refs/remotes/origin/main")
    git("merge-base", "--is-ancestor", squash, "origin/main")
    before = release.local_metadata_parent(squash, "origin/main")
    parent = release.local_metadata_parent(head, before)
    git("cat-file", "-e", f"{parent}:{gate.PIN_MARKER}")

    def version_at(sha: str) -> str:
        return git("show", f"{sha}:{release.VERSION_FILE}")

    version = version_at(head)
    previous = version_at(parent)
    if (not SEMVER.fullmatch(version) or not SEMVER.fullmatch(previous)
            or tuple(map(int, version.split("."))) <= tuple(map(int, previous.split(".")))):
        raise Refuse("Driver release must increase the stable version")
    if previous != version_at(before) or version != version_at(squash):
        raise Refuse("Driver versions at the pin and PR head do not match the merge on main")
    for sha in (head, squash):
        if json.loads(git("show", f"{sha}:.release-please-manifest.json"))["libs/cua-driver"] != version:
            raise Refuse(f"Driver manifest and VERSION disagree at {sha}")
    notes = release_notes(pr, version)
    # Keep Actions reads on the workflow token and all writes on the release App.
    api = partial(release.gh_api, token=os.environ["GATE_TOKEN"])
    evidence = gate.find(api, repo, parent, dt.datetime.now(dt.timezone.utc))
    if not evidence:
        raise Refuse(f"no current full desktop certification at {parent}")
    print(evidence)
    return head, f"cua-driver-rs-v{version}", notes


def post(path: str, payload: dict) -> dict:
    data = subprocess.check_output(
        ["gh", "api", "--method", "POST", path, "--input", "-"],
        input=json.dumps(payload), text=True,
    )
    return json.loads(data)


def existing_release(repo: str, tag: str) -> dict | None:
    # GET /releases/tags omits drafts. A retry must find an unpublished
    # release even if unrelated releases pushed it off the first page.
    page = 1
    while True:
        batch = release.gh_api(f"repos/{repo}/releases?per_page=100&page={page}")
        if not isinstance(batch, list):
            raise Refuse("cannot read the release list")
        for item in batch:
            if item["tag_name"] == tag:
                return item
        if len(batch) < 100:
            return None
        page += 1


def tag_release(repo: str, number: int) -> None:
    pr = merged_pr(repo, number)
    head, tag, notes = verify(repo, pr)
    expected = ("commit", head)
    record = remote_tag(repo, tag)
    if record is not None and record != expected:
        raise Refuse(f"{tag} already exists and is not a lightweight tag at {head}")
    existing = existing_release(repo, tag)
    if existing and (existing["target_commitish"] != head or existing["author"]["login"] != release.RELEASE_BOT):
        raise Refuse(f"{tag} has a different release target or author")
    # Recheck holds and the exact notes after reading the gate and release list.
    live = merged_pr(repo, number)
    if any(live[key] != pr[key] for key in ("title", "body", "merge_commit_sha")) or live["head"]["sha"] != head:
        raise Refuse(f"#{number} changed during certification")
    if record is None:
        try:
            post(f"repos/{repo}/git/refs", {"ref": f"refs/tags/{tag}", "sha": head})
        except subprocess.CalledProcessError:
            # A concurrent create is safe only at the identical commit.
            if remote_tag(repo, tag) != expected:
                raise
        if remote_tag(repo, tag) != expected:
            raise Refuse(f"failed to anchor {tag} at {head}")
    if existing is None:
        draft = post(f"repos/{repo}/releases", {
            "tag_name": tag, "target_commitish": head, "name": tag, "body": notes, "draft": True,
        })
        if draft["tag_name"] != tag or draft["target_commitish"] != head or draft["draft"] is not True:
            raise Refuse(f"failed to verify the {tag} draft")
    subprocess.run([
        "gh", "pr", "edit", str(number), "--repo", repo,
        "--add-label", release.TAGGED, "--remove-label", release.PENDING,
    ], check=True)
    print(f"Marked #{number} as tagged at {tag} ({head})")


def main() -> None:
    repo = os.environ["GITHUB_REPOSITORY"]
    if os.environ["GITHUB_REF"] != "refs/heads/main":
        raise Refuse("Driver releases must be prepared from main")
    pulls = json.loads(subprocess.check_output([
        "gh", "pr", "list", "--repo", repo, "--state", "merged", "--base", "main",
        "--head", release.RELEASE_BRANCH, "--label", release.PENDING,
        "--limit", "100", "--json", "number,headRefName",
    ], text=True))
    for pr in pulls:
        if pr["headRefName"] == release.RELEASE_BRANCH:
            tag_release(repo, pr["number"])


if __name__ == "__main__":
    try:
        main()
    except (Refuse, OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(f"::error::Cannot tag Driver release: {error}")
