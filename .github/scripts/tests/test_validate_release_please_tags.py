from __future__ import annotations

import importlib.util
from pathlib import Path
import subprocess

import pytest

SCRIPT_PATH = Path(__file__).resolve().parents[1] / "validate_release_please_tags.py"
SPEC = importlib.util.spec_from_file_location("validate_release_please_tags", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)
TagValidationError = MODULE.TagValidationError
package_tag = MODULE.package_tag
validate_tags = MODULE.validate_tags


CONFIG = {
    "include-component-in-tag": True,
    "include-v-in-tag": True,
    "tag-separator": "-",
    "packages": {
        "libs/cua-driver": {
            "component": "cua-driver-rs",
            "release-type": "simple",
        }
    },
}
MANIFEST = {"libs/cua-driver": "0.18.0"}


def run_git(repo: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=repo, check=True, capture_output=True, text=True
    ).stdout.strip()


@pytest.fixture
def repo(tmp_path: Path) -> Path:
    run_git(tmp_path, "init", "-b", "main")
    run_git(tmp_path, "config", "user.name", "Release Test")
    run_git(tmp_path, "config", "user.email", "release-test@example.com")
    (tmp_path / "file").write_text("first\n")
    run_git(tmp_path, "add", "file")
    run_git(tmp_path, "commit", "-m", "first")
    return tmp_path


def test_package_tag_uses_manifest_tag_options() -> None:
    assert package_tag(CONFIG, CONFIG["packages"]["libs/cua-driver"], "0.18.0") == (
        "cua-driver-rs-v0.18.0"
    )


def test_allows_missing_tag_for_newly_merged_release(repo: Path) -> None:
    assert validate_tags(repo_root=repo, config=CONFIG, manifest=MANIFEST, target="HEAD") == []


def test_accepts_manifest_tag_on_target_branch(repo: Path) -> None:
    run_git(repo, "tag", "cua-driver-rs-v0.18.0")
    (repo / "file").write_text("second\n")
    run_git(repo, "commit", "-am", "second")

    assert validate_tags(repo_root=repo, config=CONFIG, manifest=MANIFEST, target="HEAD") == [
        "cua-driver-rs-v0.18.0"
    ]


def test_rejects_manifest_tag_outside_target_branch(repo: Path) -> None:
    base = run_git(repo, "rev-parse", "HEAD")
    run_git(repo, "switch", "-c", "release-metadata")
    (repo / "metadata").write_text("notes\n")
    run_git(repo, "add", "metadata")
    run_git(repo, "commit", "-m", "metadata")
    run_git(repo, "tag", "cua-driver-rs-v0.18.0")
    run_git(repo, "switch", "main")
    (repo / "file").write_text("main\n")
    run_git(repo, "commit", "-am", "main")
    assert run_git(repo, "merge-base", "HEAD", "release-metadata") == base

    with pytest.raises(TagValidationError, match="is not an ancestor"):
        validate_tags(repo_root=repo, config=CONFIG, manifest=MANIFEST, target="HEAD")


def make_off_main_tag(repo: Path, *, problem: str = "") -> tuple[str, str]:
    parent = run_git(repo, "rev-parse", "HEAD")
    run_git(repo, "switch", "-c", "driver-release")
    if problem == "two-commits":
        run_git(repo, "commit", "--allow-empty", "-m", "non-main parent")
    version = repo / "libs/cua-driver/rust/VERSION"
    version.parent.mkdir(parents=True)
    version.write_text("0.18.1\n" if problem == "version" else "0.18.0\n")
    if problem == "extra":
        (repo / "file").write_text("unverified code\n")
    run_git(repo, "add", "-A")
    run_git(repo, "commit", "-m", "chore(main): release cua-driver-rs 0.18.0")
    head = run_git(repo, "rev-parse", "HEAD")
    if problem == "two-parents":
        head = run_git(repo, "commit-tree", "HEAD^{tree}", "-p", head, "-p", parent, "-m", "merge")
    run_git(repo, "tag", "cua-driver-rs-v0.18.0", head)
    run_git(repo, "switch", "main")
    (repo / "file").write_text("newer main code\n")
    run_git(repo, "commit", "-am", "fix(cua-driver): for next time")
    return parent, head


def test_off_main_driver_tag_may_add_one_metadata_commit(repo: Path):
    parent, head = make_off_main_tag(repo)
    assert run_git(repo, "merge-base", head, "main") == parent
    assert validate_tags(repo_root=repo, config=CONFIG, manifest=MANIFEST, target="main") == [
        "cua-driver-rs-v0.18.0",
    ]


@pytest.mark.parametrize("problem", ["version", "extra", "two-parents", "two-commits"])
def test_off_main_driver_tag_rejects_tampering_and_non_main_parents(repo: Path, problem: str):
    make_off_main_tag(repo, problem=problem)
    with pytest.raises(TagValidationError):
        validate_tags(repo_root=repo, config=CONFIG, manifest=MANIFEST, target="main")


def test_off_main_exception_never_applies_to_another_component(repo: Path):
    _, head = make_off_main_tag(repo)
    run_git(repo, "tag", "lume-v0.18.0", head)
    config = {**CONFIG, "packages": {"libs/lume": {"component": "lume"}}}
    with pytest.raises(TagValidationError, match="is not an ancestor"):
        validate_tags(repo_root=repo, config=config, manifest={"libs/lume": "0.18.0"}, target="main")
