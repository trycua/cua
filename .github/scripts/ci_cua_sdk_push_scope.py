#!/usr/bin/env python3
"""Decide whether a push to main changed inputs of the SDK-only jobs in ci-cua-sdk.yml.

`ci-cua-sdk.yml` triggers on pushes to `main` touching `libs/cua/**` and
`libs/spaces-sdk-swift/**`, and also on `libs/cua-spacesd/**` and
`libs/cua-driver/rust/**` because `cua-test-fixtures` and the Spaces suites
link a real driver core. `libs/cua` itself does not depend on those workspaces
(except for a small set of compile-time embedded files listed below), so when a
push only touches driver or daemon code, the SDK-only jobs (`rust-lint`,
`rust`, `rust-linux-build`, `rust-linux`, `rust-linux-result`, `bindings`,
`crates-dry-run`, `kotlin`) can be skipped while `spaces-e2e`, `build-sdk`,
`build-fixtures`, `build-cli`, `python`, `node`, `browser`, and `swift` still
run.

To avoid dropping a superseded pending push that touched `libs/cua/**`, the
diff is taken from the newest completed `push` run on `main` with conclusion
`success` or `failure` (ignoring `cancelled`, `skipped`, `timed_out`, and
startup failures), not from `HEAD~1`.

Fail open everywhere: any non-`push` event, non-`main` ref, missing baseline,
non-ancestor base, API/git error, or spent time budget outputs
`cua_changed=true` and exits 0.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
from typing import Callable

DEFAULT_BRANCH = "main"
DEFAULT_REF = f"refs/heads/{DEFAULT_BRANCH}"
SHA_RE = re.compile(r"^[0-9a-f]{40}$")
REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
COMPLETED_CONCLUSIONS = frozenset({"success", "failure"})
BUDGET_SECONDS = 45.0
CALL_SECONDS = 20.0

# Directory prefixes whose changes require running the SDK-only jobs.
CUA_PREFIXES: tuple[str, ...] = (
    "libs/cua/",
    "libs/spaces-sdk-swift/",
    # Embedded at compile time by libs/cua/crates/cua-agent-setup.
    "libs/cua-driver/rust/Skills/cua-driver/",
    # Cargo merges parent .cargo/config.toml files into libs/cua builds.
    ".cargo/",
    "libs/.cargo/",
    # Local actions and nextest/flaky scripts and configuration used by gated SDK jobs.
    ".github/actions/apt-install/",
    ".github/actions/linux-rust-prep/",
    ".github/actions/setup-protoc/",
    ".github/actions/rust-cache/",
    ".github/actions/rust-cache-save/",
    ".github/actions/nextest/",
    ".github/actions/flaky-upload/",
    ".github/flaky/",
    ".github/scripts/flaky/",
)

# Exact files whose changes require running the SDK-only jobs.
CUA_FILES: frozenset[str] = frozenset({
    # Embedded at compile time by libs/cua crates.
    "libs/cua-spacesd/VERSION",
    "libs/images/sandbox-images.json",
    "apps/cua-spaces-web/src/lib/keybindings.json",
    # Workflow and scope/reuse scripts.
    ".github/workflows/ci-cua-sdk.yml",
    ".github/workflows/ci-quick.yml",
    ".github/scripts/ci_reuse_pr_result.py",
    ".github/scripts/ci_cua_sdk_push_scope.py",
})

Api = Callable[[str], object]
DiffFn = Callable[[str, str], list[str]]

_deadline: float | None = None


def set_budget(seconds: float | None) -> None:
    global _deadline
    _deadline = None if seconds is None else time.monotonic() + seconds


def time_left() -> float:
    """Seconds one call may take; raises once the budget is spent."""
    if _deadline is None:
        return CALL_SECONDS
    left = _deadline - time.monotonic()
    if left <= 0.5:
        raise TimeoutError("time budget spent")
    return min(CALL_SECONDS, left)


def gh_api(path: str) -> object:
    out = subprocess.run(
        ["gh", "api", path],
        check=True,
        capture_output=True,
        text=True,
        timeout=time_left(),
    ).stdout
    return json.loads(out)


def is_cua_path(path: str) -> bool:
    return path in CUA_FILES or path.startswith(CUA_PREFIXES)


def find_last_completed_push(api: Api, repo: str, run_id: int) -> tuple[str, int] | None:
    """Return (head_sha, run_id) of the newest earlier completed push@main run."""
    run_info = api(f"repos/{repo}/actions/runs/{run_id}")
    if not isinstance(run_info, dict):
        raise ValueError("unexpected workflow run payload")
    workflow_id = run_info.get("workflow_id")
    if isinstance(workflow_id, bool) or not isinstance(workflow_id, int) or workflow_id <= 0:
        raise ValueError(f"invalid workflow_id: {workflow_id!r}")
    listing = api(
        f"repos/{repo}/actions/workflows/{workflow_id}/runs"
        f"?branch={DEFAULT_BRANCH}&event=push&status=completed&per_page=100"
    )
    if not isinstance(listing, dict) or not isinstance(listing.get("workflow_runs"), list):
        raise ValueError("unexpected workflow_runs payload")

    candidates: list[dict] = []
    for run in listing["workflow_runs"]:
        if not isinstance(run, dict):
            continue
        rid = run.get("id")
        if isinstance(rid, bool) or not isinstance(rid, int) or rid <= 0 or rid >= run_id:
            continue
        if run.get("event") != "push" or run.get("head_branch") != DEFAULT_BRANCH:
            continue
        if run.get("status") != "completed" or run.get("conclusion") not in COMPLETED_CONCLUSIONS:
            continue
        repo_obj = run.get("repository")
        if repo_obj is not None and (not isinstance(repo_obj, dict) or repo_obj.get("full_name") != repo):
            continue
        head_repo_obj = run.get("head_repository")
        if head_repo_obj is not None and (
            not isinstance(head_repo_obj, dict) or head_repo_obj.get("full_name") != repo
        ):
            continue
        sha = run.get("head_sha")
        if not isinstance(sha, str) or not SHA_RE.fullmatch(sha):
            continue
        candidates.append(run)

    if not candidates:
        return None
    candidates.sort(key=lambda r: r["id"], reverse=True)
    return candidates[0]["head_sha"], candidates[0]["id"]


def git_changed_files(base: str, head: str) -> list[str]:
    """Return every repo-relative path differing between `base` and `head`."""
    if not SHA_RE.fullmatch(base) or not SHA_RE.fullmatch(head):
        raise ValueError("invalid commit SHA")
    if base == head:
        return []
    present = subprocess.run(
        ["git", "cat-file", "-e", f"{base}^{{commit}}"],
        capture_output=True,
        text=True,
        timeout=time_left(),
    )
    if present.returncode != 0:
        subprocess.run(
            ["git", "fetch", "--no-tags", "--filter=blob:none", "--depth=1", "origin", base],
            check=True,
            capture_output=True,
            text=True,
            timeout=time_left(),
        )
    out = subprocess.run(
        ["git", "diff", "-z", "--name-only", "--no-renames", base, head],
        check=True,
        capture_output=True,
        text=True,
        timeout=time_left(),
    ).stdout
    return [p for p in out.split("\0") if p]


def decide(
    env: dict[str, str],
    *,
    api: Api = gh_api,
    diff_fn: DiffFn = git_changed_files,
) -> tuple[bool, str]:
    """Return (cua_changed, reason). Always fails open to True."""
    event = env.get("GITHUB_EVENT_NAME", "")
    ref = env.get("GITHUB_REF", "")
    if event != "push" or ref != DEFAULT_REF:
        return True, f"{event or 'this event'} on {ref or 'unknown ref'} always runs all SDK jobs"

    repo = env.get("GITHUB_REPOSITORY", "")
    head = env.get("GITHUB_SHA", "")
    raw_run_id = env.get("GITHUB_RUN_ID", "")
    if not REPO_RE.fullmatch(repo):
        return True, f"invalid GITHUB_REPOSITORY ({repo!r}); running all SDK jobs"
    if not SHA_RE.fullmatch(head):
        return True, f"invalid GITHUB_SHA ({head!r}); running all SDK jobs"
    try:
        run_id = int(raw_run_id)
    except (TypeError, ValueError):
        return True, f"invalid GITHUB_RUN_ID ({raw_run_id!r}); running all SDK jobs"
    if run_id <= 0:
        return True, f"invalid GITHUB_RUN_ID ({raw_run_id!r}); running all SDK jobs"

    try:
        found = find_last_completed_push(api, repo, run_id)
        if found is None:
            return True, "no prior completed push@main run found; running all SDK jobs"
        base, base_run_id = found
        if base != head:
            cmp = api(f"repos/{repo}/compare/{base}...{head}?per_page=1")
            if not isinstance(cmp, dict):
                return True, "unexpected compare payload; running all SDK jobs"
            status = cmp.get("status")
            behind_by = cmp.get("behind_by")
            if status not in ("ahead", "identical") or behind_by != 0:
                return (
                    True,
                    f"base {base[:10]} (run {base_run_id}) is not an ancestor of {head[:10]} "
                    f"(status={status!r}, behind_by={behind_by!r}); running all SDK jobs",
                )
        files = diff_fn(base, head)
    except Exception as err:
        return True, f"scope lookup failed ({type(err).__name__}: {err}); running all SDK jobs"

    matched = [p for p in files if is_cua_path(p)]
    if matched:
        sample = ", ".join(matched[:3])
        extra = f" (+{len(matched) - 3} more)" if len(matched) > 3 else ""
        return (
            True,
            f"{len(matched)} of {len(files)} changed file(s) since run {base_run_id} ({base[:10]}) "
            f"touch SDK inputs: {sample}{extra}",
        )
    return (
        False,
        f"{len(files)} changed file(s) since run {base_run_id} ({base[:10]}), none touch SDK inputs",
    )


def write_outputs(pairs: dict[str, str]) -> None:
    path = os.environ.get("GITHUB_OUTPUT")
    for key, value in pairs.items():
        print(f"{key}={value}")
        if path:
            with open(path, "a", encoding="utf-8") as fh:
                fh.write(f"{key}={value}\n")


def write_summary(line: str) -> None:
    path = os.environ.get("GITHUB_STEP_SUMMARY")
    print(line)
    if path:
        with open(path, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--budget", type=float, default=BUDGET_SECONDS, help="seconds for all lookups together")
    args = parser.parse_args(argv)
    set_budget(args.budget)
    try:
        changed, reason = decide(dict(os.environ))
    except Exception as err:
        changed, reason = True, f"unexpected error ({type(err).__name__}: {err}); running all SDK jobs"
    value = "true" if changed else "false"
    write_summary(f"CI cua SDK push scope: cua_changed={value} — {reason}")
    write_outputs({"cua_changed": value})
    return 0


if __name__ == "__main__":
    sys.exit(main())
