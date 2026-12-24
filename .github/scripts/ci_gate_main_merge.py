# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Find the parent whose local-ci may cover a pure merge of main.

Run from the gate's trusted base checkout. Compare the complete, NUL-delimited
Git tree deltas, including both blob IDs and file modes. A conflict resolution,
a change on both sides of a path or any extra edit requires a fresh sign-off.
No PR code is checked out or executed. The workflow checks the actual statuses.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import sys

SHA = re.compile(r"[0-9a-f]{40}")


def git(root: Path, *args: str) -> bytes:
    return subprocess.check_output(["git", *args], cwd=root, timeout=30)


def unchanged_parent(root: Path, head: str, main: str) -> str | None:
    parents = git(root, "rev-list", "--parents", "-1", head).decode().split()
    if len(parents) != 3:
        return None
    _, parent, incoming = parents
    # main may have advanced since the merge, especially in the merge queue.
    git(root, "merge-base", "--is-ancestor", incoming, main)
    bases = git(root, "merge-base", "--all", parent, incoming).decode().split()
    if len(bases) != 1 or bases[0] == incoming:
        return None

    def delta(before: str, after: str) -> bytes:
        return git(root, "diff-tree", "-r", "-z", "--raw", "--no-renames", "--no-abbrev",
                   "--ignore-submodules=none", before, after, "--")

    signed = delta(bases[0], parent)
    return parent if signed and signed == delta(incoming, head) else None


def candidate(pr: dict, repo: str, head: str, event_head: str, queue_ref: str, root: Path) -> str | None:
    if (pr["state"] != "open" or pr["base"]["ref"] != "main"
            or pr["base"]["repo"]["full_name"] != repo or pr["head"]["repo"]["full_name"] != repo
            or pr["head"]["sha"] != head):
        return None
    if queue_ref:
        if not re.fullmatch(rf"refs/heads/gh-readonly-queue/main/pr-{int(pr['number'])}-[0-9a-f]+", queue_ref):
            return None
    elif head != event_head:
        return None
    main = pr["base"]["sha"]
    if not SHA.fullmatch(head) or not SHA.fullmatch(main):
        return None
    # Only missing sign-offs pay for history. Older branches without a common
    # ancestor in this bounded fetch fall back to signing the head.
    git(root, "fetch", "--no-tags", "--no-recurse-submodules", "--filter=blob:none",
        "--depth=128", "origin", head, main)
    return unchanged_parent(root, head, main)


if __name__ == "__main__":
    try:
        payload = json.loads((Path(os.environ["RUNNER_TEMP"]) / "signoff-pr.json").read_text())
        parent = candidate(payload, os.environ["GITHUB_REPOSITORY"], os.environ["SHA"],
                           os.environ.get("PR_HEAD_SHA", ""), os.environ.get("QUEUE_REF", ""),
                           Path(__file__).resolve().parents[2])
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as exc:
        print(f"Cannot prove a pure main merge ({exc}). Require local-ci on the head.", file=sys.stderr)
        sys.exit(1)
    if parent:
        print(parent)
