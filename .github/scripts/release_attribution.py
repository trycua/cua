#!/usr/bin/env python3
"""Build and render deterministic, pull-request-first release attribution.

The collector reads the exact local tag range and uses the GitHub API only to
resolve commits to pull requests, contributors, and explicitly closed issues.
It never infers GitHub handles from a git author display name.
"""

from __future__ import annotations

import argparse
import base64
from collections import defaultdict
from dataclasses import dataclass
from hashlib import sha256
import html
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import textwrap
from typing import Any, Callable, Iterable, Mapping, Sequence
from time import sleep
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen


CONVENTIONAL_RE = re.compile(
    r"^(?P<type>[a-z][a-z0-9-]*)(?:\((?P<scope>[^)]+)\))?(?P<breaking>!)?:\s+(?P<summary>\S.*)$"
)
COAUTHOR_RE = re.compile(
    r"^Co-authored-by:\s*(?P<name>.*?)\s*<(?P<email>[^>]+)>\s*$",
    re.IGNORECASE | re.MULTILINE,
)
OVERRIDE_RE = re.compile(
    r"BEGIN_COMMIT_OVERRIDE\s*(?P<body>.*?)\s*END_COMMIT_OVERRIDE",
    re.IGNORECASE | re.DOTALL,
)
ISSUE_RE = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s*:?[ \t]*(?:(?:https://github\.com/(?P<repository>[^/]+/[^/]+)/issues/)|#)(?P<number>\d+)",
    re.IGNORECASE,
)
SOURCE_PR_RE = re.compile(
    r"\b(?:adapted from|based on|salvaged from|source[- ]?pr)\s*:?[ \t]*(?:(?:https://github\.com/(?P<repository>[^/]+/[^/]+)/pull/)|#)(?P<number>\d+)",
    re.IGNORECASE,
)
CHERRY_PICKED_SOURCE_PR_RE = re.compile(
    r"\bfrom\s*:?[ \t]*(?:(?:https://github\.com/(?P<repository>[^/]+/[^/]+)/pull/)|#)(?P<number>\d+)\b[^\n]{0,200}\bcherry-picked\b",
    re.IGNORECASE,
)
CHERRY_PICKED_FROM_PR_RE = re.compile(
    r"\bcherry-picked\s+from\s*:?[ \t]*(?:(?:https://github\.com/(?P<repository>[^/]+/[^/]+)/pull/)|#)(?P<number>\d+)",
    re.IGNORECASE,
)
VERIFIED_IDENTITY_PR_RE = re.compile(
    r"\bidentity\s+is\s+verified\s+by\b[^\n]{0,80}?(?:(?:https://github\.com/(?P<repository>[^/]+/[^/]+)/pull/)|#)(?P<number>\d+)",
    re.IGNORECASE,
)
TRAILING_PR_RE = re.compile(r"\s+\(#(?P<number>\d+)\)\s*$")
LEGACY_RELEASE_BUMP_RE = re.compile(r"^Bump (?:cua-driver-rs|lume) to v\S+$", re.IGNORECASE)
PUBLISHED_INSTALLER_BUMP_RE = re.compile(
    r"^chore\(cua-driver\): advance published installer version to "
    r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?: \[skip ci\])?(?: \(#\d+\))?$",
    re.IGNORECASE,
)
# The release workflow's post-publish bookkeeping PR: same-repository branch
# `post-publish-installer-<run id>-<attempt>` that touches only these files.
INSTALLER_BOOKKEEPING_BRANCH_RE = re.compile(r"^post-publish-installer-\d+-[1-5]$")
INSTALLER_BOOKKEEPING_PATHS = frozenset(
    {
        ".github/release-state/cua-driver-rs-published-version",
        "libs/cua-driver/scripts/_install-rust.sh",
        "libs/cua-driver/scripts/install.ps1",
    }
)
NOREPLY_RE = re.compile(
    r"^(?:\d+\+)?(?P<login>[A-Za-z0-9](?:[A-Za-z0-9-]{0,38})(?:\[bot\])?)@users\.noreply\.github\.com$",
    re.IGNORECASE,
)
RELEASING_TYPES = {"feat", "fix", "perf", "revert"}
STABLE_VERSION_RE = re.compile(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$")
NO_RELEASE_LABEL = "no-release"
PERCEPTION_OWNED_PATHS = (
    ".github/releases/cua-perception",
    "libs/cua-driver/rust/crates/cua-perception",
    "libs/cua-driver/experiments/cua-perception-inference",
)
PERCEPTION_EXACT_PATHS = ("libs/cua-driver/docs/cua-perception-rust-inference-spike.md",)
PERCEPTION_COMPANION_PATHS = (
    "libs/cua-driver/rust/Cargo.toml",
    "libs/cua-driver/rust/Cargo.lock",
)
CLA_STRICT_PATHS = (
    "apps/cua-spaces/",
    "apps/cua-spaces-desktop/",
    "apps/cua-spaces-macos/",
    "apps/cua-spaces-web/",
    "libs/cua-spacesd/",
)
CLA_WORKFLOW = Path(".github/workflows/cla.yml")
CLA_SIGNATURES_PATH = "signatures/version1/cla.json"
CLA_SIGNATURES_BRANCH = "cla-signatures"
CLA_ALLOWLIST_RE = re.compile(r'^\s*allowlist:\s*"(?P<logins>[^"]*)"\s*$', re.MULTILINE)
ALLOWED_TITLE_TYPES = RELEASING_TYPES | {
    "build",
    "chore",
    "ci",
    "docs",
    "refactor",
    "style",
    "test",
}
TYPE_HEADINGS = {
    "feat": "Features",
    "fix": "Fixes",
    "perf": "Performance",
    "revert": "Reverts",
}
ROLE_ORDER = {"author": 0, "coauthor": 1, "reporter": 2}
ASSOCIATION_INTERNAL = {"OWNER", "MEMBER", "COLLABORATOR"}


class ReleaseError(RuntimeError):
    """A release invariant failed."""


CLA_LOOKUP_ERRORS = (ReleaseError, OSError, ValueError, KeyError, TypeError)


@dataclass(frozen=True)
class CommitRecord:
    sha: str
    subject: str
    body: str


@dataclass(frozen=True)
class ConventionalEntry:
    change_type: str
    scope: str | None
    summary: str
    breaking: bool


# The pull request commits endpoint lists at most 250 commits.
PULL_COMMITS_ENDPOINT_CAP = 250
MAX_COMPARE_PAGES = 100

GET_ATTEMPTS = 5
GET_BACKOFF_SECONDS = 2.0
TRANSIENT_STATUSES = frozenset({429, 500, 502, 503, 504})


class GitHubClient:
    """Small GitHub REST client with explicit, testable endpoints."""

    def __init__(self, token: str, api_url: str = "https://api.github.com") -> None:
        if not token:
            raise ReleaseError("GH_TOKEN is required to resolve release attribution")
        self.token = token
        self.api_url = api_url.rstrip("/")

    def get(self, path: str) -> Any:
        url = path if path.startswith("http") else f"{self.api_url}/{path.lstrip('/')}"
        request = Request(
            url,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "User-Agent": "trycua-release-attribution",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        # GET is idempotent, so ride out transient GitHub 5xx, 429 and network
        # errors instead of failing a whole release over one flaky response.
        for attempt in range(GET_ATTEMPTS):
            last = attempt == GET_ATTEMPTS - 1
            try:
                with urlopen(request, timeout=30) as response:
                    return json.load(response)
            except HTTPError as error:
                detail = error.read().decode("utf-8", errors="replace")
                if error.code in TRANSIENT_STATUSES and not last:
                    sleep(GET_BACKOFF_SECONDS * 2**attempt)
                    continue
                raise ReleaseError(
                    f"GitHub API GET {path} failed: {error.code} {detail}"
                ) from error
            except (URLError, TimeoutError) as error:
                if not last:
                    sleep(GET_BACKOFF_SECONDS * 2**attempt)
                    continue
                raise ReleaseError(f"GitHub API GET {path} failed: {error}") from error
        raise AssertionError("unreachable")

    def send(self, method: str, path: str, payload: Mapping[str, Any]) -> Any:
        request = Request(
            f"{self.api_url}/{path.lstrip('/')}",
            data=json.dumps(payload).encode(),
            method=method,
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
                "User-Agent": "trycua-release-attribution",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        try:
            with urlopen(request, timeout=30) as response:
                return json.load(response)
        except HTTPError as error:
            detail = error.read().decode("utf-8", errors="replace")
            raise ReleaseError(
                f"GitHub API {method} {path} failed: {error.code} {detail}"
            ) from error

    def login_for_email(self, email: str) -> str | None:
        """The one GitHub account whose public profile email is ``email``, if any."""
        key = email.strip().lower()
        if not key or "@" not in key:
            return None
        cache = self.__dict__.setdefault("_email_logins", {})
        if key not in cache:
            login = None
            try:
                payload = self.get(f"search/users?q={quote(key + ' in:email', safe='')}&per_page=2")
                items = list(payload.get("items") or [])
                if (
                    not payload.get("incomplete_results")
                    and len(items) == 1
                    and items[0].get("type") == "User"
                ):
                    # Trust the match only when the profile's public email is exactly this one.
                    profile = self.get(f"users/{quote(str(items[0].get('login') or ''), safe='')}")
                    if str(profile.get("email") or "").strip().lower() == key:
                        login = str(profile.get("login") or "") or None
            except (ReleaseError, OSError, ValueError, AttributeError):
                login = None
            cache[key] = login
        return cache[key]

    def pulls_for_commit(self, repository: str, commit_sha: str) -> list[dict[str, Any]]:
        return list(self.get(f"repos/{repository}/commits/{commit_sha}/pulls?per_page=100"))

    def pull(self, repository: str, number: int) -> dict[str, Any]:
        return dict(self.get(f"repos/{repository}/pulls/{number}"))

    def issue(self, repository: str, number: int) -> dict[str, Any]:
        return dict(self.get(f"repos/{repository}/issues/{number}"))

    def pull_commits(self, repository: str, number: int) -> list[dict[str, Any]]:
        commits: list[dict[str, Any]] = []
        for page in range(1, 5):
            batch = list(
                self.get(f"repos/{repository}/pulls/{number}/commits?per_page=100&page={page}")
            )
            commits.extend(batch)
            if len(batch) < 100:
                return commits
        raise ReleaseError(f"pull request #{number} has too many commits to validate safely")

    def compare_commits(self, repository: str, base: str, head: str) -> tuple[list[dict[str, Any]], int]:
        """Every commit in ``base...head`` and GitHub's total, paging the compare API.

        The pull request commits endpoint stops at 250 commits; the compare
        endpoint pages through all of them.
        """
        commits: list[dict[str, Any]] = []
        spec = f"{quote(base, safe='')}...{quote(head, safe='')}"
        total = -1
        for page in range(1, MAX_COMPARE_PAGES + 1):
            payload = self.get(f"repos/{repository}/compare/{spec}?per_page=100&page={page}")
            total = int(payload.get("total_commits") or 0)
            batch = list(payload.get("commits") or [])
            commits.extend(batch)
            if not batch or len(commits) >= total:
                return commits, total
        raise ReleaseError(f"{base}...{head} has too many commits to validate safely")

    def all_pull_commits(self, repository: str, pull: Mapping[str, Any]) -> list[dict[str, Any]]:
        """Every commit of a pull request, including past the endpoint's 250 cap."""
        number = int(pull.get("number") or 0)
        expected = int(pull.get("commits") or 0)
        if expected <= PULL_COMMITS_ENDPOINT_CAP:
            commits = self.pull_commits(repository, number)
            expected = expected or len(commits)
        else:
            base_ref = str((pull.get("base") or {}).get("ref") or "")
            head_sha = str((pull.get("head") or {}).get("sha") or "")
            if not base_ref or not head_sha:
                raise ReleaseError(f"pull request #{number} has no readable base or head")
            commits, total = self.compare_commits(repository, base_ref, head_sha)
            if total != expected:
                raise ReleaseError(
                    f"GitHub compares {total} commits but pull request #{number} has "
                    f"{expected}; refusing partial attribution validation"
                )
        if len(commits) != expected or len({c.get("sha") for c in commits}) != expected:
            raise ReleaseError(
                f"GitHub returned {len(commits)} of {expected} commits for pull request "
                f"#{number}; refusing partial attribution validation"
            )
        return commits

    def pull_files(self, repository: str, number: int) -> list[str]:
        paths: list[str] = []
        for page in range(1, 31):
            batch = list(
                self.get(f"repos/{repository}/pulls/{number}/files?per_page=100&page={page}")
            )
            paths.extend(str(item.get("filename") or "") for item in batch)
            if len(batch) < 100:
                break
        return paths

    def file_json(self, repository: str, path: str, ref: str) -> Mapping[str, Any]:
        encoded_path = quote(path.strip("/"), safe="/")
        payload = self.get(f"repos/{repository}/contents/{encoded_path}?ref={quote(ref, safe='')}")
        if not isinstance(payload, Mapping) or payload.get("encoding") != "base64":
            raise ReleaseError(f"GitHub returned an invalid payload for {path} at {ref}")
        try:
            content = base64.b64decode(str(payload.get("content") or ""), validate=False)
            value = json.loads(content.decode("utf-8"))
        except (ValueError, UnicodeDecodeError) as error:
            raise ReleaseError(f"{path} at {ref} is not valid JSON: {error}") from error
        if not isinstance(value, Mapping):
            raise ReleaseError(f"{path} at {ref} must contain a JSON object")
        return value


def run_git(repo_root: Path, *args: str) -> str:
    process = subprocess.run(
        ["git", *args],
        cwd=repo_root,
        check=False,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if process.returncode != 0:
        raise ReleaseError(
            f"git {' '.join(args)} failed ({process.returncode}): {process.stderr.strip()}"
        )
    return process.stdout


def resolve_tag_sha(repo_root: Path, tag: str) -> str:
    return run_git(repo_root, "rev-list", "-n", "1", tag).strip()


def _stable_version_key(tag: str, tag_prefix: str) -> tuple[int, int, int] | None:
    if not tag.startswith(tag_prefix):
        return None
    match = STABLE_VERSION_RE.match(tag[len(tag_prefix) :])
    if not match:
        return None
    major, minor, patch = (int(part) for part in match.groups())
    return major, minor, patch


def find_previous_tag(repo_root: Path, current_tag: str, tag_prefix: str) -> str | None:
    """Return the newest tag whose version precedes the current release.

    A higher version tag, such as an abandoned Release Please tag, is never a
    valid base: selecting it would silently drop real changes from the range.
    """
    tags = run_git(repo_root, "tag", "--list", f"{tag_prefix}*", "--sort=-v:refname").splitlines()
    current_key = _stable_version_key(current_tag, tag_prefix)
    for tag in tags:
        if not tag or tag == current_tag:
            continue
        tag_key = _stable_version_key(tag, tag_prefix)
        if current_key is None or (tag_key is not None and tag_key < current_key):
            return tag
    return None


def commits_in_range(
    repo_root: Path,
    previous_tag: str | None,
    current_tag: str,
    paths: Sequence[str],
    exclude_paths: Sequence[str] = (),
    exclude_companion_paths: Sequence[str] = (),
) -> list[CommitRecord]:
    range_spec = f"{previous_tag}..{current_tag}" if previous_tag else current_tag
    pathspecs = [*paths, *(f":(exclude){path}" for path in exclude_paths)]
    shas = run_git(repo_root, "log", "--reverse", "--format=%H", range_spec, "--", *pathspecs)
    records: list[CommitRecord] = []
    for commit_sha in shas.splitlines():
        if not commit_sha:
            continue
        if exclude_companion_paths:
            changed_files = run_git(
                repo_root,
                "show",
                "--format=",
                "--name-only",
                commit_sha,
            ).splitlines()
            owns_excluded_path = any(
                file == excluded or file.startswith(f"{excluded}/")
                for file in changed_files
                for excluded in exclude_paths
            )
            only_excluded_or_companion = all(
                file in exclude_companion_paths
                or any(
                    file == excluded or file.startswith(f"{excluded}/")
                    for excluded in exclude_paths
                )
                for file in changed_files
            )
            if owns_excluded_path and only_excluded_or_companion:
                continue
        raw = run_git(repo_root, "show", "-s", "--format=%s%x00%B", commit_sha)
        subject, _, body = raw.partition("\x00")
        records.append(CommitRecord(commit_sha, subject.strip(), body.strip()))
    return records


def is_release_metadata_only_commit(
    repo_root: Path,
    commit_sha: str,
    paths: Sequence[str],
    exclude_paths: Sequence[str],
    metadata_paths: Sequence[str],
) -> bool:
    """Return whether a commit's in-scope diff touches only release metadata files."""
    if not metadata_paths:
        return False
    pathspecs = [*paths, *(f":(exclude){path}" for path in exclude_paths)]
    changed_files = [
        file
        for file in run_git(
            repo_root, "show", "--format=", "--name-only", commit_sha, "--", *pathspecs
        ).splitlines()
        if file
    ]
    return bool(changed_files) and all(file in metadata_paths for file in changed_files)


def parse_conventional_line(line: str) -> ConventionalEntry | None:
    match = CONVENTIONAL_RE.match(line.strip())
    if not match:
        return None
    summary = TRAILING_PR_RE.sub("", match.group("summary").strip()).strip().rstrip(".")
    return ConventionalEntry(
        change_type=match.group("type"),
        scope=match.group("scope"),
        summary=summary,
        breaking=bool(match.group("breaking")),
    )


def release_entries(
    subject: str,
    commit_body: str,
    pull_body: str,
    *,
    allowed_types: set[str] = RELEASING_TYPES,
) -> list[ConventionalEntry]:
    override = OVERRIDE_RE.search(pull_body or "")
    candidates = override.group("body").splitlines() if override else [subject]
    entries = [entry for line in candidates if (entry := parse_conventional_line(line))]
    if "BREAKING CHANGE:" in commit_body or "BREAKING-CHANGE:" in commit_body:
        entries = [
            ConventionalEntry(entry.change_type, entry.scope, entry.summary, True)
            for entry in entries
        ]
    return [entry for entry in entries if entry.change_type in allowed_types]


def is_installer_bookkeeping_pr(
    *,
    title: str,
    head_ref: str,
    head_repository: str,
    repository: str,
    changed_paths: Sequence[str],
) -> bool:
    """Return whether this is the release workflow's installer-version bookkeeping PR.

    The PR is opened before any label can exist (gh applies labels after the
    create call, and the app's label event cannot re-run the opened check in
    time), so the validator recognises it by what it is: a same-repository
    branch with the workflow's name, the exact bookkeeping title and a diff
    limited to the three installer-version files. All four must hold.
    """
    return (
        bool(repository)
        and head_repository == repository
        and INSTALLER_BOOKKEEPING_BRANCH_RE.match(head_ref) is not None
        and PUBLISHED_INSTALLER_BUMP_RE.match(title) is not None
        and bool(changed_paths)
        and set(changed_paths) <= INSTALLER_BOOKKEEPING_PATHS
    )


def validate_pr_title(
    title: str,
    *,
    require_release: bool = False,
    allow_non_release: bool = False,
    forbid_any_releasing_title: bool = False,
    pull_body: str = "",
) -> None:
    entry = parse_conventional_line(title)
    if not entry:
        raise ReleaseError(
            "pull request title must use Conventional Commit syntax, for example "
            "'fix(driver): preserve input while reconnecting'"
        )
    if entry.change_type not in ALLOWED_TITLE_TYPES:
        allowed = ", ".join(sorted(ALLOWED_TITLE_TYPES))
        raise ReleaseError(
            f"unsupported pull request type '{entry.change_type}'; use one of: {allowed}"
        )
    override = OVERRIDE_RE.search(pull_body or "")
    override_entries = (
        [
            parsed
            for line in override.group("body").splitlines()
            if (parsed := parse_conventional_line(line))
        ]
        if override
        else []
    )
    forbidden_entries = [entry, *override_entries]
    if forbid_any_releasing_title and any(
        candidate.change_type in RELEASING_TYPES or candidate.breaking
        for candidate in forbidden_entries
    ):
        raise ReleaseError(
            "Perception changes that also modify shared Cargo metadata cannot use a "
            "releasing or breaking title or commit override because Release Please would "
            "also classify the commit as a Driver release; use an accurate non-releasing "
            "type with the 'no-release' label"
        )
    if require_release and entry.change_type not in RELEASING_TYPES and not allow_non_release:
        raise ReleaseError(
            f"pull request type '{entry.change_type}' makes Release Please skip changes to "
            "release-tracked product files; use 'fix(scope): ...' for a patch, "
            "'feat(scope): ...' for a minor release, 'feat(scope)!: ...' for a breaking "
            "release, or add the 'no-release' label when the change is intentionally "
            "non-releasing"
        )


def is_perception_only_diff(paths: Sequence[str]) -> bool:
    """Return whether the complete diff is Perception-owned plus allowed companions."""
    perception_owned = False
    for path in paths:
        if path in PERCEPTION_EXACT_PATHS or any(
            path == root or path.startswith(f"{root}/") for root in PERCEPTION_OWNED_PATHS
        ):
            perception_owned = True
            continue
        if path in PERCEPTION_COMPANION_PATHS:
            continue
        return False
    return perception_owned


def login_from_email(email: str, overrides: Mapping[str, str]) -> str | None:
    normalized = email.strip().lower()
    if normalized in overrides:
        return overrides[normalized]
    match = NOREPLY_RE.match(normalized)
    return match.group("login") if match else None


def lookup_email_login(github: Any, email: str) -> str | None:
    """Best-effort GitHub account lookup by public email; never raises."""
    lookup = getattr(github, "login_for_email", None)
    if lookup is None:
        return None
    try:
        return lookup(email) or None
    except (ReleaseError, OSError, ValueError):
        return None


def pull_commit_email_logins(github: Any, repository: str, number: int) -> dict[str, str]:
    """Map each commit email GitHub links to an account, from the commits API.

    Uses ``author.login`` for the author email and ``committer.login`` for the
    committer email of every commit in the pull request. Best effort.
    """
    fetch = getattr(github, "pull_commits", None)
    if fetch is None or not number:
        return {}
    try:
        commits = fetch(repository, number)
    except (ReleaseError, OSError, ValueError):
        return {}
    return commit_email_logins(commits)


def commit_email_logins(commits: Iterable[Mapping[str, Any]]) -> dict[str, str]:
    """Map each commit email GitHub links to an account in commits-API items."""
    logins: dict[str, str] = {}
    for item in commits:
        commit = item.get("commit") or {}
        for role in ("author", "committer"):
            email = str((commit.get(role) or {}).get("email") or "").strip().lower()
            login = str((item.get(role) or {}).get("login") or "").strip()
            if email and login:
                logins.setdefault(email, login)
    return logins


def display_name_credit(name: str) -> str:
    """A safe plain-text display name: never an @-mention, no markup."""
    cleaned = re.sub(r"[\r\n\t]+", " ", name)
    cleaned = re.sub(r"[@<>\[\]`*|\\]", "", cleaned)
    return re.sub(r"\s+", " ", cleaned).strip()[:80]


def is_bot(login: str, configured_bots: set[str]) -> bool:
    lowered = login.lower()
    return lowered.endswith("[bot]") or lowered in configured_bots


def is_external(association: str | None, login: str, internal_handles: set[str]) -> bool:
    if login.lower() in internal_handles:
        return False
    return (association or "").upper() not in ASSOCIATION_INTERNAL


def _local_reference_numbers(
    pattern: re.Pattern[str], text: str, repository: str | None
) -> list[int]:
    numbers = {
        int(match.group("number"))
        for match in pattern.finditer(text or "")
        if not match.group("repository")
        or not repository
        or match.group("repository").lower() == repository.lower()
    }
    return sorted(numbers)


def linked_issue_numbers(pull_body: str, repository: str | None = None) -> list[int]:
    return _local_reference_numbers(ISSUE_RE, pull_body, repository)


def source_pull_numbers(text: str, repository: str | None = None) -> list[int]:
    return sorted(
        {
            *_local_reference_numbers(SOURCE_PR_RE, text, repository),
            *_local_reference_numbers(CHERRY_PICKED_SOURCE_PR_RE, text, repository),
            *_local_reference_numbers(CHERRY_PICKED_FROM_PR_RE, text, repository),
            *_local_reference_numbers(VERIFIED_IDENTITY_PR_RE, text, repository),
        }
    )


def _normalized_map(config: Mapping[str, Any], key: str) -> dict[str, str]:
    return {
        str(identity).strip().lower(): str(login).strip()
        for identity, login in dict(config.get(key, {})).items()
    }


def _normalized_set(config: Mapping[str, Any], key: str) -> set[str]:
    return {str(item).strip().lower() for item in config.get(key, [])}


def unresolved_coauthor_identities(
    commits: Sequence[CommitRecord], config: Mapping[str, Any]
) -> list[dict[str, str]]:
    """Return commit trailers that cannot resolve to a trusted contributor."""
    ignored = _normalized_set(config, "ignoredCoauthorEmails")
    overrides = _normalized_map(config, "identityOverrides")
    coauthor_overrides = _normalized_map(config, "coauthorOverrides")
    unresolved: dict[tuple[str, str], dict[str, str]] = {}
    for commit in commits:
        for match in COAUTHOR_RE.finditer(commit.body):
            name = match.group("name").strip() or "unknown"
            email = match.group("email").strip().lower()
            if not email or email in ignored:
                continue
            identity = f"{name} <{email}>".lower()
            login = coauthor_overrides.get(identity) or login_from_email(email, overrides)
            if login:
                continue
            unresolved.setdefault(
                (commit.sha, email), {"sha": commit.sha, "name": name, "email": email}
            )
    return sorted(unresolved.values(), key=lambda item: (item["email"], item["sha"]))


def resolve_login(
    config: Mapping[str, Any],
    name: str,
    email: str,
    linked_login: str = "",
    github: Any = None,
    email_logins: Mapping[str, str] | None = None,
) -> str | None:
    return (
        linked_login
        or _normalized_map(config, "coauthorOverrides").get(f"{name.strip()} <{email}>".lower())
        or login_from_email(email, _normalized_map(config, "identityOverrides"))
        or (email_logins or {}).get(email)
        or lookup_email_login(github, email)
        or None
    )


def unsigned_cla_contributors(
    *,
    repository: str,
    pull: Mapping[str, Any],
    commits: Sequence[Mapping[str, Any]],
    config: Mapping[str, Any],
    signed: set[str],
    github: GitHubClient,
) -> list[str]:
    problems: list[str] = []
    bots = _normalized_set(config, "bots")
    ignored = _normalized_set(config, "ignoredCoauthorEmails")
    unsigned: dict[str, set[int]] = defaultdict(set)

    def add(
        number: int,
        name: str,
        email: str,
        linked_login: str = "",
        email_logins: Mapping[str, str] | None = None,
    ) -> None:
        email = email.strip().lower()
        login = resolve_login(config, name, email, linked_login, github, email_logins)
        if email in ignored or (login and (is_bot(login, bots) or login.lower() in signed)):
            return
        person = f"@{login}" if login else f"{name.strip()} <{email}> (no GitHub login)"
        unsigned[person].add(number)

    def add_pull(
        number: int, source: Mapping[str, Any], items: Iterable[Mapping[str, Any]]
    ) -> set[int]:
        add(number, "", "", str((source.get("user") or {}).get("login") or ""))
        sources = set(source_pull_numbers(str(source.get("body") or ""), repository))
        items = list(items)
        # A trailer email that a commit in this pull request links to an account
        # is that account, as in release attribution.
        email_logins = commit_email_logins(items)
        for item in items:
            commit = item.get("commit") or {}
            author = commit.get("author") or {}
            linked_author = str((item.get("author") or {}).get("login") or "")
            add(
                number, str(author.get("name") or ""), str(author.get("email") or ""), linked_author
            )
            message = str(commit.get("message") or "")
            for match in COAUTHOR_RE.finditer(message):
                add(number, match.group("name"), match.group("email"), "", email_logins)
            sources.update(source_pull_numbers(message, repository))
        return sources

    pull_number = int(pull.get("number") or 0)
    for number in sorted(add_pull(pull_number, pull, commits) - {pull_number}):
        try:
            source = github.pull(repository, number)
            items = github.all_pull_commits(repository, {**source, "number": number})
        except CLA_LOOKUP_ERRORS as error:
            problems.append(f"could not read source pull request #{number}: {error}")
            continue
        add_pull(number, source, items)
    return problems + [
        f"{person} has not signed the CLA; sign it on "
        + " or ".join(f"#{n}" for n in sorted(numbers))
        for person, numbers in sorted(unsigned.items())
    ]


def validate_pr_cla(*, repository: str, number: int, config_path: Path, github: GitHubClient) -> None:
    """Enforce the CLA on Spaces paths; warn about every problem elsewhere."""
    try:
        paths = github.pull_files(repository, number)
    except (ReleaseError, OSError, ValueError) as error:
        raise ReleaseError(
            f"cannot read the changed files of pull request #{number}; "
            f"treating it as touching Spaces paths: {error}"
        ) from error
    strict = any(path and path.startswith(CLA_STRICT_PATHS) for path in paths)
    problems: list[str] = []
    pull = commits = config = None
    signed: set[str] | None = None
    try:
        pull = github.pull(repository, number)
        expected = pull.get("changed_files")
        if not isinstance(expected, int) or expected != len(paths) or not all(paths):
            problems.append(f"changed files of pull request #{number} are incomplete")
    except CLA_LOOKUP_ERRORS as error:
        problems.append(f"could not read pull request #{number}: {error}")
    names: set[str] | None = None
    try:
        entries = github.file_json(repository, CLA_SIGNATURES_PATH, CLA_SIGNATURES_BRANCH).get(
            "signedContributors"
        )
        if isinstance(entries, list):
            names = {
                str(entry.get("name") or "").lower() for entry in entries if isinstance(entry, Mapping)
            }
        else:
            problems.append(
                "signatures/version1/cla.json on cla-signatures has no signedContributors list"
            )
    except CLA_LOOKUP_ERRORS as error:
        problems.append(f"signatures/version1/cla.json on cla-signatures could not be read: {error}")
    allowed: set[str] | None = None
    try:
        match = CLA_ALLOWLIST_RE.search(CLA_WORKFLOW.read_text())
    except (OSError, ValueError):
        match = None
    if match:
        allowed = {login.strip().lower() for login in match.group("logins").split(",")}
    else:
        problems.append(".github/workflows/cla.yml has no readable allowlist")
    try:
        config = json.loads(config_path.read_text())
        if pull is not None:
            commits = github.all_pull_commits(repository, {**pull, "number": number})
    except CLA_LOOKUP_ERRORS as error:
        problems.append(f"could not read the pull request commits or attribution config: {error}")
    if names is not None and allowed is not None:
        signed = names | allowed
    if signed is not None and pull is not None and commits is not None and config is not None:
        problems += unsigned_cla_contributors(
            repository=repository,
            pull=pull,
            commits=commits,
            config=config,
            signed=signed,
            github=github,
        )
    if problems and strict:
        raise ReleaseError(
            "CLA is not signed or could not be verified on a pull request touching Spaces paths:\n- "
            + "\n- ".join(problems)
        )
    for problem in problems:
        print(f"::warning::{problem}")


def is_clean_main_sync(github, repository, sha, parents, main_sha) -> bool:
    if len(parents) != 2 or not main_sha:
        return False
    try:
        ancestry = github.get(f"repos/{repository}/compare/{parents[1]}...{main_sha}")
        if ancestry.get("status") not in {"ahead", "identical"}:
            return False
        changed_paths = []
        for parent in parents:
            files = github.get(f"repos/{repository}/compare/{parent}...{sha}").get("files")
            if files is None or len(files) >= 300:
                return False
            changed_paths.append(
                {file.get(key) for file in files for key in ("filename", "previous_filename")}
                - {None}
            )
        return changed_paths[0].isdisjoint(changed_paths[1])
    except (ReleaseError, OSError, ValueError, KeyError, TypeError):
        return False


def validate_pr_attribution(
    *,
    repository: str,
    pull: Mapping[str, Any],
    commits: Sequence[Mapping[str, Any]],
    base_config: Mapping[str, Any],
    identity_changes: Mapping[str, str | None],
    github: GitHubClient,
    main_sha: str = "",
) -> None:
    """Fail closed when preserved human authorship cannot reach a GitHub login.

    The base configuration is trusted policy. The pull request's configuration
    may only satisfy a new identity mapping when an explicitly referenced,
    same-repository source pull request verifies the exact GitHub login.
    """

    bots = _normalized_set(base_config, "bots")
    internal = _normalized_set(base_config, "internalHandles")
    opt_out = _normalized_set(base_config, "optOutHandles")
    ignored = _normalized_set(base_config, "ignoredCoauthorEmails")
    base_overrides = _normalized_map(base_config, "identityOverrides")

    override_errors = [
        f"{email}={login!r} (expected {base_overrides[email]!r})"
        for email, login in sorted(identity_changes.items())
        if email in base_overrides and login != base_overrides[email]
    ]
    if override_errors:
        raise ReleaseError(
            "the pull request removes or changes trusted identityOverrides: "
            + ", ".join(override_errors)
        )

    pull_number = int(pull.get("number") or 0)
    pull_login = str((pull.get("user") or {}).get("login") or "").strip()
    pull_body_sources = source_pull_numbers(str(pull.get("body") or ""), repository)
    all_pr_sources = set(pull_body_sources)
    unresolved: dict[str, dict[str, Any]] = {}
    preserved_authors: list[dict[str, Any]] = []
    early_errors: list[str] = []

    commit_shas = {str(item.get("sha") or "") for item in commits}
    credited_coauthors: set[str] = set()
    for item in commits:
        message = str((item.get("commit") or {}).get("message") or "")
        for match in COAUTHOR_RE.finditer(message):
            email = match.group("email").strip().lower()
            login = resolve_login(base_config, match.group("name"), email, "", github)
            if login and email not in ignored:
                credited_coauthors.add(login.lower())

    def record_unresolved(
        *, email: str, name: str, sha: str, kind: str, references: Sequence[int]
    ) -> None:
        normalized_email = email.strip().lower()
        if not normalized_email:
            raise ReleaseError(f"commit {sha} has a {kind} with no email address")
        item = unresolved.setdefault(
            normalized_email,
            {"names": set(), "shas": set(), "kinds": set(), "references": set()},
        )
        item["names"].add(name.strip() or "unknown")
        item["shas"].add(sha)
        item["kinds"].add(kind)
        item["references"].update(references)

    for item in commits:
        sha = str(item.get("sha") or "unknown")
        commit = item.get("commit") or {}
        message = str(commit.get("message") or "")
        commit_sources = source_pull_numbers(message, repository)
        all_pr_sources.update(commit_sources)
        references = commit_sources or pull_body_sources

        author = commit.get("author") or {}
        author_name = str(author.get("name") or "")
        author_email = str(author.get("email") or "").strip().lower()
        linked_author = str((item.get("author") or {}).get("login") or "").strip()
        author_login = resolve_login(base_config, author_name, author_email, linked_author, github)
        parents = [str(parent.get("sha") or "") for parent in item.get("parents") or []]
        is_base_sync_merge = len(parents) > 1 and any(
            parent and parent not in commit_shas for parent in parents[1:]
        )
        unlinked_author = not author_login and author_email not in ignored
        distinct_external_author = bool(author_login) and (
            author_login.lower() != pull_login.lower()
            and not is_bot(author_login, bots)
            and author_login.lower() not in internal
            and author_login.lower() not in opt_out
        )
        # An ordinary direct PR author is credited from pull-request metadata even
        # when their commit email is private. A distinct unlinked author committed
        # by the landing PR author is a strong cherry-pick/preservation signal.
        #
        # A base synchronization merge imports a parent outside the PR commit set,
        # so it is not salvaged contributor work. Its distinct author must still
        # have explicit coauthor credit elsewhere in the PR unless it is a clean main sync.
        if is_base_sync_merge and distinct_external_author:
            if author_login.lower() not in credited_coauthors and not is_clean_main_sync(
                github, repository, sha, parents, main_sha
            ):
                trailer = f"Co-authored-by: {author_name} <{author_email}>"
                early_errors.append(
                    f"base synchronization merge {sha} is authored by @{author_login}, "
                    "distinct from the landing PR author, but that contribution is not "
                    f"credited; add `{trailer}` to a commit in this PR"
                )
        elif unlinked_author:
            record_unresolved(
                email=author_email,
                name=author_name,
                sha=sha,
                kind="unlinked commit author (would become a squash coauthor)",
                references=references,
            )
        elif distinct_external_author:
            if not references:
                early_errors.append(
                    f"commit {sha} is authored by @{author_login}, distinct from landing "
                    f"PR author @{pull_login or 'unknown'}, but has no explicit source PR; "
                    "add `Salvaged from #<pr>` so release attribution preserves the author"
                )
            else:
                preserved_authors.append(
                    {
                        "login": author_login,
                        "sha": sha,
                        "references": set(references),
                    }
                )

        for match in COAUTHOR_RE.finditer(message):
            name = match.group("name").strip()
            email = match.group("email").strip().lower()
            login = resolve_login(base_config, name, email, "", github)
            if email in ignored:
                continue
            if login and (
                is_bot(login, bots)
                or login.lower() in internal
                or login.lower() in opt_out
                or login.lower() == pull_login.lower()
            ):
                continue
            if not login:
                record_unresolved(
                    email=email,
                    name=name,
                    sha=sha,
                    kind="coauthor",
                    references=references,
                )

    new_overrides = {
        email: login
        for email, login in identity_changes.items()
        if login is not None and email not in base_overrides
    }
    if not unresolved and not new_overrides and not preserved_authors and not early_errors:
        return

    source_evidence: dict[int, tuple[str, set[str]]] = {}
    all_references = sorted(
        {
            *all_pr_sources,
            *{number for item in unresolved.values() for number in item["references"]},
        }
    )
    for number in all_references:
        if number == pull_number:
            raise ReleaseError(f"source pull request #{number} is the landing pull request itself")
        source = github.pull(repository, number)
        if int(source.get("number") or 0) != number:
            raise ReleaseError(f"source pull request #{number} could not be verified")
        login = str((source.get("user") or {}).get("login") or "").strip()
        if not login:
            raise ReleaseError(f"source pull request #{number} has no GitHub author")
        source_emails = {
            str(((item.get("commit") or {}).get("author") or {}).get("email") or "").strip().lower()
            for item in github.pull_commits(repository, number)
        }
        source_evidence[number] = (login, source_emails - {""})

    suggestions: dict[str, str] = {}
    errors: list[str] = list(early_errors)
    identities = {
        email: {
            "references": set(identity["references"]),
            "location": ", ".join(sorted(identity["shas"])),
            "description": "/".join(sorted(identity["kinds"])),
        }
        for email, identity in unresolved.items()
    }
    for email in new_overrides:
        identities.setdefault(
            email,
            {
                "references": set(all_pr_sources),
                "location": "the identityOverrides change",
                "description": "new identity override",
            },
        )

    for email, identity in sorted(identities.items()):
        references = sorted(identity["references"])
        if not references:
            errors.append(
                f"{email} ({identity['description']}; {identity['location']}) is "
                "unresolved and has no explicit same-repository source PR; use a linked "
                "GitHub/noreply email or add `Salvaged from #<pr>`"
            )
            continue
        verified = {
            source_evidence[number][0]
            for number in references
            if email in source_evidence[number][1]
        }
        if not verified:
            refs = ", ".join(f"#{number}" for number in references)
            errors.append(
                f"{email} is not an exact commit-author email in the referenced source "
                f"pull request(s) {refs}; use verifiable provenance instead of guessing"
            )
            continue
        logins = verified
        if len(logins) != 1:
            refs = ", ".join(
                f"#{number}=@{source_evidence[number][0]}"
                for number in references
                if email in source_evidence[number][1]
            )
            errors.append(
                f"{email} has ambiguous source-PR authors ({refs}); reference exactly one "
                "contributor identity"
            )
            continue
        suggestions[email] = next(iter(logins))

    for author in preserved_authors:
        referenced_logins = {source_evidence[number][0] for number in author["references"]}
        if author["login"] not in referenced_logins:
            refs = ", ".join(
                f"#{number}=@{source_evidence[number][0]}"
                for number in sorted(author["references"])
            )
            errors.append(
                f"commit {author['sha']} is authored by @{author['login']}, but its "
                f"source reference(s) identify {refs}; reference that author's source PR"
            )

    for email, expected in sorted(suggestions.items()):
        actual = identity_changes.get(email)
        if actual != expected:
            fragment = json.dumps(
                {"identityOverrides": {email: expected}}, indent=2, sort_keys=True
            )
            if actual:
                errors.append(
                    f"identityOverrides maps {email} to @{actual}, but the verified source "
                    f"PR author is @{expected}; use this exact JSON:\n{fragment}"
                )
            else:
                errors.append(
                    f"verified source PR maps {email} uniquely to @{expected}; add this exact "
                    f"JSON to .github/release-attribution-config.json in this PR:\n{fragment}"
                )

    if errors:
        raise ReleaseError("contributor attribution is not merge-ready:\n- " + "\n- ".join(errors))


def select_pull(pulls: Sequence[Mapping[str, Any]], commit_sha: str) -> Mapping[str, Any]:
    if not pulls:
        raise ReleaseError(f"commit {commit_sha} is not associated with a pull request")
    exact = [pull for pull in pulls if pull.get("merge_commit_sha") == commit_sha]
    candidates = exact or [pull for pull in pulls if pull.get("merged_at")]
    if not candidates:
        candidates = list(pulls)
    candidates = sorted(candidates, key=lambda pull: int(pull.get("number", 0)))
    return candidates[-1]


def resolve_pull_for_commit(
    github: GitHubClient,
    repository: str,
    commit: CommitRecord,
    *,
    required: bool = True,
) -> Mapping[str, Any] | None:
    """Resolve a commit to its merged PR, including an exact squash-title fallback."""
    pulls = github.pulls_for_commit(repository, commit.sha)
    if pulls:
        selected = select_pull(pulls, commit.sha)
        return github.pull(repository, int(selected["number"]))

    reference = TRAILING_PR_RE.search(commit.subject)
    if not reference:
        if not required:
            return None
        raise ReleaseError(f"commit {commit.sha} is not associated with a pull request")

    pull = github.pull(repository, int(reference.group("number")))
    expected_title = TRAILING_PR_RE.sub("", commit.subject).strip()
    if not pull.get("merged_at") or str(pull.get("title") or "").strip() != expected_title:
        raise ReleaseError(
            f"commit {commit.sha} has an unverified pull request suffix "
            f"#{reference.group('number')}"
        )
    return pull


def contributor(
    login: str,
    role: str,
    external: bool,
) -> dict[str, Any]:
    return {"login": login, "role": role, "external": external}


def merge_contributors(items: Iterable[Mapping[str, Any]]) -> list[dict[str, Any]]:
    by_login: dict[str, dict[str, Any]] = {}
    for item in items:
        login = str(item["login"])
        mention = bool(item.get("mention", True))
        key = login.lower() if mention else f"name:{login.lower()}"
        existing = by_login.setdefault(
            key,
            {
                "login": login,
                "roles": set(),
                "external": bool(item.get("external", True)),
                "mention": mention,
            },
        )
        existing["roles"].add(str(item["role"]))
        existing["external"] = existing["external"] and bool(item.get("external", True))
    merged = []
    for item in by_login.values():
        row = {
            "login": item["login"],
            "roles": sorted(item["roles"], key=lambda role: ROLE_ORDER.get(role, 99)),
            "external": item["external"],
        }
        if not item["mention"]:
            row["mention"] = False
        merged.append(row)
    return sorted(merged, key=lambda value: (value.get("mention") is False, value["login"].lower()))


def asset_checksums(asset_dir: Path | None) -> list[dict[str, Any]]:
    if not asset_dir:
        return []
    assets: list[dict[str, Any]] = []
    for path in sorted(asset_dir.rglob("*")):
        if not path.is_file() or path.name in {
            "release-manifest.json",
            "release-body.md",
            "release-social.txt",
            "release-card.svg",
            "release-card.png",
        }:
            continue
        digest = sha256(path.read_bytes()).hexdigest()
        assets.append(
            {
                "name": path.relative_to(asset_dir).as_posix(),
                "bytes": path.stat().st_size,
                "sha256": digest,
            }
        )
    return assets


def merging_maintainer_squash_coauthor(
    pull: Mapping[str, Any],
    name: str,
    github: GitHubClient,
    repository: str,
    internal_handles: set[str],
) -> str | None:
    """The internal maintainer behind a GitHub-generated squash co-author trailer.

    When a maintainer pushes commits onto someone else's pull request and then
    squash-merges it, GitHub writes ``Co-authored-by: <commit author name>
    <account email>`` using that account's own (often private) email, which no
    commit in the pull request carries. Such a trailer resolves to the merging
    account only when every one of these holds:

    - that account merged the pull request;
    - it is listed in ``internalHandles`` (so no external contributor's credit
      can be claimed or moved this way); and
    - one of the pull request's commits is linked by GitHub to that account and
      its git author name is exactly the trailer's name.

    Anything else stays unresolved and fails closed.
    """
    number = int(pull.get("number") or 0)
    if not number:
        return None
    merged_by = pull.get("merged_by")
    if not merged_by:
        merged_by = github.pull(repository, number).get("merged_by")
    merger = str((merged_by or {}).get("login") or "").strip()
    if not merger or merger.lower() not in internal_handles:
        return None
    wanted = name.strip().lower()
    if not wanted:
        return None
    for item in github.pull_commits(repository, number):
        linked = str((item.get("author") or {}).get("login") or "").strip()
        author_name = str(((item.get("commit") or {}).get("author") or {}).get("name") or "")
        if linked.lower() == merger.lower() and author_name.strip().lower() == wanted:
            return merger
    return None


def _change_contributors(
    pull: Mapping[str, Any],
    commit: CommitRecord,
    github: GitHubClient,
    repository: str,
    config: Mapping[str, Any],
    unresolved: list[dict[str, str]] | None = None,
) -> tuple[list[dict[str, Any]], list[int], bool]:
    """Credit everyone behind one change; attribution is best effort and never raises.

    A trailer resolves, in order, through ``coauthorOverrides``/``identityOverrides``
    or a noreply email, the merging maintainer's squash trailer, the commits API
    ``author.login``/``committer.login`` of the pull request's commits, and a
    GitHub search by public email. Whatever stays unresolved is credited by
    display name without an @-mention and appended to ``unresolved`` for the
    rolling maintainer issue.
    """
    bots = {str(item).lower() for item in config.get("bots", [])}
    overrides = {
        str(email).lower(): str(login)
        for email, login in dict(config.get("identityOverrides", {})).items()
    }
    coauthor_overrides = {
        str(identity).lower(): str(login)
        for identity, login in dict(config.get("coauthorOverrides", {})).items()
    }
    ignored_coauthor_emails = {
        str(item).lower() for item in config.get("ignoredCoauthorEmails", [])
    }
    internal = {str(item).lower() for item in config.get("internalHandles", [])}
    opt_out = {str(item).lower() for item in config.get("optOutHandles", [])}
    items: list[dict[str, Any]] = []
    pull_logins: dict[str, str] | None = None

    author_login = str((pull.get("user") or {}).get("login") or "")
    if author_login and not is_bot(author_login, bots) and author_login.lower() not in opt_out:
        items.append(
            contributor(
                author_login,
                "author",
                is_external(str(pull.get("author_association") or ""), author_login, internal),
            )
        )

    for match in COAUTHOR_RE.finditer(commit.body):
        email = match.group("email").strip().lower()
        if email in ignored_coauthor_emails:
            continue
        identity = f"{match.group('name').strip()} <{email}>".lower()
        login = coauthor_overrides.get(identity) or login_from_email(email, overrides)
        if not login:
            login = merging_maintainer_squash_coauthor(
                pull, match.group("name"), github, repository, internal
            )
        if not login:
            if pull_logins is None:
                pull_logins = pull_commit_email_logins(
                    github, repository, int(pull.get("number") or 0)
                )
            login = pull_logins.get(email) or lookup_email_login(github, email)
        if not login:
            display = display_name_credit(match.group("name"))
            if unresolved is not None:
                unresolved.append(
                    {
                        "sha": commit.sha,
                        "name": match.group("name").strip() or "unknown",
                        "email": email,
                    }
                )
            if display and display.lower() != "unknown":
                items.append(
                    {"login": display, "role": "coauthor", "external": True, "mention": False}
                )
            continue
        if is_bot(login, bots) or login.lower() in opt_out:
            continue
        items.append(contributor(login, "coauthor", login.lower() not in internal))

    source_numbers = source_pull_numbers(f"{commit.body}\n{pull.get('body') or ''}", repository)
    for number in source_numbers:
        source = github.pull(repository, number)
        login = str((source.get("user") or {}).get("login") or "")
        if not login or is_bot(login, bots) or login.lower() in opt_out:
            continue
        items.append(
            contributor(
                login,
                "coauthor",
                is_external(str(source.get("author_association") or ""), login, internal),
            )
        )

    issues = linked_issue_numbers(str(pull.get("body") or ""), repository)
    for number in issues:
        issue = github.issue(repository, number)
        if issue.get("pull_request"):
            continue
        login = str((issue.get("user") or {}).get("login") or "")
        if not login or is_bot(login, bots) or login.lower() in opt_out:
            continue
        items.append(
            contributor(
                login,
                "reporter",
                is_external(str(issue.get("author_association") or ""), login, internal),
            )
        )

    labels = {str((label or {}).get("name") or "") for label in pull.get("labels", [])}
    return _dedupe_change_contributors(items), issues, "release-visual" in labels


def _dedupe_change_contributors(items: Iterable[Mapping[str, Any]]) -> list[dict[str, Any]]:
    unique: dict[tuple[str, str, str], dict[str, Any]] = {}
    for item in items:
        key = (
            str(item["login"]).lower(),
            str(item["role"]),
            str(item.get("mention", True)),
        )
        unique[key] = dict(item)
    return sorted(
        unique.values(),
        key=lambda item: (ROLE_ORDER.get(str(item["role"]), 99), str(item["login"]).lower()),
    )


def extract_changelog_section(changelog: Path, version: str) -> str:
    content = changelog.read_text()
    pattern = re.compile(
        rf"^##\s+(?:\[{re.escape(version)}\]|{re.escape(version)})(?:\s|\(|$).*?(?=^##\s|\Z)",
        re.MULTILINE | re.DOTALL,
    )
    match = pattern.search(content)
    if not match:
        raise ReleaseError(f"{changelog} has no changelog section for {version}")
    return match.group(0).rstrip() + "\n"


def load_changelog_addenda(path: Path | None, tag: str) -> dict[int, str]:
    """Pull requests a reviewed file on main accepts as tagged but not in the changelog.

    A pull request that merges after Release Please built its PR is in the tag
    but not in the immutable changelog. The file lives in the release-control
    checkout (main), never in the tag, so a reviewed PR is the only way to add
    an entry. Each entry needs a reason. The release notes still list the pull
    request because they come from git.
    """
    if path is None:
        return {}
    entry = json.loads(path.read_text()).get(tag) or {}
    pulls = entry.get("pull_requests") or {}
    if not isinstance(pulls, dict):
        raise ReleaseError(f"{path}: {tag} pull_requests must map a number to a reason")
    result: dict[int, str] = {}
    for number, reason in pulls.items():
        if not str(number).isdigit() or not isinstance(reason, str) or not reason.strip():
            raise ReleaseError(f"{path}: {tag} needs a numeric pull request and a reason")
        result[int(number)] = reason.strip()
    return result


def changelog_references_change(
    changelog_section: str,
    pull_number: int,
    commit_shas: Iterable[str],
) -> bool:
    """Accept Release Please's PR link or its verified commit-link fallback."""
    if f"#{pull_number}" in changelog_section or f"/pull/{pull_number}" in changelog_section:
        return True
    return any(commit_sha in changelog_section for commit_sha in commit_shas)


def release_bump(changes: Sequence[Mapping[str, Any]], version: str) -> str:
    """Classify a release using the same pre-major policy as Release Please."""
    major_match = re.match(r"^(?P<major>0|[1-9]\d*)\.", version)
    if not major_match:
        raise ReleaseError(f"release version is not semantic: {version}")
    if any(change["breaking"] for change in changes):
        return "minor" if int(major_match.group("major")) == 0 else "major"
    if any(change["type"] == "feat" for change in changes):
        return "minor"
    return "patch"


def build_manifest(
    *,
    repo_root: Path,
    repository: str,
    product: str,
    display_name: str,
    version: str,
    tag: str,
    previous_tag: str | None,
    expected_sha: str,
    paths: Sequence[str],
    changelog_path: Path,
    attribution_config: Mapping[str, Any],
    github: GitHubClient,
    release_ref: str | None = None,
    exclude_paths: Sequence[str] = (),
    exclude_companion_paths: Sequence[str] = (),
    release_metadata_paths: Sequence[str] = (),
    asset_dir: Path | None = None,
    channel: str = "stable",
    changelog_addenda: Mapping[int, str] | None = None,
) -> dict[str, Any]:
    if channel not in {"stable", "nightly"}:
        raise ReleaseError(f"unsupported release channel: {channel}")
    current_ref = release_ref or tag
    actual_sha = resolve_tag_sha(repo_root, current_ref)
    if actual_sha != expected_sha:
        raise ReleaseError(
            f"release ref {current_ref} points to {actual_sha}, expected {expected_sha}"
        )

    changes: list[dict[str, Any]] = []
    seen_changes: set[tuple[int, str, str]] = set()
    pull_commits: dict[int, set[str]] = defaultdict(set)
    all_contributors: list[dict[str, Any]] = []
    visual_requested = False
    unresolved_identities: list[dict[str, str]] = []

    for commit in commits_in_range(
        repo_root,
        previous_tag,
        current_ref,
        paths,
        exclude_paths,
        exclude_companion_paths,
    ):
        if (
            re.match(r"^chore(?:\([^)]+\))?: release\b", commit.subject, re.IGNORECASE)
            or LEGACY_RELEASE_BUMP_RE.match(commit.subject)
            or PUBLISHED_INSTALLER_BUMP_RE.match(commit.subject)
        ):
            continue
        parsed_subject = parse_conventional_line(commit.subject)
        included_types = ALLOWED_TITLE_TYPES if channel == "nightly" else RELEASING_TYPES
        subject_is_included = bool(parsed_subject and parsed_subject.change_type in included_types)
        pull = resolve_pull_for_commit(
            github,
            repository,
            commit,
            required=subject_is_included,
        )
        if pull is None:
            continue
        pull_body = str(pull.get("body") or "")
        if not subject_is_included and not OVERRIDE_RE.search(pull_body):
            continue
        # A maintainer-labeled release-control pull request that only edits
        # version or changelog metadata is part of preparing this release, not
        # a product change the changelog must cite. Product diffs stay required.
        if (
            channel == "stable"
            and NO_RELEASE_LABEL in {str(label.get("name")) for label in pull.get("labels") or []}
            and is_release_metadata_only_commit(
                repo_root, commit.sha, paths, exclude_paths, release_metadata_paths
            )
        ):
            continue
        pull_number = int(pull["number"])
        pull_commits[pull_number].add(commit.sha)
        entries = release_entries(
            commit.subject,
            commit.body,
            pull_body,
            allowed_types=included_types,
        )
        if not entries:
            continue
        try:
            contributors, issues, pull_visual = _change_contributors(
                pull,
                commit,
                github,
                repository,
                attribution_config,
                unresolved=unresolved_identities,
            )
        except ReleaseError as error:
            raise ReleaseError(f"pull request #{pull_number}: {error}") from error
        visual_requested = visual_requested or pull_visual
        all_contributors.extend(contributors)

        for entry in entries:
            key = (pull_number, entry.change_type, entry.summary.lower())
            if key in seen_changes:
                continue
            seen_changes.add(key)
            changes.append(
                {
                    "type": entry.change_type,
                    "scope": entry.scope,
                    "summary": entry.summary,
                    "breaking": entry.breaking,
                    "pr": pull_number,
                    "issues": issues,
                    "contributors": contributors,
                }
            )

    if not changes and channel == "stable":
        raise ReleaseError(f"no releasing pull requests found for {tag}")

    if channel == "stable":
        changelog_content = extract_changelog_section(changelog_path, version)
        missing_prs = sorted(
            {
                int(change["pr"])
                for change in changes
                if int(change["pr"]) not in (changelog_addenda or {})
                and not changelog_references_change(
                    changelog_content,
                    int(change["pr"]),
                    pull_commits[int(change["pr"])],
                )
            }
        )
        if missing_prs:
            raise ReleaseError(f"changelog section is missing pull requests: {missing_prs}")
    else:
        changelog_content = changelog_path.read_text()

    bump = release_bump(changes, version) if changes else "patch"

    owner, repo = repository.split("/", 1)
    compare_target = actual_sha if channel == "nightly" else tag
    compare_url = (
        f"https://github.com/{owner}/{repo}/compare/{quote(previous_tag)}...{quote(compare_target)}"
        if previous_tag
        else f"https://github.com/{owner}/{repo}/releases/tag/{quote(tag)}"
    )
    manifest = {
        "schema": (
            f"https://raw.githubusercontent.com/{repository}/{actual_sha}/"
            ".github/release-manifest.schema.json"
        ),
        "schemaVersion": 1,
        "repository": repository,
        "product": product,
        "displayName": display_name,
        "version": version,
        "bump": bump,
        "tag": tag,
        "sha": actual_sha,
        "previousTag": previous_tag,
        "compareUrl": compare_url,
        "changelog": {
            "path": changelog_path.relative_to(repo_root).as_posix(),
            "sha256": sha256(changelog_content.encode()).hexdigest(),
        },
        "visualRequested": channel == "stable" and (visual_requested or bump == "major"),
        "changes": changes,
        "contributors": merge_contributors(all_contributors),
        "assets": asset_checksums(asset_dir),
    }
    if channel == "nightly":
        manifest["channel"] = "nightly"
    deduped = _dedupe_identities(unresolved_identities)
    if deduped:
        manifest["unresolvedIdentities"] = deduped
    return manifest


def credit(item: Mapping[str, Any]) -> str:
    """``@login`` for a resolved account, the plain display name otherwise."""
    login = str(item["login"])
    return f"@{login}" if item.get("mention", True) else login


def format_change_thanks(change: Mapping[str, Any]) -> str:
    external: dict[str, Mapping[str, Any]] = {}
    reporters: dict[str, Mapping[str, Any]] = {}
    for item in change.get("contributors", []):
        if not item.get("external"):
            continue
        login = str(item["login"])
        key = login.lower() if item.get("mention", True) else f"name:{login.lower()}"
        if item.get("role") in {"author", "coauthor"}:
            external.setdefault(key, item)
        elif item.get("role") == "reporter":
            reporters.setdefault(key, item)
    for key in external:
        reporters.pop(key, None)

    parts: list[str] = []
    if external:
        parts.append("Thanks " + ", ".join(credit(item) for item in external.values()))
    if reporters:
        parts.append("reported by " + ", ".join(credit(item) for item in reporters.values()))
    return "; ".join(parts)


def render_body(manifest: Mapping[str, Any], footer: str = "") -> str:
    display_name = str(manifest["displayName"])
    version = str(manifest["version"])
    changes = list(manifest["changes"])
    repository_url = f"https://github.com/{manifest['repository']}"
    feature_count = sum(change["type"] == "feat" for change in changes)
    fix_count = sum(change["type"] == "fix" for change in changes)
    if feature_count and fix_count:
        summary = f"This release adds {feature_count} features and includes {fix_count} fixes."
    elif feature_count:
        noun = "feature" if feature_count == 1 else "features"
        summary = f"This release adds {feature_count} {noun}."
    elif fix_count:
        noun = "fix" if fix_count == 1 else "fixes"
        summary = f"This release includes {fix_count} {noun}."
    else:
        noun = "change" if len(changes) == 1 else "changes"
        summary = f"This release includes {len(changes)} user-facing {noun}."

    lines = [f"# {display_name} {version}", "", "## Summary", "", summary]
    if manifest.get("visualRequested"):
        card_url = (
            f"https://github.com/{manifest['repository']}/releases/download/"
            f"{quote(str(manifest['tag']), safe='')}/release-card.png"
        )
        lines.extend(
            [
                "",
                f"![{display_name} {version} release highlights]({card_url})",
            ]
        )
    grouped: dict[str, list[Mapping[str, Any]]] = defaultdict(list)
    for change in changes:
        grouped[str(change["type"])].append(change)
    for change_type in ("feat", "fix", "perf", "revert"):
        if not grouped[change_type]:
            continue
        lines.extend(["", f"## {TYPE_HEADINGS[change_type]}", ""])
        for change in grouped[change_type]:
            suffix = format_change_thanks(change)
            bullet = (
                f"- {change['summary']}. ([#{change['pr']}]({repository_url}/pull/{change['pr']}))"
            )
            if suffix:
                bullet += f" {suffix}."
            lines.append(bullet)

    external = [item for item in manifest["contributors"] if item.get("external")]
    lines.extend(["", "## Contributors", ""])
    if external:
        lines.append(
            "Thanks to "
            + ", ".join(credit(item) for item in external)
            + " for contributing to this release."
        )
    else:
        lines.append("This release contains maintainer changes only.")

    if footer.strip():
        lines.extend(["", footer.strip()])

    assets = list(manifest.get("assets", []))
    if assets:
        lines.extend(["", "## SHA256 Checksums", "", "```text"])
        lines.extend(f"{asset['sha256']}  {asset['name']}" for asset in assets)
        lines.append("```")

    lines.extend(
        [
            "",
            "## Full changelog",
            "",
            f"[{manifest.get('previousTag') or 'Initial release'}...{manifest['tag']}]({manifest['compareUrl']})",
            "",
        ]
    )
    return "\n".join(lines)


def render_social(manifest: Mapping[str, Any]) -> str:
    first = str(manifest["changes"][0]["summary"]).rstrip(".")
    external = [item for item in manifest["contributors"] if item.get("external")]
    thanks = ""
    if external:
        noun = "contributor" if len(external) == 1 else "contributors"
        thanks = f"\n\nThanks to {len(external)} community {noun}."
    url = f"https://github.com/{manifest['repository']}/releases/tag/{manifest['tag']}"
    prefix = f"{manifest['displayName']} {manifest['version']} is out.\n\n"
    suffix = f"{thanks}\n\nRelease notes: {url}"
    available = max(40, 280 - len(prefix) - len(suffix))
    if len(first) > available:
        first = first[: available - 1].rstrip() + "…"
    return f"{prefix}{first}.{suffix}\n"


def render_card_svg(manifest: Mapping[str, Any]) -> str:
    changes = list(manifest["changes"])[:5]
    lines: list[str] = []
    y = 640
    for change in changes:
        wrapped = textwrap.wrap(str(change["summary"]), width=44)[:2]
        lines.append(f'<circle cx="170" cy="{y - 13}" r="9" fill="#8BE9FD"/>')
        for index, text in enumerate(wrapped):
            lines.append(
                f'<text x="205" y="{y + index * 48}" class="change">{html.escape(text)}</text>'
            )
        y += 65 + 44 * max(0, len(wrapped) - 1)
    contributors = sum(item.get("external", False) for item in manifest["contributors"])
    return f"""<svg xmlns="http://www.w3.org/2000/svg" width="1600" height="1600" viewBox="0 0 1600 1600">
<defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop stop-color="#08111f"/><stop offset="1" stop-color="#123a55"/></linearGradient></defs>
<rect width="1600" height="1600" fill="url(#bg)"/><rect x="80" y="80" width="1440" height="1440" rx="52" fill="none" stroke="#8BE9FD" stroke-width="4" opacity="0.65"/>
<style>.eyebrow{{font:600 34px system-ui;letter-spacing:8px;fill:#8BE9FD}}.title{{font:700 118px system-ui;fill:#fff}}.version{{font:500 64px ui-monospace,monospace;fill:#BD93F9}}.change{{font:500 42px system-ui;fill:#F8F8F2}}.meta{{font:500 32px ui-monospace,monospace;fill:#A8B2C1}}</style>
<text x="150" y="220" class="eyebrow">CUA RELEASE</text><text x="150" y="395" class="title">{html.escape(str(manifest["displayName"]))}</text><text x="150" y="495" class="version">v{html.escape(str(manifest["version"]))}</text>
{"".join(lines)}
<text x="150" y="1430" class="meta">{len(manifest["changes"])} changes · {contributors} external contributors · {html.escape(str(manifest["repository"]))}</text></svg>\n"""


def render_card_alt_text(manifest: Mapping[str, Any]) -> str:
    highlights = "; ".join(str(change["summary"]).rstrip(".") for change in manifest["changes"][:5])
    contributors = sum(item.get("external", False) for item in manifest["contributors"])
    noun = "contributor" if contributors == 1 else "contributors"
    return (
        f"{manifest['displayName']} {manifest['version']} release highlights: "
        f"{highlights}. {len(manifest['changes'])} changes and {contributors} "
        f"external {noun}.\n"
    )


def _dedupe_identities(items: Iterable[Mapping[str, str]]) -> list[dict[str, str]]:
    unique: dict[str, dict[str, str]] = {}
    for item in items:
        email = str(item.get("email") or "").strip().lower()
        if email:
            unique.setdefault(
                email,
                {
                    "sha": str(item.get("sha") or ""),
                    "name": str(item.get("name") or "unknown"),
                    "email": email,
                },
            )
    return sorted(unique.values(), key=lambda value: value["email"])


UNRESOLVED_ISSUE_TITLE = "Contributor attribution: unresolved identities"
UNRESOLVED_ENTRY_RE = re.compile(r"^- `(?P<email>[^`\s]+)`: (?P<rest>.+)$")
UNRESOLVED_ISSUE_INTRO = (
    "Contributor attribution is best effort and never blocks a pull request, nightly or "
    "stable release. These commit identities could not be linked to a GitHub account, so "
    "release notes credit them by display name without an @-mention.\n\n"
    "To credit one by handle, link the email to the GitHub account or add a verified "
    "`identityOverrides` entry in `.github/release-attribution-config.json` (no wildcard or "
    "human-email ignores). Resolved entries drop off this list on the next refresh.\n\n"
    "Unresolved identities:\n"
)


def merge_unresolved_issue_body(
    existing_body: str,
    identities: Sequence[Mapping[str, str]],
    config: Mapping[str, Any],
    source: str,
    resolves: Callable[[str], str | None] | None = None,
) -> str:
    """The rolling issue body: deduplicated by email, minus identities now resolved.

    ``resolves`` re-checks every stored email (for example through a GitHub
    lookup); overrides, coauthor overrides and noreply emails always apply.
    """
    overrides = _normalized_map(config, "identityOverrides")
    coauthor_emails = {
        key.rsplit("<", 1)[-1].rstrip(">").strip()
        for key in _normalized_map(config, "coauthorOverrides")
    }
    entries: dict[str, str] = {}
    for line in existing_body.splitlines():
        match = UNRESOLVED_ENTRY_RE.match(line.strip())
        if match:
            entries[match.group("email").lower()] = match.group("rest")
    for item in identities:
        email = str(item["email"]).strip().lower()
        name = display_name_credit(str(item.get("name") or "unknown")) or "unknown"
        entries.setdefault(email, f"{name} (commit `{item.get('sha', '')}`, {source})")
    lines = [
        f"- `{email}`: {rest}"
        for email, rest in sorted(entries.items())
        if login_from_email(email, overrides) is None
        and email not in coauthor_emails
        and not (resolves and resolves(email))
    ]
    return UNRESOLVED_ISSUE_INTRO + ("\n".join(lines) if lines else "_None right now._") + "\n"


def report_unresolved_identities(
    github: GitHubClient,
    repository: str,
    identities: Sequence[Mapping[str, str]],
    config: Mapping[str, Any],
    source: str,
) -> int | None:
    """Create or refresh the one rolling maintainer issue. Best effort, never raises."""
    try:
        pending = [
            item
            for item in _dedupe_identities(identities)
            if not lookup_email_login(github, item["email"])
        ]
        found = github.get(
            "search/issues?q="
            + quote(f'repo:{repository} is:issue is:open in:title "{UNRESOLVED_ISSUE_TITLE}"')
            + "&per_page=20"
        )
        existing = next(
            (
                issue
                for issue in found.get("items") or []
                if issue.get("title") == UNRESOLVED_ISSUE_TITLE
            ),
            None,
        )
        if not existing and not pending:
            return None
        body = merge_unresolved_issue_body(
            str((existing or {}).get("body") or ""),
            pending,
            config,
            source,
            resolves=lambda email: lookup_email_login(github, email),
        )
        if existing:
            if body != str(existing.get("body") or ""):
                github.send("PATCH", f"repos/{repository}/issues/{existing['number']}", {"body": body})
            return int(existing["number"])
        created = github.send(
            "POST",
            f"repos/{repository}/issues",
            {"title": UNRESOLVED_ISSUE_TITLE, "body": body},
        )
        return int(created["number"])
    except Exception as error:  # noqa: BLE001 - reporting must never fail a release
        print(f"::warning::could not update the unresolved attribution issue: {error}")
        return None


def write_json(path: Path, value: Mapping[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def collect_command(args: argparse.Namespace) -> None:
    repo_root = args.repo_root.resolve()
    config = json.loads(args.config.read_text())
    previous_tag = args.previous_tag or find_previous_tag(repo_root, args.tag, args.tag_prefix)
    client = GitHubClient(
        os.environ.get("GH_TOKEN", ""), os.environ.get("GITHUB_API_URL", "https://api.github.com")
    )
    manifest = build_manifest(
        repo_root=repo_root,
        repository=args.repository,
        product=args.product,
        display_name=args.display_name,
        version=args.version,
        tag=args.tag,
        previous_tag=previous_tag,
        expected_sha=args.sha,
        paths=args.path,
        changelog_path=(repo_root / args.changelog).resolve(),
        attribution_config=config,
        github=client,
        release_ref=args.ref,
        exclude_paths=args.exclude_path,
        exclude_companion_paths=args.exclude_companion_path,
        release_metadata_paths=args.release_metadata_path,
        asset_dir=args.asset_dir.resolve() if args.asset_dir else None,
        channel=args.channel,
        changelog_addenda=load_changelog_addenda(args.changelog_addenda, args.tag),
    )
    write_json(args.output, manifest)
    print(f"wrote {args.output} with {len(manifest['changes'])} changes")
    unresolved = manifest.get("unresolvedIdentities") or []
    if unresolved:
        print(
            f"::warning::{len(unresolved)} contributor identities could not be linked to "
            "GitHub; they are credited by display name without an @-mention"
        )
    if args.report_issue:
        # Also refreshes the rolling issue when nothing is unresolved, so resolved entries drop off.
        report_unresolved_identities(client, args.repository, unresolved, config, args.tag)



def report_unresolved_command(args: argparse.Namespace) -> None:
    identities = json.loads(args.identities.read_text())
    config = json.loads(args.config.read_text())
    client = GitHubClient(
        os.environ.get("GH_TOKEN", ""), os.environ.get("GITHUB_API_URL", "https://api.github.com")
    )
    report_unresolved_identities(client, args.repository, identities, config, args.source)


def pull_request_from_event(args: argparse.Namespace) -> tuple[str, int, GitHubClient]:
    event = json.loads(args.event.read_text())
    event_pull = event.get("pull_request") or {}
    repository = str((event.get("repository") or {}).get("full_name") or "")
    number = int(event_pull.get("number") or event.get("number") or 0)
    if not repository or not number:
        raise ReleaseError("event does not identify a repository and pull request")
    client = GitHubClient(
        os.environ.get("GH_TOKEN", ""), os.environ.get("GITHUB_API_URL", "https://api.github.com")
    )
    return repository, number, client


def validate_pr_command(args: argparse.Namespace) -> None:
    repository, number, client = pull_request_from_event(args)
    pull = client.pull(repository, number)
    head = pull.get("head") or {}
    head_repository = str((head.get("repo") or {}).get("full_name") or "")
    head_sha = str(head.get("sha") or "")
    if not head_repository or not head_sha:
        raise ReleaseError(f"pull request #{number} has no readable head repository")

    commits = client.all_pull_commits(repository, {**pull, "number": number})

    base_config = json.loads(args.config.read_text())
    head_config = client.file_json(head_repository, args.config.as_posix(), head_sha)
    trusted_sha = run_git(Path.cwd(), "rev-parse", "HEAD").strip()
    comparison = client.get(
        f"repos/{repository}/compare/{trusted_sha}...{head_sha}?per_page=1"
    )
    ancestor_sha = str((comparison.get("merge_base_commit") or {}).get("sha") or "")
    if not ancestor_sha:
        raise ReleaseError("GitHub returned no merge base for attribution validation")
    ancestor_config = client.file_json(repository, args.config.as_posix(), ancestor_sha)
    ancestor_overrides = _normalized_map(ancestor_config, "identityOverrides")
    head_overrides = _normalized_map(head_config, "identityOverrides")
    identity_changes = {
        email: head_overrides.get(email)
        for email in ancestor_overrides.keys() | head_overrides.keys()
        if head_overrides.get(email) != ancestor_overrides.get(email)
    }
    validate_pr_attribution(
        repository=repository,
        pull=pull,
        commits=commits,
        base_config=base_config,
        identity_changes=identity_changes,
        github=client,
        main_sha=trusted_sha,
    )
    print(f"contributor attribution is merge-ready for pull request #{number}")


def report_pr_attribution(args: argparse.Namespace) -> None:
    """Run the PR attribution validation as information only.

    The CLA check runs first and enforces the path policy: it fails on Spaces
    paths (or an unreadable file list). Attribution is best effort: every finding, and any error while checking,
    becomes a warning annotation and step summary. The check always passes so
    the required ``contributor-attribution`` status never blocks a merge.
    """
    repository, number, client = pull_request_from_event(args)
    validate_pr_cla(
        repository=repository, number=number, config_path=args.config, github=client
    )
    try:
        validate_pr_command(args)
        return
    except Exception as error:  # noqa: BLE001 - informational check must never fail
        message = str(error)
    warning = (
        "Contributor attribution warning (informational, this check still passes). "
        "Unresolved contributors are credited by display name without an @-mention in release "
        "notes. To credit by handle, use a GitHub-linked or noreply commit email, or add a "
        "verified `identityOverrides` entry.\n" + message
    )
    for line in message.splitlines() or [message]:
        print(f"::warning title=Contributor attribution::{line}")
    print(warning)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write(f"### Contributor attribution (informational)\n\n{warning}\n")


def render_command(args: argparse.Namespace) -> None:
    manifest = json.loads(args.manifest.read_text())
    if manifest.get("schemaVersion") != 1:
        raise ReleaseError(f"unsupported release manifest schema {manifest.get('schemaVersion')}")
    footer = args.footer.read_text() if args.footer else ""
    body = render_body(manifest, footer)
    if len(body.encode()) > 125_000:
        raise ReleaseError("rendered GitHub release body exceeds 125,000 bytes")
    for output in (args.body, args.social, args.card, args.alt):
        if output:
            output.parent.mkdir(parents=True, exist_ok=True)
    args.body.write_text(body)
    args.social.write_text(render_social(manifest))
    if args.card and manifest.get("visualRequested"):
        args.card.write_text(render_card_svg(manifest))
        if args.alt:
            args.alt.write_text(render_card_alt_text(manifest))


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    validate = subparsers.add_parser("validate-title")
    validate.add_argument("--title", required=True)
    validate.add_argument("--require-release", action="store_true")
    validate.add_argument("--allow-non-release", action="store_true")
    validate.add_argument("--head-ref", default="")
    validate.add_argument("--head-repository", default="")
    validate.add_argument("--repository", default="")
    validate.add_argument("--changed-path", action="append", default=[])
    validate.add_argument("--forbid-any-releasing-title", action="store_true")
    validate.add_argument("--pull-body", default="")

    classify = subparsers.add_parser("classify-perception-diff")
    classify.add_argument("--path", action="append", default=[])

    validate_pr = subparsers.add_parser("validate-pr")
    validate_pr.add_argument("--event", type=Path, required=True)
    validate_pr.add_argument(
        "--config", type=Path, default=Path(".github/release-attribution-config.json")
    )

    collect = subparsers.add_parser("collect")
    collect.add_argument("--repo-root", type=Path, default=Path.cwd())
    collect.add_argument("--repository", required=True)
    collect.add_argument("--product", required=True)
    collect.add_argument("--display-name", required=True)
    collect.add_argument("--version", required=True)
    collect.add_argument("--tag", required=True)
    collect.add_argument("--ref", help="git ref to inspect before the release tag exists")
    collect.add_argument("--tag-prefix", required=True)
    collect.add_argument("--previous-tag")
    collect.add_argument("--sha", required=True)
    collect.add_argument("--path", action="append", required=True)
    collect.add_argument("--exclude-path", action="append", default=[])
    collect.add_argument("--exclude-companion-path", action="append", default=[])
    collect.add_argument(
        "--release-metadata-path",
        action="append",
        default=[],
        help="version or changelog file a no-release release-control PR may edit",
    )
    collect.add_argument("--changelog", type=Path, required=True)
    collect.add_argument(
        "--changelog-addenda",
        type=Path,
        help="reviewed JSON on main naming pull requests a tag carries that its changelog lacks",
    )
    collect.add_argument(
        "--config", type=Path, default=Path(".github/release-attribution-config.json")
    )
    collect.add_argument("--asset-dir", type=Path)
    collect.add_argument("--channel", choices=("stable", "nightly"), default="stable")
    collect.add_argument("--output", type=Path, required=True)
    collect.add_argument(
        "--report-issue",
        action="store_true",
        help="record unresolved identities in the rolling maintainer issue (best effort)",
    )

    report = subparsers.add_parser("report-unresolved")
    report.add_argument("--repository", required=True)
    report.add_argument("--identities", type=Path, required=True, help="JSON list of identities")
    report.add_argument("--source", default="nightly")
    report.add_argument(
        "--config", type=Path, default=Path(".github/release-attribution-config.json")
    )

    render = subparsers.add_parser("render")
    render.add_argument("--manifest", type=Path, required=True)
    render.add_argument("--body", type=Path, required=True)
    render.add_argument("--social", type=Path, required=True)
    render.add_argument("--card", type=Path)
    render.add_argument("--alt", type=Path)
    render.add_argument("--footer", type=Path)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "validate-title":
            validate_pr_title(
                args.title,
                require_release=args.require_release,
                allow_non_release=args.allow_non_release
                or is_installer_bookkeeping_pr(
                    title=args.title,
                    head_ref=args.head_ref,
                    head_repository=args.head_repository,
                    repository=args.repository,
                    changed_paths=args.changed_path,
                ),
                forbid_any_releasing_title=args.forbid_any_releasing_title,
                pull_body=args.pull_body,
            )
            print("release title is valid")
        elif args.command == "classify-perception-diff":
            print("true" if is_perception_only_diff(args.path) else "false")
        elif args.command == "validate-pr":
            report_pr_attribution(args)
        elif args.command == "collect":
            collect_command(args)
        elif args.command == "report-unresolved":
            report_unresolved_command(args)
        elif args.command == "render":
            render_command(args)
        else:
            parser.error(f"unknown command {args.command}")
    except (ReleaseError, OSError, ValueError) as error:
        print(f"release attribution error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
