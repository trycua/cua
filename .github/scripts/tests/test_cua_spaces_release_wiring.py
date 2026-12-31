"""Cua Spaces releases are driven by the shipped macOS app, not the Tauri or
Electron app; both share its version."""

from __future__ import annotations

import contextlib
from datetime import datetime, timedelta, timezone
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock


REPO_ROOT = Path(__file__).resolve().parents[3]
MACOS = "apps/cua-spaces-macos"
TAURI = "apps/cua-spaces"
ELECTRON = "apps/cua-spaces-desktop"


def load_script(name: str):
    spec = importlib.util.spec_from_file_location(
        name, REPO_ROOT / ".github/scripts" / f"{name}.py"
    )
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def packages_paths(config: dict) -> list[str]:
    package = config["packages"][MACOS]
    return [MACOS, *package["additional-paths"]]


class TestCuaSpacesReleaseWiring(unittest.TestCase):
    def setUp(self) -> None:
        self.config = json.loads((REPO_ROOT / "release-please-config.json").read_text())
        self.manifest = json.loads(
            (REPO_ROOT / ".release-please-manifest.json").read_text()
        )

    def test_component_lives_on_the_macos_app(self) -> None:
        packages = self.config["packages"]
        spaces = [path for path, package in packages.items() if package["component"] == "cua-spaces"]
        self.assertEqual(spaces, [MACOS])
        # The Tauri app must not be a package: its commits never open a release PR.
        self.assertNotIn(TAURI, packages)
        self.assertNotIn(TAURI, self.manifest)
        # Nor the Electron app: it rides the cua-spaces version, and its
        # commits count through additional-paths.
        self.assertNotIn(ELECTRON, packages)
        self.assertNotIn(ELECTRON, self.manifest)
        self.assertEqual(
            packages[MACOS]["additional-paths"],
            ["libs/cua", "apps/cua-spaces-web", ELECTRON],
        )
        self.assertEqual(
            self.manifest[MACOS], (REPO_ROOT / MACOS / "VERSION").read_text().strip()
        )
        self.assertFalse((REPO_ROOT / TAURI / "VERSION").exists())
        self.assertTrue((REPO_ROOT / MACOS / "CHANGELOG.md").is_file())

    def test_tauri_and_electron_apps_and_info_plist_share_the_version(self) -> None:
        package = self.config["packages"][MACOS]
        self.assertEqual(package["version-file"], "VERSION")
        self.assertEqual(package["changelog-path"], "CHANGELOG.md")
        paths = {extra["path"] for extra in package["extra-files"]}
        self.assertEqual(
            paths,
            {
                "Support/Info.plist",
                f"/{TAURI}/package.json",
                f"/{TAURI}/src-tauri/tauri.conf.json",
                f"/{TAURI}/src-tauri/Cargo.toml",
                f"/{TAURI}/src-tauri/Cargo.lock",
                f"/{ELECTRON}/package.json",
            },
        )
        for extra in package["extra-files"]:
            path = extra["path"]
            on_disk = REPO_ROOT / (path[1:] if path.startswith("/") else f"{MACOS}/{path}")
            self.assertTrue(on_disk.is_file(), path)
        electron = json.loads((REPO_ROOT / ELECTRON / "package.json").read_text())
        self.assertEqual(electron["version"], self.manifest[MACOS])

    def test_release_scripts_resolve_every_component_to_its_package(self) -> None:
        expected = {
            package["component"]: path for path, package in self.config["packages"].items()
        }
        for name in ("resolve_release_please_request", "merge_release_please_manifests"):
            self.assertEqual(load_script(name).COMPONENT_PATHS, expected, name)
        self.assertEqual(set(self.manifest), set(self.config["packages"]))

    def test_a_missed_spaces_release_is_caught(self) -> None:
        guard = (REPO_ROOT / ".github/workflows/release-spaces-guard.yml").read_text()
        self.assertIn("check_spaces_release_counts.py", guard)
        self.assertIn("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1", guard)
        self.assertNotIn("actions/checkout@v4", guard)
        self.assertIn("fetch-depth: 0", guard)
        self.assertIn("fetch-tags: true", guard)
        self.assertIn("timeout-minutes: 10", guard)
        guard_job = guard.split("\n  guard:\n", 1)[1].split("\n    steps:\n", 1)[0]
        self.assertIn("if: github.event_name != 'push'", guard_job)
        self.assertEqual(guard.count("if: github.event_name != 'push'"), 1)
        script_text = (REPO_ROOT / ".github/scripts/check_spaces_release_counts.py").read_text()
        for path in packages_paths(self.config):
            self.assertIn(f'"{path}"', script_text)
        checker = load_script("check_spaces_release_counts")
        component = self.config["packages"][MACOS]["component"]
        self.assertEqual(
            checker.RELEASE_BRANCH,
            f"release-please--branches--main--components--{component}",
        )
        self.assertEqual(checker.TAG_PREFIX, f"{component}-v")
        title = (REPO_ROOT / ".github/workflows/ci-pr-title.yml").read_text()
        self.assertIn("feat|fix|perf", title)

    def test_release_workflow_reads_the_macos_changelog(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/cd-cua-spaces.yml").read_text()
        self.assertIn(f'changelog-notes.py "$VERSION" {MACOS}/CHANGELOG.md', workflow)
        self.assertNotIn(f"{TAURI}/CHANGELOG.md", workflow)
        self.assertNotIn(f"{TAURI}/VERSION", workflow)

    def test_ci_runs_the_offline_engine_preview(self) -> None:
        ci = (REPO_ROOT / ".github/workflows/ci-test-scripts.yml").read_text()
        self.assertIn("release_please_spaces_preview.cjs", ci)
        self.assertIn(f'"{MACOS}/VERSION"', ci)

    def test_nothing_is_published_before_verify_release_passes(self) -> None:
        workflow = (REPO_ROOT / ".github/workflows/cd-cua-spaces.yml").read_text()
        verify = workflow.split("\n  verify-release:\n", 1)[1].split("\n  installer-manifest:\n", 1)[0]
        # It runs on the signed and notarized build of every platform.
        self.assertIn(
            "needs: [build-macos, electron-plan, electron-mac, electron-windows, electron-publish]",
            verify,
        )
        self.assertIn(f"{MACOS}/scripts/verify-release.sh --dir release", verify)
        self.assertIn('--repo "$GITHUB_REPOSITORY"', verify)
        # installer-manifest publishes the release and the feeds only after it.
        publish = workflow.split("\n  installer-manifest:\n", 1)[1]
        self.assertIn("verify-release", publish.split("\n", 3)[1])
        self.assertIn("staging-gate]", publish.split("\n", 3)[1])
        self.assertIn("needs.verify-release.result == 'success'", publish)
        # checksums.txt and release-artifacts.json cover every asset, the
        # Electron Windows and Linux installers included (CUA-1507).
        self.assertIn('gh release download "$TAG" --dir assets', publish)
        self.assertIn("scripts/install/check_release_manifest.py --dir assets --component app", publish)
        # verify-release reads the macOS build on tag runs too.
        self.assertNotIn("Keep the macOS build (manual runs)", workflow)
        script = (REPO_ROOT / MACOS / "scripts/verify-release.sh").read_text()
        for check in (
            "spctl -a -vv -t install",
            "xcrun stapler validate",
            "codesign --verify --deep --strict",
            "osslsigncode verify",
            "verify-appcast.sh",
        ):
            self.assertIn(check, script)
        self.assertTrue((REPO_ROOT / MACOS / "scripts/certs/microsoft-identity-verification-root-2020.pem").is_file())

    def test_cla_never_locks_a_release_please_pull_request(self) -> None:
        # Release Please comments on the merged release PR when it tags the
        # release; a locked one fails every run ("issue is locked").
        cla = (REPO_ROOT / ".github/workflows/cla.yml").read_text()
        self.assertIn("lock-pullrequest-aftermerge: false", cla)


class TestCheckSpacesReleaseCounts(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.checker = load_script("check_spaces_release_counts")

    def _git(self, repo: Path, *args: str, env: dict[str, str] | None = None) -> str:
        cmd = [
            "git",
            "-c",
            "user.name=Test User",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            *args,
        ]
        merged_env = os.environ.copy()
        if env:
            merged_env.update(env)
        return subprocess.run(
            cmd, cwd=repo, check=True, capture_output=True, text=True, env=merged_env
        ).stdout.strip()

    def _init_repo(self, root: Path) -> Path:
        repo = root / "repo"
        repo.mkdir()
        self._git(repo, "init", "-b", "main")
        self._commit(repo, f"{MACOS}/CHANGELOG.md", "# Changelog\n", "chore: init")
        return repo

    def _commit(
        self,
        repo: Path,
        rel_path: str,
        content: str,
        subject: str,
        *,
        days_ago: int = 0,
    ) -> str:
        target = repo / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content)
        self._git(repo, "add", rel_path)
        stamp = (datetime.now(timezone.utc) - timedelta(days=days_ago)).strftime(
            "%Y-%m-%dT%H:%M:%SZ"
        )
        self._git(
            repo,
            "commit",
            "-m",
            subject,
            env={"GIT_AUTHOR_DATE": stamp, "GIT_COMMITTER_DATE": stamp},
        )
        return self._git(repo, "rev-parse", "HEAD")

    def _run_main(self, repo: Path, prs: list[dict], ref: str = "HEAD") -> tuple[int, str]:
        buf = io.StringIO()
        with (
            mock.patch.object(self.checker, "open_release_prs", return_value=prs),
            contextlib.redirect_stdout(buf),
        ):
            rc = self.checker.main(
                ["--repo", "trycua/cua", "--ref", ref, "--since", "3 days ago"],
                cwd=repo,
            )
        return rc, buf.getvalue()

    def test_release_branch_matches_only_exact_cua_spaces_component(self) -> None:
        self.assertTrue(
            self.checker.is_spaces_release_branch(
                "release-please--branches--main--components--cua-spaces"
            )
        )
        for ref in (
            "release-please--branches--main--components--cua-spacesd",
            "release-please--branches--main--components--cua-spaces-web",
            "release-please--branches--main--components--cua-spaces-macos",
            "release-please--branches--main--components--cua-sdk",
            "release-please--branches--release--components--cua-spaces",
            "custom/components--cua-spaces",
            "",
        ):
            self.assertFalse(self.checker.is_spaces_release_branch(ref), ref)

    def test_release_pr_text_ignores_spacesd_and_fork_prs(self) -> None:
        prs = [
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spacesd",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix from daemon PR (#10654)",
            },
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "fork-user/cua"},
                },
                "body": "* spoofed from fork (#10654)",
            },
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": None,
                },
                "body": "* spoofed from deleted fork (#10654)",
            },
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                },
                "body": "* spoofed with missing repo key (#10654)",
            },
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": "trycua/cua",
                },
                "body": "* spoofed with non-dict repo (#10654)",
            },
            {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* real spaces entry (#10650)",
            },
        ]
        text = self.checker.release_pr_text(prs, repo="trycua/cua")
        self.assertIn("#10650", text)
        self.assertNotIn("#10654", text)

    def test_validate_repo_rejects_malformed_names(self) -> None:
        for valid in ("trycua/cua", "my-org/my_repo.v2", "A/b"):
            self.assertEqual(self.checker.validate_repo(valid), valid)
        for invalid in (
            "",
            "trycua",
            "trycua/",
            "/cua",
            "trycua/cua/extra",
            "trycua/cua?state=open",
            "trycua/cua#frag",
            "trycua /cua",
            "../cua",
            "trycua/..",
            "./cua",
            "trycua/.",
            "trycua/cua\n",
        ):
            with self.subTest(repo=invalid):
                with self.assertRaises(ValueError):
                    self.checker.open_release_prs(invalid)
                with self.assertRaises(ValueError):
                    self.checker.main(["--repo", invalid])

    def test_git_commands_use_hardened_ref_arguments(self) -> None:
        with mock.patch.object(self.checker, "run", return_value="") as run_mock:
            self.assertIsNone(self.checker.latest_release_tag("HEAD"))
        run_mock.assert_called_once_with(
            "git", "tag", "--merged=HEAD", "--list", "cua-spaces-v*", cwd=None
        )

        with mock.patch.object(self.checker, "run", return_value="") as run_mock:
            self.assertEqual(
                list(
                    self.checker.merged_spaces_commits(
                        "3 days ago", "HEAD", base_tag="cua-spaces-v0.45.30"
                    )
                ),
                [],
            )
        run_mock.assert_called_once_with(
            "git",
            "log",
            "--first-parent",
            "--format=%H%x09%s",
            "--end-of-options",
            "refs/tags/cua-spaces-v0.45.30..HEAD",
            "--",
            *self.checker.SPACES_PATHS,
            cwd=None,
        )

    def test_open_release_prs_filters_to_owner_base_and_exact_head(self) -> None:
        with mock.patch.object(self.checker, "run", return_value="[]") as run_mock:
            self.assertEqual(self.checker.open_release_prs("trycua/cua"), [])
        run_mock.assert_called_once_with(
            "gh",
            "api",
            "repos/trycua/cua/pulls?state=open&base=main&head=trycua:release-please--branches--main--components--cua-spaces&per_page=100",
        )

    def test_commits_in_latest_release_tag_are_not_flagged_even_if_omitted_from_changelog(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._init_repo(Path(tmp))
            self._commit(
                repo,
                "libs/cua/kv.py",
                "x = 1\n",
                "fix(sdk): keep Keyvault payloads consistent (#10562)",
            )
            self._commit(
                repo,
                "apps/cua-spaces-web/app.ts",
                "export const v = 1;\n",
                "fix(spaces): cancel relay after detach (#8962)",
            )
            self._commit(
                repo,
                f"{MACOS}/CHANGELOG.md",
                "# Changelog\n\n## 0.45.23\n\n* only older fix (#10557)\n",
                "chore(main): release cua-spaces 0.45.23 (#10567)",
            )
            self._git(repo, "tag", "cua-spaces-v0.45.23")

            self.assertEqual(
                self.checker.latest_release_tag("HEAD", cwd=repo), "cua-spaces-v0.45.23"
            )
            self.assertEqual(
                list(self.checker.merged_spaces_commits("3 days ago", "HEAD", cwd=repo)),
                [],
            )
            rc, out = self._run_main(repo, prs=[])
            self.assertEqual(rc, 0, out)
            self.assertIn("every releasable Spaces change is counted", out)
            self.assertIn("cua-spaces-v0.45.23", out)

    def test_uncounted_fix_after_tag_is_flagged_even_when_spacesd_pr_mentions_it(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._init_repo(Path(tmp))
            self._commit(
                repo,
                "libs/cua/kv.py",
                "x = 1\n",
                "fix(sdk): shipped before stale tag (#10562)",
            )
            self._commit(
                repo,
                f"{MACOS}/CHANGELOG.md",
                "# Changelog\n\n## 0.45.30\n",
                "chore(main): release cua-spaces 0.45.30 (#10646)",
            )
            self._git(repo, "tag", "cua-spaces-v0.45.30")
            # Non-releasable and outside-Spaces commits after the tag must be ignored.
            self._commit(
                repo,
                f"{MACOS}/Tests.swift",
                "let a = 1\n",
                "test(spaces-macos): stabilize test (#10639)",
            )
            self._commit(
                repo,
                "libs/cua-spacesd/main.rs",
                "fn main() {}\n",
                "fix(cua-spacesd): daemon only (#10647)",
            )
            # Real releasable Spaces fix after the tag.
            self._commit(
                repo,
                f"{MACOS}/App.swift",
                "let b = 2\n",
                "fix(cua-spaces): avoid duplicate sample (#10654)",
            )

            spacesd_pr = {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spacesd",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix(cua-spaces): avoid duplicate sample (#10654)",
            }
            rc, out = self._run_main(repo, prs=[spacesd_pr])
            self.assertEqual(rc, 1, out)
            self.assertIn("#10654", out)
            self.assertNotIn("#10562", out)
            self.assertNotIn("#10639", out)
            self.assertNotIn("#10647", out)

            spaces_pr = {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix(cua-spaces): avoid duplicate sample (#10654)",
            }
            rc_ok, out_ok = self._run_main(repo, prs=[spacesd_pr, spaces_pr])
            self.assertEqual(rc_ok, 0, out_ok)

    def test_pr_number_prefix_collision_is_still_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._init_repo(Path(tmp))
            self._commit(
                repo,
                f"{MACOS}/CHANGELOG.md",
                (
                    "# Changelog\n\n## 0.45.30\n\n"
                    "* fix(cua-spaces): longer pr number "
                    "([#10654](https://github.com/trycua/cua/pull/10654))\n"
                ),
                "chore(main): release cua-spaces 0.45.30 (#10646)",
            )
            self._git(repo, "tag", "cua-spaces-v0.45.30")
            self._commit(
                repo,
                f"{MACOS}/App.swift",
                "let b = 2\n",
                "fix(cua-spaces): shorter pr number (#1065)",
            )

            prefix_only_pr = {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix(cua-spaces): mentions #10654 and /pull/10654) only",
            }
            rc, out = self._run_main(repo, prs=[prefix_only_pr])
            self.assertEqual(rc, 1, out)
            self.assertIn("#1065", out)

            exact_pr = {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix(cua-spaces): shorter pr number (#1065)",
            }
            rc_ok, out_ok = self._run_main(repo, prs=[exact_pr])
            self.assertEqual(rc_ok, 0, out_ok)

            url_only_pr = {
                "head": {
                    "ref": "release-please--branches--main--components--cua-spaces",
                    "repo": {"full_name": "trycua/cua"},
                },
                "body": "* fix(cua-spaces): [link](https://github.com/trycua/cua/pull/1065)",
            }
            rc_url, out_url = self._run_main(repo, prs=[url_only_pr])
            self.assertEqual(rc_url, 0, out_url)

    def test_latest_tag_ignores_prerelease_nightly_sibling_and_unmerged_tags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._init_repo(Path(tmp))
            self._commit(repo, "libs/cua/a.py", "1\n", "fix(sdk): one (#1)", days_ago=20)
            self._git(repo, "tag", "cua-spaces-v0.45.9")

            c2 = self._commit(
                repo, "libs/cua/a.py", "2\n", "fix(sdk): two (#2)", days_ago=15
            )
            # Annotated tag with higher numeric patch (10 > 9).
            self._git(repo, "tag", "-a", "cua-spaces-v0.45.10", "-m", "release 0.45.10")

            # Unmerged side branch with a higher tag must not affect main.
            self._git(repo, "checkout", "-b", "side")
            self._commit(repo, "libs/cua/side.py", "s\n", "fix(sdk): side (#99)", days_ago=14)
            self._git(repo, "tag", "cua-spaces-v0.46.0")
            self._git(repo, "checkout", "main")

            # Non-stable, nightly, and sibling tags after 0.45.10 must be ignored.
            self._commit(repo, "libs/cua/a.py", "3\n", "fix(sdk): three (#3)", days_ago=10)
            self._git(repo, "tag", "cua-spaces-v0.45.11-beta.1")
            self._git(repo, "tag", "cua-spaces-nightly-20261227.85")
            self._git(repo, "tag", "cua-spacesd-v9.9.9")

            self.assertEqual(
                self.checker.latest_release_tag("HEAD", cwd=repo), "cua-spaces-v0.45.10"
            )
            # Commit #3 is 10 days old (> 3 days) but still after the latest stable tag.
            self.assertEqual(
                list(self.checker.merged_spaces_commits("3 days ago", "HEAD", cwd=repo)),
                [(3, "fix(sdk): three (#3)")],
            )
            # Passing --ref at the tagged commit excludes everything up to it.
            self.assertEqual(
                list(self.checker.merged_spaces_commits("3 days ago", c2, cwd=repo)),
                [],
            )

    def test_falls_back_to_since_window_when_no_release_tag_exists(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = self._init_repo(Path(tmp))
            self._commit(
                repo, "apps/cua-spaces-web/old.ts", "1\n", "fix(web): old (#201)", days_ago=10
            )
            self._commit(
                repo, "apps/cua-spaces-web/new.ts", "2\n", "fix(web): recent (#202)", days_ago=0
            )
            self._git(repo, "tag", "cua-spacesd-v1.0.0")

            self.assertIsNone(self.checker.latest_release_tag("HEAD", cwd=repo))
            self.assertEqual(
                list(self.checker.merged_spaces_commits("3 days ago", "HEAD", cwd=repo)),
                [(202, "fix(web): recent (#202)")],
            )
            rc, out = self._run_main(repo, prs=[])
            self.assertEqual(rc, 1, out)
            self.assertIn("::warning::", out)
            self.assertIn("#202", out)
            self.assertNotIn("#201", out)


if __name__ == "__main__":
    unittest.main()


def test_publish_step_clears_prerelease_on_stable_release():
    # The Electron job can create the draft first; a stable release must not stay a prerelease,
    # or the cua.ai /download page and the DMG redirect skip it (0.19.4, 3 Nov 2026).
    workflow = (Path(__file__).resolve().parents[2] / "workflows" / "cd-cua-spaces.yml").read_text()
    assert "flags+=(--prerelease=false)" in workflow
    assert "--draft --prerelease --verify-tag" not in workflow
