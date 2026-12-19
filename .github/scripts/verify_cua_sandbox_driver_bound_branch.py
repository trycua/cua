"""Fail closed unless the cua-sandbox driver-bound branch holds only the bound sync.

release-please.yml rebuilds `automation/cua-sandbox-driver-bound` from main and then
enables auto-merge on its pull request. The branch is not protected, so anything that
can push to it could append a commit that touches other files. A diff scoped to the
files the sync owns cannot see that. This guard looks at the whole branch.

    verify_cua_sandbox_driver_bound_branch.py --base origin/main \
        --head <branch sha> --expected <locally built sha> [--repo-root DIR]

It exits 0 only when all of these hold:

- the branch has at least one commit past the base, and none is a merge commit;
- every commit, and the branch as a whole against the merge base, changes only files
  listed in `sync_cua_sandbox_driver_bound.FILES`, each as a plain modification
  (no add, delete, rename, copy or mode change);
- the set of changed files equals the set the local build changed;
- each changed file has the same content as the local build.

Any other result exits 1 with the reason on stderr, and the caller must not enable
auto-merge.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from sync_cua_sandbox_driver_bound import FILES  # noqa: E402


class GuardError(Exception):
    pass


def git(root: Path, *args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=False
    )
    if result.returncode != 0:
        raise GuardError(f"git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def modified_files(root: Path, label: str, *diff_args: str) -> set[str]:
    """Names changed by a diff; raises on anything but a plain in-scope modification."""
    out = git(root, "diff", "--name-status", "-z", "--no-renames", "--no-ext-diff", *diff_args)
    fields = out.split("\0")
    if fields and fields[-1] == "":
        fields.pop()
    if len(fields) % 2:
        raise GuardError(f"{label}: could not parse the diff")
    found: set[str] = set()
    for status, path in zip(fields[0::2], fields[1::2]):
        if status != "M":
            raise GuardError(f"{label}: {path} is {status!r}, only plain modifications are allowed")
        if path not in FILES:
            raise GuardError(f"{label}: {path} is outside the files the bound sync owns")
        found.add(path)
    # Mode changes show as M; compare the raw modes too.
    raw = git(root, "diff", "--raw", "-z", "--no-renames", *diff_args).split("\0")
    for meta in raw[0::2]:
        if meta.startswith(":") and meta.split()[0].lstrip(":") != meta.split()[1]:
            raise GuardError(f"{label}: a file mode changed")
    return found


def verify(root: Path, base: str, head: str, expected: str) -> set[str]:
    if git(root, "rev-list", "--merges", f"{base}..{head}").strip():
        raise GuardError("the branch contains a merge commit")
    commits = git(root, "rev-list", "--reverse", f"{base}..{head}").split()
    if not commits:
        raise GuardError("the branch has no commit past the base")
    for sha in commits:
        modified_files(root, f"commit {sha[:12]}", f"{sha}^", sha)
    changed = modified_files(root, "branch", f"{base}...{head}")
    if not changed:
        raise GuardError("the branch changes no file")
    expected_changed = modified_files(root, "local build", f"{base}", expected)
    if changed != expected_changed:
        raise GuardError(
            "the branch changes "
            f"{sorted(changed)} but the local build changes {sorted(expected_changed)}"
        )
    for path in sorted(changed):
        branch_blob = git(root, "rev-parse", f"{head}:{path}").strip()
        expected_blob = git(root, "rev-parse", f"{expected}:{path}").strip()
        if branch_blob != expected_blob:
            raise GuardError(f"{path} differs from the local build")
    return changed


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base", required=True)
    parser.add_argument("--head", required=True)
    parser.add_argument("--expected", required=True)
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    try:
        changed = verify(args.repo_root.resolve(), args.base, args.head, args.expected)
    except GuardError as err:
        print(
            f"::error::Refusing to enable auto-merge on the driver-bound branch: {err}",
            file=sys.stderr,
        )
        return 1
    print(f"driver-bound branch is clean: {len(changed)} files, all owned by the sync")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
