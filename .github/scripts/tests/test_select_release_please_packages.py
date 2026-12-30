"""Unit, workflow-simulation, and contract tests for scoped release PR generation."""

from __future__ import annotations

import ast
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
SCRIPTS = ROOT / ".github/scripts"
WORKFLOW_PATH = ROOT / ".github/workflows/release-please.yml"
METADATA_WORKFLOW_PATH = ROOT / ".github/workflows/ci-release-metadata.yml"
sys.path.insert(0, str(SCRIPTS))

import release_branch_needs_rebase as rebase  # noqa: E402
import release_pr_automerge as automerge  # noqa: E402
import select_release_please_packages as selector  # noqa: E402

PREFIX = rebase.COMPONENT_PREFIX
PINNED_SHA_RE = re.compile(r"^[\w.-]+/[\w.-]+(?:/[\w./-]+)?@[0-9a-f]{40}$")
DRIVER_ONLY_SCRIPTS = {
    ".github/scripts/cua_driver_certification.py",
    ".github/scripts/cua_driver_e2e_gate_paths.py",
    ".github/scripts/cua_driver_release_pr_skip.py",
}

CONFIG = {
    "separate-pull-requests": True,
    "include-component-in-tag": True,
    "include-v-in-tag": True,
    "tag-separator": "-",
    "packages": {
        "libs/cua-driver": {
            "release-type": "simple",
            "component": "cua-driver-rs",
            "exclude-paths": ["libs/cua-driver/docs"],
        },
        "libs/cua-bench": {
            "release-type": "simple",
            "component": "bench",
            "changelog-path": "CHANGELOG.md",
        },
        "libs/cua-spacesd": {
            "release-type": "simple",
            "component": "cua-spacesd",
            "exclude-paths": ["libs/cua-spacesd/docs", "libs/cua-spacesd/README.md"],
            "changelog-path": "CHANGELOG.md",
        },
        "libs/cua": {
            "release-type": "simple",
            "component": "cua-sdk",
            "exclude-paths": ["libs/cua/README.md"],
            "changelog-path": "CHANGELOG.md",
        },
        "apps/cua-spaces-macos": {
            "release-type": "simple",
            "component": "cua-spaces",
            "additional-paths": ["libs/cua", "apps/cua-spaces-web"],
            "changelog-path": "CHANGELOG.md",
        },
    },
}

MANIFEST = {
    "libs/cua-driver": "0.88.0",
    "libs/cua-bench": "0.4.0",
    "libs/cua-spacesd": "0.27.0",
    "libs/cua": "0.36.0",
    "apps/cua-spaces-macos": "0.46.0",
}


def git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", "-C", str(repo), *args],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()


def write(repo: Path, rel: str, content: str) -> None:
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")


def commit(repo: Path, message: str, *, allow_empty: bool = False) -> str:
    git(repo, "add", "-A")
    args = ["commit", "-qm", message]
    if allow_empty:
        args.append("--allow-empty")
    git(repo, *args)
    return git(repo, "rev-parse", "HEAD")


def init_repo(tmp_path: Path, *, with_remote: bool = False) -> tuple[Path, Path | None]:
    repo = tmp_path / "repo"
    repo.mkdir(parents=True)
    git(repo, "init", "-q", "-b", "main")
    git(repo, "config", "user.name", "CI")
    git(repo, "config", "user.email", "ci@example.org")
    git(repo, "config", "commit.gpgsign", "false")
    write(repo, "release-please-config.json", json.dumps(CONFIG, indent=2) + "\n")
    write(repo, ".release-please-manifest.json", json.dumps(MANIFEST, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.4.0"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", "# Changelog\n")
    write(repo, "libs/cua-spacesd/VERSION", "0.27.0\n")
    write(repo, "libs/cua-spacesd/CHANGELOG.md", "# Changelog\n")
    write(repo, "libs/cua/VERSION", "0.36.0\n")
    write(repo, "libs/cua/CHANGELOG.md", "# Changelog\n")
    write(repo, "apps/cua-spaces-macos/VERSION", "0.46.0\n")
    write(repo, "apps/cua-spaces-macos/CHANGELOG.md", "# Changelog\n")
    base = commit(repo, "chore: initial release baseline")
    for pkg, ver in MANIFEST.items():
        comp = CONFIG["packages"][pkg]["component"]
        git(repo, "tag", f"{comp}-v{ver}", base)
    remote = None
    if with_remote:
        remote = tmp_path / "remote.git"
        git(tmp_path, "init", "--bare", "-q", str(remote))
        git(repo, "remote", "add", "origin", str(remote))
        git(repo, "push", "-q", "--tags", "origin", "main")
    return repo, remote


def open_branch(repo: Path, component: str, pkg_path: str, new_version: str, extra_files: dict[str, str]) -> dict[str, object]:
    branch = f"{PREFIX}{component}"
    prev = git(repo, "rev-parse", "HEAD")
    git(repo, "checkout", "-q", "-b", branch, "main")
    manifest = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    manifest[pkg_path] = new_version
    write(repo, ".release-please-manifest.json", json.dumps(manifest, indent=2) + "\n")
    for rel, content in extra_files.items():
        write(repo, rel, content)
    head = commit(repo, f"chore(main): release {component} {new_version}")
    git(repo, "checkout", "-q", "main")
    assert git(repo, "rev-parse", "HEAD") == prev
    return {
        "number": 100,
        "branch": branch,
        "head_sha": head,
        "has_release_label": True,
    }


def plan(repo: Path, monkeypatch, *, open_prs=None, pending_merged=0, fetch=False, override_checker=None):
    monkeypatch.chdir(repo)
    return selector.select_packages(
        config_path="release-please-config.json",
        manifest_path=".release-please-manifest.json",
        target="main",
        excluded_paths={"libs/cua-driver"},
        open_prs=open_prs or {},
        pending_merged=pending_merged,
        fetch=fetch,
        override_checker=override_checker,
    )


def test_unrelated_pushes_skip_all_packages(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    bench_pr = open_branch(repo, "bench", "libs/cua-bench", "0.4.1", {"libs/cua-bench/pyproject.toml": 'version = "0.4.1"\n'})
    write(repo, "docs/guide.md", "docs update\n")
    commit(repo, "docs: update guide")
    write(repo, ".github/workflows/ci-other.yml", "name: other\n")
    commit(repo, "ci: tweak unrelated workflow")
    write(repo, ".github/scripts/ci_weekly_report.py", "print(1)\n")
    commit(repo, "fix(ci): tweak weekly report")
    write(repo, "libs/cua-spacesd/docs/notes.md", "excluded doc\n")
    commit(repo, "fix(cua-spacesd): update excluded doc")
    write(repo, "libs/cua-spacesd/README.md", "excluded readme\n")
    commit(repo, "fix(cua-spacesd): update excluded readme")
    write(repo, "libs/cua-bench-sibling/a.py", "sibling prefix\n")
    commit(repo, "fix(cua-bench-sibling): sibling package")
    write(repo, "libs/cua-driver/rust/src/main.rs", "excluded driver\n")
    commit(repo, "fix(cua-driver): handled by certified pin")
    commit(repo, "chore: empty commit", allow_empty=True)

    result = plan(repo, monkeypatch, open_prs={"bench": bench_pr}, override_checker=lambda _: False)
    assert result["include_paths"] == []
    assert result["pre_heads"] == {"bench": bench_pr["head_sha"]}


def test_relevant_commits_and_additional_paths_select_only_affected(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    bench_pr = open_branch(repo, "bench", "libs/cua-bench", "0.4.1", {"libs/cua-bench/pyproject.toml": 'version = "0.4.1"\n'})
    write(repo, "libs/cua/src/lib.rs", "pub fn ok() {}\n")
    commit(repo, "fix(cua): fix sdk core")

    result = plan(repo, monkeypatch, open_prs={"bench": bench_pr}, override_checker=lambda _: False)
    assert result["include_paths"] == ["libs/cua", "apps/cua-spaces-macos"]


def test_burst_of_commits_selects_every_touched_package(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    write(repo, "libs/cua-bench/run.py", "pass\n")
    commit(repo, "feat(bench): add runner")
    write(repo, "apps/cua-spaces-web/index.ts", "export {};\n")
    commit(repo, "perf(spaces-web): faster render")
    write(repo, "docs/after-burst.md", "docs\n")
    commit(repo, "docs: trailing unrelated commit")

    result = plan(repo, monkeypatch, override_checker=lambda _: False)
    assert set(result["include_paths"]) == {"libs/cua-bench", "apps/cua-spaces-macos"}


def test_non_releasing_commits_and_pr_override_and_cap(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    write(repo, "libs/cua-spacesd/src/a.rs", "fn a() {}\n")
    sha = commit(repo, "refactor(cua-spacesd): tidy internal helper")

    assert plan(repo, monkeypatch, override_checker=lambda _: False)["include_paths"] == []
    assert plan(repo, monkeypatch, override_checker=lambda s: s == sha)["include_paths"] == ["libs/cua-spacesd"]

    # Footer / Release-As / breaking / empty Release-As all trigger without PR override lookup.
    for i in range(selector.MAX_OVERRIDE_LOOKUPS):
        write(repo, "libs/cua-bench/f.py", f"x = {i}\n")
        commit(repo, f"chore(bench): touch {i}")
    assert plan(repo, monkeypatch, override_checker=lambda _: False)["include_paths"] == []
    write(repo, "libs/cua-bench/f.py", "x = 999\n")
    commit(repo, "chore(bench): exceed cap")
    assert plan(repo, monkeypatch, override_checker=lambda _: False)["include_paths"] == ["libs/cua-bench"]


@pytest.mark.parametrize(
    "msg,expected",
    [
        ("fix(bench): bug", True),
        ("feat: feature", True),
        ("feature(sdk): feature", True),
        ("perf(sdk): faster", True),
        ("revert: fix(bench): bug", True),
        ('Revert "feat: feature"', True),
        ("refactor(sdk)!: drop legacy field", True),
        ("chore: drop\n\nBREAKING CHANGE: removed api", True),
        ("chore: drop\n\nBREAKING-CHANGE: removed api", True),
        ("chore: bump\n\nRelease-As: 1.2.3", True),
        ("chore: multi\n\nfix(bench): nested footer", True),
        ("chore: wrapper\n\nBEGIN_COMMIT_OVERRIDE\nfix: real\nEND_COMMIT_OVERRIDE", True),
        ("chore: tidy", False),
        ("refactor(driver): internal cleanup", False),
        ("docs: clarify readme", False),
        ("test: add coverage", False),
        ("chore: summary\n\n* fix: bullet is not a footer", False),
    ],
)
def test_is_releasable_message(msg, expected):
    assert selector.is_releasable_message(msg) is expected


def test_rename_empty_release_as_and_custom_sections(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    write(repo, "libs/cua-bench/old.py", "1\n")
    commit(repo, "chore(bench): seed file")
    (repo / "docs").mkdir(exist_ok=True)
    git(repo, "mv", "libs/cua-bench/old.py", "docs/moved.py")
    commit(repo, "fix(bench): move file out")
    assert plan(repo, monkeypatch, override_checker=lambda _: False)["include_paths"] == ["libs/cua-bench"]

    repo2, _ = init_repo(tmp_path / "r2")
    commit(repo2, "chore: release override\n\nRelease-As: 9.0.0", allow_empty=True)
    assert len(plan(repo2, monkeypatch, override_checker=lambda _: False)["include_paths"]) == 4

    repo3, _ = init_repo(tmp_path / "r3")
    cfg = json.loads((repo3 / "release-please-config.json").read_text(encoding="utf-8"))
    cfg["changelog-sections"] = [{"type": "docs", "section": "Docs", "hidden": False}]
    write(repo3, "release-please-config.json", json.dumps(cfg, indent=2) + "\n")
    write(repo3, "libs/cua-bench/notes.md", "hi\n")
    commit(repo3, "docs(bench): visible docs note")
    assert plan(repo3, monkeypatch, override_checker=lambda _: False)["include_paths"] == ["libs/cua-bench"]


def test_config_manifest_script_and_fail_closed_baselines(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)
    bench_pr = open_branch(repo, "bench", "libs/cua-bench", "0.4.1", {"libs/cua-bench/pyproject.toml": 'version = "0.4.1"\n'})
    sd_pr = open_branch(repo, "cua-spacesd", "libs/cua-spacesd", "0.27.1", {"libs/cua-spacesd/VERSION": "0.27.1\n"})

    # Editing only bench's package entry selects only bench.
    cfg = json.loads((repo / "release-please-config.json").read_text(encoding="utf-8"))
    cfg["packages"]["libs/cua-bench"]["draft"] = True
    write(repo, "release-please-config.json", json.dumps(cfg, indent=2) + "\n")
    commit(repo, "ci: tweak bench release config")
    res = plan(repo, monkeypatch, open_prs={"bench": bench_pr, "cua-spacesd": sd_pr})
    assert res["include_paths"] == ["libs/cua-bench"]

    # Editing top-level config selects both open PRs.
    cfg["commit-search-depth"] = 2500
    write(repo, "release-please-config.json", json.dumps(cfg, indent=2) + "\n")
    commit(repo, "ci: raise commit search depth")
    res = plan(repo, monkeypatch, open_prs={"bench": bench_pr, "cua-spacesd": sd_pr})
    assert set(res["include_paths"]) == {"libs/cua-bench", "libs/cua-spacesd"}

    # Pending merged release PR defers all packages.
    res = plan(repo, monkeypatch, open_prs={"bench": bench_pr, "cua-spacesd": sd_pr}, pending_merged=1)
    assert res["include_paths"] == []

    # Fresh repo: wrapper script change, manifest change, unreachable PR, unlabeled PR.
    repo2, remote2 = init_repo(tmp_path / "r2", with_remote=True)
    sd_pr2 = open_branch(repo2, "cua-spacesd", "libs/cua-spacesd", "0.27.1", {"libs/cua-spacesd/VERSION": "0.27.1\n"})
    write(repo2, ".github/scripts/release_please.sh", "# updated\n")
    commit(repo2, "ci: update wrapper")
    assert plan(repo2, monkeypatch, open_prs={"cua-spacesd": sd_pr2})["include_paths"] == ["libs/cua-spacesd"]

    # Newly created remote tag fetched when --fetch is enabled skips package.
    repo3, remote3 = init_repo(tmp_path / "r3", with_remote=True)
    write(repo3, "libs/cua-bench/a.py", "1\n")
    commit(repo3, "fix(bench): shipped")
    m = json.loads((repo3 / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m["libs/cua-bench"] = "0.4.1"
    write(repo3, ".release-please-manifest.json", json.dumps(m, indent=2) + "\n")
    rel_sha = commit(repo3, "chore(main): release bench 0.4.1")
    git(repo3, "push", "-q", "origin", "main")
    git(repo3, "tag", "bench-v0.4.1", rel_sha)
    git(repo3, "push", "-q", "origin", "refs/tags/bench-v0.4.1")
    git(repo3, "tag", "-d", "bench-v0.4.1")
    assert plan(repo3, monkeypatch, fetch=False)["include_paths"] == ["libs/cua-bench"]
    assert plan(repo3, monkeypatch, fetch=True)["include_paths"] == []

    # Manifest version change for a DIFFERENT package does not select spacesd; its own does.
    repo4, _ = init_repo(tmp_path / "r4")
    sd_pr4 = open_branch(repo4, "cua-spacesd", "libs/cua-spacesd", "0.27.1", {"libs/cua-spacesd/VERSION": "0.27.1\n"})
    m4 = json.loads((repo4 / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m4["libs/cua-bench"] = "0.4.1"
    write(repo4, ".release-please-manifest.json", json.dumps(m4, indent=2) + "\n")
    b_rel = commit(repo4, "chore(main): release bench 0.4.1")
    git(repo4, "tag", "bench-v0.4.1", b_rel)
    assert plan(repo4, monkeypatch, open_prs={"cua-spacesd": sd_pr4})["include_paths"] == []
    m4["libs/cua-spacesd"] = "0.27.1"
    write(repo4, ".release-please-manifest.json", json.dumps(m4, indent=2) + "\n")
    commit(repo4, "chore(main): release cua-spacesd 0.27.1")
    assert plan(repo4, monkeypatch, open_prs={"cua-spacesd": sd_pr4})["include_paths"] == ["libs/cua-spacesd"]

    # Unlabeled open PR is ignored as a baseline and falls back to the release tag (fail closed).
    repo5, _ = init_repo(tmp_path / "r5")
    write(repo5, "libs/cua-bench/x.py", "1\n")
    commit(repo5, "fix(bench): pending release")
    unlabeled = open_branch(repo5, "bench", "libs/cua-bench", "0.4.1", {"libs/cua-bench/pyproject.toml": 'version = "0.4.1"\n'})
    unlabeled["has_release_label"] = False
    assert plan(repo5, monkeypatch, open_prs={"bench": unlabeled})["include_paths"] == ["libs/cua-bench"]

    # Unreachable open PR head fails closed.
    bad_pr = {"number": 9, "branch": PREFIX + "bench", "head_sha": "f" * 40, "has_release_label": True}
    assert plan(repo3, monkeypatch, open_prs={"bench": bad_pr})["include_paths"] == ["libs/cua-bench"]


def test_find_unrecorded_commit(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path, with_remote=True)
    scan_main = git(repo, "rev-parse", "main")
    write(repo, "libs/cua-bench/a.py", "1\n")
    mid_sha = commit(repo, "fix(bench): landed during scan")
    git(repo, "push", "-q", "origin", "main")

    # Branch cut on mid_sha WITHOUT recording mid_sha in CHANGELOG.md -> detected.
    branch = PREFIX + "bench"
    git(repo, "checkout", "-q", "-b", branch, "main")
    write(repo, "libs/cua-bench/CHANGELOG.md", "# Changelog\n\n## 0.4.1\n\n* fix: older\n")
    head_missing = commit(repo, "chore(main): release bench 0.4.1")
    monkeypatch.chdir(repo)
    assert selector.find_unrecorded_commit(
        config_path="release-please-config.json",
        branch=branch,
        head=head_missing,
        scan_main=scan_main,
        main_ref="origin/main",
        override_checker=lambda _: False,
    ) == mid_sha

    # Branch cut on mid_sha WITH mid_sha recorded in added lines -> clean.
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.4.1\n\n* fix: new ([{mid_sha[:7]}](https://example.com/commit/{mid_sha}))\n")
    head_ok = commit(repo, "chore(main): release bench 0.4.1")
    assert selector.find_unrecorded_commit(
        config_path="release-please-config.json",
        branch=branch,
        head=head_ok,
        scan_main=scan_main,
        main_ref="origin/main",
        override_checker=lambda _: False,
    ) is None


def test_config_release_as_selects_without_open_pr(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path)

    # Matching manifest version or blank release-as does not select the package.
    cfg = json.loads((repo / "release-please-config.json").read_text(encoding="utf-8"))
    cfg["packages"]["libs/cua-bench"]["release-as"] = "0.4.0"
    cfg["packages"]["libs/cua-spacesd"]["release-as"] = "   "
    write(repo, "release-please-config.json", json.dumps(cfg, indent=2) + "\n")
    commit(repo, "ci: keep matching release-as")
    assert plan(repo, monkeypatch, override_checker=lambda _: False)["include_paths"] == []

    # Config-only release-as differing from manifest selects without code commits.
    cfg["packages"]["libs/cua-bench"]["release-as"] = "0.5.0"
    write(repo, "release-please-config.json", json.dumps(cfg, indent=2) + "\n")
    commit(repo, "ci: set release-as for bench")
    res = plan(repo, monkeypatch, override_checker=lambda _: False)
    assert res["include_paths"] == ["libs/cua-bench"]
    assert "0.5.0" in res["reasons"]["libs/cua-bench"]


def test_pr_override_checker_fails_closed_on_non_list_json(monkeypatch):
    payloads = ['{"message": "Not Found"}', '"error"', "null", "123", "{bad-json"]
    for idx, payload in enumerate(payloads):
        monkeypatch.setattr(
            selector,
            "_gh",
            lambda *args, check=True, p=payload: subprocess.CompletedProcess(
                args=["gh", *args], returncode=0, stdout=p, stderr=""
            ),
        )
        checker = selector.make_pr_override_checker("trycua/cua")
        assert checker(f"{idx}" * 40) is True, payload

    monkeypatch.setattr(
        selector,
        "_gh",
        lambda *args, check=True: subprocess.CompletedProcess(
            args=["gh", *args], returncode=0, stdout="[]", stderr=""
        ),
    )
    assert selector.make_pr_override_checker("trycua/cua")("a" * 40) is False


def test_find_unrecorded_empty_release_as_and_mid_scan_metadata(tmp_path, monkeypatch):
    repo, _ = init_repo(tmp_path, with_remote=True)
    scan_main = git(repo, "rev-parse", "main")
    release_as_sha = commit(repo, "chore: force version\n\nRelease-As: 9.0.0", allow_empty=True)
    git(repo, "push", "-q", "origin", "main")

    branch = PREFIX + "bench"
    git(repo, "checkout", "-q", "-b", branch, "main")
    write(repo, "libs/cua-bench/CHANGELOG.md", "# Changelog\n\n## 0.4.1\n\n* fix: older\n")
    head = commit(repo, "chore(main): release bench 0.4.1")
    monkeypatch.chdir(repo)
    assert selector.find_unrecorded_commit(
        config_path="release-please-config.json",
        branch=branch,
        head=head,
        scan_main=scan_main,
        main_ref="origin/main",
        override_checker=lambda _: False,
    ) == release_as_sha

    cli = subprocess.run(
        [
            sys.executable,
            str(SCRIPTS / "select_release_please_packages.py"),
            "--check-unrecorded",
            "--config",
            "release-please-config.json",
            "--manifest",
            ".release-please-manifest.json",
            "--branch",
            branch,
            "--head",
            head,
            "--scan-main",
            scan_main,
            "--main-ref",
            "origin/main",
            "--no-pr-override-check",
        ],
        cwd=repo,
        capture_output=True,
        text=True,
    )
    assert cli.returncode == 0, cli.stderr
    assert cli.stdout.strip() == release_as_sha

    # Release-As touching only an unrelated package, plus unrelated config/manifest edits, do not flag bench.
    repo2, _ = init_repo(tmp_path / "r2", with_remote=True)
    scan2 = git(repo2, "rev-parse", "main")
    write(repo2, "libs/cua-spacesd/a.rs", "fn main() {}\n")
    commit(repo2, "chore(spacesd): bump\n\nRelease-As: 0.28.0")
    cfg2 = json.loads((repo2 / "release-please-config.json").read_text(encoding="utf-8"))
    cfg2["packages"]["libs/cua-spacesd"]["draft"] = True
    write(repo2, "release-please-config.json", json.dumps(cfg2, indent=2) + "\n")
    commit(repo2, "ci: edit unrelated spacesd config")
    m2 = json.loads((repo2 / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m2["libs/cua-spacesd"] = "0.27.1"
    write(repo2, ".release-please-manifest.json", json.dumps(m2, indent=2) + "\n")
    commit(repo2, "chore(main): release cua-spacesd 0.27.1")
    git(repo2, "push", "-q", "origin", "main")
    git(repo2, "checkout", "-q", "-b", branch, "main")
    head2 = commit(repo2, "chore(main): release bench 0.4.1", allow_empty=True)
    monkeypatch.chdir(repo2)
    assert selector.find_unrecorded_commit(
        config_path="release-please-config.json",
        branch=branch,
        head=head2,
        scan_main=scan2,
        main_ref="origin/main",
        override_checker=lambda _: False,
    ) is None

    # Mid-scan generation-script change flags bench so sync replays onto scan_main.
    git(repo2, "checkout", "-q", "main")
    write(repo2, ".github/scripts/release_please.sh", "# updated\n")
    script_sha = commit(repo2, "ci: update release_please.sh")
    git(repo2, "push", "-q", "origin", "main")
    git(repo2, "checkout", "-q", "-B", branch, "main")
    head3 = commit(repo2, "chore(main): release bench 0.4.1", allow_empty=True)
    assert selector.find_unrecorded_commit(
        config_path="release-please-config.json",
        branch=branch,
        head=head3,
        scan_main=scan2,
        main_ref="origin/main",
        override_checker=lambda _: False,
    ) == script_sha


def test_query_pending_merged_count_splits_comma_separated_labels(monkeypatch):
    seen_args = []

    def fake_gh(*args, check=True):
        seen_args.append(list(args))
        return subprocess.CompletedProcess(
            args=["gh", *args],
            returncode=0,
            stdout=json.dumps([
                {"number": 7, "headRefName": PREFIX + "bench", "headRepositoryOwner": {"login": "trycua"}},
                {"number": 8, "headRefName": "feat/other", "headRepositoryOwner": {"login": "trycua"}},
                {"number": 9, "headRefName": PREFIX + "lume", "headRepositoryOwner": {"login": "fork"}},
            ]),
            stderr="",
        )

    monkeypatch.setattr(selector, "_gh", fake_gh)
    count = selector.query_pending_merged_count(
        "trycua/cua",
        "main",
        {"label": " release , autorelease: pending , "},
    )
    assert count == 1
    args = seen_args[0]
    labels = [args[i + 1] for i, token in enumerate(args) if token == "--label"]
    assert labels == ["autorelease: pending", "release"]

    selector.query_pending_merged_count("trycua/cua", "main", {"label": " , "})
    fallback_args = seen_args[1]
    fallback_labels = [fallback_args[i + 1] for i, token in enumerate(fallback_args) if token == "--label"]
    assert fallback_labels == ["autorelease: pending"]


def _setup_workflow_harness(tmp_path: Path):
    workflow = yaml.safe_load(WORKFLOW_PATH.read_text(encoding="utf-8"))
    steps = workflow["jobs"]["release-please"]["steps"]
    scope_step = next(s for s in steps if s.get("id") == "scope")
    dispatch_step = next(s for s in steps if s.get("id") == "dispatch-snapshot")
    sync_step = next(s for s in steps if s.get("name") == "Synchronize generated files on release pull requests")

    repo, _ = init_repo(tmp_path, with_remote=True)
    sc = repo / ".github/scripts"
    sc.mkdir(parents=True)
    for tool in (
        "select_release_please_packages.py",
        "release_branch_needs_rebase.py",
        "validate_release_please_tags.py",
        "cua_driver_release_pr_skip.py",
        "replay_release_branch.sh",
        "merge_release_please_manifests.py",
    ):
        shutil.copy(SCRIPTS / tool, sc / tool)
    write(sc, "sync_uv_member_locks.py", "print()\n")
    write(sc, "validate_release_versions.py", "print('ok')\n")
    write(sc, "sync_sdk_release_docs.py", "pass\n")
    write(sc, "sync_sdk_release_locks.py", "print()\n")
    commit(repo, "ci: add release scripts")
    git(repo, "push", "-q", "origin", "main")

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    fake_gh = bin_dir / "gh"
    fake_gh.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, sys\n"
        "state = json.loads(open(os.environ['GH_STATE']).read())\n"
        "args = sys.argv[1:]\n"
        "if args[0] == 'api' and '/pulls?' in args[1]:\n"
        "    head = args[1].split('head=')[1].split('&')[0]\n"
        "    print(json.dumps(state['open_api'].get(head, [])))\n"
        "elif args[0] == 'api' and '/commits/' in args[1]:\n"
        "    print('[]')\n"
        "elif args[:2] == ['pr', 'list'] and '--label' in args:\n"
        "    print(json.dumps(state.get('pending_merged', [])))\n"
        "elif args[:2] == ['pr', 'list'] and '--head' in args:\n"
        "    branch = args[args.index('--head') + 1]\n"
        "    num = state['list_by_branch'].get(branch)\n"
        "    if num is not None: print(num)\n"
        "elif args[:2] == ['pr', 'view']:\n"
        "    print(json.dumps(state['views'][args[2]]))\n"
        "else:\n"
        "    sys.exit(f'unexpected gh call: {args}')\n",
        encoding="utf-8",
    )
    fake_gh.chmod(0o755)
    fake_cargo = bin_dir / "cargo"
    fake_cargo.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_cargo.chmod(0o755)

    def make_state(prs: dict[str, tuple[int, str, str]], pending=None) -> dict:
        open_api = {}
        list_by_branch = {}
        views = {}
        for component, (num, head_sha, marker_file) in prs.items():
            branch = PREFIX + component
            open_api[f"trycua:{branch}"] = [{
                "number": num,
                "head": {"ref": branch, "sha": head_sha, "repo": {"full_name": "trycua/cua"}},
                "labels": [{"name": "autorelease: pending"}],
            }]
            list_by_branch[branch] = num
            views[str(num)] = {
                "headRefName": branch,
                "headRepositoryOwner": {"login": "trycua"},
                "files": [{"path": marker_file}],
            }
        return {
            "open_api": open_api,
            "pending_merged": pending or [],
            "list_by_branch": list_by_branch,
            "views": views,
        }

    def run_step(step, main_sha: str, state: dict, **extra_env) -> dict[str, str]:
        state_file = tmp_path / "gh_state.json"
        state_file.write_text(json.dumps(state), encoding="utf-8")
        out_file = tmp_path / "gh_out"
        out_file.write_text("", encoding="utf-8")
        (tmp_path / "rtmp").mkdir(exist_ok=True)
        env = dict(
            os.environ,
            PATH=f"{bin_dir}:{os.environ['PATH']}",
            GH_STATE=str(state_file),
            GH_TOKEN="fake",
            PYTHONDONTWRITEBYTECODE="1",
            REPO="trycua/cua",
            GITHUB_REPOSITORY="trycua/cua",
            GITHUB_REF="refs/heads/main",
            GITHUB_SHA=main_sha,
            GITHUB_OUTPUT=str(out_file),
            RUNNER_TEMP=str(tmp_path / "rtmp"),
            **extra_env,
        )
        res = subprocess.run(["bash", "-ec", step["run"]], cwd=repo, env=env, capture_output=True, text=True)
        assert res.returncode == 0, res.stdout + res.stderr
        return dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines() if "=" in line)

    return repo, scope_step, dispatch_step, sync_step, make_state, run_step


def test_sync_does_not_advance_fresh_branch_past_later_main_commit(tmp_path):
    repo, scope_step, dispatch_step, sync_step, make_state, run_step = _setup_workflow_harness(tmp_path)
    bench_branch = PREFIX + "bench"
    h1 = str(open_branch(
        repo, "bench", "libs/cua-bench", "0.4.1",
        {"libs/cua-bench/pyproject.toml": 'name = "cua-bench"\nversion = "0.4.1"\n'},
    )["head_sha"])
    git(repo, "push", "-q", "origin", bench_branch)

    # Run #1 scans M1 and selects bench.
    git(repo, "checkout", "-q", "main")
    write(repo, "libs/cua-bench/first.py", "x = 1\n")
    m1 = commit(repo, "feat(bench): first")
    git(repo, "push", "-q", "origin", "main")
    git(repo, "checkout", "-q", "--detach", m1)
    st1 = make_state({"bench": (10, h1, "libs/cua-bench/pyproject.toml")})
    out1 = run_step(scope_step, m1, st1)
    assert out1["has_packages"] == "true"
    assert out1["include_paths"] == "libs/cua-bench"

    # Release Please generates H2 on M1 recording M1.
    git(repo, "checkout", "-q", "-B", bench_branch, m1)
    manifest = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    manifest["libs/cua-bench"] = "0.5.0"
    write(repo, ".release-please-manifest.json", json.dumps(manifest, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.5.0"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.5.0\n\n* feat: first ({m1})\n")
    h2 = commit(repo, "chore(main): release bench 0.5.0")
    git(repo, "push", "-q", "--force", "origin", bench_branch)

    # M2 lands on origin/main BEFORE sync runs.
    git(repo, "checkout", "-q", "main")
    write(repo, "libs/cua-bench/second.py", "x = 2\n")
    m2 = commit(repo, "feat(bench): second")
    git(repo, "push", "-q", "origin", "main")
    git(repo, "checkout", "-q", "--detach", m1)

    st2 = make_state({"bench": (10, h2, "libs/cua-bench/pyproject.toml")})
    run_step(
        sync_step,
        m1,
        st2,
        SCAN_MAIN=out1["target_sha"],
        INCLUDE_PATHS=out1["include_paths"],
        PRE_HEADS_JSON=out1["pre_heads_json"],
        PENDING_MERGED=out1["pending_merged"],
    )
    assert git(repo, "rev-parse", f"origin/{bench_branch}") == h2
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m1

    # Run #2 on M2 still sees M2 and selects libs/cua-bench.
    git(repo, "checkout", "-q", "--detach", m2)
    out2 = run_step(scope_step, m2, st2)
    assert out2["has_packages"] == "true"
    assert out2["include_paths"] == "libs/cua-bench"

    # If H2 has a foreign manifest edit while M2 already landed, sync replays onto
    # M1 (not M2) to reconcile the manifest and still leaves M2 for Run #2.
    git(repo, "checkout", "-q", "-B", bench_branch, m1)
    stale_manifest = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    stale_manifest["libs/cua-bench"] = "0.5.0"
    stale_manifest["libs/cua-spacesd"] = "0.26.0"
    write(repo, ".release-please-manifest.json", json.dumps(stale_manifest, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.5.0"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.5.0\n\n* feat: first ({m1})\n")
    h2_foreign = commit(repo, "chore(main): release bench 0.5.0")
    git(repo, "push", "-q", "--force", "origin", bench_branch)
    git(repo, "checkout", "-q", "--detach", m1)

    st_foreign = make_state({"bench": (10, h2_foreign, "libs/cua-bench/pyproject.toml")})
    run_step(
        sync_step,
        m1,
        st_foreign,
        SCAN_MAIN=out1["target_sha"],
        INCLUDE_PATHS=out1["include_paths"],
        PRE_HEADS_JSON=out1["pre_heads_json"],
        PENDING_MERGED=out1["pending_merged"],
    )
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m1
    fixed_manifest = json.loads(git(repo, "show", f"origin/{bench_branch}:.release-please-manifest.json"))
    assert fixed_manifest["libs/cua-spacesd"] == "0.27.0"
    assert fixed_manifest["libs/cua-bench"] == "0.5.0"

    # workflow_dispatch snapshot also prevents advancing past M3 when M3 lands mid-scan,
    # and rolls back to M2 if Release Please cuts H3 on M3 without recording M3.
    cur_head = git(repo, "rev-parse", f"origin/{bench_branch}")
    git(repo, "checkout", "-q", "--detach", m2)
    st_disp = make_state({"bench": (10, cur_head, "libs/cua-bench/pyproject.toml")})
    disp = run_step(dispatch_step, m2, st_disp)
    assert disp["target_sha"] == m2

    git(repo, "checkout", "-q", "main")
    write(repo, "libs/cua-bench/third.py", "x = 3\n")
    m3 = commit(repo, "feat(bench): third")
    git(repo, "push", "-q", "origin", "main")

    # Case A: H3 cut on M2 (before M3).
    git(repo, "checkout", "-q", "-B", bench_branch, m2)
    manifest2 = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    manifest2["libs/cua-bench"] = "0.5.0"
    write(repo, ".release-please-manifest.json", json.dumps(manifest2, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.5.0"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.5.0\n\n* feat: second ({m2})\n")
    h3_on_m2 = commit(repo, "chore(main): release bench 0.5.0")
    git(repo, "push", "-q", "--force", "origin", bench_branch)
    git(repo, "checkout", "-q", "--detach", m2)
    run_step(
        sync_step,
        m2,
        make_state({"bench": (10, h3_on_m2, "libs/cua-bench/pyproject.toml")}),
        SCAN_MAIN=disp["target_sha"],
        INCLUDE_PATHS=disp["include_paths"],
        PRE_HEADS_JSON=disp["pre_heads_json"],
        PENDING_MERGED=disp["pending_merged"],
    )
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m2

    # Case B: H3 cut on M3 without recording M3 -> replayed back onto M2.
    git(repo, "checkout", "-q", "-B", bench_branch, m3)
    manifest3 = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    manifest3["libs/cua-bench"] = "0.5.0"
    write(repo, ".release-please-manifest.json", json.dumps(manifest3, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.5.0"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.5.0\n\n* feat: second ({m2})\n")
    h3_on_m3 = commit(repo, "chore(main): release bench 0.5.0")
    git(repo, "push", "-q", "--force", "origin", bench_branch)
    git(repo, "checkout", "-q", "--detach", m2)
    run_step(
        sync_step,
        m2,
        make_state({"bench": (10, h3_on_m3, "libs/cua-bench/pyproject.toml")}),
        SCAN_MAIN=disp["target_sha"],
        INCLUDE_PATHS=disp["include_paths"],
        PRE_HEADS_JSON=disp["pre_heads_json"],
        PENDING_MERGED=disp["pending_merged"],
    )
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m2


def test_sync_does_not_rebase_selected_unchanged_branch(tmp_path):
    repo, scope_step, _, sync_step, make_state, run_step = _setup_workflow_harness(tmp_path)
    bench_branch = PREFIX + "bench"
    m0 = git(repo, "rev-parse", "main")
    h1 = str(open_branch(
        repo, "bench", "libs/cua-bench", "0.4.1",
        {"libs/cua-bench/pyproject.toml": 'name = "cua-bench"\nversion = "0.4.1"\n'},
    )["head_sha"])
    git(repo, "push", "-q", "origin", bench_branch)

    git(repo, "checkout", "-q", "main")
    write(repo, "libs/cua-bench/first.py", "x = 1\n")
    m1 = commit(repo, "feat(bench): first")
    git(repo, "push", "-q", "origin", "main")
    git(repo, "checkout", "-q", "--detach", m1)

    st = make_state({"bench": (10, h1, "libs/cua-bench/pyproject.toml")})
    out = run_step(scope_step, m1, st)
    assert out["has_packages"] == "true"
    assert out["include_paths"] == "libs/cua-bench"

    # Simulate Release Please exiting 0 without advancing bench (REMOTE_HEAD == PRE_HEAD).
    run_step(
        sync_step,
        m1,
        st,
        SCAN_MAIN=out["target_sha"],
        INCLUDE_PATHS=out["include_paths"],
        PRE_HEADS_JSON=out["pre_heads_json"],
        PENDING_MERGED=out["pending_merged"],
    )
    assert git(repo, "rev-parse", f"origin/{bench_branch}") == h1
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m0

    # The next run still selects libs/cua-bench for M1.
    out_next = run_step(scope_step, m1, st)
    assert out_next["has_packages"] == "true"
    assert out_next["include_paths"] == "libs/cua-bench"


def test_workflow_steps_end_to_end_leave_unaffected_prs_untouched(tmp_path):
    workflow = yaml.safe_load(WORKFLOW_PATH.read_text(encoding="utf-8"))
    steps = workflow["jobs"]["release-please"]["steps"]
    scope_step = next(s for s in steps if s.get("id") == "scope")
    dispatch_step = next(s for s in steps if s.get("id") == "dispatch-snapshot")
    sync_step = next(s for s in steps if s.get("name") == "Synchronize generated files on release pull requests")

    repo, _ = init_repo(tmp_path, with_remote=True)
    # Use a 2-package config whose manifest lines are non-adjacent via extra keys
    # so unrelated releases do not create artificial manifest context conflicts.
    sc = repo / ".github/scripts"
    sc.mkdir(parents=True)
    for tool in (
        "select_release_please_packages.py",
        "release_branch_needs_rebase.py",
        "validate_release_please_tags.py",
        "cua_driver_release_pr_skip.py",
        "replay_release_branch.sh",
        "merge_release_please_manifests.py",
    ):
        shutil.copy(SCRIPTS / tool, sc / tool)
    write(sc, "sync_uv_member_locks.py", "print()\n")
    write(sc, "validate_release_versions.py", "print('ok')\n")
    write(sc, "sync_sdk_release_docs.py", "pass\n")
    write(sc, "sync_sdk_release_locks.py", "print()\n")
    commit(repo, "ci: add release scripts")
    git(repo, "push", "-q", "origin", "main")

    bench_branch = PREFIX + "bench"
    spaces_branch = PREFIX + "cua-spaces"
    bench_pr = open_branch(repo, "bench", "libs/cua-bench", "0.4.1", {"libs/cua-bench/pyproject.toml": 'name = "cua-bench"\nversion = "0.4.1"\n'})
    spaces_pr = open_branch(repo, "cua-spaces", "apps/cua-spaces-macos", "0.46.1", {"apps/cua-spaces-macos/VERSION": "0.46.1\n"})
    git(repo, "push", "-q", "origin", bench_branch, spaces_branch)
    bench_head = str(bench_pr["head_sha"])
    spaces_head = str(spaces_pr["head_sha"])

    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    fake_gh = bin_dir / "gh"
    fake_gh.write_text(
        "#!/usr/bin/env python3\n"
        "import json, os, sys\n"
        "state = json.loads(open(os.environ['GH_STATE']).read())\n"
        "args = sys.argv[1:]\n"
        "if args[0] == 'api' and '/pulls?' in args[1]:\n"
        "    head = args[1].split('head=')[1].split('&')[0]\n"
        "    print(json.dumps(state['open_api'].get(head, [])))\n"
        "elif args[0] == 'api' and '/commits/' in args[1]:\n"
        "    print('[]')\n"
        "elif args[:2] == ['pr', 'list'] and '--label' in args:\n"
        "    print(json.dumps(state.get('pending_merged', [])))\n"
        "elif args[:2] == ['pr', 'list'] and '--head' in args:\n"
        "    branch = args[args.index('--head') + 1]\n"
        "    num = state['list_by_branch'].get(branch)\n"
        "    if num is not None: print(num)\n"
        "elif args[:2] == ['pr', 'view']:\n"
        "    print(json.dumps(state['views'][args[2]]))\n"
        "else:\n"
        "    sys.exit(f'unexpected gh call: {args}')\n",
        encoding="utf-8",
    )
    fake_gh.chmod(0o755)
    # Remove any need for real cargo during sync.
    fake_cargo = bin_dir / "cargo"
    fake_cargo.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    fake_cargo.chmod(0o755)

    def make_state(bh: str, sh: str, pending=None) -> dict:
        return {
            "open_api": {
                f"trycua:{bench_branch}": [{
                    "number": 10,
                    "head": {"ref": bench_branch, "sha": bh, "repo": {"full_name": "trycua/cua"}},
                    "labels": [{"name": "autorelease: pending"}],
                }],
                f"trycua:{spaces_branch}": [{
                    "number": 20,
                    "head": {"ref": spaces_branch, "sha": sh, "repo": {"full_name": "trycua/cua"}},
                    "labels": [{"name": "autorelease: pending"}],
                }],
            },
            "pending_merged": pending or [],
            "list_by_branch": {bench_branch: 10, spaces_branch: 20},
            "views": {
                "10": {"headRefName": bench_branch, "headRepositoryOwner": {"login": "trycua"}, "files": [{"path": "libs/cua-bench/pyproject.toml"}]},
                "20": {"headRefName": spaces_branch, "headRepositoryOwner": {"login": "trycua"}, "files": [{"path": "apps/cua-spaces-macos/VERSION"}]},
            },
        }

    def run_step(step, main_sha: str, state: dict, **extra_env) -> dict[str, str]:
        state_file = tmp_path / "gh_state.json"
        state_file.write_text(json.dumps(state), encoding="utf-8")
        out_file = tmp_path / "gh_out"
        out_file.write_text("", encoding="utf-8")
        env = dict(
            os.environ,
            PATH=f"{bin_dir}:{os.environ['PATH']}",
            GH_STATE=str(state_file),
            GH_TOKEN="fake",
            PYTHONDONTWRITEBYTECODE="1",
            REPO="trycua/cua",
            GITHUB_REPOSITORY="trycua/cua",
            GITHUB_REF="refs/heads/main",
            GITHUB_SHA=main_sha,
            GITHUB_OUTPUT=str(out_file),
            RUNNER_TEMP=str(tmp_path / "rtmp"),
            **extra_env,
        )
        (tmp_path / "rtmp").mkdir(exist_ok=True)
        res = subprocess.run(["bash", "-ec", step["run"]], cwd=repo, env=env, capture_output=True, text=True)
        assert res.returncode == 0, res.stdout + res.stderr
        return dict(line.split("=", 1) for line in out_file.read_text(encoding="utf-8").splitlines() if "=" in line)

    # Two consecutive unrelated main pushes leave both open release PRs untouched.
    for idx in (1, 2):
        git(repo, "checkout", "-q", "main")
        write(repo, f"docs/unrelated-{idx}.md", f"note {idx}\n")
        m_sha = commit(repo, f"docs: unrelated {idx}")
        git(repo, "push", "-q", "origin", "main")
        git(repo, "checkout", "-q", "--detach", m_sha)
        st = make_state(bench_head, spaces_head)
        out = run_step(scope_step, m_sha, st)
        assert out["has_packages"] == "false"
        assert out["include_paths"] == ""
        run_step(
            sync_step,
            m_sha,
            st,
            SCAN_MAIN=out["target_sha"],
            INCLUDE_PATHS=out["include_paths"],
            PRE_HEADS_JSON=out["pre_heads_json"],
            PENDING_MERGED=out["pending_merged"],
        )
        assert git(repo, "rev-parse", f"origin/{bench_branch}") == bench_head
        assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head

    # Relevant commit to bench selects only bench; spaces stays untouched.
    git(repo, "checkout", "-q", "main")
    write(repo, "libs/cua-bench/feature.py", "print('ok')\n")
    m_bench = commit(repo, "fix(bench): add feature")
    git(repo, "push", "-q", "origin", "main")
    git(repo, "checkout", "-q", "--detach", m_bench)
    st = make_state(bench_head, spaces_head)
    out = run_step(scope_step, m_bench, st)
    assert out["has_packages"] == "true"
    assert out["include_paths"] == "libs/cua-bench"

    # Simulate a mid-scan commit landing on origin/main touching cua-spaces
    # before sync runs: sync must NOT prematurely rebase untouched spaces onto it,
    # while bench (which release-please supposedly cut on that newer tip without
    # recording a new bench commit) gets replayed back onto SCAN_MAIN.
    scan_main = out["target_sha"]
    git(repo, "checkout", "-q", "main")
    write(repo, "apps/cua-spaces-web/later.ts", "export const x = 1;\n")
    m_later_spaces = commit(repo, "fix(spaces-web): landed mid-scan")
    write(repo, "libs/cua-bench/later.py", "x = 1\n")
    m_later_bench = commit(repo, "fix(bench): landed mid-scan")
    git(repo, "push", "-q", "origin", "main")

    # Simulate release-please force-pushing bench onto m_later_bench without
    # including m_later_bench in CHANGELOG.md.
    git(repo, "checkout", "-q", "-B", bench_branch, m_later_bench)
    manifest = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    manifest["libs/cua-bench"] = "0.4.1"
    write(repo, ".release-please-manifest.json", json.dumps(manifest, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.4.1"\n')
    write(repo, "libs/cua-bench/CHANGELOG.md", f"# Changelog\n\n## 0.4.1\n\n* fix: first ({m_bench})\n")
    new_bench_raw = commit(repo, "chore(main): release bench 0.4.1")
    git(repo, "push", "-q", "--force", "origin", bench_branch)
    git(repo, "checkout", "-q", "--detach", m_bench)

    st2 = make_state(new_bench_raw, spaces_head)
    run_step(
        sync_step,
        m_bench,
        st2,
        SCAN_MAIN=scan_main,
        INCLUDE_PATHS=out["include_paths"],
        PRE_HEADS_JSON=out["pre_heads_json"],
        PENDING_MERGED=out["pending_merged"],
    )
    # Untouched spaces PR stayed on its old head (not prematurely rebased onto m_later_spaces).
    assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head
    # Freshly generated bench PR was replayed back onto scan_main so m_later_bench is picked up next run.
    replayed_bench = git(repo, "rev-parse", f"origin/{bench_branch}")
    assert git(repo, "merge-base", "origin/main", replayed_bench) == scan_main
    assert not (replayed_bench == new_bench_raw)

    # Pending merged release PR prevents rebasing untouched spaces PR even at m_later_spaces.
    st3 = make_state(replayed_bench, spaces_head, pending=[{"number": 99, "headRefName": PREFIX + "cua-spacesd", "headRepositoryOwner": {"login": "trycua"}}])
    git(repo, "checkout", "-q", "--detach", m_later_bench)
    out_pending = run_step(scope_step, m_later_bench, st3)
    assert out_pending["has_packages"] == "false"
    assert out_pending["pending_merged"] == "1"
    run_step(
        sync_step,
        m_later_bench,
        st3,
        SCAN_MAIN=out_pending["target_sha"],
        INCLUDE_PATHS=out_pending["include_paths"],
        PRE_HEADS_JSON=out_pending["pre_heads_json"],
        PENDING_MERGED=out_pending["pending_merged"],
    )
    assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head

    # Calling sync without a snapshot fails closed: bench is NOT advanced past unrecorded m_later_bench.
    st4 = make_state(replayed_bench, spaces_head)
    run_step(sync_step, m_later_bench, st4, TARGET_COMPONENT="bench")
    assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == scan_main

    # Targeted workflow_dispatch with its pre-scan snapshot keeps bench at scan_main if
    # Release Please did not advance it, and advances only once Release Please writes the new branch.
    disp_bench = run_step(dispatch_step, m_later_bench, st4)
    run_step(
        sync_step,
        m_later_bench,
        st4,
        TARGET_COMPONENT="bench",
        SCAN_MAIN=disp_bench["target_sha"],
        INCLUDE_PATHS=disp_bench["include_paths"],
        PRE_HEADS_JSON=disp_bench["pre_heads_json"],
        PENDING_MERGED=disp_bench["pending_merged"],
    )
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == scan_main

    git(repo, "checkout", "-q", "-B", bench_branch, m_later_bench)
    m_b = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m_b["libs/cua-bench"] = "0.4.1"
    write(repo, ".release-please-manifest.json", json.dumps(m_b, indent=2) + "\n")
    write(repo, "libs/cua-bench/pyproject.toml", 'name = "cua-bench"\nversion = "0.4.1"\n')
    write(
        repo,
        "libs/cua-bench/CHANGELOG.md",
        f"# Changelog\n\n## 0.4.1\n\n* fix: first ({m_bench})\n* fix: later ({m_later_bench})\n",
    )
    updated_bench = commit(repo, "chore(main): release bench 0.4.1")
    git(repo, "push", "-q", "--force", "origin", bench_branch)
    git(repo, "checkout", "-q", "--detach", m_later_bench)
    st4_updated = make_state(updated_bench, spaces_head)
    run_step(
        sync_step,
        m_later_bench,
        st4_updated,
        TARGET_COMPONENT="bench",
        SCAN_MAIN=disp_bench["target_sha"],
        INCLUDE_PATHS=disp_bench["include_paths"],
        PRE_HEADS_JSON=disp_bench["pre_heads_json"],
        PENDING_MERGED=disp_bench["pending_merged"],
    )
    assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head
    assert git(repo, "merge-base", "origin/main", f"origin/{bench_branch}") == m_later_bench

    # Even with an unrelated package release, a manifest conflict does NOT rebase
    # spaces while m_later_spaces is still unrecorded; once spaces is updated to
    # m_later_bench and another package releases (creating a conflict with no
    # unrecorded spaces commits), replay_release_branch.sh reconciles the manifest.
    git(repo, "checkout", "-q", "main")
    m_cur = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m_cur["libs/cua"] = "0.36.1"
    write(repo, ".release-please-manifest.json", json.dumps(m_cur, indent=2) + "\n")
    m_conflict = commit(repo, "chore(main): release cua-sdk 0.36.1")
    git(repo, "tag", "cua-sdk-v0.36.1", m_conflict)
    git(repo, "push", "-q", "--tags", "origin", "main")
    git(repo, "checkout", "-q", "--detach", m_conflict)
    st5_stale = make_state(git(repo, "rev-parse", f"origin/{bench_branch}"), spaces_head)
    st5_stale["list_by_branch"] = {spaces_branch: 20}
    disp_stale = run_step(dispatch_step, m_conflict, st5_stale)
    run_step(
        sync_step,
        m_conflict,
        st5_stale,
        TARGET_COMPONENT="cua-spaces",
        SCAN_MAIN=disp_stale["target_sha"],
        INCLUDE_PATHS=disp_stale["include_paths"],
        PRE_HEADS_JSON=disp_stale["pre_heads_json"],
        PENDING_MERGED=disp_stale["pending_merged"],
    )
    assert git(repo, "rev-parse", f"origin/{spaces_branch}") == spaces_head

    # Now update spaces onto m_later_bench (so m_later_spaces is recorded; no unrecorded
    # commits remain before m_conflict), and verify the unrelated cua-sdk 0.36.1 release
    # triggers replay_release_branch.sh and reconciles the shared manifest.
    git(repo, "checkout", "-q", "-B", spaces_branch, m_later_bench)
    m_sp = json.loads((repo / ".release-please-manifest.json").read_text(encoding="utf-8"))
    m_sp["apps/cua-spaces-macos"] = "0.46.1"
    write(repo, ".release-please-manifest.json", json.dumps(m_sp, indent=2) + "\n")
    write(repo, "apps/cua-spaces-macos/VERSION", "0.46.1\n")
    write(
        repo,
        "apps/cua-spaces-macos/CHANGELOG.md",
        f"# Changelog\n\n## 0.46.1\n\n* fix: spaces ({m_later_spaces})\n",
    )
    spaces_clean = commit(repo, "chore(main): release cua-spaces 0.46.1")
    git(repo, "push", "-q", "--force", "origin", spaces_branch)
    git(repo, "checkout", "-q", "--detach", m_conflict)
    st5 = make_state(git(repo, "rev-parse", f"origin/{bench_branch}"), spaces_clean)
    st5["list_by_branch"] = {spaces_branch: 20}
    disp_conflict = run_step(dispatch_step, m_conflict, st5)
    run_step(
        sync_step,
        m_conflict,
        st5,
        TARGET_COMPONENT="cua-spaces",
        SCAN_MAIN=disp_conflict["target_sha"],
        INCLUDE_PATHS=disp_conflict["include_paths"],
        PRE_HEADS_JSON=disp_conflict["pre_heads_json"],
        PENDING_MERGED=disp_conflict["pending_merged"],
    )
    assert git(repo, "merge-base", "origin/main", f"origin/{spaces_branch}") == m_conflict
    reconciled = json.loads(git(repo, "show", f"origin/{spaces_branch}:.release-please-manifest.json"))
    assert reconciled["libs/cua"] == "0.36.1"
    assert reconciled["apps/cua-spaces-macos"] == "0.46.1"


def test_workflow_contracts_and_shared_paths_closure():
    raw = WORKFLOW_PATH.read_text(encoding="utf-8")
    workflow = yaml.safe_load(raw)
    assert workflow["permissions"] == {"actions": "read", "contents": "write", "pull-requests": "write"}
    assert "git push --force " not in raw
    for job in workflow["jobs"].values():
        for step in job.get("steps", []):
            uses = step.get("uses")
            if uses and not uses.startswith("./"):
                assert PINNED_SHA_RE.fullmatch(uses), f"unpinned action: {uses}"

    steps = workflow["jobs"]["release-please"]["steps"]
    names = [s.get("name") for s in steps]
    scope = steps[names.index("Select automatic release packages")]
    automatic = steps[names.index("Open or update automatic release pull requests")]
    sync = steps[names.index("Synchronize generated files on release pull requests")]
    tag = steps[names.index("Tag merged release pull requests")]
    assert names.index(tag["name"]) < names.index(scope["name"]) < names.index(automatic["name"]) < names.index(sync["name"])
    assert scope["if"] == "github.event_name == 'push' && github.ref == 'refs/heads/main'"
    assert "workflow_dispatch" not in scope["if"]
    assert "${{" not in scope["run"]
    assert "${{" not in sync["run"]
    assert "steps.scope.outputs.has_packages == 'true'" in automatic["if"]
    assert "inputs.component == 'automatic' && inputs.bump == 'automatic'" in automatic["if"]
    assert "unset RELEASE_PLEASE_INCLUDE_PATHS" in automatic["run"]
    assert "TARGET_COMPONENT" in sync["env"]
    assert "INCLUDE_PATHS" in sync["env"]
    dispatch_snapshot = steps[names.index("Snapshot release state before manual dispatch")]
    assert names.index(tag["name"]) < names.index(dispatch_snapshot["name"]) < names.index(automatic["name"])
    assert dispatch_snapshot["if"] == "github.event_name == 'workflow_dispatch' && inputs.component != 'cua-driver-rs'"
    assert "${{" not in dispatch_snapshot["run"]
    assert "steps.scope.outputs.target_sha" in sync["env"]["SCAN_MAIN"]
    assert "steps.dispatch-snapshot.outputs.target_sha" in sync["env"]["SCAN_MAIN"]
    assert "steps.scope.outputs.include_paths" in sync["env"]["INCLUDE_PATHS"]
    assert "steps.dispatch-snapshot.outputs.include_paths" in sync["env"]["INCLUDE_PATHS"]

    # automerge and release_branch_needs_rebase share the exact same path list.
    assert automerge.RELEASE_SHARED_PATHS == rebase.SHARED_PATHS
    for rel in rebase.SHARED_PATHS:
        assert (ROOT / rel).is_file(), f"missing SHARED_PATHS entry: {rel}"
    assert ".github/scripts" not in rebase.SHARED_PATHS
    assert all(not rel.startswith(".github/scripts/tests/") for rel in rebase.SHARED_PATHS)

    # Every non-driver script executed by ci-release-metadata.yml or the
    # release-please sync step (plus its transitive local Python imports) must
    # stay listed in SHARED_PATHS so drift fails fast in tests.
    referenced = set(re.findall(r"\.github/scripts/[A-Za-z0-9_.-]+", METADATA_WORKFLOW_PATH.read_text(encoding="utf-8")))
    referenced.update(re.findall(r"\.github/scripts/[A-Za-z0-9_.-]+", sync["run"]))
    referenced.update(rebase.RELEASE_GENERATION_PATHS)
    referenced -= DRIVER_ONLY_SCRIPTS

    py_modules = {p.stem for p in SCRIPTS.glob("*.py")}
    queue = [p for p in referenced if p.endswith(".py")]
    seen = set(referenced)
    while queue:
        rel = queue.pop()
        tree = ast.parse((ROOT / rel).read_text(encoding="utf-8"))
        for node in ast.walk(tree):
            mods = []
            if isinstance(node, ast.Import):
                mods = [alias.name for alias in node.names]
            elif isinstance(node, ast.ImportFrom) and node.module:
                mods = [node.module]
            for mod in mods:
                if mod in py_modules:
                    dep = f".github/scripts/{mod}.py"
                    if dep not in DRIVER_ONLY_SCRIPTS and dep not in seen:
                        seen.add(dep)
                        queue.append(dep)

    missing = sorted(seen - set(rebase.SHARED_PATHS))
    assert not missing, f"SHARED_PATHS is missing release script(s): {missing}"
