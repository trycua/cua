# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Exercise the base gate's merge proof against real Git objects, without GitHub."""
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_gate_main_merge as gate  # noqa: E402


@pytest.fixture
def history(tmp_path):
    def git(*args, data=None):
        return subprocess.check_output(["git", *args], cwd=tmp_path, input=data).decode().strip()

    git("init", "--quiet", "--bare")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")

    def commit(files, *parents):
        entries = b""
        for path, value in files.items():
            mode = "100755" if path.startswith("*") else "100644"
            blob = git("hash-object", "-w", "--stdin", data=value)
            entries += f"{mode} blob {blob}\t{path.lstrip('*')}\0".encode()
        tree = git("mktree", "-z", data=entries)
        return git("commit-tree", tree, *(a for p in parents for a in ("-p", p)), "-m", "test")

    original = {"old": b"old"}
    edits = {"tab\tand\nnewline": b"a\0b", "tool": b"changed"}
    start = commit(original)
    signed = commit(edits, start)
    main = commit({**original, "main": b"new"}, start)
    merged = {**edits, "main": b"new"}
    head = commit(merged, signed, main)
    return commit, signed, main, head, merged


def test_unchanged_delta_includes_deletions_binary_files_and_unusual_names(tmp_path, history):
    commit, signed, main, head, merged = history
    assert gate.unchanged_parent(tmp_path, head, main) == signed
    advanced = commit({"later": b"later"}, main)
    assert gate.unchanged_parent(tmp_path, head, advanced) == signed
    for files in ({**merged, "extra": b"new"}, {**merged, "tool": b"edited"},
                  {**merged, "old": b"old"}, {**merged, "main": b"reverted"},
                  {**merged, "tab\tand\nnewline": b"a\0c"},
                  {"*tool": b"changed", "tab\tand\nnewline": b"a\0b", "main": b"new"}):
        assert gate.unchanged_parent(tmp_path, commit(files, signed, main), main) is None


def test_non_merge_octopus_unrelated_branch_and_conflicts_need_new_status(tmp_path, history):
    commit, signed, main, head, merged = history
    other = commit({"other": b"other"}, main)
    assert gate.unchanged_parent(tmp_path, signed, main) is None
    assert gate.unchanged_parent(tmp_path, commit(merged, signed, main, other), main) is None
    with pytest.raises(subprocess.CalledProcessError):
        gate.unchanged_parent(tmp_path, commit(merged, signed, other), main)
    overlap = commit({"tool": b"also changed", "main": b"new"}, main)
    assert gate.unchanged_parent(tmp_path, commit(merged, signed, overlap), overlap) is None


def test_only_the_gated_same_repo_head_into_main_or_its_queue_entry(tmp_path, history):
    _, signed, main, head, _ = history
    repo = {"full_name": "test/repo"}
    pr = {"number": 7, "state": "open", "head": {"sha": head, "repo": repo},
          "base": {"sha": main, "ref": "main", "repo": repo}}
    runner = tmp_path / "runner"
    subprocess.run(["git", "init", "--quiet", "--bare", runner], check=True)
    gate.git(runner, "remote", "add", "origin", tmp_path.as_uri())
    gate.git(tmp_path, "config", "uploadpack.allowFilter", "true")
    gate.git(tmp_path, "update-ref", "refs/heads/main", main)
    gate.git(tmp_path, "update-ref", "refs/heads/feature", head)

    def candidate(payload, event_head=head, queue=""):
        return gate.candidate(payload, "test/repo", head, event_head, queue, runner)

    assert candidate(pr) == signed
    assert candidate(pr, "", "refs/heads/gh-readonly-queue/main/pr-7-abc") == signed
    assert candidate(pr, "", "refs/heads/gh-readonly-queue/main/pr-8-abc") is None
    assert candidate(pr, signed) is None
    for fields in ({"head": {"sha": signed, "repo": repo}}, {"state": "closed"},
                   {"head": {"sha": head, "repo": {"full_name": "fork/repo"}}},
                   {"base": {**pr["base"], "ref": "release"}}, {"base": {**pr["base"], "sha": "-v"}}):
        assert candidate({**pr, **fields}) is None
