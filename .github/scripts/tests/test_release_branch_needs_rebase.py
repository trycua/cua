"""Dry-run checks for the release branch rebase decision."""

from __future__ import annotations

import importlib.util
import subprocess
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "release_branch_needs_rebase.py"
spec = importlib.util.spec_from_file_location("release_branch_needs_rebase", SCRIPT)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

BRANCH = mod.COMPONENT_PREFIX + "lume"
CONFIG = {
    "packages": {
        "libs/lume": {"component": "lume"},
        "libs/cua-driver": {"component": "cua-driver-rs"},
    }
}


def run(repo: Path, *args: str) -> None:
    subprocess.run(["git", "-C", str(repo), *args], check=True, capture_output=True)


def commit(repo: Path, path: str, text: str) -> None:
    target = repo / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text)
    run(repo, "add", path)
    run(repo, "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-m", f"edit {path}")


def make_repo(tmp_path: Path) -> Path:
    run(tmp_path, "init", "-q", "-b", "main")
    commit(tmp_path, "libs/lume/a.txt", "base\n")
    run(tmp_path, "checkout", "-q", "-b", "release")
    commit(tmp_path, "libs/lume/VERSION", "1.1.0\n")
    run(tmp_path, "checkout", "-q", "main")
    return tmp_path


def decide(repo: Path, monkeypatch) -> str:
    monkeypatch.chdir(repo)
    return mod.decide(CONFIG, BRANCH, "main", "release")[0]


def test_unrelated_main_push_keeps_branch(tmp_path, monkeypatch):
    repo = make_repo(tmp_path)
    commit(repo, "docs/readme.md", "unrelated\n")
    assert decide(repo, monkeypatch) == "keep"


def test_other_component_push_keeps_branch(tmp_path, monkeypatch):
    repo = make_repo(tmp_path)
    commit(repo, "libs/cua-driver/x.rs", "other\n")
    assert decide(repo, monkeypatch) == "keep"


def test_component_commit_triggers_rebase(tmp_path, monkeypatch):
    repo = make_repo(tmp_path)
    commit(repo, "libs/lume/b.txt", "new feature\n")
    assert decide(repo, monkeypatch) == "rebase"


def test_shared_release_tooling_triggers_rebase(tmp_path, monkeypatch):
    repo = make_repo(tmp_path)
    commit(repo, ".github/scripts/validate_release_versions.py", "x\n")
    assert decide(repo, monkeypatch) == "rebase"


def test_conflict_triggers_rebase(tmp_path, monkeypatch):
    repo = make_repo(tmp_path)
    commit(repo, "libs/lume/VERSION", "9.9.9\n")
    assert decide(repo, monkeypatch) == "rebase"


def test_unknown_branch_keeps_old_behavior():
    assert mod.decide(CONFIG, "feature/x", "main", "HEAD")[0] == "rebase"


def test_branch_rewriting_another_components_manifest_entry_triggers_rebase(tmp_path, monkeypatch):
    import json

    run(tmp_path, "init", "-q", "-b", "main")
    manifest = {"libs/lume": "1.0.0", "libs/cua-driver": "2.0.0"}
    commit(tmp_path, ".release-please-manifest.json", json.dumps(manifest))
    run(tmp_path, "checkout", "-q", "-b", "release")
    manifest.update({"libs/lume": "1.1.0", "libs/cua-driver": "1.9.0"})
    commit(tmp_path, ".release-please-manifest.json", json.dumps(manifest))
    run(tmp_path, "checkout", "-q", "main")
    commit(tmp_path, "docs/readme.md", "unrelated\n")
    monkeypatch.chdir(tmp_path)
    action, reason = mod.decide(CONFIG, BRANCH, "main", "release")
    assert action == "rebase"
    assert "libs/cua-driver" in reason


def test_branch_changing_only_its_own_manifest_entry_keeps(tmp_path, monkeypatch):
    import json

    run(tmp_path, "init", "-q", "-b", "main")
    manifest = {"libs/lume": "1.0.0", "libs/cua-driver": "2.0.0"}
    commit(tmp_path, ".release-please-manifest.json", json.dumps(manifest))
    run(tmp_path, "checkout", "-q", "-b", "release")
    manifest["libs/lume"] = "1.1.0"
    commit(tmp_path, ".release-please-manifest.json", json.dumps(manifest))
    run(tmp_path, "checkout", "-q", "main")
    commit(tmp_path, "docs/readme.md", "unrelated\n")
    monkeypatch.chdir(tmp_path)
    assert mod.decide(CONFIG, BRANCH, "main", "release")[0] == "keep"


def test_pinned_driver_moves_only_for_a_new_pin_bump_or_conflict(tmp_path, monkeypatch):
    repo = tmp_path
    run(repo, "init", "-q", "-b", "main")
    commit(repo, mod.driver.VERSION_FILE, "1.0.0\n")
    run(repo, "checkout", "-q", "-b", "release")
    commit(repo, mod.driver.VERSION_FILE, "1.0.1\n")
    run(repo, "checkout", "-q", "main")
    monkeypatch.chdir(repo)
    branch = mod.driver.RELEASE_BRANCH
    pin = mod.git("rev-parse", "main").stdout.strip()
    commit(repo, "libs/cua-driver/rust/src/main.rs", "for later\n")
    commit(repo, ".github/scripts/example.py", "tooling\n")
    newer = mod.git("rev-parse", "main").stdout.strip()

    def action(onto, **kwargs):
        return mod.decide(CONFIG, branch, "main", "release", onto=onto, **kwargs)[0]

    assert action(pin) == "keep"
    unfinished = {"autoMergeRequest": None, "isInMergeQueue": False, "mergeable": "MERGEABLE"}
    assert action(pin, pr=unfinished) == "rebase"  # the engine wrote VERSION but sync never wrote the lock
    assert action(newer) == "rebase"
    for status in ({"autoMergeRequest": {"enabledAt": "now"}, "isInMergeQueue": False},
                   {"autoMergeRequest": None, "isInMergeQueue": True}):
        assert action(newer, pr=dict(status, mergeable="MERGEABLE")) == "keep"
        assert action(newer, pr=dict(status, mergeable="CONFLICTING")) == "rebase"
    commit(repo, mod.driver.VERSION_FILE, "1.3.0\n")
    assert action(pin) == "rebase"


def test_explicit_driver_version_override_refreshes_only_when_needed(tmp_path, monkeypatch):
    run(tmp_path, "init", "-q", "-b", "main")
    commit(tmp_path, mod.driver.VERSION_FILE, "1.0.0\n")
    run(tmp_path, "checkout", "-q", "-b", "release")
    commit(tmp_path, mod.driver.VERSION_FILE, "1.0.1\n")
    monkeypatch.chdir(tmp_path)
    args = (CONFIG, mod.driver.RELEASE_BRANCH, "main", "release")
    assert mod.decide(*args, release_as="1.0.1")[0] == "keep"
    assert mod.decide(*args, release_as="1.1.0")[0] == "rebase"


def test_excluded_paths_and_unrelated_scripts_keep_branch(tmp_path, monkeypatch):
    cfg = {
        "packages": {
            "libs/cua-spacesd": {
                "component": "cua-spacesd",
                "exclude-paths": ["libs/cua-spacesd/docs", "libs/cua-spacesd/README.md"],
            },
            "libs/cua": {"component": "cua-sdk"},
            "apps/cua-spaces-macos": {
                "component": "cua-spaces",
                "additional-paths": ["libs/cua"],
            },
            "libs/cua-bench": {"component": "bench"},
            "libs/parent": {"component": "parent"},
            "libs/parent/child": {"component": "child"},
        }
    }
    run(tmp_path, "init", "-q", "-b", "main")
    commit(tmp_path, "libs/cua-spacesd/src/lib.rs", "base\n")
    commit(tmp_path, "libs/cua-bench/a.py", "base\n")
    commit(tmp_path, "libs/parent/a.rs", "base\n")
    commit(tmp_path, "apps/cua-spaces-macos/a.swift", "base\n")
    run(tmp_path, "checkout", "-q", "-b", "release")
    commit(tmp_path, "libs/cua-spacesd/VERSION", "1.0.1\n")
    run(tmp_path, "checkout", "-q", "main")
    commit(tmp_path, "libs/cua-spacesd/docs/guide.md", "doc\n")
    commit(tmp_path, "libs/cua-spacesd/README.md", "readme\n")
    commit(tmp_path, ".github/scripts/ci_weekly_report.py", "report\n")
    commit(tmp_path, ".github/scripts/tests/test_unrelated.py", "test\n")
    commit(tmp_path, "libs/cua-bench-sibling/a.py", "sibling\n")
    commit(tmp_path, "libs/parent/child/x.rs", "child\n")
    monkeypatch.chdir(tmp_path)
    assert mod.decide(cfg, mod.COMPONENT_PREFIX + "cua-spacesd", "main", "release")[0] == "keep"
    assert mod.decide(cfg, mod.COMPONENT_PREFIX + "bench", "main", "release")[0] == "keep"
    assert mod.decide(cfg, mod.COMPONENT_PREFIX + "parent", "main", "release")[0] == "keep"
    commit(tmp_path, "libs/cua/src/lib.rs", "core\n")
    assert mod.decide(cfg, mod.COMPONENT_PREFIX + "cua-spaces", "main", "release")[0] == "rebase"
    commit(tmp_path, "libs/cua-spacesd/src/lib.rs", "code\n")
    assert mod.decide(cfg, mod.COMPONENT_PREFIX + "cua-spacesd", "main", "release")[0] == "rebase"
