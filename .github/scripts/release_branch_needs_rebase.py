#!/usr/bin/env python3
"""Decide whether a Release Please branch must be replayed.

Every rebase force-pushes the branch, and every force-push restarts the
release PR's whole check suite. Driver stays on its certified parent until a
new pin, an explicit bump or a merge conflict. Leave armed and queued PRs
alone unless they conflict. Other components need a rebase when:

* the branch no longer merges cleanly into main, or
* the branch itself rewrote another component's version in the shared
  .release-please-manifest.json (a Release Please run on a stale snapshot does
  this; git merges it cleanly, so only a replay's reconcile step repairs it), or
* commits that touch this component's non-excluded paths (or the shared
  release tooling) landed on main after the branch's merge base, so the
  changelog and generated files could be stale.

Prints ``rebase <reason>`` or ``keep <reason>`` and always exits 0 on a
decision. Release Please itself still regenerates the branch whenever a
relevant commit lands, so the changelog stays complete.
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys

import cua_driver_release_pr_skip as driver

COMPONENT_PREFIX = "release-please--branches--main--components--"
# Inputs that change how Release Please itself builds release PRs.
RELEASE_GENERATION_PATHS = (
    "release-please-config.json",
    ".github/scripts/release_please.sh",
    ".github/scripts/release_please_additional_paths.cjs",
)
# Shared inputs that change how release branches are generated, synced or
# checked. Kept explicit so unrelated files under .github/scripts (such as
# unit tests or reporting helpers) do not mark every open release PR stale.
SHARED_PATHS = (
    *RELEASE_GENERATION_PATHS,
    ".github/scripts/github_release.py",
    ".github/scripts/merge_release_please_manifests.py",
    ".github/scripts/release_attribution.py",
    ".github/scripts/release_branch_needs_rebase.py",
    ".github/scripts/release_channels.py",
    ".github/scripts/release_notes.py",
    ".github/scripts/release_please_tag_guard.cjs",
    ".github/scripts/release_queue_preflight.py",
    ".github/scripts/replay_release_branch.sh",
    ".github/scripts/resolve_release_please_request.py",
    ".github/scripts/select_release_please_packages.py",
    ".github/scripts/sync_sandbox_release_docs.py",
    ".github/scripts/sync_sdk_release_docs.py",
    ".github/scripts/sync_sdk_release_locks.py",
    ".github/scripts/sync_uv_member_locks.py",
    ".github/scripts/validate_release_please_tags.py",
    ".github/scripts/validate_release_versions.py",
    ".github/scripts/widen_sibling_dependency_caps.py",
)


def git(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args], check=check, capture_output=True, text=True
    )


def matches_prefix(file_path: str, prefix: str) -> bool:
    normalized = prefix.strip("/")
    if not normalized or normalized == ".":
        return True
    cleaned = file_path.lstrip("/")
    return cleaned == normalized or cleaned.startswith(normalized + "/")


def file_matches_package(config: dict, pkg_path: str, file_path: str) -> bool:
    """Return True when file_path belongs to pkg_path under Release Please rules.

    Mirrors CommitSplit (longest matching package path wins), CommitExclude
    (exclude-paths drop matching files and directories), and the
    additional-paths preload (release_please_additional_paths.cjs).
    """

    packages = config.get("packages", {})
    package = packages.get(pkg_path)
    if not isinstance(package, dict):
        return False

    excluded = [str(p) for p in package.get("exclude-paths", [])]
    if any(matches_prefix(file_path, ex) for ex in excluded):
        return False

    target = pkg_path.strip("/") or "."
    if target == ".":
        return True

    non_root = sorted(
        ((p.strip("/"), p) for p in packages if (p.strip("/") or ".") != "."),
        key=lambda item: len(item[0]),
        reverse=True,
    )
    owner = next(
        (raw for norm, raw in non_root if matches_prefix(file_path, norm)),
        None,
    )
    if owner == pkg_path:
        return True

    additional = [str(p) for p in package.get("additional-paths", [])]
    return any(matches_prefix(file_path, extra) for extra in additional)


def component_paths(config: dict, branch: str) -> list[str]:
    if not branch.startswith(COMPONENT_PREFIX):
        return []
    component = branch[len(COMPONENT_PREFIX) :]
    return [
        tracked
        for path, package in config.get("packages", {}).items()
        if package.get("component") == component
        for tracked in [path, *package.get("additional-paths", [])]
    ]


def component_package_paths(config: dict, branch: str) -> list[str]:
    if not branch.startswith(COMPONENT_PREFIX):
        return []
    component = branch[len(COMPONENT_PREFIX) :]
    return [
        path
        for path, package in config.get("packages", {}).items()
        if package.get("component") == component
    ]


def is_relevant_change(config: dict, branch: str, file_path: str) -> bool:
    if any(matches_prefix(file_path, shared) for shared in SHARED_PATHS):
        return True
    return any(
        file_matches_package(config, pkg_path, file_path)
        for pkg_path in component_package_paths(config, branch)
    )


def foreign_manifest_edits(config: dict, branch: str, merge_base: str, head: str) -> list[str]:
    """Manifest entries this branch changed although another component owns them."""

    component = branch[len(COMPONENT_PREFIX) :]
    owned = {
        path
        for path, package in config.get("packages", {}).items()
        if package.get("component") == component
    }

    def load(ref: str) -> dict:
        shown = git("show", f"{ref}:.release-please-manifest.json", check=False)
        return json.loads(shown.stdout) if shown.returncode == 0 else {}

    before, after = load(merge_base), load(head)
    return sorted(
        path
        for path in before.keys() | after.keys()
        if path not in owned and before.get(path) != after.get(path)
    )


def driver_status(number: int, head: str) -> dict:
    """Check identity and read both kinds of merge request before Release Please can push."""
    repo = os.environ["GITHUB_REPOSITORY"]
    sha = git("rev-parse", head).stdout.strip()
    driver.decide(dict(EVENT="pull_request", REPO=repo, PR_NUMBER=str(number), PR_HEAD_SHA=sha))
    query = """query($owner: String!, $name: String!, $number: Int!) {
      repository(owner: $owner, name: $name) {
        pullRequest(number: $number) {
          state headRefOid mergeable isInMergeQueue autoMergeRequest { enabledAt }
        }
      }
    }"""
    owner, name = repo.split("/")
    data = subprocess.check_output([
        "gh", "api", "graphql", "-f", f"query={query}", "-f", f"owner={owner}",
        "-f", f"name={name}", "-F", f"number={number}",
    ], text=True)
    pr = json.loads(data)["data"]["repository"]["pullRequest"]
    if pr["state"] != "OPEN" or pr["headRefOid"] != sha:
        raise driver.Refuse("Driver PR moved while selecting a pin")
    return pr


def decide(config: dict, branch: str, base: str, head: str, *, onto: str | None = None,
           pr: dict | None = None, release_as: str | None = None) -> tuple[str, str]:
    paths = component_paths(config, branch)
    if not paths:
        return "rebase", "unknown component; keep the previous behavior"

    merge_tree = git("merge-tree", "--write-tree", base, head, check=False)
    if merge_tree.returncode == 1 or (pr and pr["mergeable"] == "CONFLICTING"):
        return "rebase", "branch conflicts with main"
    merge_tree.check_returncode()

    if branch == driver.RELEASE_BRANCH:
        if pr and (pr["autoMergeRequest"] is not None or pr["isInMergeQueue"]):
            return "keep", "Driver PR is armed or queued"
        pin = git("rev-parse", onto or base).stdout.strip()
        if git("show", "-s", "--format=%P", head).stdout.strip() != pin:
            return "rebase", f"build one release commit on {pin}"
        if release_as and git("show", f"{head}:{driver.VERSION_FILE}").stdout.strip() != release_as:
            return "rebase", f"explicitly requested version {release_as}"
        # If preparation stopped between the engine push and the sync step,
        # the raw commit can already sit on the pin. Only sync writes this lock.
        if pr and not git("diff", "--name-only", pin, head, "--", "libs/cua-driver/rust/Cargo.lock").stdout:
            return "rebase", "Driver lockfile sync is incomplete"
        return "keep", f"Driver PR already built on {pin}"

    base = onto or base
    merge_base = git("merge-base", base, head).stdout.strip()
    foreign = foreign_manifest_edits(config, branch, merge_base, head)
    if foreign:
        return "rebase", f"branch rewrote the manifest version of {', '.join(foreign)}"
    raw_changed = git(
        "-c", "core.quotePath=false",
        "diff", "--name-only", "-z", "--no-renames", merge_base, base, "--", *paths, *SHARED_PATHS,
    ).stdout.split("\0")
    changed = [
        file_path for file_path in raw_changed
        if file_path and is_relevant_change(config, branch, file_path)
    ]
    if changed:
        return "rebase", f"main changed {len(changed)} relevant file(s), e.g. {changed[0]}"
    return "keep", "no relevant commits landed on main since the branch base"


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--branch", required=True)
    parser.add_argument("--base", default="origin/main")
    parser.add_argument("--onto", help="replay target (defaults to --base)")
    parser.add_argument("--driver-pr", type=int, help="check the live Driver PR before refreshing")
    parser.add_argument("--release-as")
    parser.add_argument("--head", default="HEAD")
    parser.add_argument("--config", default="release-please-config.json")
    args = parser.parse_args()
    with open(args.config, encoding="utf-8") as handle:
        config = json.load(handle)
    pr = driver_status(args.driver_pr, args.head) if args.driver_pr else None
    action, reason = decide(config, args.branch, args.base, args.head, onto=args.onto,
                            pr=pr, release_as=args.release_as)
    print(f"{action} {reason}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
