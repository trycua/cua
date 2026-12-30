from __future__ import annotations

from pathlib import Path

import release_queue_preflight as rqp

ROOT = Path(__file__).resolve().parents[3]


def test_only_touched_version_files_are_checked():
    assert rqp.changed_products(["README.md"]) == []
    assert rqp.changed_products(["libs/lume/VERSION", "libs/cua-driver/rust/VERSION"]) == [
        "libs/cua-driver/rust/VERSION",
        "libs/lume/VERSION",
    ]


def test_driver_arguments_match_the_release_workflow(tmp_path: Path):
    args = rqp.collect_args(
        "libs/cua-driver/rust/VERSION",
        version="0.47.20",
        repository="trycua/cua",
        sha="a" * 40,
        output=tmp_path / "m.json",
        addenda=None,
    )
    assert args[args.index("--tag") + 1] == "cua-driver-rs-v0.47.20"
    assert args[args.index("--changelog") + 1] == "libs/cua-driver/rust/CHANGELOG.md"
    assert "--changelog-addenda" not in args
    # The release workflow's attribution preflight must use the same product definition.
    workflow = (ROOT / ".github/workflows/cd-rust-cua-driver.yml").read_text()
    for flag, value in zip(rqp.DRIVER_PATHS[::2], rqp.DRIVER_PATHS[1::2]):
        assert f"{flag} {value} " in workflow, (flag, value)


def test_addenda_are_passed_only_when_the_file_exists(tmp_path: Path):
    addenda = tmp_path / "a.json"
    kwargs = dict(version="1.0.0", repository="r/r", sha="b" * 40, output=tmp_path / "m.json")
    assert "--changelog-addenda" not in rqp.collect_args("libs/lume/VERSION", addenda=addenda, **kwargs)
    addenda.write_text("{}")
    assert "--changelog-addenda" in rqp.collect_args("libs/lume/VERSION", addenda=addenda, **kwargs)


def test_driver_queue_checks_the_same_changelog_and_history_as_validation(tmp_path, monkeypatch):
    import json
    import subprocess

    import pytest
    import yaml
    import release_attribution as attribution
    from .test_release_attribution import git, _commit, LabeledPullsGitHub

    steps = yaml.safe_load((ROOT / ".github/workflows/ci-gate.yml").read_text())["jobs"]["ci-gate"]["steps"]
    checkout = next(step for step in steps if step.get("with", {}).get("path") == "queue")
    preflight = next(step for step in steps if "release_queue_preflight.py" in step.get("run", ""))
    assert checkout["with"]["ref"] == preflight["env"]["HEAD_SHA"] == (
        "${{ steps.driver_certification.outputs.release_head || github.event.merge_group.head_sha }}"
    )
    validation = yaml.safe_load((ROOT / ".github/workflows/ci-release-metadata.yml").read_text())
    validate = next(step for step in validation["jobs"]["validate"]["steps"]
                    if "release_queue_preflight.py" in step.get("run", ""))
    assert validate["env"]["HEAD_SHA"] == "${{ github.event.pull_request.head.sha }}"

    git(tmp_path, "init", "-q", "-b", "main")
    git(tmp_path, "config", "user.name", "CI")
    git(tmp_path, "config", "user.email", "ci@example.org")
    product = "libs/cua-driver/rust"
    _commit(tmp_path, f"{product}/VERSION", "1.2.2\n", "chore: seed")
    git(tmp_path, "tag", "cua-driver-rs-v1.2.2")
    pin = _commit(tmp_path, f"{product}/driver.rs", "one", "fix(cua-driver): first fix (#12)")
    git(tmp_path, "switch", "-qc", "release")
    (tmp_path / product / "VERSION").write_text("1.2.3\n")
    head = _commit(tmp_path, f"{product}/CHANGELOG.md", "## [1.2.3]\n\n* first fix (#12)\n",
                   "chore(main): release cua-driver-rs 1.2.3")
    git(tmp_path, "switch", "-q", "main")
    later = _commit(tmp_path, f"{product}/driver.rs", "two", "fix(cua-driver): deferred (#13)")
    git(tmp_path, "merge", "--squash", "release")
    git(tmp_path, "commit", "-m", "chore(main): release cua-driver-rs 1.2.3 (#14)")
    squash = git(tmp_path, "rev-parse", "HEAD")
    github = LabeledPullsGitHub({pin: (12, []), later: (13, [])})
    monkeypatch.setattr(attribution, "GitHubClient", lambda *_: github)
    original_run = subprocess.run

    def collect(command, **kwargs):
        if command[1].endswith("/release_attribution.py"):
            return subprocess.CompletedProcess(command, attribution.main(command[2:]))
        return original_run(command, **kwargs)

    monkeypatch.setattr(subprocess, "run", collect)

    def check(candidate):
        return rqp.run(["--repo-root", str(tmp_path), "--control", str(ROOT), "--repository", "trycua/cua",
                        "--base-sha", later, "--head-sha", candidate, "--output-dir", str(tmp_path)])

    assert check(squash) == 1  # history contains #13, deliberately absent from these notes
    with pytest.raises(ValueError, match="release head checkout"):
        check(head)
    git(tmp_path, "switch", "-q", "release")
    assert check(head) == 0
    manifest = json.loads((tmp_path / "cua-driver-rs-release-manifest.json").read_text())
    assert [change["pr"] for change in manifest["changes"]] == [12]
