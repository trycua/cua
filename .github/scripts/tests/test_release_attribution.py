from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess

import pytest
import yaml
from jsonschema import Draft202012Validator

from release_attribution import (
    CommitRecord,
    LEGACY_RELEASE_BUMP_RE,
    PUBLISHED_INSTALLER_BUMP_RE,
    ReleaseError,
    _change_contributors,
    unresolved_coauthor_identities,
    build_manifest,
    changelog_references_change,
    commits_in_range,
    find_previous_tag,
    is_installer_bookkeeping_pr,
    is_perception_only_diff,
    linked_issue_numbers,
    load_changelog_addenda,
    login_from_email,
    merge_contributors,
    GitHubClient,
    merge_unresolved_issue_body,
    report_unresolved_identities,
    release_bump,
    release_entries,
    render_body,
    render_card_svg,
    render_card_alt_text,
    render_social,
    resolve_pull_for_commit,
    source_pull_numbers,
    unsigned_cla_contributors,
    validate_pr_title,
)


REPO_ROOT = Path(__file__).resolve().parents[3]


def git(root: Path, *args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=root, check=True, text=True, capture_output=True
    ).stdout.strip()


class FakeGitHub:
    def __init__(self, commit_sha: str) -> None:
        self.commit_sha = commit_sha

    def pulls_for_commit(self, repository: str, commit_sha: str):
        assert repository == "trycua/cua"
        assert commit_sha == self.commit_sha
        return [{"number": 12, "merge_commit_sha": commit_sha, "merged_at": "now"}]

    def pull(self, repository: str, number: int):
        if number == 9:
            return {
                "number": 9,
                "user": {"login": "source-author"},
                "author_association": "NONE",
                "body": "",
                "labels": [],
            }
        assert number == 12
        return {
            "number": 12,
            "user": {"login": "pr-author"},
            "author_association": "NONE",
            "body": "Closes #7\n\nSalvaged from #9",
            "labels": [{"name": "release-visual"}],
        }

    def issue(self, repository: str, number: int):
        assert number == 7
        return {
            "number": 7,
            "user": {"login": "bug-reporter"},
            "author_association": "NONE",
        }


def test_title_validation_and_override_entries():
    validate_pr_title("feat(driver)!: expose structured reconnect state")
    with pytest.raises(ReleaseError, match="Conventional Commit"):
        validate_pr_title("Make reconnect better")
    with pytest.raises(ReleaseError, match="unsupported"):
        validate_pr_title("release(driver): reconnect")

    entries = release_entries(
        "chore: merge work",
        "",
        "BEGIN_COMMIT_OVERRIDE\nfeat(driver): add readiness\nfix(driver): keep focus\nEND_COMMIT_OVERRIDE",
    )
    assert [(entry.change_type, entry.summary) for entry in entries] == [
        ("feat", "add readiness"),
        ("fix", "keep focus"),
    ]
    assert release_entries("feat(driver): add policies (#2235)", "", "")[0].summary == (
        "add policies"
    )


def test_release_tracked_changes_require_a_releasing_title_or_explicit_opt_out():
    for title in (
        "fix(cua-driver): preserve browser attachment",
        "feat(lume): add resumable pulls",
        "perf(cua-driver): reduce snapshot latency",
        "revert(lume): restore prior network setup",
    ):
        validate_pr_title(title, require_release=True)

    with pytest.raises(ReleaseError, match="makes Release Please skip"):
        validate_pr_title(
            "test(cua-driver): harden browser certification",
            require_release=True,
        )

    validate_pr_title(
        "style(cua-driver): apply deterministic formatting",
        require_release=True,
        allow_non_release=True,
    )


def test_perception_diff_scope_includes_crate_and_release_controls():
    assert is_perception_only_diff(
        [
            "libs/cua-driver/rust/crates/cua-perception/VERSION",
            "libs/cua-driver/rust/crates/cua-perception/CHANGELOG.md",
            ".github/releases/cua-perception/artifact-manifest.schema.json",
        ]
    )
    assert not is_perception_only_diff(
        [
            "libs/cua-driver/rust/crates/cua-perception/VERSION",
            ".github/releases/components.json",
        ]
    )


def test_login_from_noreply_and_override():
    assert login_from_email("123+octo-user@users.noreply.github.com", {}) == "octo-user"
    assert (
        login_from_email("github-actions[bot]@users.noreply.github.com", {})
        == "github-actions[bot]"
    )
    assert login_from_email("person@example.com", {"person@example.com": "person"}) == "person"
    assert login_from_email("person@example.com", {}) is None


def test_release_notes_dedupe_contributors_across_roles_and_login_case():
    contributors = [
        {"login": "ngnichtel", "role": "author", "external": True},
        {"login": "ngnichtel", "role": "coauthor", "external": True},
        {"login": "goldenfish123321", "role": "coauthor", "external": True},
        {"login": "GoldenFish123321", "role": "reporter", "external": True},
    ]
    assert merge_contributors(contributors) == [
        {
            "login": "goldenfish123321",
            "roles": ["coauthor", "reporter"],
            "external": True,
        },
        {
            "login": "ngnichtel",
            "roles": ["author", "coauthor"],
            "external": True,
        },
    ]

    manifest = {
        "displayName": "Cua Driver",
        "version": "0.13.1",
        "repository": "trycua/cua",
        "tag": "cua-driver-rs-v0.13.1",
        "compareUrl": (
            "https://github.com/trycua/cua/compare/cua-driver-rs-v0.12.6...cua-driver-rs-v0.13.1"
        ),
        "visualRequested": False,
        "changes": [
            {
                "type": "fix",
                "summary": "preserve contributor credit",
                "pr": 2559,
                "contributors": contributors,
            }
        ],
        "contributors": merge_contributors(contributors),
    }
    body = render_body(manifest)
    assert "Thanks @ngnichtel, @goldenfish123321." in body
    assert "reported by @GoldenFish123321" not in body
    assert body.count("@ngnichtel") == 2
    assert body.count("@goldenfish123321") == 2
    assert "@GoldenFish123321" not in body


def test_cross_repository_references_are_not_resolved_in_cua():
    body = (
        "Closes https://github.com/other/project/issues/7 and closes #8. "
        "Salvaged from https://github.com/other/project/pull/9 and source-pr: #10"
    )
    assert linked_issue_numbers(body, "trycua/cua") == [8]
    assert source_pull_numbers(body, "trycua/cua") == [10]


def test_exact_squash_title_resolves_when_commit_association_is_missing():
    class UnassociatedGitHub:
        def pulls_for_commit(self, repository: str, commit_sha: str):
            return []

        def pull(self, repository: str, number: int):
            assert repository == "trycua/cua"
            assert number == 2235
            return {
                "number": 2235,
                "title": "feat(driver): add YAML and Rego permission policies",
                "merged_at": "2026-07-15T23:19:09Z",
            }

    commit = CommitRecord(
        "abc123",
        "feat(driver): add YAML and Rego permission policies (#2235)",
        "",
    )
    pull = resolve_pull_for_commit(UnassociatedGitHub(), "trycua/cua", commit)
    assert pull["number"] == 2235

    with pytest.raises(ReleaseError, match="not associated"):
        resolve_pull_for_commit(
            UnassociatedGitHub(),
            "trycua/cua",
            CommitRecord("def456", "feat(driver): no pull suffix", ""),
        )
    assert (
        resolve_pull_for_commit(
            UnassociatedGitHub(),
            "trycua/cua",
            CommitRecord("def456", "test(driver): no pull suffix", ""),
            required=False,
        )
        is None
    )


def test_merged_pr_override_recovers_a_non_releasing_squash_title(tmp_path: Path):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    product = tmp_path / "libs/cua-driver/rust"
    product.mkdir(parents=True)
    (product / "CHANGELOG.md").write_text("# Changelog\n")
    (product / "driver.txt").write_text("initial\n")
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "chore: seed fixture")
    git(tmp_path, "tag", "cua-driver-rs-v0.9.0")

    (product / "driver.txt").write_text("hardened\n")
    (product / "CHANGELOG.md").write_text(
        "# Changelog\n\n"
        "## [0.9.1] (2026-07-20)\n\n"
        "* harden exact-profile browser attachment (#2367)\n"
    )
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "test(cua-driver): harden browser certification (#2367)")
    release_sha = git(tmp_path, "rev-parse", "HEAD")
    git(tmp_path, "tag", "cua-driver-rs-v0.9.1")

    class OverrideGitHub:
        def pulls_for_commit(self, repository: str, commit_sha: str):
            assert repository == "trycua/cua"
            assert commit_sha == release_sha
            return [{"number": 2367, "merge_commit_sha": commit_sha, "merged_at": "now"}]

        def pull(self, repository: str, number: int):
            assert repository == "trycua/cua"
            assert number == 2367
            return {
                "number": 2367,
                "user": {"login": "browser-author"},
                "author_association": "MEMBER",
                "body": (
                    "BEGIN_COMMIT_OVERRIDE\n"
                    "fix(cua-driver): harden exact-profile browser attachment\n\n"
                    "fix(cua-driver): fail closed for unsupported browser routes\n"
                    "END_COMMIT_OVERRIDE"
                ),
                "labels": [],
            }

        def issue(self, repository: str, number: int):
            raise AssertionError("the override fixture does not reference issues")

    manifest = build_manifest(
        repo_root=tmp_path,
        repository="trycua/cua",
        product="cua-driver-rs",
        display_name="Cua Driver",
        version="0.9.1",
        tag="cua-driver-rs-v0.9.1",
        previous_tag="cua-driver-rs-v0.9.0",
        expected_sha=release_sha,
        paths=("libs/cua-driver",),
        changelog_path=product / "CHANGELOG.md",
        attribution_config={
            "bots": [],
            "coauthorOverrides": {},
            "ignoredCoauthorEmails": [],
            "identityOverrides": {},
            "internalHandles": ["browser-author"],
            "optOutHandles": [],
        },
        github=OverrideGitHub(),
    )

    assert [
        (change["type"], change["summary"], change["pr"]) for change in manifest["changes"]
    ] == [
        ("fix", "harden exact-profile browser attachment", 2367),
        ("fix", "fail closed for unsupported browser routes", 2367),
    ]


def test_legacy_release_bump_subject_is_recognized():
    assert LEGACY_RELEASE_BUMP_RE.match("Bump cua-driver-rs to v0.8.3")
    assert LEGACY_RELEASE_BUMP_RE.match("Bump lume to v0.3.16")
    assert not LEGACY_RELEASE_BUMP_RE.match("feat(driver): bump reconnect retries")


def test_published_installer_bump_subject_is_recognized_narrowly():
    assert PUBLISHED_INSTALLER_BUMP_RE.match(
        "chore(cua-driver): advance published installer version to 0.19.3 [skip ci]"
    )
    assert PUBLISHED_INSTALLER_BUMP_RE.match(
        "chore(cua-driver): advance published installer version to 0.19.3 (#5536)"
    )
    assert not PUBLISHED_INSTALLER_BUMP_RE.match(
        "chore(cua-driver): advance published installer version to nightly [skip ci]"
    )
    assert not PUBLISHED_INSTALLER_BUMP_RE.match(
        "feat(cua-driver): advance published installer version to 0.19.3 [skip ci]"
    )


def test_installer_bookkeeping_pr_passes_without_a_label_but_only_when_exact():
    good = dict(
        title="chore(cua-driver): advance published installer version to 0.19.3",
        head_ref="post-publish-installer-123456-1",
        head_repository="trycua/cua",
        repository="trycua/cua",
        changed_paths=[
            ".github/release-state/cua-driver-rs-published-version",
            "libs/cua-driver/scripts/_install-rust.sh",
        ],
    )
    assert is_installer_bookkeeping_pr(**good)
    for override in (
        {"head_repository": "someone/cua"},
        {"head_ref": "post-publish-installer-abc"},
        {"title": "chore(cua-driver): tweak the sampler"},
        {"changed_paths": []},
        {"changed_paths": good["changed_paths"] + ["libs/cua-driver/rust/src/main.rs"]},
    ):
        assert not is_installer_bookkeeping_pr(**{**good, **override})


def test_changelog_accepts_verified_commit_link_when_pr_suffix_is_missing():
    commit_sha = "2dad3e519e17b27eaa793151b8671957f578072c"
    section = (
        "## [0.11.0] (2026-07-22)\n\n"
        "* **cua-driver:** add persistent sessions "
        f"([{commit_sha[:7]}](https://github.com/trycua/cua/commit/{commit_sha}))\n"
    )

    assert changelog_references_change(section, 2339, [commit_sha])
    assert changelog_references_change(section + "* fix ([#2408](url))\n", 2408, [])
    assert not changelog_references_change(section, 9999, ["f" * 40])


def test_breaking_change_remains_minor_before_one_dot_zero():
    changes = [{"type": "feat", "breaking": True}]

    assert release_bump(changes, "0.11.0") == "minor"
    assert release_bump(changes, "1.0.0") == "major"
    with pytest.raises(ReleaseError, match="not semantic"):
        release_bump(changes, "next")


def test_manifest_is_pr_first_and_renders_deterministically(tmp_path: Path):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    product = tmp_path / "libs/cua-driver/rust"
    product.mkdir(parents=True)
    (product / "CHANGELOG.md").write_text("# Changelog\n")
    (product / "driver.txt").write_text("initial\n")
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "chore: seed fixture")
    git(tmp_path, "tag", "cua-driver-rs-v0.8.1")

    python = tmp_path / "libs/cua-driver/python"
    python.mkdir(parents=True)
    (python / "wrapper.py").write_text("excluded\n")
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "fix(python): excluded wrapper change")

    (product / "driver.txt").write_text("fixed\n")
    (product / "CHANGELOG.md").write_text(
        "# Changelog\n\n"
        "## [0.8.2](https://github.com/trycua/cua/compare/"
        "cua-driver-rs-v0.8.1...cua-driver-rs-v0.8.2) (2026-07-16)\n\n"
        "* fix: preserve focus (#12)\n"
    )
    git(tmp_path, "add", ".")
    git(
        tmp_path,
        "commit",
        "-m",
        "fix(driver): preserve focus while reconnecting",
        "-m",
        "Co-authored-by: Claude Opus <noreply@anthropic.com>\n"
        "Co-authored-by: Actions <github-actions[bot]@users.noreply.github.com>\n"
        "Co-authored-by: Pair <123+pair-user@users.noreply.github.com>",
    )
    commit_sha = git(tmp_path, "rev-parse", "HEAD")
    git(tmp_path, "tag", "cua-driver-rs-v0.8.2")

    assets = tmp_path / "assets"
    assets.mkdir()
    (assets / "cua-driver").write_bytes(b"binary")
    manifest = build_manifest(
        repo_root=tmp_path,
        repository="trycua/cua",
        product="cua-driver-rs",
        display_name="Cua Driver",
        version="0.8.2",
        tag="cua-driver-rs-v0.8.2",
        previous_tag="cua-driver-rs-v0.8.1",
        expected_sha=commit_sha,
        paths=("libs/cua-driver",),
        exclude_paths=("libs/cua-driver/python",),
        changelog_path=product / "CHANGELOG.md",
        attribution_config={
            "bots": ["github-actions[bot]"],
            "coauthorOverrides": {},
            "ignoredCoauthorEmails": ["noreply@anthropic.com"],
            "identityOverrides": {},
            "internalHandles": [],
            "optOutHandles": [],
        },
        github=FakeGitHub(commit_sha),
        asset_dir=assets,
    )

    assert manifest["repository"] == "trycua/cua"
    assert manifest["schema"].endswith(f"/{commit_sha}/.github/release-manifest.schema.json")
    assert manifest["bump"] == "patch"
    assert manifest["visualRequested"] is True
    assert manifest["changes"] == [
        {
            "type": "fix",
            "scope": "driver",
            "summary": "preserve focus while reconnecting",
            "breaking": False,
            "pr": 12,
            "issues": [7],
            "contributors": [
                {"login": "pr-author", "role": "author", "external": True},
                {"login": "pair-user", "role": "coauthor", "external": True},
                {"login": "source-author", "role": "coauthor", "external": True},
                {"login": "bug-reporter", "role": "reporter", "external": True},
            ],
        }
    ]
    assert manifest["assets"][0]["name"] == "cua-driver"
    schema = json.loads((REPO_ROOT / ".github/release-manifest.schema.json").read_text())
    Draft202012Validator(schema, format_checker=None).validate(manifest)
    body = render_body(manifest)
    assert "Thanks @pr-author, @pair-user, @source-author; reported by @bug-reporter." in body
    assert "https://github.com/trycua/cua/pull/12" in body
    assert "releases/download/cua-driver-rs-v0.8.2/release-card.png" in body
    social = render_social(manifest)
    assert len(social.rstrip()) <= 280
    assert "releases/tag/cua-driver-rs-v0.8.2" in social
    assert "Thanks to 4 community contributors." in social
    assert "@pr-author" not in social
    card = render_card_svg(manifest)
    assert "Cua Driver" in card
    assert "trycua/cua" in card
    alt = render_card_alt_text(manifest)
    assert alt.startswith("Cua Driver 0.8.2 release highlights:")
    assert "4 external contributors" in alt

    preflight = build_manifest(
        repo_root=tmp_path,
        repository="trycua/cua",
        product="cua-driver-rs",
        display_name="Cua Driver",
        version="0.8.2",
        tag="cua-driver-rs-v0.8.2-not-created-yet",
        release_ref=commit_sha,
        previous_tag="cua-driver-rs-v0.8.1",
        expected_sha=commit_sha,
        paths=("libs/cua-driver",),
        exclude_paths=("libs/cua-driver/python",),
        changelog_path=product / "CHANGELOG.md",
        attribution_config={
            "bots": ["github-actions[bot]"],
            "coauthorOverrides": {},
            "ignoredCoauthorEmails": ["noreply@anthropic.com"],
            "identityOverrides": {},
            "internalHandles": [],
            "optOutHandles": [],
        },
        github=FakeGitHub(commit_sha),
        asset_dir=assets,
    )
    assert preflight["tag"] == "cua-driver-rs-v0.8.2-not-created-yet"
    assert preflight["sha"] == commit_sha


def test_nightly_manifest_attributes_maintenance_prs_without_a_versioned_changelog(
    tmp_path: Path,
):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    product = tmp_path / "libs/cua-driver/rust"
    product.mkdir(parents=True)
    (product / "CHANGELOG.md").write_text("# Changelog\n")
    (product / "driver.txt").write_text("initial\n")
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "chore: seed fixture")
    git(tmp_path, "tag", "cua-driver-rs-v0.8.1")

    (product / "driver.txt").write_text("documented\n")
    git(tmp_path, "add", ".")
    git(tmp_path, "commit", "-m", "docs(driver): explain nightly sessions")
    commit_sha = git(tmp_path, "rev-parse", "HEAD")

    config = {
        "bots": [],
        "coauthorOverrides": {},
        "ignoredCoauthorEmails": [],
        "identityOverrides": {},
        "internalHandles": [],
        "optOutHandles": [],
    }
    manifest = build_manifest(
        repo_root=tmp_path,
        repository="trycua/cua",
        product="cua-driver-rs",
        display_name="Cua Driver",
        version="0.8.2-nightly.20260812.42",
        tag="nightly-cua-driver-rs-v0.8.2-nightly.20260812.42",
        release_ref=commit_sha,
        previous_tag="cua-driver-rs-v0.8.1",
        expected_sha=commit_sha,
        paths=("libs/cua-driver",),
        changelog_path=product / "CHANGELOG.md",
        attribution_config=config,
        github=FakeGitHub(commit_sha),
        channel="nightly",
    )

    assert manifest["channel"] == "nightly"
    assert manifest["compareUrl"].endswith(f"/compare/cua-driver-rs-v0.8.1...{commit_sha}")
    assert manifest["visualRequested"] is False
    assert manifest["changes"][0]["type"] == "docs"
    assert manifest["changes"][0]["pr"] == 12
    assert {item["login"] for item in manifest["contributors"]} == {
        "bug-reporter",
        "pr-author",
        "source-author",
    }
    schema = json.loads((REPO_ROOT / ".github/release-manifest.schema.json").read_text())
    validator = Draft202012Validator(schema, format_checker=None)
    validator.validate(manifest)
    stable_shaped = dict(manifest)
    stable_shaped.pop("channel")
    assert any("is not one of" in error.message for error in validator.iter_errors(stable_shaped))

    with pytest.raises(ReleaseError, match="no releasing pull requests"):
        build_manifest(
            repo_root=tmp_path,
            repository="trycua/cua",
            product="cua-driver-rs",
            display_name="Cua Driver",
            version="0.8.2",
            tag="cua-driver-rs-v0.8.2",
            release_ref=commit_sha,
            previous_tag="cua-driver-rs-v0.8.1",
            expected_sha=commit_sha,
            paths=("libs/cua-driver",),
            changelog_path=product / "CHANGELOG.md",
            attribution_config=config,
            github=FakeGitHub(commit_sha),
        )


BEST_EFFORT_CONFIG = {
    "bots": [],
    "coauthorOverrides": {},
    "ignoredCoauthorEmails": [],
    "identityOverrides": {},
    "internalHandles": [],
    "optOutHandles": [],
}
UNRESOLVED_COMMIT = CommitRecord(
    "deadbeef",
    "fix(driver): preserve focus",
    "Co-authored-by: Unknown Person <private@example.com>",
)
UNRESOLVED_PULL = {
    "user": {"login": "author"},
    "author_association": "NONE",
    "body": "",
    "labels": [],
}


def test_unresolved_coauthor_is_credited_by_name_without_a_mention():
    unresolved: list[dict[str, str]] = []
    contributors, _, _ = _change_contributors(
        UNRESOLVED_PULL,
        UNRESOLVED_COMMIT,
        FakeGitHub("deadbeef"),
        "trycua/cua",
        BEST_EFFORT_CONFIG,
        unresolved=unresolved,
    )
    assert contributors == [
        {"login": "author", "role": "author", "external": True},
        {"login": "Unknown Person", "role": "coauthor", "external": True, "mention": False},
    ]
    assert unresolved == [
        {"sha": "deadbeef", "name": "Unknown Person", "email": "private@example.com"}
    ]


class LinkedGitHub(FakeGitHub):
    def __init__(self, commit_sha, *, commits=(), searched=None):
        super().__init__(commit_sha)
        self._commits = list(commits)
        self._searched = searched or {}

    def pull_commits(self, repository, number):
        return self._commits

    def login_for_email(self, email):
        return self._searched.get(email)


def test_unresolved_coauthor_resolves_through_commits_api_and_email_search():
    via_commits = LinkedGitHub(
        "deadbeef",
        commits=[
            {
                "author": {"login": "from-commits"},
                "commit": {"author": {"email": "private@example.com"}},
            }
        ],
    )
    contributors, _, _ = _change_contributors(
        {**UNRESOLVED_PULL, "number": 12}, UNRESOLVED_COMMIT, via_commits, "trycua/cua", BEST_EFFORT_CONFIG
    )
    assert {"login": "from-commits", "role": "coauthor", "external": True} in contributors

    via_search = LinkedGitHub("deadbeef", searched={"private@example.com": "from-search"})
    unresolved: list[dict[str, str]] = []
    contributors, _, _ = _change_contributors(
        UNRESOLVED_PULL,
        UNRESOLVED_COMMIT,
        via_search,
        "trycua/cua",
        BEST_EFFORT_CONFIG,
        unresolved=unresolved,
    )
    assert {"login": "from-search", "role": "coauthor", "external": True} in contributors
    assert unresolved == []


def test_render_credits_unresolved_names_without_mentions():
    manifest = {
        "displayName": "Cua Driver",
        "version": "1.0.0",
        "tag": "cua-driver-rs-v1.0.0",
        "repository": "trycua/cua",
        "previousTag": None,
        "compareUrl": "https://github.com/trycua/cua/releases/tag/cua-driver-rs-v1.0.0",
        "changes": [
            {
                "type": "fix",
                "summary": "preserve focus",
                "pr": 12,
                "contributors": [
                    {"login": "author", "role": "author", "external": True},
                    {
                        "login": "Unknown Person",
                        "role": "coauthor",
                        "external": True,
                        "mention": False,
                    },
                ],
            }
        ],
        "contributors": merge_contributors(
            [
                {"login": "author", "role": "author", "external": True},
                {"login": "Unknown Person", "role": "coauthor", "external": True, "mention": False},
            ]
        ),
    }
    body = render_body(manifest)
    assert "Thanks @author, Unknown Person." in body
    assert "Thanks to @author, Unknown Person for contributing" in body
    assert "@Unknown" not in body


def test_stable_release_with_unresolved_coauthor_publishes(tmp_path: Path):
    """A stable manifest builds, credits by name, and lists the identity for the issue."""
    root = tmp_path
    git(root, "init")
    ident = ("-c", "user.name=Test", "-c", "user.email=test@example.invalid")
    (root / "libs/cua-driver").mkdir(parents=True)
    (root / "libs/cua-driver/CHANGELOG.md").write_text(
        "## 0.8.2\n\n- fix(driver): preserve focus (#12) (abc)\n"
    )
    git(root, "add", ".")
    git(root, *ident, "commit", "-m", "chore: start")
    git(root, "tag", "cua-driver-rs-v0.8.1")
    (root / "libs/cua-driver/a.txt").write_text("x")
    git(root, "add", ".")
    git(
        root,
        *ident,
        "commit",
        "-m",
        "fix(driver): preserve focus (#12)",
        "-m",
        "Co-authored-by: Unknown Person <private@example.com>",
    )
    sha = git(root, "rev-parse", "HEAD")

    class Hub(FakeGitHub):
        def pull(self, repository, number):
            return {
                "number": 12,
                "user": {"login": "pr-author"},
                "author_association": "NONE",
                "body": "",
                "labels": [],
            }

    manifest = build_manifest(
        repo_root=root,
        repository="trycua/cua",
        product="cua-driver-rs",
        display_name="Cua Driver",
        version="0.8.2",
        tag="cua-driver-rs-v0.8.2",
        release_ref=sha,
        previous_tag="cua-driver-rs-v0.8.1",
        expected_sha=sha,
        paths=("libs/cua-driver",),
        changelog_path=root / "libs/cua-driver/CHANGELOG.md",
        attribution_config=BEST_EFFORT_CONFIG,
        github=Hub(sha),
    )

    assert manifest["unresolvedIdentities"] == [
        {"sha": sha, "name": "Unknown Person", "email": "private@example.com"}
    ]
    assert {"login": "Unknown Person", "roles": ["coauthor"], "external": True, "mention": False} in (
        manifest["contributors"]
    )
    assert "@Unknown" not in render_body(manifest)


def test_rolling_issue_body_dedupes_and_drops_resolved_identities():
    first = merge_unresolved_issue_body(
        "",
        [
            {"sha": "aaa", "name": "Some One", "email": "some@example.com"},
            {"sha": "bbb", "name": "Some One", "email": "SOME@example.com"},
            {"sha": "ccc", "name": "Other", "email": "other@example.com"},
        ],
        BEST_EFFORT_CONFIG,
        "v1",
    )
    assert first.count("`some@example.com`") == 1
    assert "`other@example.com`" in first
    refreshed = merge_unresolved_issue_body(
        first,
        [{"sha": "ddd", "name": "New", "email": "new@example.com"}],
        {**BEST_EFFORT_CONFIG, "identityOverrides": {"other@example.com": "other-login"}},
        "v2",
    )
    assert "`other@example.com`" not in refreshed
    assert "`some@example.com`" in refreshed and "`new@example.com`" in refreshed


class SearchHub:
    """GitHub client double: fixed GET responses, recorded writes."""

    login_for_email = GitHubClient.login_for_email

    def __init__(self, responses):
        self.responses = responses
        self.writes = []

    def get(self, path):
        return self.responses[path]

    def send(self, method, path, payload):
        self.writes.append((method, path, payload))
        return {"number": 77}


def _search_path(email):
    return f"search/users?q={email.replace('@', '%40').replace(':', '%3A')}%20in%3Aemail&per_page=2"


def test_email_search_requires_exact_public_email_match():
    email = "who@example.com"
    search = {"items": [{"login": "someone", "type": "User"}]}
    hub = SearchHub({
        _search_path(email).replace("%20", "%20"): search,
        "users/someone": {"login": "someone", "email": "other@example.com"},
    })
    assert hub.login_for_email(email) is None
    hub = SearchHub({
        _search_path(email): search,
        "users/someone": {"login": "someone", "email": "Who@Example.com"},
    })
    assert hub.login_for_email(email) == "someone"
    hub = SearchHub({_search_path(email): {**search, "incomplete_results": True}})
    assert hub.login_for_email(email) is None


def test_rolling_issue_refresh_clears_entries_that_now_resolve():
    body = merge_unresolved_issue_body(
        "",
        [
            {"sha": "a", "name": "One", "email": "one@example.com"},
            {"sha": "b", "name": "Two", "email": "two@example.com"},
            {"sha": "c", "name": "Three", "email": "three@example.com"},
        ],
        BEST_EFFORT_CONFIG,
        "v1",
    )
    config = {**BEST_EFFORT_CONFIG, "coauthorOverrides": {"Two <two@example.com>": "two"}}
    refreshed = merge_unresolved_issue_body(
        body, [], config, "v2", resolves=lambda email: "three" if email.startswith("three") else None
    )
    assert "`one@example.com`" in refreshed
    assert "two@example.com" not in refreshed and "three@example.com" not in refreshed

    only_resolved = merge_unresolved_issue_body(
        body,
        [],
        {**config, "identityOverrides": {"one@example.com": "one"}},
        "v3",
        resolves=lambda email: "x",
    )
    assert "_None right now._" in only_resolved

    hub = SearchHub({
        "search/issues?q=repo%3Atrycua/cua%20is%3Aissue%20is%3Aopen%20in%3Atitle%20%22Contributor%20attribution%3A%20unresolved%20identities%22&per_page=20": {
            "items": [
                {
                    "number": 5,
                    "title": "Contributor attribution: unresolved identities",
                    "body": body,
                }
            ]
        }
    })
    report_unresolved_identities(hub, "trycua/cua", [], {**config, "identityOverrides": {
        "one@example.com": "one", "two@example.com": "two", "three@example.com": "three"}}, "v4")
    assert hub.writes and hub.writes[0][0] == "PATCH"
    assert "_None right now._" in hub.writes[0][2]["body"]


def test_checked_in_override_resolves_adam():
    config = json.loads((REPO_ROOT / ".github/release-attribution-config.json").read_text())
    commits = [
        CommitRecord("b2", "fix: y", "Co-authored-by: adam <admr0805@gmail.com>"),
    ]
    assert unresolved_coauthor_identities(commits, config) == []


def test_pr_2805_coauthor_resolves_through_trusted_identity_override():
    config = json.loads((REPO_ROOT / ".github/release-attribution-config.json").read_text())
    commit = CommitRecord(
        "aebd9962d2686e75ff9e17e0a3735e303ff96981",
        "fix(cua-driver): stop Windows update --apply from killing itself (#2805)",
        "Co-authored-by: Roman Syuzyov <rsyuzyov@gmail.com>",
    )
    pull = {
        "user": {"login": "rsyuzyov"},
        "author_association": "CONTRIBUTOR",
        "body": "",
        "labels": [],
    }

    contributors, issues, visual_requested = _change_contributors(
        pull,
        commit,
        FakeGitHub(commit.sha),
        "trycua/cua",
        config,
    )

    assert contributors == [
        {"login": "rsyuzyov", "role": "author", "external": True},
        {"login": "rsyuzyov", "role": "coauthor", "external": True},
    ]
    assert issues == []
    assert visual_requested is False


def test_pr_3266_squash_coauthor_resolves_through_verified_identity_override():
    config = json.loads((REPO_ROOT / ".github/release-attribution-config.json").read_text())
    commit = CommitRecord(
        "2fd8bfc6dd5d7d67d00a4151c1159e665abb9ef0",
        "test(cua-driver): seed macOS Lume TCC grants (#3266)",
        "Co-authored-by: jf-mac-mini <jf-mac-mini@jf-mac-mini-4.local>",
    )
    pull = {
        "user": {"login": "0xjohnnydev"},
        "author_association": "CONTRIBUTOR",
        "body": "",
        "labels": [],
    }

    contributors, _, _ = _change_contributors(
        pull,
        commit,
        FakeGitHub(commit.sha),
        "trycua/cua",
        config,
    )
    assert contributors == [
        {"login": "0xjohnnydev", "role": "author", "external": True},
        {"login": "0xjohnnydev", "role": "coauthor", "external": True},
    ]


class SquashTrailerGitHub:
    """PR #4500's shape: a maintainer pushed onto a contributor PR and merged it."""

    def __init__(self, merger: str, commits: list[tuple[str, str]]) -> None:
        self.merger = merger
        self.commits = commits

    def pull(self, repository: str, number: int):
        assert (repository, number) == ("trycua/cua", 4500)
        return {"number": 4500, "merged_by": {"login": self.merger}}

    def pull_commits(self, repository: str, number: int):
        assert (repository, number) == ("trycua/cua", 4500)
        return [
            {"author": {"login": login}, "commit": {"author": {"name": name}}}
            for login, name in self.commits
        ]


SQUASH_4500 = CommitRecord(
    "c8edda06",
    "fix(cua-driver): batch Windows foreground multiline input (#4500)",
    "Co-authored-by: Dillon DuPont <dev@example.com>",
)
PULL_4500 = {
    "number": 4500,
    "user": {"login": "wszkxlllll"},
    "author_association": "CONTRIBUTOR",
    "body": "",
    "labels": [],
}
SQUASH_CONFIG = {
    "bots": [],
    "coauthorOverrides": {},
    "ignoredCoauthorEmails": [],
    "identityOverrides": {},
    "internalHandles": ["ddupont808"],
    "optOutHandles": [],
}


def test_merging_maintainer_squash_trailer_resolves_to_that_maintainer():
    github = SquashTrailerGitHub(
        "ddupont808",
        [("wszkxlllll", "wszkxlllll"), ("ddupont808", "Dillon DuPont")],
    )
    contributors, _, _ = _change_contributors(
        PULL_4500, SQUASH_4500, github, "trycua/cua", SQUASH_CONFIG
    )
    assert contributors == [
        {"login": "wszkxlllll", "role": "author", "external": True},
        {"login": "ddupont808", "role": "coauthor", "external": False},
    ]


def test_pr_4500_squash_trailer_resolves_with_the_checked_in_config():
    config = json.loads((REPO_ROOT / ".github/release-attribution-config.json").read_text())
    github = SquashTrailerGitHub(
        "ddupont808",
        [("wszkxlllll", "wszkxlllll"), ("ddupont808", "Dillon DuPont")],
    )
    contributors, _, _ = _change_contributors(
        PULL_4500, SQUASH_4500, github, "trycua/cua", config
    )
    assert {"login": "ddupont808", "role": "coauthor", "external": False} in contributors


@pytest.mark.parametrize(
    ("merger", "commits"),
    [
        # An external merger cannot claim a trailer this way.
        ("outsider", [("outsider", "Dillon DuPont")]),
        # The internal merger never authored a commit under that name.
        ("ddupont808", [("ddupont808", "Someone Else")]),
        # The name belongs to a commit GitHub links to a different account.
        ("ddupont808", [("wszkxlllll", "Dillon DuPont")]),
        # An unlinked commit carrying the name proves nothing.
        ("ddupont808", [("", "Dillon DuPont")]),
    ],
)
def test_squash_trailer_without_maintainer_provenance_is_credited_by_name(merger, commits):
    unresolved: list[dict[str, str]] = []
    contributors, _, _ = _change_contributors(
        PULL_4500,
        SQUASH_4500,
        SquashTrailerGitHub(merger, commits),
        "trycua/cua",
        SQUASH_CONFIG,
        unresolved=unresolved,
    )
    assert unresolved
    assert all(
        item.get("mention") is False for item in contributors if item["role"] == "coauthor"
    )


def _commit(root: Path, path: str, content: str, subject: str) -> str:
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content)
    git(root, "add", ".")
    git(root, "commit", "-m", subject)
    return git(root, "rev-parse", "HEAD")


def test_change_detection_skips_only_excluded_crate_and_companion_commits(tmp_path: Path):
    """Driver nightlies ignore Perception-only changes, even with lockfile companions."""
    driver = "libs/cua-driver"
    perception = "libs/cua-driver/rust/crates/cua-perception"
    lockfile = "libs/cua-driver/rust/Cargo.lock"
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    _commit(tmp_path, f"{driver}/src.rs", "base\n", "chore: seed fixture")
    git(tmp_path, "tag", "base")

    def change(subject: str, *paths: str) -> None:
        for path in paths:
            target = tmp_path / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(f"{subject}\n")
        git(tmp_path, "add", ".")
        git(tmp_path, "commit", "-m", subject)

    change("perception only", f"{perception}/src/lib.rs")
    change("perception with lockfile", f"{perception}/Cargo.toml", lockfile)
    change("perception with driver source", f"{perception}/src/lib.rs", lockfile, f"{driver}/src.rs")
    change("lockfile only", lockfile)
    change("driver only", f"{driver}/src.rs")

    commits = commits_in_range(
        tmp_path, "base", "HEAD", [driver], [perception], [lockfile]
    )

    assert [commit.subject for commit in commits] == [
        "perception with driver source",
        "lockfile only",
        "driver only",
    ]


def test_previous_tag_ignores_a_higher_abandoned_version_tag(tmp_path: Path):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    _commit(tmp_path, "seed.txt", "seed\n", "chore: seed fixture")
    for tag in ("cua-driver-rs-v0.9.9", "cua-driver-rs-v0.10.0", "cua-driver-rs-v0.11.0"):
        git(tmp_path, "tag", tag)

    assert find_previous_tag(tmp_path, "cua-driver-rs-v0.10.1", "cua-driver-rs-v") == (
        "cua-driver-rs-v0.10.0"
    )
    assert find_previous_tag(tmp_path, "cua-driver-rs-v0.11.0", "cua-driver-rs-v") == (
        "cua-driver-rs-v0.10.0"
    )
    assert find_previous_tag(tmp_path, "cua-driver-rs-v0.9.9", "cua-driver-rs-v") is None


class LabeledPullsGitHub:
    """Resolve each commit to one internal pull request with the given labels."""

    def __init__(self, pulls_by_sha: dict[str, tuple[int, list[str]]]) -> None:
        self.pulls_by_sha = pulls_by_sha
        self.by_number = {number: labels for number, labels in pulls_by_sha.values()}

    def pulls_for_commit(self, repository: str, commit_sha: str):
        number, _ = self.pulls_by_sha[commit_sha]
        return [{"number": number, "merge_commit_sha": commit_sha, "merged_at": "now"}]

    def pull(self, repository: str, number: int):
        return {
            "number": number,
            "user": {"login": "maintainer"},
            "author_association": "MEMBER",
            "body": "",
            "labels": [{"name": label} for label in self.by_number[number]],
        }


def test_no_release_metadata_only_pulls_are_not_required_changelog_entries(tmp_path: Path):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    changelog = "libs/cua-driver/rust/CHANGELOG.md"
    version = "libs/cua-driver/rust/VERSION"
    _commit(tmp_path, version, "0.8.1\n", "chore: seed fixture")
    git(tmp_path, "tag", "cua-driver-rs-v0.8.1")
    product = _commit(
        tmp_path, "libs/cua-driver/rust/driver.txt", "fixed\n", "fix(driver): keep focus"
    )
    metadata = _commit(
        tmp_path,
        changelog,
        "## [0.8.2] (2026-07-16)\n\n* **driver:** keep focus (#12)\n",
        "fix(cua-driver): release 0.8.2 metadata",
    )
    _commit(tmp_path, version, "0.8.2\n", "fix(cua-driver): align release version")
    unlabeled = git(tmp_path, "rev-parse", "HEAD")
    config = {
        "bots": [],
        "coauthorOverrides": {},
        "ignoredCoauthorEmails": [],
        "identityOverrides": {},
        "internalHandles": ["maintainer"],
        "optOutHandles": [],
    }

    def manifest(pulls: dict[str, tuple[int, list[str]]], metadata_paths=(changelog, version)):
        return build_manifest(
            repo_root=tmp_path,
            repository="trycua/cua",
            product="cua-driver-rs",
            display_name="Cua Driver",
            version="0.8.2",
            tag="cua-driver-rs-v0.8.2",
            previous_tag="cua-driver-rs-v0.8.1",
            release_ref="HEAD",
            expected_sha=unlabeled,
            paths=("libs/cua-driver",),
            changelog_path=tmp_path / changelog,
            attribution_config=config,
            github=LabeledPullsGitHub(pulls),
            release_metadata_paths=metadata_paths,
        )

    # An unlabeled metadata pull request remains a required releasing entry.
    with pytest.raises(ReleaseError, match=r"missing pull requests: \[13, 14\]"):
        manifest({product: (12, []), metadata: (13, []), unlabeled: (14, [])})

    # Without declared metadata paths the label alone never removes attribution.
    with pytest.raises(ReleaseError, match=r"missing pull requests: \[13, 14\]"):
        manifest(
            {product: (12, []), metadata: (13, ["no-release"]), unlabeled: (14, ["no-release"])},
            metadata_paths=(),
        )

    result = manifest(
        {product: (12, []), metadata: (13, ["no-release"]), unlabeled: (14, ["no-release"])}
    )
    assert [change["pr"] for change in result["changes"]] == [12]

    # A no-release label cannot hide a product diff from attribution.
    result = manifest(
        {
            product: (12, ["no-release"]),
            metadata: (13, ["no-release"]),
            unlabeled: (14, ["no-release"]),
        }
    )
    assert [change["pr"] for change in result["changes"]] == [12]


def test_changelog_addenda_accept_a_pull_request_the_tag_carries_but_the_changelog_lacks(
    tmp_path: Path,
):
    git(tmp_path, "init")
    git(tmp_path, "config", "user.name", "Release Test")
    git(tmp_path, "config", "user.email", "release@example.com")
    changelog = "libs/cua-driver/rust/CHANGELOG.md"
    _commit(tmp_path, "libs/cua-driver/rust/VERSION", "0.8.1\n", "chore: seed fixture")
    git(tmp_path, "tag", "cua-driver-rs-v0.8.1")
    cited = _commit(tmp_path, "libs/cua-driver/rust/a.txt", "a\n", "fix(cua-driver): a (#12)")
    late = _commit(tmp_path, "libs/cua-driver/rust/b.txt", "b\n", "fix(cua-driver): b (#13)")
    _commit(
        tmp_path,
        changelog,
        "## [0.8.2] (2026-07-16)\n\n* **cua-driver:** a (#12)\n",
        "chore(main): release cua-driver-rs 0.8.2",
    )
    head = git(tmp_path, "rev-parse", "HEAD")
    config = {
        "bots": [],
        "coauthorOverrides": {},
        "ignoredCoauthorEmails": [],
        "identityOverrides": {},
        "internalHandles": ["maintainer"],
        "optOutHandles": [],
    }

    def manifest(addenda):
        return build_manifest(
            repo_root=tmp_path,
            repository="trycua/cua",
            product="cua-driver-rs",
            display_name="Cua Driver",
            version="0.8.2",
            tag="cua-driver-rs-v0.8.2",
            previous_tag="cua-driver-rs-v0.8.1",
            release_ref="HEAD",
            expected_sha=head,
            paths=("libs/cua-driver",),
            changelog_path=tmp_path / changelog,
            attribution_config=config,
            github=LabeledPullsGitHub({cited: (12, []), late: (13, [])}),
            changelog_addenda=addenda,
        )

    with pytest.raises(ReleaseError, match=r"missing pull requests: \[13\]"):
        manifest(None)
    result = manifest({13: "merged after the release PR was built"})
    assert sorted(change["pr"] for change in result["changes"]) == [12, 13]

    addenda = tmp_path / "addenda.json"
    addenda.write_text(
        json.dumps({"cua-driver-rs-v0.8.2": {"pull_requests": {"13": "late merge"}}})
    )
    assert load_changelog_addenda(addenda, "cua-driver-rs-v0.8.2") == {13: "late merge"}
    assert load_changelog_addenda(addenda, "cua-driver-rs-v0.8.3") == {}
    assert load_changelog_addenda(None, "cua-driver-rs-v0.8.2") == {}
    addenda.write_text(json.dumps({"t": {"pull_requests": {"13": " "}}}))
    with pytest.raises(ReleaseError, match="needs a numeric pull request and a reason"):
        load_changelog_addenda(addenda, "t")


def _http_error(code: int):
    import io
    from urllib.error import HTTPError

    return HTTPError("https://api.github.com/x", code, "err", {}, io.BytesIO(b""))


class _Response:
    def __enter__(self):
        return self

    def __exit__(self, *_):
        return False

    def read(self, *_):
        return b'{"ok": true}'


def test_github_get_retries_transient_errors(monkeypatch):
    import release_attribution as ra

    calls = []

    def fake_urlopen(request, timeout):
        calls.append(1)
        if len(calls) < 3:
            raise _http_error(500)
        return _Response()

    monkeypatch.setattr(ra, "urlopen", fake_urlopen)
    monkeypatch.setattr(ra, "sleep", lambda _s: None)
    assert GitHubClient("t").get("repos/x/y/pulls/1") == {"ok": True}
    assert len(calls) == 3


def test_github_get_does_not_retry_client_errors(monkeypatch):
    import release_attribution as ra

    calls = []

    def fake_urlopen(request, timeout):
        calls.append(1)
        raise _http_error(404)

    monkeypatch.setattr(ra, "urlopen", fake_urlopen)
    monkeypatch.setattr(ra, "sleep", lambda _s: None)
    with pytest.raises(ReleaseError, match="404"):
        GitHubClient("t").get("repos/x/y/pulls/1")
    assert len(calls) == 1


def test_github_get_gives_up_after_bounded_attempts(monkeypatch):
    import release_attribution as ra

    calls = []

    def fake_urlopen(request, timeout):
        calls.append(1)
        raise _http_error(503)

    monkeypatch.setattr(ra, "urlopen", fake_urlopen)
    monkeypatch.setattr(ra, "sleep", lambda _s: None)
    with pytest.raises(ReleaseError, match="503"):
        GitHubClient("t").get("repos/x/y/pulls/1")
    assert len(calls) == ra.GET_ATTEMPTS


class NoSearchGitHub:
    """No public email matches; any source pull read is an error."""

    def login_for_email(self, email):
        return None


def _cla_commit(email, login, message="change"):
    return {
        "commit": {"author": {"name": "x", "email": email}, "message": message},
        "author": {"login": login} if login else None,
    }


def test_cla_coauthor_trailer_uses_the_pull_requests_own_commit_email_link():
    email = "signer@example.com"
    trailer = f"fix\n\nCo-authored-by: Signer <{email}>"
    commits = [
        _cla_commit(email, "signer"),
        _cla_commit("lead@example.com", "lead", trailer),
    ]
    pull = {"number": 7, "user": {"login": "lead"}, "body": ""}

    def unsigned(items, signed):
        return unsigned_cla_contributors(
            repository="o/r",
            pull=pull,
            commits=items,
            config={},
            signed=signed,
            github=NoSearchGitHub(),
        )

    assert unsigned(commits, {"lead", "signer"}) == []
    assert unsigned(commits, {"lead"}) == ["@signer has not signed the CLA; sign it on #7"]
    # Without the linking commit the trailer is an unknown person.
    assert unsigned(commits[1:], {"lead", "signer"}) == [
        f"Signer <{email}> (no GitHub login) has not signed the CLA; sign it on #7"
    ]


@pytest.mark.parametrize(
    ("title", "labels", "accepted"),
    [
        ("fix(cua-driver): keep the CLI", [], True),
        ("chore(main): release cua-driver-rs 0.88.1", [], True),
        ("fix(cua-driver): explain a!: in a title", [], True),
        ("feat(cua-driver)!: remove commands", [], False),
        ("feat!: remove commands", ["no-release"], False),
        ("feat(cua-driver)!: remove commands", ["breaking-change-approved"], True),
    ],
)
def test_a_breaking_title_needs_the_approval_label(title, labels, accepted):
    workflow = Path(__file__).resolve().parents[2] / "workflows/ci-release-metadata.yml"
    steps = yaml.safe_load(workflow.read_text())["jobs"]["validate"]["steps"]
    step = next(s for s in steps if s.get("name") == "Require approval for a breaking title")
    result = subprocess.run(
        ["bash", "-eo", "pipefail", "-c", step["run"]],
        env={**os.environ, "PR_TITLE": title, "PR_LABELS": json.dumps(labels)},
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) is accepted, result.stdout + result.stderr
