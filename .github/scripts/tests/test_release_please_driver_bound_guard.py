"""The release workflow must not enable auto-merge on a tainted driver-bound branch."""

import os
from pathlib import Path
import subprocess

import pytest

from sync_cua_sandbox_driver_bound import FILES
import verify_cua_sandbox_driver_bound_branch as guard

REPO = Path(__file__).resolve().parents[3]
WORKFLOW = REPO / ".github/workflows/release-please.yml"


def run(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(root), *args], check=True, capture_output=True, text=True
    ).stdout.strip()


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    root = tmp_path / "r"
    root.mkdir()
    run(root, "init", "-q", "-b", "main")
    run(root, "config", "user.name", "t")
    run(root, "config", "user.email", "t@example.com")
    for rel in FILES:
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text("bound <0.55\n")
    (root / "src.py").write_text("print(1)\n")
    (root / ".github/workflows").mkdir(parents=True, exist_ok=True)
    (root / ".github/workflows/ci.yml").write_text("name: ci\n")
    run(root, "add", "-A")
    run(root, "commit", "-q", "-m", "base")
    return root


def sync_commit(root: Path, branch: str) -> str:
    run(root, "checkout", "-q", "-B", branch, "main")
    for rel in FILES:
        (root / rel).write_text("bound <0.56\n")
    run(root, "commit", "-q", "-am", "sync")
    return run(root, "rev-parse", "HEAD")


def check(root: Path, head: str, expected: str) -> int:
    return guard.main(
        ["--repo-root", str(root), "--base", "main", "--head", head, "--expected", expected]
    )


def test_legitimate_sync_is_allowed(repo: Path) -> None:
    sha = sync_commit(repo, "expected")
    assert check(repo, sha, sha) == 0


def test_remote_branch_cut_from_older_main_is_allowed(repo: Path) -> None:
    old = sync_commit(repo, "bound")
    run(repo, "checkout", "-q", "main")
    (repo / "src.py").write_text("print(2)\n")
    run(repo, "commit", "-q", "-am", "unrelated main commit")
    expected = sync_commit(repo, "expected")
    assert check(repo, old, expected) == 0


@pytest.mark.parametrize("path", ["src.py", ".github/workflows/ci.yml", "new_file.py"])
def test_extra_commit_outside_scope_is_refused(repo: Path, path: str, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    (repo / path).write_text("evil\n")
    run(repo, "add", "-A")
    run(repo, "commit", "-q", "-m", "taint")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1
    err = capsys.readouterr().err
    assert "exactly one" in err


def test_tainted_commit_that_is_later_reverted_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    (repo / "src.py").write_text("evil\n")
    run(repo, "commit", "-q", "-am", "taint")
    (repo / "src.py").write_text("print(1)\n")
    run(repo, "commit", "-q", "-am", "undo")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


@pytest.mark.parametrize("path", ["src.py", ".github/workflows/ci.yml"])
@pytest.mark.parametrize("with_sync", [False, True])
def test_single_commit_out_of_scope_file_is_refused(
    repo: Path, path: str, with_sync: bool, capsys
) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    if with_sync:
        for rel in FILES:
            (repo / rel).write_text("bound <0.56\n")
    (repo / path).write_text("evil\n")
    run(repo, "commit", "-q", "-am", "taint")
    assert check(repo, head(repo), good) == 1
    assert f"{path} is outside the files the bound sync owns" in capsys.readouterr().err


def test_renamed_file_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    run(repo, "mv", "src.py", "moved.py")
    run(repo, "commit", "-q", "-m", "rename")
    assert check(repo, head(repo), good) == 1
    assert "only plain modifications are allowed" in capsys.readouterr().err


def test_in_scope_file_with_extra_content_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    (repo / FILES[0]).write_text("bound <0.56\nmalicious\n")
    run(repo, "commit", "-q", "-a", "--amend", "--no-edit")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1
    assert "differs from the local build" in capsys.readouterr().err


def test_merge_commit_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "side", "main")
    (repo / "src.py").write_text("side\n")
    run(repo, "commit", "-q", "-am", "side")
    run(repo, "checkout", "-q", "-B", "bound", good)
    run(repo, "merge", "-q", "--no-ff", "-m", "merge", "side")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


def test_empty_branch_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    assert check(repo, run(repo, "rev-parse", "main"), good) == 1


def test_empty_commit_diff_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    run(repo, "commit", "-q", "--allow-empty", "-m", "empty")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


def test_missing_file_from_the_set_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    (repo / FILES[0]).write_text("bound <0.56\n")
    run(repo, "commit", "-q", "-am", "partial")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


def bound_on(repo: Path, good: str) -> None:
    run(repo, "checkout", "-q", "-B", "bound", good)


def head(repo: Path) -> str:
    return run(repo, "rev-parse", "HEAD")


def test_mode_change_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    for rel in FILES:
        (repo / rel).write_text("bound <0.56\n")
    (repo / FILES[0]).chmod(0o755)
    run(repo, "config", "core.fileMode", "true")
    run(repo, "commit", "-q", "-am", "mode")
    assert check(repo, head(repo), good) == 1
    assert "mode" in capsys.readouterr().err


def test_symlink_typechange_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    for rel in FILES[1:]:
        (repo / rel).write_text("bound <0.56\n")
    (repo / FILES[0]).unlink()
    (repo / FILES[0]).symlink_to("/etc/passwd")
    run(repo, "commit", "-q", "-am", "symlink")
    assert check(repo, head(repo), good) == 1


def test_deleted_file_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    run(repo, "rm", "-q", FILES[0])
    run(repo, "commit", "-q", "-m", "delete")
    assert check(repo, head(repo), good) == 1


def test_copy_with_diff_renames_copies_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "config", "diff.renames", "copies")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    (repo / "copy.py").write_text("print(1)\n")
    run(repo, "add", "-A")
    run(repo, "commit", "-q", "-m", "copy")
    assert check(repo, head(repo), good) == 1
    assert "only plain modifications are allowed" in capsys.readouterr().err


def test_extra_empty_commit_on_top_of_sync_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    bound_on(repo, good)
    run(repo, "commit", "-q", "--allow-empty", "-m", "empty")
    assert check(repo, head(repo), good) == 1
    assert "exactly one" in capsys.readouterr().err


def test_gitlink_bump_is_refused_under_ignore_submodules_all(repo: Path, capsys) -> None:
    # main already carries a gitlink, so the branch commit is a plain "M" on it:
    # only the mode check (and --ignore-submodules=none) can see it.
    run(repo, "update-index", "--add", "--cacheinfo", "160000," + "1" * 40 + ",vendor/sub")
    run(repo, "commit", "-q", "-m", "add gitlink")
    good = sync_commit(repo, "expected")
    run(repo, "config", "diff.ignoreSubmodules", "all")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    for rel in FILES:
        (repo / rel).write_text("bound <0.56\n")
    run(repo, "add", *FILES)
    run(repo, "update-index", "--cacheinfo", "160000," + "2" * 40 + ",vendor/sub")
    run(repo, "commit", "-q", "-m", "gitlink")
    assert check(repo, head(repo), good) == 1
    err = capsys.readouterr().err
    assert "vendor/sub mode 160000 -> 160000, only regular 100644 files are allowed" in err


def test_shallow_clone_without_merge_base_is_refused(repo: Path, tmp_path: Path, capsys) -> None:
    old = sync_commit(repo, "bound")
    run(repo, "checkout", "-q", "main")
    for n in range(3):
        (repo / "src.py").write_text(f"print({n + 10})\n")
        run(repo, "commit", "-q", "-am", f"main {n}")
    expected = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "main")
    shallow = tmp_path / "shallow"
    run(tmp_path, "clone", "-q", "--no-local", "--depth", "1", "--no-single-branch",
        f"file://{repo}", str(shallow))
    run(shallow, "update-ref", "refs/remotes/b", old)
    run(shallow, "fetch", "-q", "--depth", "1", f"file://{repo}", old)
    assert guard.main(
        ["--repo-root", str(shallow), "--base", "origin/main", "--head", old,
         "--expected", expected]
    ) == 1
    assert "error" in capsys.readouterr().err


def test_disjoint_history_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "--orphan", "orphan")
    run(repo, "commit", "-q", "-m", "orphan root")
    for rel in FILES:
        (repo / rel).write_text("bound <0.57\n")
    run(repo, "commit", "-q", "-am", "sync")
    assert check(repo, head(repo), good) == 1
    assert "merge base" in capsys.readouterr().err


def test_invalid_or_option_like_ref_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    assert check(repo, "does-not-exist", good) == 1
    for bad in ("--output=/tmp/x", "-h"):
        with pytest.raises(guard.GuardError):
            guard.verify(repo, "main", bad, good)


def test_non_utf8_path_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", "main")
    blob = run(repo, "hash-object", "-w", "src.py")
    run(repo, "update-index", "--add", "--cacheinfo",
        f"100644,{blob},{os.fsdecode(b'bad' + bytes([255]) + b'.py')}")
    run(repo, "commit", "-q", "-m", "bad path")
    assert check(repo, head(repo), good) == 1
    assert "non-UTF-8 output" in capsys.readouterr().err


def test_workflow_hardening_contract() -> None:
    text = WORKFLOW.read_text()
    start = text.index("driver-bound:")
    job = text[start:]
    assert "fetch-depth: 0" in job[: job.index("Raise cua-sandbox")]
    assert '--match-head-commit "$HEAD_SHA"' in job
    assert "head=${REPO%/*}:$BOUND_BRANCH" in job and "per_page=100" in job
    assert "gh pr list" not in job[job.index("same_repo_pr()") :]
    assert "--disable-auto" in job


def test_workflow_runs_the_full_branch_guard_before_auto_merge() -> None:
    text = WORKFLOW.read_text()
    guard_at = text.index("verify_cua_sandbox_driver_bound_branch.py")
    merge_at = text.index('gh pr merge "$PR" --auto --squash')
    create_at = text.index('gh pr create --base main --head "$BOUND_BRANCH"')
    assert guard_at < create_at < merge_at
    block = text[guard_at - 40 : guard_at + 200]
    assert '--head "$HEAD_SHA"' in block and "--expected HEAD" in block
    # The path-scoped diff alone no longer decides whether auto-merge is safe.
    assert text.count("gh pr merge") == 3
