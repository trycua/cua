#!/usr/bin/env python3
"""Select which Release Please packages need automatic PR generation on push.

Release Please walks commit history back to the oldest configured package tag
and compares each candidate PR body as an exact string (including the UTC date
heading). Running it across every package on every push to main wastes minutes
scanning unaffected history and can regenerate or force-push open release PRs
whose package received zero relevant commits (for example across UTC midnight).

For each managed package (excluding any explicitly excluded paths such as the
certified-pin Driver package), this planner compares the target main SHA
against:

* the merge base of its open same-repo release PR (when labeled with the
  configured pending or snapshot release label), or
* its current manifest release tag (when no release PR is open).

A package is selected only when a relevant generation input changed (its
package-level config, top-level config, Release Please wrapper scripts, or its
own manifest entry), when its baseline cannot be verified (fail closed), or
when a first-parent commit after the baseline touched a non-excluded path of
the package with a releasable message (or a BEGIN_COMMIT_OVERRIDE in its PR
body). Manual workflow_dispatch runs bypass this planner so maintainers can
always force a full refresh.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from typing import Any, Callable, Mapping, Sequence

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from release_branch_needs_rebase import (  # noqa: E402
    COMPONENT_PREFIX,
    component_package_paths,
    file_matches_package,
    matches_prefix,
)
from validate_release_please_tags import TagValidationError, package_tag  # noqa: E402

SHA_RE = re.compile(r"^[0-9a-f]{40}$")
BREAKING_HEADER_RE = re.compile(r"^[a-zA-Z]+(?:\([^)\n]*\))?!:", re.MULTILINE)
CONVENTIONAL_LINE_RE = re.compile(r"^([a-zA-Z]+)(?:\([^)\n]*\))?:", re.MULTILINE)
REVERT_HEADER_RE = re.compile(r'^Revert "', re.MULTILINE)
BREAKING_NOTE_RE = re.compile(r"BREAKING[ -]CHANGE:", re.IGNORECASE)
RELEASE_AS_RE = re.compile(r"^Release-As:", re.IGNORECASE | re.MULTILINE)
OVERRIDE_MARKER = "BEGIN_COMMIT_OVERRIDE"
DEFAULT_VISIBLE_TYPES = frozenset({"feat", "feature", "fix", "perf", "revert"})
GENERATION_SCRIPTS = (
    ".github/scripts/release_please.sh",
    ".github/scripts/release_please_additional_paths.cjs",
)
MAX_OVERRIDE_LOOKUPS = 20


def _git(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["git", *args], check=check, capture_output=True, text=True)


def _gh(*args: str, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["gh", *args], check=check, capture_output=True, text=True)


def load_json_at_ref(ref: str, rel_path: str) -> dict[str, Any] | None:
    shown = _git("show", f"{ref}:{rel_path}", check=False)
    if shown.returncode != 0:
        return None
    try:
        parsed = json.loads(shown.stdout)
    except json.JSONDecodeError:
        return None
    return parsed if isinstance(parsed, dict) else None


def visible_commit_types(config: Mapping[str, Any], package: Mapping[str, Any]) -> frozenset[str]:
    sections = package.get("changelog-sections", config.get("changelog-sections"))
    if isinstance(sections, list):
        return frozenset(
            str(entry["type"]).lower()
            for entry in sections
            if isinstance(entry, Mapping) and entry.get("type") and not entry.get("hidden", False)
        )
    return DEFAULT_VISIBLE_TYPES


def is_releasable_message(message: str, visible_types: frozenset[str] = DEFAULT_VISIBLE_TYPES) -> bool:
    """Return True if a commit message can change a Release Please release PR."""

    if OVERRIDE_MARKER in message:
        return True
    if RELEASE_AS_RE.search(message):
        return True
    if BREAKING_HEADER_RE.search(message) or BREAKING_NOTE_RE.search(message):
        return True
    if REVERT_HEADER_RE.search(message):
        return True
    return any(match.group(1).lower() in visible_types for match in CONVENTIONAL_LINE_RE.finditer(message))


def config_changed_for_package(
    before: Mapping[str, Any] | None,
    after: Mapping[str, Any] | None,
    pkg_path: str,
) -> bool:
    """Return True when config changes can affect pkg_path (fail closed if unreadable)."""

    if not isinstance(before, Mapping) or not isinstance(after, Mapping):
        return True
    before_top = {k: v for k, v in before.items() if k != "packages"}
    after_top = {k: v for k, v in after.items() if k != "packages"}
    if before_top != after_top:
        return True
    before_pkgs = before.get("packages")
    after_pkgs = after.get("packages")
    if not isinstance(before_pkgs, Mapping) or not isinstance(after_pkgs, Mapping):
        return True
    if before_pkgs.get(pkg_path) != after_pkgs.get(pkg_path):
        return True
    for changed_key in before_pkgs.keys() ^ after_pkgs.keys():
        if matches_prefix(str(changed_key), pkg_path) or matches_prefix(pkg_path, str(changed_key)):
            return True
    return False


def commits_in_range(baseline: str, target: str) -> list[tuple[str, str, list[str]]]:
    """Return first-parent commits in baseline..target as (sha, message, files)."""

    if baseline == target:
        return []
    out = _git(
        "-c",
        "core.quotePath=false",
        "log",
        "--first-parent",
        "-m",
        "--no-renames",
        "--name-only",
        "-z",
        "--format=format:%x1e%H%x00%B%x00",
        f"{baseline}..{target}",
    ).stdout
    commits: list[tuple[str, str, list[str]]] = []
    for record in out.split("\x1e"):
        if not record:
            continue
        parts = record.split("\x00")
        if len(parts) < 2:
            continue
        sha = parts[0]
        message = parts[1]
        raw_files = list(parts[2:])
        if raw_files and raw_files[0].startswith("\n"):
            raw_files[0] = raw_files[0][1:]
        files = [entry for entry in raw_files if entry]
        commits.append((sha, message, files))
    return commits


def _configured_labels(config: Mapping[str, Any], package: Mapping[str, Any], key: str, default: str) -> set[str]:
    raw = package.get(key, config.get(key, default))
    return {part.strip() for part in str(raw).split(",") if part.strip()}


def query_open_prs(repo: str, base_branch: str, config: Mapping[str, Any], excluded_paths: set[str]) -> dict[str, dict[str, Any]]:
    """Fetch open same-repo release PRs keyed by component name."""

    owner = repo.split("/", 1)[0]
    result: dict[str, dict[str, Any]] = {}
    for pkg_path, package in config.get("packages", {}).items():
        if pkg_path in excluded_paths or not isinstance(package, Mapping):
            continue
        component = str(package.get("component") or "").strip()
        if not component or component in result:
            continue
        branch = f"{COMPONENT_PREFIX}{component}"
        resp = _gh(
            "api",
            f"repos/{repo}/pulls?state=open&base={base_branch}&head={owner}:{branch}&per_page=100",
        )
        pulls = json.loads(resp.stdout)
        for pr in pulls:
            head = pr.get("head") or {}
            head_repo = head.get("repo") or {}
            head_sha = str(head.get("sha") or "")
            if head_repo.get("full_name") != repo or head.get("ref") != branch:
                continue
            if not SHA_RE.fullmatch(head_sha):
                continue
            labels = {str(lbl.get("name") or "") for lbl in pr.get("labels") or []}
            pending = _configured_labels(config, package, "label", "autorelease: pending")
            snapshot = _configured_labels(config, package, "snapshot-label", "autorelease: snapshot")
            result[component] = {
                "number": int(pr["number"]),
                "branch": branch,
                "head_sha": head_sha,
                "has_release_label": bool(
                    (pending and pending.issubset(labels))
                    or (snapshot and snapshot.issubset(labels))
                ),
            }
            break
    return result


def query_pending_merged_count(repo: str, base_branch: str, config: Mapping[str, Any]) -> int:
    owner = repo.split("/", 1)[0]
    labels = sorted(_configured_labels(config, {}, "label", "autorelease: pending"))
    if not labels:
        labels = ["autorelease: pending"]
    cmd = [
        "pr",
        "list",
        "--repo",
        repo,
        "--state",
        "merged",
        "--base",
        base_branch,
    ]
    for label in labels:
        cmd.extend(["--label", label])
    cmd.extend(
        [
            "--limit",
            "100",
            "--json",
            "number,headRefName,headRepositoryOwner",
        ]
    )
    resp = _gh(*cmd)
    pulls = json.loads(resp.stdout)
    return sum(
        1
        for pr in pulls
        if (pr.get("headRepositoryOwner") or {}).get("login") == owner
        and str(pr.get("headRefName") or "").startswith("release-please--branches--")
    )


def make_pr_override_checker(repo: str) -> Callable[[str], bool]:
    cache: dict[str, bool] = {}

    def has_override(sha: str) -> bool:
        if sha in cache:
            return cache[sha]
        resp = _gh("api", f"repos/{repo}/commits/{sha}/pulls?per_page=100", check=False)
        if resp.returncode != 0:
            # Fail closed when GitHub cannot be queried.
            cache[sha] = True
            return True
        try:
            pulls = json.loads(resp.stdout)
        except json.JSONDecodeError:
            cache[sha] = True
            return True
        if not isinstance(pulls, list):
            cache[sha] = True
            return True
        found = any(OVERRIDE_MARKER in str(pr.get("body") or "") for pr in pulls if isinstance(pr, Mapping))
        cache[sha] = found
        return found

    return has_override


def _ensure_commit(sha: str, branch: str, fetch: bool) -> bool:
    if _git("cat-file", "-e", f"{sha}^{{commit}}", check=False).returncode == 0:
        return True
    if not fetch:
        return False
    _git("fetch", "-q", "origin", f"+refs/heads/{branch}:refs/remotes/origin/{branch}", check=False)
    return _git("cat-file", "-e", f"{sha}^{{commit}}", check=False).returncode == 0


def _ensure_tag(tag: str, fetch: bool) -> str | None:
    ref = f"refs/tags/{tag}^{{commit}}"
    res = _git("rev-parse", "--verify", "--quiet", ref, check=False)
    if res.returncode == 0:
        return res.stdout.strip()
    if not fetch:
        return None
    _git("fetch", "-q", "origin", f"refs/tags/{tag}:refs/tags/{tag}", check=False)
    res = _git("rev-parse", "--verify", "--quiet", ref, check=False)
    return res.stdout.strip() if res.returncode == 0 else None


def _touching_commits_need_release(
    config: Mapping[str, Any],
    pkg_path: str,
    package: Mapping[str, Any],
    commits: Sequence[tuple[str, str, list[str]]],
    override_checker: Callable[[str], bool] | None,
) -> tuple[bool, str]:
    visible = visible_commit_types(config, package)
    touching: list[tuple[str, str]] = []
    for sha, message, files in commits:
        if any(file_matches_package(dict(config), pkg_path, file_path) for file_path in files):
            touching.append((sha, message))
        elif not files and RELEASE_AS_RE.search(message):
            touching.append((sha, message))

    if not touching:
        return False, "no commits touched package paths"

    for sha, message in touching:
        if is_releasable_message(message, visible):
            return True, f"releasable commit {sha[:10]} touched package paths"

    if override_checker is not None:
        if len(touching) > MAX_OVERRIDE_LOOKUPS:
            return True, f"{len(touching)} non-releasing commits exceed override lookup cap"
        for sha, _ in touching:
            if override_checker(sha):
                return True, f"commit {sha[:10]} PR body may contain {OVERRIDE_MARKER}"

    return False, f"only non-releasing commits ({len(touching)}) touched package paths"


def select_packages(
    *,
    config_path: str,
    manifest_path: str,
    target: str,
    excluded_paths: set[str],
    open_prs: Mapping[str, Mapping[str, Any]],
    pending_merged: int = 0,
    fetch: bool = False,
    override_checker: Callable[[str], bool] | None = None,
) -> dict[str, Any]:
    target_sha = _git("rev-parse", f"{target}^{{commit}}").stdout.strip()
    config = load_json_at_ref(target_sha, config_path)
    manifest = load_json_at_ref(target_sha, manifest_path)
    if config is None or not isinstance(config.get("packages"), Mapping):
        raise RuntimeError(f"cannot read packages from {target_sha}:{config_path}")
    if manifest is None:
        raise RuntimeError(f"cannot read manifest from {target_sha}:{manifest_path}")

    pre_heads: dict[str, str] = {}
    for component, info in open_prs.items():
        head_sha = str(info.get("head_sha") or "")
        if SHA_RE.fullmatch(head_sha):
            pre_heads[component] = head_sha

    include_paths: list[str] = []
    reasons: dict[str, str] = {}
    commit_cache: dict[str, list[tuple[str, str, list[str]]]] = {}
    config_cache: dict[str, dict[str, Any] | None] = {}
    manifest_cache: dict[str, dict[str, Any] | None] = {}
    scripts_changed_cache: dict[str, bool] = {}

    def get_commits(baseline: str) -> list[tuple[str, str, list[str]]]:
        if baseline not in commit_cache:
            commit_cache[baseline] = commits_in_range(baseline, target_sha)
        return commit_cache[baseline]

    def get_config(ref: str) -> dict[str, Any] | None:
        if ref not in config_cache:
            config_cache[ref] = load_json_at_ref(ref, config_path)
        return config_cache[ref]

    def get_manifest(ref: str) -> dict[str, Any] | None:
        if ref not in manifest_cache:
            manifest_cache[ref] = load_json_at_ref(ref, manifest_path)
        return manifest_cache[ref]

    def generation_scripts_changed(baseline: str) -> bool:
        if baseline not in scripts_changed_cache:
            diff = _git("diff", "--name-only", baseline, target_sha, "--", *GENERATION_SCRIPTS).stdout.strip()
            scripts_changed_cache[baseline] = bool(diff)
        return scripts_changed_cache[baseline]

    for pkg_path, package in config["packages"].items():
        if pkg_path in excluded_paths:
            continue
        if not isinstance(package, Mapping):
            include_paths.append(pkg_path)
            reasons[pkg_path] = "include: malformed package config"
            continue

        if pending_merged > 0:
            reasons[pkg_path] = f"skip: {pending_merged} merged release PR(s) still pending tagging"
            continue

        component = str(package.get("component") or "").strip()
        if not component:
            include_paths.append(pkg_path)
            reasons[pkg_path] = "include: missing component name"
            continue

        pr_info = open_prs.get(component)
        if pr_info and pr_info.get("has_release_label"):
            head_sha = str(pr_info.get("head_sha") or "")
            branch = str(pr_info.get("branch") or f"{COMPONENT_PREFIX}{component}")
            if not SHA_RE.fullmatch(head_sha) or not _ensure_commit(head_sha, branch, fetch):
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: open release branch {branch} is unreachable"
                continue
            mb = _git("merge-base", target_sha, head_sha, check=False)
            if mb.returncode != 0:
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: open release branch {branch} has no merge base with target"
                continue
            baseline = mb.stdout.strip()
            if baseline == head_sha:
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: open release branch {branch} has no commits ahead of base"
                continue
            if config_changed_for_package(get_config(baseline), config, pkg_path):
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: release config changed for package since {baseline[:10]}"
                continue
            base_manifest = get_manifest(baseline)
            if base_manifest is None or base_manifest.get(pkg_path) != manifest.get(pkg_path):
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: manifest version changed for package since {baseline[:10]}"
                continue
            if generation_scripts_changed(baseline):
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: release generation script changed since {baseline[:10]}"
                continue
            if baseline == target_sha:
                reasons[pkg_path] = f"skip: open PR #{pr_info.get('number', '?')} is already at target {target_sha[:10]}"
                continue
            needed, detail = _touching_commits_need_release(
                config, pkg_path, package, get_commits(baseline), override_checker
            )
            if needed:
                include_paths.append(pkg_path)
                reasons[pkg_path] = f"include: {detail} (since PR base {baseline[:10]})"
            else:
                reasons[pkg_path] = f"skip: {detail} (since PR base {baseline[:10]})"
            continue

        version = manifest.get(pkg_path)
        if not isinstance(version, str) or not version.strip():
            include_paths.append(pkg_path)
            reasons[pkg_path] = "include: missing manifest version"
            continue
        release_as = package.get("release-as")
        if release_as is not None and not isinstance(release_as, bool):
            release_as_str = str(release_as).strip()
            if release_as_str and release_as_str != version.strip():
                include_paths.append(pkg_path)
                reasons[pkg_path] = (
                    f"include: configured release-as {release_as_str} differs from manifest {version.strip()}"
                )
                continue
        try:
            tag = package_tag(config, package, version.strip())
        except TagValidationError as exc:
            include_paths.append(pkg_path)
            reasons[pkg_path] = f"include: invalid tag configuration ({exc})"
            continue
        tag_sha = _ensure_tag(tag, fetch)
        if tag_sha is None:
            include_paths.append(pkg_path)
            reasons[pkg_path] = f"include: release tag {tag} not found"
            continue
        if _git("merge-base", "--is-ancestor", tag_sha, target_sha, check=False).returncode != 0:
            include_paths.append(pkg_path)
            reasons[pkg_path] = f"include: release tag {tag} is not an ancestor of target"
            continue
        if tag_sha == target_sha:
            reasons[pkg_path] = f"skip: no commits since release tag {tag}"
            continue
        needed, detail = _touching_commits_need_release(
            config, pkg_path, package, get_commits(tag_sha), override_checker
        )
        if needed:
            include_paths.append(pkg_path)
            reasons[pkg_path] = f"include: {detail} (since {tag})"
        else:
            reasons[pkg_path] = f"skip: {detail} (since {tag})"

    return {
        "target_sha": target_sha,
        "include_paths": include_paths,
        "pre_heads": pre_heads,
        "pending_merged": pending_merged,
        "reasons": reasons,
    }


def find_unrecorded_commit(
    *,
    config_path: str,
    manifest_path: str = ".release-please-manifest.json",
    branch: str,
    head: str,
    scan_main: str,
    main_ref: str = "origin/main",
    override_checker: Callable[[str], bool] | None = None,
) -> str | None:
    """Return a commit SHA if head was cut past scan_main without recording a releasable commit.

    Release Please creates/updates branches against the live tip of main. If a
    releasable commit merges while Release Please is mid-scan, the branch can
    land on top of that newer commit without listing it in the changelog. The
    workflow replays such a branch back onto scan_main so the queued follow-up
    run regenerates it cleanly.
    """

    if not branch.startswith(COMPONENT_PREFIX):
        return None
    scan_sha = _git("rev-parse", f"{scan_main}^{{commit}}").stdout.strip()
    mb = _git("merge-base", main_ref, head, check=False)
    if mb.returncode != 0:
        return None
    parent = mb.stdout.strip()
    if parent == scan_sha:
        return None
    if _git("merge-base", "--is-ancestor", scan_sha, parent, check=False).returncode != 0:
        return None

    config = load_json_at_ref(parent, config_path)
    if config is None or not isinstance(config.get("packages"), Mapping):
        return parent
    scan_config = load_json_at_ref(scan_sha, config_path)
    if scan_config is None or not isinstance(scan_config.get("packages"), Mapping):
        return parent
    pkg_paths = component_package_paths(config, branch)
    if not pkg_paths:
        if component_package_paths(scan_config, branch):
            return parent
        return None

    intervening = commits_in_range(scan_sha, parent)
    if not intervening:
        return None

    if _git("diff", "--name-only", scan_sha, parent, "--", *GENERATION_SCRIPTS).stdout.strip():
        return parent

    scan_manifest = load_json_at_ref(scan_sha, manifest_path)
    parent_manifest = load_json_at_ref(parent, manifest_path)

    for pkg_path in pkg_paths:
        if config_changed_for_package(scan_config, config, pkg_path):
            return parent
        if (
            scan_manifest is None
            or parent_manifest is None
            or scan_manifest.get(pkg_path) != parent_manifest.get(pkg_path)
        ):
            return parent
        package = config.get("packages", {}).get(pkg_path)
        if not isinstance(package, Mapping):
            continue
        changelog = str(package.get("changelog-path", "CHANGELOG.md")).lstrip("/")
        if (pkg_path.strip("/") or ".") != ".":
            changelog = f"{pkg_path.rstrip('/')}/{changelog}"
        raw_diff = _git("diff", "-U0", parent, head, "--", changelog, check=False).stdout
        diff_text = "\n".join(
            line for line in raw_diff.splitlines() if line.startswith("+") and not line.startswith("+++")
        )
        visible = visible_commit_types(config, package)
        non_releasing: list[str] = []
        for sha, message, files in intervening:
            matches_pkg = any(file_matches_package(config, pkg_path, file_path) for file_path in files)
            if not matches_pkg and not (not files and RELEASE_AS_RE.search(message)):
                continue
            if sha in diff_text:
                continue
            if is_releasable_message(message, visible):
                return sha
            non_releasing.append(sha)
        if override_checker is not None and non_releasing:
            if len(non_releasing) > MAX_OVERRIDE_LOOKUPS:
                return non_releasing[0]
            for sha in non_releasing:
                if override_checker(sha):
                    return sha
    return None


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", default="release-please-config.json")
    parser.add_argument("--manifest", default=".release-please-manifest.json")
    parser.add_argument("--target", default="origin/main")
    parser.add_argument("--base-branch", default="main")
    parser.add_argument("--exclude-path", action="append", default=[])
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""))
    parser.add_argument("--open-prs-json", help="offline fixture JSON mapping component -> PR metadata")
    parser.add_argument("--pending-merged", type=int, default=None)
    parser.add_argument("--fetch", action="store_true", help="fetch missing release tags and PR branches from origin")
    parser.add_argument("--no-pr-override-check", action="store_true")
    parser.add_argument("--format", choices=("json", "paths"), default="json")
    parser.add_argument("--check-unrecorded", action="store_true")
    parser.add_argument("--branch")
    parser.add_argument("--head")
    parser.add_argument("--scan-main")
    parser.add_argument("--main-ref", default="origin/main")
    args = parser.parse_args(argv)

    override_checker = None
    if args.repo and not args.no_pr_override_check:
        override_checker = make_pr_override_checker(args.repo)

    if args.check_unrecorded:
        if not args.branch or not args.head or not args.scan_main:
            parser.error("--check-unrecorded requires --branch, --head, and --scan-main")
        missing = find_unrecorded_commit(
            config_path=args.config,
            manifest_path=args.manifest,
            branch=args.branch,
            head=args.head,
            scan_main=args.scan_main,
            main_ref=args.main_ref,
            override_checker=override_checker,
        )
        if missing:
            print(missing)
            return 0
        return 1

    excluded = set(args.exclude_path)
    target_sha = _git("rev-parse", f"{args.target}^{{commit}}").stdout.strip()
    config = load_json_at_ref(target_sha, args.config)
    if config is None:
        raise SystemExit(f"cannot read config at {target_sha}:{args.config}")

    if args.open_prs_json:
        with open(args.open_prs_json, encoding="utf-8") as handle:
            open_prs = json.load(handle)
        pending_merged = args.pending_merged or 0
    else:
        if not args.repo:
            parser.error("--repo (or --open-prs-json) is required")
        open_prs = query_open_prs(args.repo, args.base_branch, config, excluded)
        pending_merged = (
            args.pending_merged
            if args.pending_merged is not None
            else query_pending_merged_count(args.repo, args.base_branch, config)
        )

    plan = select_packages(
        config_path=args.config,
        manifest_path=args.manifest,
        target=target_sha,
        excluded_paths=excluded,
        open_prs=open_prs,
        pending_merged=pending_merged,
        fetch=args.fetch,
        override_checker=override_checker,
    )
    if args.format == "json":
        print(json.dumps(plan, sort_keys=True))
    else:
        print(",".join(plan["include_paths"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
