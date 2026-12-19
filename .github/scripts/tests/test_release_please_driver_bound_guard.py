"""The release workflow must not enable auto-merge on a tainted driver-bound branch."""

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
    assert "outside the files" in err or "only plain" in err


def test_tainted_commit_that_is_later_reverted_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    (repo / "src.py").write_text("evil\n")
    run(repo, "commit", "-q", "-am", "taint")
    (repo / "src.py").write_text("print(1)\n")
    run(repo, "commit", "-q", "-am", "undo")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


def test_renamed_file_is_refused(repo: Path) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    run(repo, "mv", "src.py", "moved.py")
    run(repo, "commit", "-q", "-m", "rename")
    assert check(repo, run(repo, "rev-parse", "HEAD"), good) == 1


def test_in_scope_file_with_extra_content_is_refused(repo: Path, capsys) -> None:
    good = sync_commit(repo, "expected")
    run(repo, "checkout", "-q", "-B", "bound", good)
    (repo / FILES[0]).write_text("bound <0.56\nmalicious\n")
    run(repo, "commit", "-q", "-am", "tweak")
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


def test_workflow_runs_the_full_branch_guard_before_auto_merge() -> None:
    text = WORKFLOW.read_text()
    guard_at = text.index("verify_cua_sandbox_driver_bound_branch.py")
    merge_at = text.index('gh pr merge "$PR" --auto --squash')
    create_at = text.index('gh pr create --base main --head "$BOUND_BRANCH"')
    assert guard_at < create_at < merge_at
    block = text[guard_at - 40 : guard_at + 200]
    assert '--head "$HEAD_SHA"' in block and "--expected HEAD" in block
    # The path-scoped diff alone no longer decides whether auto-merge is safe.
    assert text.count("gh pr merge") == 2
