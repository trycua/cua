"""Fail closed unless the cua-sandbox driver-bound branch holds only the bound sync.

release-please.yml rebuilds `automation/cua-sandbox-driver-bound` from main and then
enables auto-merge on its pull request. The branch is not protected, so anything that
can push to it could append a commit that touches other files. A diff scoped to the
files the sync owns cannot see that. This guard looks at the whole branch.

    verify_cua_sandbox_driver_bound_branch.py --base origin/main \
        --head <branch sha> --expected <locally built sha> [--repo-root DIR]

It exits 0 only when all of these hold:

- the branch and the base share exactly one merge base (a shallow clone or a disjoint
  history fails closed);
- the branch is exactly one non-merge commit past the base, and that commit and the
  branch as a whole against the merge base change only files listed in
  `sync_cua_sandbox_driver_bound.FILES`, each as a plain modification of a regular
  100644 file (no add, delete, rename, copy, symlink, submodule or mode change);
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
        ["git", "-C", str(root), *args], capture_output=True, check=False
    )
    if result.returncode != 0:
        err = result.stderr.decode("utf-8", errors="replace").strip()
        raise GuardError(f"git {' '.join(args)} failed: {err}")
    try:
        return result.stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise GuardError(f"git {' '.join(args)} produced non-UTF-8 output") from exc


def resolve(root: Path, ref: str) -> str:
    """Full commit SHA for a ref; an option-looking or unknown ref is refused."""
    return git(root, "rev-parse", "--verify", "--end-of-options", f"{ref}^{{commit}}").strip()


def modified_files(root: Path, label: str, *revs: str) -> set[str]:
    """Names changed by a diff; raises on anything but a plain in-scope modification.

    Submodule changes are always shown (a repo or user config of
    diff.ignoreSubmodules=all would otherwise hide a gitlink bump) and renames and
    copies are never detected, so every change is a single raw entry.
    """
    out = git(
        root, "diff", "--raw", "-z", "--no-renames", "--no-ext-diff", "--no-textconv",
        "--ignore-submodules=none", *revs, "--",
    )
    fields = out.split("\0")
    if fields and fields[-1] == "":
        fields.pop()
    if len(fields) % 2:
        raise GuardError(f"{label}: could not parse the diff")
    found: set[str] = set()
    for meta, path in zip(fields[0::2], fields[1::2]):
        if not meta.startswith(":"):
            raise GuardError(f"{label}: could not parse the diff entry for {path!r}")
        parts = meta[1:].split()
        if len(parts) != 5:
            raise GuardError(f"{label}: could not parse the diff entry for {path!r}")
        old_mode, new_mode, _old, _new, status = parts
        if status != "M":
            raise GuardError(f"{label}: {path} is {status!r}, only plain modifications are allowed")
        if old_mode != "100644" or new_mode != "100644":
            raise GuardError(
                f"{label}: {path} mode {old_mode} -> {new_mode}, only regular 100644 files are allowed"
            )
        if path not in FILES:
            raise GuardError(f"{label}: {path} is outside the files the bound sync owns")
        found.add(path)
    return found


def verify(root: Path, base_ref: str, head_ref: str, expected_ref: str) -> set[str]:
    base = resolve(root, base_ref)
    head = resolve(root, head_ref)
    expected = resolve(root, expected_ref)
    try:
        merge_bases = git(root, "merge-base", "--all", base, head).split()
    except GuardError:
        merge_bases = []
    if len(merge_bases) != 1:
        raise GuardError(
            f"the branch and the base share {len(merge_bases)} merge bases "
            "(a shallow or disjoint history cannot be verified)"
        )
    if git(root, "rev-list", "--merges", f"{base}..{head}").strip():
        raise GuardError("the branch contains a merge commit")
    commits = git(root, "rev-list", "--reverse", f"{base}..{head}").split()
    if len(commits) != 1:
        raise GuardError(
            f"the branch holds {len(commits)} commits past the base, exactly one is allowed"
        )
    sha = commits[0]
    if not modified_files(root, f"commit {sha[:12]}", f"{sha}^", sha):
        raise GuardError(f"commit {sha[:12]} changes no file")
    changed = modified_files(root, "branch", merge_bases[0], head)
    if not changed:
        raise GuardError("the branch changes no file")
    expected_changed = modified_files(root, "local build", base, expected)
    if changed != expected_changed:
        raise GuardError(
            "the branch changes "
            f"{sorted(changed)} but the local build changes {sorted(expected_changed)}"
        )
    for path in sorted(changed):
        branch_blob = git(root, "rev-parse", "--verify", f"{head}:{path}").strip()
        expected_blob = git(root, "rev-parse", "--verify", f"{expected}:{path}").strip()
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
