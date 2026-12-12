"""Regression tests for cua-driver-rs release and PyPI wiring."""

import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import textwrap
import tomllib
import unittest


REPO_ROOT = Path(__file__).resolve().parents[3]


class TestCuaDriverReleaseWiring(unittest.TestCase):
    """Verify cua-driver-rs releases feed the Python cua-driver publisher."""

    def read(self, relative_path: str) -> str:
        return (REPO_ROOT / relative_path).read_text()

    def test_python_publish_follows_rust_workflow_run(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")

        self.assertIn('workflows: ["CD: Cua Driver (cross-platform)"]', workflow)
        self.assertNotIn("branches:\n      - main", workflow)
        self.assertIn("github.event.workflow_run.conclusion == 'success'", workflow)
        self.assertIn("  actions: read", workflow)
        self.assertIn('RUN_ID: ${{ github.event.workflow_run.id }}', workflow)
        self.assertIn(
            'actions/runs/$RUN_ID/artifacts?per_page=100',
            workflow,
        )
        self.assertIn("cua-driver-release-metadata-", workflow)
        self.assertIn('"${#RELEASE_VERSIONS[@]}" -gt 1', workflow)
        sha_fallback = 'git tag --points-at "$HEAD_SHA"'
        self.assertIn(sha_fallback, workflow)
        self.assertLess(
            workflow.index("cua-driver-release-metadata-"),
            workflow.index(sha_fallback),
        )
        self.assertIn('gh release view "$TAG" --repo "$GITHUB_REPOSITORY"', workflow)

    def run_sdk_version_step(
        self, metadata: str, *, manual: bool = False, artifacts: str = "",
        tag: str = "cua-driver-rs-v0.23.2", release_status: int = 0,
        input_version: str = "0.23.2",
    ) -> tuple[subprocess.CompletedProcess, dict[str, str]]:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")
        step = workflow.split("      - name: Determine version\n", 1)[1]
        script = textwrap.dedent(
            step.split("        run: |\n", 1)[1].split("\n  # Build wheels", 1)[0]
        )
        self.assertNotIn("${{", script)
        mocks = r'''
gh() {
  if [ "$1" = api ]; then
    printf '%s\n' "$TEST_ARTIFACTS"
  elif [ "$*" = "release view $TEST_TAG --repo example/repo --json tagName,isDraft" ]; then
    printf '%s' "$TEST_METADATA"
    return "$TEST_RELEASE_STATUS"
  else
    echo "Unexpected gh arguments: $*" >&2
    return 99
  fi
}
git() {
  case "$*" in
    'fetch --tags') ;;
    "tag --points-at $HEAD_SHA") printf '%s\n' "$TEST_TAG" ;;
    *) echo "Unexpected git arguments: $*" >&2; return 99 ;;
  esac
}
# macOS ships Bash 3; emulate only the array read used by this Ubuntu step.
if [ "${BASH_VERSINFO[0]}" -lt 4 ]; then
  mapfile() {
    [ "$*" = '-t RELEASE_VERSIONS' ] || return 99
    RELEASE_VERSIONS=()
    while IFS= read -r line; do
      RELEASE_VERSIONS+=("$line")
    done
  }
fi
'''
        with tempfile.TemporaryDirectory() as temp:
            output = Path(temp) / "outputs"
            result = subprocess.run(
                ["bash", "-eo", "pipefail", "-c", mocks + script],
                cwd=REPO_ROOT,
                env={
                    **os.environ,
                    "EVENT_NAME": "workflow_dispatch" if manual else "workflow_run",
                    "INPUT_VERSION": input_version,
                    "RUN_ID": "123",
                    "HEAD_SHA": "a" * 40,
                    "GITHUB_REPOSITORY": "example/repo",
                    "GITHUB_OUTPUT": str(output),
                    "RUNNER_TEMP": temp,
                    "TEST_ARTIFACTS": artifacts,
                    "TEST_TAG": tag,
                    "TEST_METADATA": metadata,
                    "TEST_RELEASE_STATUS": str(release_status),
                },
                capture_output=True, text=True,
            )
            outputs = dict(
                line.split("=", 1)
                for line in (output.read_text().splitlines() if output.exists() else [])
            )
        return result, outputs

    def test_sdk_publish_requires_exact_published_release_metadata(self) -> None:
        tag = "cua-driver-rs-v0.23.2"
        cases = {
            "published": (json.dumps({"tagName": tag, "isDraft": False}), 0, True),
            "published_prerelease": (
                json.dumps({"tagName": tag, "isDraft": False, "isPrerelease": True}),
                0, True,
            ),
            "draft": (json.dumps({"tagName": tag, "isDraft": True}), 0, False),
            "missing": ("", 1, False),
            "wrong_tag": ('{"tagName":"cua-driver-rs-v9.9.9","isDraft":false}', 0, False),
            "malformed": ("not json", 0, False),
            "empty": ("", 0, False),
            "null": ("null", 0, False),
            "missing_draft": (json.dumps({"tagName": tag}), 0, False),
            "string_draft": (json.dumps({"tagName": tag, "isDraft": "false"}), 0, False),
            "multiple_objects": (
                json.dumps({"tagName": tag, "isDraft": False}) + '\n{}', 0, False,
            ),
        }
        for manual in (False, True):
            for name, (metadata, status, publish) in cases.items():
                with self.subTest(manual=manual, metadata=name):
                    result, outputs = self.run_sdk_version_step(
                        metadata, manual=manual, release_status=status,
                    )
                    if manual and not publish:
                        self.assertNotEqual(result.returncode, 0, result.stdout)
                        self.assertNotEqual(outputs.get("should_publish"), "true")
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(outputs["should_publish"], str(publish).lower())
                        self.assertEqual(outputs["tag"], tag)

    def test_sdk_publish_artifact_resolution_also_checks_publication(self) -> None:
        for draft in (False, True):
            with self.subTest(draft=draft):
                result, outputs = self.run_sdk_version_step(
                    json.dumps({"tagName": "cua-driver-rs-v0.23.2", "isDraft": draft}),
                    artifacts="cua-driver-release-metadata-0.23.2",
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(outputs["should_publish"], str(not draft).lower())

    def test_sdk_publish_no_matching_tag_skips(self) -> None:
        result, outputs = self.run_sdk_version_step("", tag="")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(outputs, {
            "version": "0.0.0", "tag": "cua-driver-rs-v0.0.0", "should_publish": "false",
        })

    def test_sdk_publish_accepts_published_prerelease_versions(self) -> None:
        for version in ("0.23.2-rc.1", "0.23.2+build.7", "0.23.2-rc.1+build.7"):
            tag = "cua-driver-rs-v" + version
            for manual, artifacts in ((True, ""), (False, ""),
                                      (False, "cua-driver-release-metadata-" + version)):
                with self.subTest(version=version, manual=manual, artifacts=artifacts):
                    result, outputs = self.run_sdk_version_step(
                        json.dumps({"tagName": tag, "isDraft": False, "isPrerelease": True}),
                        manual=manual, artifacts=artifacts, tag=tag, input_version=version,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(outputs, {
                        "version": version, "tag": tag, "should_publish": "true",
                    })

    def test_sdk_publish_rejects_invalid_versions(self) -> None:
        for version in ("0.23.2/other", "$(exit 0)", "0.23.2\nshould_publish=true"):
            with self.subTest(version=version):
                result, outputs = self.run_sdk_version_step(
                    "", manual=True, input_version=version,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("Invalid Cua Driver version:", result.stderr)
                self.assertNotEqual(outputs.get("should_publish"), "true")

    def test_python_publish_defaults_to_current_rust_version(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")

        self.assertIn("required: false", workflow)
        self.assertIn('default: ""', workflow)
        self.assertIn("libs/cua-driver/rust/Cargo.toml", workflow)

    def test_python_publish_builds_linux_arm64_wheel(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")

        self.assertIn("os: ubuntu-24.04-arm", workflow)
        self.assertIn("arch: arm64", workflow)

    def test_python_publish_smokes_windows_arm64_on_arm64(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")

        self.assertIn("os: windows-11-arm", workflow)
        self.assertEqual(workflow.count("os: windows-latest"), 1)

    def test_windows_node_runtime_statically_links_and_verifies_the_crt(self) -> None:
        build_script = self.read("libs/cua-driver/scripts/build-node-runtime.mjs")
        release_workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        self.assertIn('target.endsWith("-pc-windows-msvc")', build_script)
        self.assertIn('"-C target-feature=+crt-static"', build_script)
        self.assertIn("Verify Node runtime is self-contained on Windows", release_workflow)
        self.assertIn("dumpbin /DEPENDENTS", release_workflow)
        self.assertIn("VCRUNTIME|MSVCP|CONCRT|UCRTBASE|api-ms-win-crt-", release_workflow)
        self.assertIn("verify-windows-node-runtime:", release_workflow)
        self.assertIn("os: windows-11-arm", release_workflow)
        self.assertIn("Import exact candidate through public SDK", release_workflow)
        self.assertIn("process.arch !== '${{ matrix.node_arch }}'", release_workflow)

    def test_npm_publish_uses_explicit_local_tarball_paths(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")

        self.assertIn('npm publish "./$package"', workflow)
        self.assertIn(
            'npm publish "./dist/trycua-cua-driver-$VERSION.tgz"',
            workflow,
        )
        self.assertNotIn('npm publish "$package"', workflow)

    def test_npm_packages_declare_and_verify_provenance_repository(self) -> None:
        workflow = self.read(".github/workflows/cd-py-cua-driver.yml")
        package = json.loads(
            self.read("libs/cua-driver/typescript/package.json")
        )
        package_lock = json.loads(
            self.read("libs/cua-driver/typescript/package-lock.json")
        )
        expected = {
            "type": "git",
            "url": "git+https://github.com/trycua/cua.git",
        }

        self.assertEqual(package["repository"], expected)
        self.assertEqual(package_lock["packages"][""]["repository"], expected)
        self.assertIn("npm pkg set repository.type=git", workflow)
        self.assertIn(
            'test "$REPOSITORY" = "git+https://github.com/trycua/cua.git"',
            workflow,
        )

    def test_macos_bundle_explains_screen_capture_and_automation_prompts(self) -> None:
        plist = self.read(
            "libs/cua-driver/rust/scripts/CuaDriverBundle/Contents/Info.plist"
        )

        self.assertIn("NSScreenCaptureUsageDescription", plist)
        self.assertIn("NSAppleEventsUsageDescription", plist)
        self.assertNotIn("NSMicrophoneUsageDescription", plist)

        cli = self.read("libs/cua-driver/rust/crates/cua-driver/src/cli.rs")
        self.assertIn("isn't in the Screen & System Audio Recording list", cli)
        self.assertIn("choose {app_path}", cli)

        limits = self.read("docs/content/docs/cua-driver/guides/troubleshoot.mdx")
        self.assertIn("without this grant it returns the tree only (no PNG)", limits)

    def test_release_please_owns_driver_and_lume(self) -> None:
        config = self.read("release-please-config.json")
        workflow = self.read(".github/workflows/release-please.yml")

        self.assertIn('"libs/cua-driver"', config)
        self.assertIn('"libs/lume"', config)
        self.assertIn('"component": "cua-driver-rs"', config)
        self.assertIn('"component": "lume"', config)
        self.assertIn("5c625bfb5d1ff62eadeeb3772007f7f66fdcf071", workflow)
        self.assertIn("validate_release_please_tags.py --target HEAD", workflow)
        self.assertIn('-p cua-driver --precise "$DRIVER_VERSION"', workflow)
        self.assertIn(
            '--head "release-please--branches--main--components--$component"',
            workflow,
        )
        self.assertIn("jq -r '.packages[].component' release-please-config.json", workflow)
        self.assertNotIn('--search "head:release-please--branches--"', workflow)
        self.assertNotIn(
            "gh pr list --state open --base main --limit 100 --json number",
            workflow,
        )
        self.assertIn(
            'git fetch origin "+refs/heads/$BRANCH:refs/remotes/origin/$BRANCH"',
            workflow,
        )
        # The replay onto main (manifest reconciliation, generated-commit drop,
        # abort on a real conflict) lives in replay_release_branch.sh.
        replay = (REPO_ROOT / ".github/scripts/replay_release_branch.sh").read_text()
        self.assertIn("replay_release_branch.sh", workflow)
        self.assertIn("git rebase origin/main", replay)
        self.assertIn("merge_release_please_manifests.py", replay)
        self.assertIn('git diff --name-only --diff-filter=U', replay)
        self.assertIn("git rebase --abort", replay)
        self.assertIn('--force-with-lease="refs/heads/$BRANCH:$REMOTE_HEAD"', workflow)
        self.assertNotIn("git push --force ", workflow)
        self.assertNotIn("sync_driver_release_docs.py", workflow)
        self.assertIn(
            "chore(cua-driver-rs): synchronize generated release files",
            workflow,
        )
        self.assertNotIn("sync_lume_release_docs.py", workflow)
        self.assertIn("chore(lume): synchronize release files", workflow)
        # Generated reference pages carry no release version, so a release
        # never regenerates or re-stamps them (docs-version-stamp.test.ts).
        self.assertNotIn("runner.ts --library sandbox", workflow)
        self.assertNotIn("sync_bench_release_docs.py", workflow)
        self.assertNotIn("if: steps.release.outputs.prs_created == 'true'", workflow)
        self.assertNotIn("RELEASE_PRS: ${{ steps.release.outputs.prs }}", workflow)

    def test_driver_breaking_changes_remain_pre_major(self) -> None:
        config = json.loads(self.read("release-please-config.json"))
        driver = config["packages"]["libs/cua-driver"]

        self.assertTrue(driver["bump-minor-pre-major"])
        self.assertNotIn("bump-minor-pre-major", config["packages"]["libs/lume"])

    def test_release_please_exposes_targeted_bump_dropdowns(self) -> None:
        workflow = self.read(".github/workflows/release-please.yml")

        for option in ("automatic", "cua-driver-rs", "lume", "sandbox"):
            self.assertIn(f"          - {option}\n", workflow)
        for bump in ("patch", "minor", "major"):
            self.assertIn(f"          - {bump}\n", workflow)
        self.assertIn("resolve_release_please_request.py", workflow)
        self.assertIn('"--path=$RELEASE_PATH"', workflow)
        self.assertIn('ARGS+=("--release-as=$RELEASE_AS")', workflow)
        self.assertIn('.github/scripts/release_please.sh "${ARGS[@]}"', workflow)
        runner = self.read(".github/scripts/release_please.sh")
        self.assertIn("ENGINE_VERSION=17.3.0", runner)
        self.assertIn("EXPECTED_INTEGRITY=", runner)

    def test_required_release_metadata_check_runs_for_every_pull_request(self) -> None:
        workflow = self.read(".github/workflows/ci-release-metadata.yml")

        trigger = workflow.split("permissions:", 1)[0]
        self.assertNotIn("    paths:", trigger)
        self.assertIn("Determine product release scope", workflow)
        self.assertIn("if: steps.scope.outputs.product_changed == 'true'", workflow)
        self.assertIn("--require-release", workflow)
        self.assertIn('index("no-release") != null', workflow)
        self.assertIn('"$HEAD_REF" == release-please--branches--*', workflow)
        self.assertIn("labeled, unlabeled", workflow)
        self.assertIn('--head-ref "$HEAD_REF"', workflow)
        self.assertIn('--changed-path "$CHANGED_PATH"', workflow)

    def test_agent_and_human_guidance_explain_the_release_title_contract(self) -> None:
        """The release-title contract must be documented, and reachable from AGENTS.md.

        CONTRIBUTING.md is the canonical copy. This used to require both files to
        restate the literals, which made #3927 ("deduplicate repository agent
        guidance") turn every subsequent pull request red: that commit removed the
        restatement from AGENTS.md on purpose and replaced it with a link, so the
        assertion failed on `main` itself and, because CI tests the merge result,
        on every branch merged into it.

        Restoring the literals to AGENTS.md would undo the deduplication and bring
        back the two-copies-that-drift problem it was written to fix. So assert what
        actually matters: the contract exists in the canonical document, and an
        agent reading AGENTS.md is pointed at it.
        """
        contributing = self.read(".github/CONTRIBUTING.md")
        for token in ("fix(cua-driver):", "feat(lume):", "no-release", "squash"):
            self.assertIn(token, contributing, ".github/CONTRIBUTING.md")

        # Either AGENTS.md carries the contract itself or it links to the file
        # that does -- both satisfy "an agent can find the rules from here".
        agents = self.read("AGENTS.md")
        self.assertIn(
            "CONTRIBUTING.md",
            agents,
            "AGENTS.md must reach the release-title contract, by link or restatement",
        )

    def test_legacy_release_routes_exclude_driver_and_lume(self) -> None:
        workflow = self.read(".github/workflows/release-bump-version.yml")
        self.assertIn('name: "Legacy packages: Bump Version"', workflow)
        self.assertIn("Cua Driver, Lume, and Sandbox use Release Please", workflow)
        self.assertNotIn("          - cua-driver-rs\n", workflow)
        self.assertNotIn("          - lume\n", workflow)
        self.assertNotIn("gh api -X DELETE", workflow)
        self.assertIn("release tags are immutable", workflow)

        for path in (
            ".github/workflows/release-on-merge.yml",
            ".github/workflows/ci-release-reminder.yml",
            ".github/workflows/release-unreleased-digest.yml",
        ):
            legacy = self.read(path)
            self.assertNotIn('="cua-driver-rs"', legacy, path)
            self.assertNotIn('SERVICE_TAG_DIR["lume"]', legacy, path)

    def test_distro_compat_downloads_release_asset_once_per_run(self) -> None:
        workflow = self.read(".github/workflows/ci-distro-compat-cua-driver.yml")

        self.assertEqual(
            workflow.count('"$BINARY_URL" -o cua-driver-release.tar.gz'),
            1,
        )
        self.assertIn("actions/upload-artifact@v4", workflow)
        self.assertIn("actions/download-artifact@v4", workflow)
        self.assertIn("cua-driver-release-${{ steps.pick.outputs.version }}", workflow)
        self.assertIn('CUA_DRIVER_RS_TELEMETRY_ENABLED: "false"', workflow)
        self.assertIn('CUA_TELEMETRY_ENABLED: "false"', workflow)

    def test_distro_compat_does_not_run_for_unreleased_source_changes(self) -> None:
        workflow = self.read(".github/workflows/ci-distro-compat-cua-driver.yml")

        self.assertNotIn('      - "libs/cua-driver/rust/**"', workflow)
        self.assertEqual(
            workflow.count('      - ".github/workflows/ci-distro-compat-cua-driver.yml"'),
            2,
        )
        self.assertIn("  release:\n", workflow)
        self.assertIn("    types: [published]", workflow)
        self.assertIn(
            "startsWith(github.event.release.tag_name, 'cua-driver-rs-v')",
            workflow,
        )
        self.assertIn('VERSION="${RELEASE_TAG#cua-driver-rs-v}"', workflow)
        self.assertNotIn('      - "cua-driver-rs-v*"', workflow)
        self.assertIn("  workflow_dispatch:", workflow)

    def test_expensive_rust_workflows_do_not_watch_the_entire_tree(self) -> None:
        for relative_path in (
            ".github/workflows/ci-nix-linux.yml",
            ".github/workflows/ci-rust-linux.yml",
            ".github/workflows/ci-rust-windows.yml",
        ):
            workflow = self.read(relative_path)
            self.assertNotIn('      - "libs/cua-driver/rust/**"', workflow, relative_path)
            self.assertIn(
                '      - "libs/cua-driver/rust/crates/cua-driver/**"',
                workflow,
                relative_path,
            )
            self.assertIn(
                '      - "libs/cua-driver/rust/crates/cua-driver-core/**"',
                workflow,
                relative_path,
            )

    def test_linux_unit_triggers_on_every_member_its_workspace_clippy_lints(self) -> None:
        manifest = tomllib.loads(self.read("libs/cua-driver/rust/Cargo.toml"))
        workflow = self.read(".github/workflows/ci-rust-linux.yml")
        triggers = workflow.split("\n  workflow_dispatch:", 1)[0]
        _, pull_request, push = re.split(r"\n  (?:pull_request|push):\n", triggers)
        for member in manifest["workspace"]["members"]:
            entry = f'      - "libs/cua-driver/rust/{member}/**"\n'
            self.assertIn(entry, pull_request, member)
            self.assertIn(entry, push, member)

    def test_release_please_keeps_release_version_sources_synced(self) -> None:
        config = self.read("release-please-config.json")

        self.assertIn('"path": "rust/Cargo.toml"', config)
        self.assertIn('"path": "python/pyproject.toml"', config)
        self.assertIn('"path": "python/src/cua_driver/__init__.py"', config)
        self.assertIn('"path": "typescript/package.json"', config)
        driver_files = json.loads(config)["packages"]["libs/cua-driver"]["extra-files"]
        self.assertEqual(
            [entry["path"] for entry in driver_files].count("typescript/package-lock.json"), 2
        )
        self.assertNotIn('"path": "scripts/_install-rust.sh"', config)
        self.assertNotIn('"path": "scripts/install.ps1"', config)
        self.assertIn('"path": "rust/Skills/cua-driver/SKILL.md"', config)

    def test_release_please_bumps_the_spacesd_lockfiles(self) -> None:
        """cua-spacesd and its e2e workspaces lock the driver and spacesd
        crates by path: each release PR must bump them there too, or every
        --locked build of those workspaces fails until they are re-locked."""
        import tomllib

        packages = json.loads(self.read("release-please-config.json"))["packages"]
        workspaces = {
            "libs/cua-driver": REPO_ROOT / "libs/cua-driver/rust",
            "libs/cua-spacesd": REPO_ROOT / "libs/cua-spacesd/crates",
        }
        lockfiles = [
            "libs/cua-spacesd/Cargo.lock",
            "libs/cua-spacesd/tests/spaces-e2e/Cargo.lock",
            "libs/cua-spacesd/tests/teleport-e2e/Cargo.lock",
        ]
        for package, root in workspaces.items():
            crates = set()
            for manifest in root.rglob("Cargo.toml"):
                if "target" in manifest.parts:
                    continue
                crate = tomllib.loads(manifest.read_text()).get("package", {})
                if crate.get("version") == {"workspace": True}:
                    crates.add(crate["name"])
            entries = {
                (entry["path"], entry.get("jsonpath"))
                for entry in packages[package]["extra-files"]
                if isinstance(entry, dict)
            }
            for lockfile in lockfiles:
                locked = tomllib.loads(self.read(lockfile))["package"]
                for crate in locked:
                    if "source" in crate or crate["name"] not in crates:
                        continue
                    with self.subTest(package=package, lockfile=lockfile, crate=crate["name"]):
                        self.assertIn(
                            (
                                f"/{lockfile}",
                                f"$.package[?(@.name.value=='{crate['name']}')].version",
                            ),
                            entries,
                        )

    def test_driver_installer_version_advances_only_after_publication(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        release_job = workflow.index("  release:")
        control_checkout = workflow.index(
            "- name: Check out release control tooling", release_job
        )
        stamp = workflow.index(
            "python3 release-control/.github/scripts/"
            "update_cua_driver_installer_version.py",
            control_checkout,
        )
        staged_shell = workflow.index(
            "--shell-path release-upload/_install-rust.sh", stamp
        )
        staged_powershell = workflow.index(
            "--powershell-path release-upload/install.ps1", stamp
        )
        publish = workflow.index(
            "- name: Publish the verified Release Please draft", staged_powershell
        )
        verify_public = workflow.index(
            "- name: Verify the release and every staged asset are public", publish
        )
        bake_job = workflow.index("  advance-installer-version:", verify_public)
        app_token = workflow.index(
            "- name: Generate post-publication GitHub App token", bake_job
        )
        advance = workflow.index(
            "- name: Advance public installer version through a pull request", app_token
        )

        self.assertLess(release_job, control_checkout)
        self.assertLess(control_checkout, stamp)
        self.assertLess(stamp, staged_shell)
        self.assertLess(staged_shell, staged_powershell)
        self.assertLess(staged_powershell, publish)
        self.assertLess(publish, verify_public)
        self.assertLess(verify_public, bake_job)
        self.assertLess(bake_job, app_token)
        self.assertLess(app_token, advance)
        self.assertIn("ref: ${{ github.workflow_sha }}", workflow)
        self.assertIn("path: release-control", workflow)
        self.assertIn("select(.draft == false and .published_at != null)", workflow)
        self.assertIn("missing-release-assets.txt", workflow)
        self.assertIn("--allow-newer", workflow)
        self.assertIn(
            "--state-path "
            '"$UPDATE_ROOT/.github/release-state/cua-driver-rs-published-version"',
            workflow,
        )
        self.assertNotIn("git/refs/heads/main", workflow)
        self.assertNotIn("[skip ci]\"", workflow)
        self.assertIn("gh pr create", workflow)
        self.assertIn("gh pr merge", workflow)

    def test_release_installers_preserve_legacy_telemetry_state_before_cleanup(self) -> None:
        installer = self.read("libs/cua-driver/scripts/_install-rust.sh")
        cleanup = installer.index('rm -rf "$LEGACY_HOME_DIR"')
        self.assertLess(
            installer.index("for telemetry_file in .telemetry_id .installation_recorded"),
            cleanup,
        )
        self.assertLess(
            installer.index('cp -p "$LEGACY_HOME_DIR/$telemetry_file"'),
            cleanup,
        )

        powershell = self.read("libs/cua-driver/scripts/install.ps1")
        cleanup = powershell.index("Remove-Item -LiteralPath $LegacyHomeDir -Recurse -Force")
        self.assertLess(
            powershell.index(
                "foreach ($telemetryFile in @('.telemetry_id', '.installation_recorded'))"
            ),
            cleanup,
        )
        self.assertLess(
            powershell.index("Copy-Item -LiteralPath $legacyTelemetryPath"),
            cleanup,
        )

    def test_release_installers_bound_cursor_theme_compatibility(self) -> None:
        shell = self.read("libs/cua-driver/scripts/_install-rust.sh")
        self.assertIn('CURSOR_THEME_REQUIRED_FROM="0.12.7"', shell)
        self.assertIn('"$VERSION" "$CURSOR_THEME_REQUIRED_FROM"', shell)

        powershell = self.read("libs/cua-driver/scripts/install.ps1")
        self.assertIn('$CursorThemeRequiredFrom = [version]"0.12.7"', powershell)
        self.assertIn("[version]$version -ge $CursorThemeRequiredFrom", powershell)

    def run_release_installer_path_block(
        self, user_shell: str, *, no_modify_path: str = "0"
    ) -> tuple[str, str | None, str]:
        shell = self.read("libs/cua-driver/scripts/_install-rust.sh")
        snippets = [
            re.search(r"^log\(\) .*$", shell, re.M),
            re.search(r"^print_path_hint\(\) \{$.*?^\}$", shell, re.M | re.S),
            re.search(r'^if \[\[ ":\$PATH:" .*?^fi$', shell, re.M | re.S),
        ]
        self.assertTrue(all(snippets))
        with tempfile.TemporaryDirectory() as temp:
            home = Path(temp) / "home dir"
            home.mkdir()
            bin_dir = str(home / "cua bin")
            result = subprocess.run(
                [
                    "bash",
                    "-c",
                    f'BIN_DIR="{bin_dir}"\nBIN_LINK="$BIN_DIR/cua-driver"\n'
                    + "\n".join(snippet.group(0) for snippet in snippets),
                ],
                env={
                    **os.environ,
                    "HOME": str(home),
                    "SHELL": user_shell,
                    "NO_MODIFY_PATH": no_modify_path,
                },
                capture_output=True,
                text=True,
                check=True,
            )
            bashrc = home / ".bashrc"
            bashrc_text = bashrc.read_text() if bashrc.exists() else None
            return result.stdout, bashrc_text, bin_dir

    def test_release_installer_always_prints_an_actionable_path_hint(self) -> None:
        posix_export = 'export PATH="{bin_dir}:$PATH"'
        quoted_run = '"{bin_dir}/cua-driver" --version'
        cases = {
            "/bin/bash": (posix_export, "  " + quoted_run),
            "/opt/homebrew/bin/fish": ('fish_add_path "{bin_dir}"', "  " + quoted_run),
            "/usr/local/bin/nu": (
                '$env.PATH = ($env.PATH | prepend "{bin_dir}")',
                "  ^" + quoted_run,
            ),
            "": (posix_export, "  " + quoted_run),
        }
        for user_shell, expected_lines in cases.items():
            for no_modify_path in ("0", "1"):
                with self.subTest(shell=user_shell, no_modify_path=no_modify_path):
                    stdout, bashrc, bin_dir = self.run_release_installer_path_block(
                        user_shell, no_modify_path=no_modify_path
                    )
                    for expected in expected_lines:
                        self.assertIn(expected.format(bin_dir=bin_dir) + "\n", stdout)
                    if user_shell == "":
                        self.assertIn("POSIX-compatible shells:", stdout)
                    if user_shell == "/bin/bash" and no_modify_path == "0":
                        self.assertIn(f'export PATH="{bin_dir}:$PATH"', bashrc)
                    else:
                        self.assertIsNone(bashrc)

    def test_windows_installer_elevates_autostart_binary_without_command_string(
        self,
    ) -> None:
        powershell = self.read("libs/cua-driver/scripts/install.ps1")
        block = powershell.split(
            "function Register-CuaDriverAutostart {", maxsplit=1
        )[1].split(
            "# ---------- Concurrent-install lockfile", maxsplit=1
        )[0]

        self.assertIn(
            "Start-Process -FilePath $InstalledBinary",
            block,
        )
        self.assertIn(
            '-ArgumentList @("autostart", "enable")',
            block,
        )
        self.assertNotIn("$elevCmd", block)
        self.assertNotIn("Read-Host", block)

    def test_local_installer_does_not_clean_release_or_legacy_homes(self) -> None:
        installer = self.read("libs/cua-driver/scripts/_install-local-rust.sh")

        self.assertIn(
            'HOME_DIR="${CUA_DRIVER_LOCAL_HOME:-$HOME/.cua-driver-local}"',
            installer,
        )
        self.assertNotIn("LEGACY_HOME_DIR", installer)
        self.assertNotIn(".cua-driver-rs", installer)
        self.assertNotIn('rm -rf "$HOME/.cua-driver"', installer)

    def test_local_install_hints_name_the_local_permission_identity(self) -> None:
        installer = self.read("libs/cua-driver/scripts/_install-local-rust.sh")
        shared_hints = self.read("libs/cua-driver/scripts/post-install-hints.txt")

        self.assertIn('permission prompts say \\"Cua Driver Local\\"', installer)
        self.assertNotIn('permission prompts say \\"Cua Driver\\"', installer)
        self.assertIn("launches the installed", shared_hints)
        self.assertNotIn("launches CuaDriver", shared_hints)

    def test_post_install_hints_stay_short_and_point_at_mcp_config(self) -> None:
        shared_hints = self.read("libs/cua-driver/scripts/post-install-hints.txt")

        # Three essential steps; client snippets live behind `mcp-config`.
        for step in ("  1. ", "  2. ", "  3. "):
            self.assertIn(step, shared_hints)
        self.assertNotIn("  4. ", shared_hints)
        self.assertLess(len(shared_hints.splitlines()), 30)
        self.assertIn("{{BINARY}} permissions grant", shared_hints)
        self.assertIn("{{BINARY}} mcp-config --client <name>", shared_hints)
        for removed in (
            '"mcpServers"',
            "codex mcp add",
            "droid mcp add",
            "qwen mcp add",
            "check_permissions",
            "open -n -g",
            "-a CuaDriver",
        ):
            self.assertNotIn(removed, shared_hints)

    def test_clients_without_an_mcp_config_preset_are_documented(self) -> None:
        # Muse Code and GitHub Copilot CLI have no `mcp-config --client` preset;
        # their snippets moved out of the installer output into the docs.
        docs = self.read("docs/content/docs/cua-driver/guides/connect-your-agent.mdx")

        self.assertIn("Muse Code (macOS, Linux)", docs)
        self.assertIn("$XDG_CONFIG_HOME/muse/settings.json", docs)
        self.assertIn('"mcp_servers"', docs)
        self.assertIn('"transport": "stdio"', docs)
        self.assertIn("MCP servers load at startup", docs)
        self.assertIn("GitHub Copilot CLI", docs)
        self.assertIn("~/.copilot/mcp-config.json", docs)

    def test_permission_docs_use_canonical_capability_manifest_flags(self) -> None:
        docs = self.read("docs/content/docs/cua-driver/guides/permissions.mdx")

        self.assertIn("--capability-manifest", docs)
        self.assertIn("--approve-capability-manifest", docs)
        self.assertNotIn("--session-policy", docs)
        self.assertNotIn("--approve-session-policy", docs)

    def test_agent_sdk_examples_use_implicit_sessions_and_per_call_targets(self) -> None:
        example_dir = REPO_ROOT / "libs/cua-driver/examples/agent-sdks"
        examples = "\n".join(
            path.read_text()
            for path in example_dir.iterdir()
            if path.suffix in {".py", ".ts", ".md"}
        )

        for forbidden in [
            "CUA_CAPTURE_SCOPE",
            "StartSessionInput",
            "CaptureScope",
            "capture_scope",
        ]:
            self.assertNotIn(forbidden, examples)
        self.assertIn("implicit lifecycle session", examples)
        self.assertIn("ActionTarget.DESKTOP", examples)
        self.assertIn("new ActionTarget.Desktop", examples)

    def test_local_macos_signing_uses_an_unambiguous_identity_hash(self) -> None:
        signing = self.read("libs/cua-driver/scripts/_local-signing.sh")

        self.assertIn(
            'security find-identity -p codesigning "$kc"',
            signing,
        )
        self.assertNotIn('security find-identity -v -p codesigning "$kc"', signing)
        self.assertIn('sign_id="$(ensure_local_signing_identity)"', signing)
        self.assertIn(
            'codesign_bounded 20 --force --deep --sign "$sign_id" "$app_stage"',
            signing,
        )
        self.assertNotIn("printf '%s' \"$CUA_LOCAL_SIGN_CN\"; return", signing)

    def test_release_installers_persist_channel_before_binary_swap(self) -> None:
        shell = self.read("libs/cua-driver/scripts/_install-rust.sh")
        hint = shell.index('> "$HOME_DIR/.telemetry_install_channel"')
        self.assertLess(hint, shell.index('ditto "$SRC_APP" "$APP_DEST"'))
        self.assertLess(hint, shell.index('mv -Tf "$TMP_LINK" "$CURRENT_LINK"'))

        powershell = self.read("libs/cua-driver/scripts/install.ps1")
        hint = powershell.index("Set-Content -LiteralPath $telemetryHintPath")
        self.assertLess(hint, powershell.index("Ensure-Junction $CurrentDir    $versionedDir"))

    def test_release_installers_gate_channel_hint_on_effective_consent(self) -> None:
        shell = self.read("libs/cua-driver/scripts/_install-rust.sh")
        self.assertIn(
            "for telemetry_env_name in CUA_DRIVER_RS_TELEMETRY_ENABLED CUA_TELEMETRY_ENABLED",
            shell,
        )
        self.assertIn('[[ "$TELEMETRY_HINT_FROM_ENV" == "0"', shell)
        self.assertIn('"telemetry_enabled"', shell)
        self.assertIn('[[ "$TELEMETRY_HINT_ENABLED" == "1" ]]', shell)

        powershell = self.read("libs/cua-driver/scripts/install.ps1")
        self.assertIn(
            "@('CUA_DRIVER_RS_TELEMETRY_ENABLED', 'CUA_TELEMETRY_ENABLED')",
            powershell,
        )
        self.assertIn("Properties['telemetry_enabled']", powershell)
        self.assertIn("if ($telemetryHintEnabled)", powershell)

    def test_release_and_skill_installers_do_not_depend_on_github_latest(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        self.assertIn("--prerelease", workflow)
        self.assertNotIn("softprops/action-gh-release", workflow)
        self.assertNotIn("bake version into install scripts", workflow.lower())

        skill_installer = self.read(
            "libs/cua-driver/rust/crates/cua-driver/src/skills.rs"
        )
        self.assertIn(
            'const STABLE_RELEASE_TAG_PREFIX: &str = "cua-driver-rs-v"',
            skill_installer,
        )
        self.assertIn(
            'const NIGHTLY_RELEASE_TAG_PREFIX: &str = "nightly-cua-driver-rs-v"',
            skill_installer,
        )
        self.assertIn(
            "releases/download/{tag_prefix}{version}/",
            skill_installer,
        )
        self.assertIn(
            "{STABLE_RELEASE_TAG_PREFIX}{version}-skills.tar.gz",
            skill_installer,
        )
        self.assertIn(
            "raw.githubusercontent.com/trycua/cua/main/"
            "libs/cua-driver/rust/Skills/cua-driver",
            skill_installer,
        )
        self.assertNotIn("releases/latest", skill_installer)

        windows_skill = self.read("libs/cua-driver/rust/Skills/cua-driver/WINDOWS.md")
        self.assertIn("https://cua.ai/driver/install.ps1", windows_skill)
        self.assertNotIn("/releases/latest/download/install.ps1", windows_skill)

    def test_driver_cd_builds_the_exact_tag_with_cross_targets(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        # Every candidate build checks out the tag (or the nightly source ref);
        # there is no dispatch path that retargets an older tag for publication.
        self.assertEqual(
            workflow.count("ref: ${{ inputs.rebuild_sha || inputs.source_ref || github.ref }}"), 6
        )
        self.assertNotIn("inputs.publish", workflow)
        self.assertNotIn("format('refs/tags/cua-driver-rs-v{0}', inputs.version)", workflow)
        self.assertIn(
            "name: Ensure Rust target is installed\n"
            "        working-directory: libs/cua-driver/rust",
            workflow,
        )
        self.assertIn('rustup target add "${{ matrix.target }}"', workflow)
        self.assertIn(
            "rustup target add \\\n"
            "            aarch64-apple-darwin x86_64-apple-darwin",
            workflow,
        )
        self.assertIn('--tag "${{ steps.version.outputs.tag }}"', workflow)
        self.assertIn('--sha "${{ steps.version.outputs.sha }}"', workflow)

    def test_driver_attribution_preflight_gates_candidate_builds(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        preflight = workflow.index("  release-attribution-preflight:")
        linux = workflow.index("  build-linux:", preflight)
        windows = workflow.index("  build-windows:", linux)
        macos = workflow.index("  build-macos-universal:", windows)
        release = workflow.index("  release:", macos)
        preflight_block = workflow[preflight:linux]

        self.assertIn("name: release attribution preflight", preflight_block)
        self.assertIn("ref: ${{ github.workflow_sha }}", preflight_block)
        self.assertIn("path: release-control", preflight_block)
        self.assertIn(
            "python3 release-control/.github/scripts/release_attribution.py collect",
            preflight_block,
        )
        self.assertIn('--repo-root "$GITHUB_WORKSPACE"', preflight_block)
        self.assertIn('--sha "$SHA"', preflight_block)
        self.assertIn(
            "No immutable release candidate requested; skipping attribution preflight.",
            preflight_block,
        )
        for block in (
            workflow[linux:windows],
            workflow[windows:macos],
            workflow[macos:release],
        ):
            self.assertIn("needs: release-attribution-preflight", block)

        # Keep the publication-time guard as defense in depth, and run it with
        # the same release-control tooling as the preflight so both agree.
        self.assertEqual(
            workflow.count(
                "python3 release-control/.github/scripts/release_attribution.py collect"
            ),
            2,
        )
        self.assertNotIn("python3 .github/scripts/release_attribution.py", workflow)
        self.assertEqual(
            workflow.count("--release-metadata-path libs/cua-driver/rust/CHANGELOG.md"),
            2,
        )

    def test_driver_windows_release_signs_every_pe_binary_before_packaging(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        windows = workflow.index("  build-windows:")
        next_job = workflow.index("  verify-windows-node-runtime:", windows)
        block = workflow[windows:next_job]

        self.assertIn("  id-token: write\n", workflow)
        self.assertIn("    environment: cua-driver-release-signing\n", block)
        self.assertIn(
            "azure/login@f5d393ae46f8fde4be8b75f32e3fc50e654ad0ca",
            block,
        )
        self.assertIn(
            "azure/artifact-signing-action@c7ab2a863ab5f9a846ddb8265964877ef296ee82",
            block,
        )
        self.assertIn("${{ vars.AZURE_ARTIFACT_SIGNING_ENDPOINT }}", block)
        self.assertIn("${{ vars.AZURE_ARTIFACT_SIGNING_ACCOUNT_NAME }}", block)
        self.assertIn(
            "${{ vars.AZURE_ARTIFACT_SIGNING_CERTIFICATE_PROFILE_NAME }}",
            block,
        )
        for binary in (
            "cua-driver.exe",
            "cua-cursor-theme.exe",
            "cua-driver-uia.exe",
            "cua_driver_sdk.dll",
            "cua_driver_node_runtime.node",
        ):
            self.assertIn(binary, block)

        login = block.index("- name: Azure login for Artifact Signing")
        helper = block.index("cargo build --locked -p cua-driver-shell-launch")
        self.assertLess(helper, login)
        self.assertIn("$env:REBUILD_TAG -and !(Test-Path crates/cua-driver-shell-launch/Cargo.toml)", block[:helper])
        sign_helper = block.index("- name: Sign shell helper", login)
        verify_helper = block.index("Get-AuthenticodeSignature -FilePath $helper", sign_helper)
        self.assertIn("cua-driver-shell-launch.exe", block[sign_helper:verify_helper])
        embed = block.index('"CUA_DRIVER_SHELL_HELPER=$helper" >> $env:GITHUB_ENV', verify_helper)
        self.assertIn("$signature.Status -ne 'Valid'", block[verify_helper:embed])
        self.assertIn("Cua AI, Inc", block[verify_helper:embed])
        sdk = block.index("-p cua-driver-sdk", embed)
        signing = block.index("- name: Sign Windows binaries", sdk)
        verify = block.index("- name: Verify Authenticode signatures", signing)
        package = block.index("- name: Package", verify)
        self.assertLess(login, signing)
        self.assertLess(signing, verify)
        self.assertLess(verify, package)
        self.assertIn("Get-AuthenticodeSignature", block)
        self.assertIn("$signature.Status -ne 'Valid'", block)
        self.assertIn("Cua AI, Inc", block)
        self.assertNotIn("currently shipped UNSIGNED", block)

    def test_driver_nightly_grants_oidc_to_reusable_signing_workflow(self) -> None:
        workflow = self.read(".github/workflows/nightly-cua-driver.yml")
        self.assertIn("  id-token: write\n", workflow)
        self.assertIn("uses: ./.github/workflows/cd-rust-cua-driver.yml", workflow)

    def test_driver_tag_push_publishes_only_after_automatic_e2e_gate(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        tag_push = (
            "((github.event_name == 'push' && "
            "startsWith(github.ref, 'refs/tags/cua-driver-rs-v')) || "
            "(github.event_name == 'workflow_dispatch' && inputs.rebuild_tag != ''))"
        )

        # No manual publish input or dispatch path exists.
        dispatch = workflow.split("  workflow_dispatch:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertNotIn("publish:", dispatch)
        self.assertNotIn("inputs.publish", workflow)
        self.assertNotIn("publish recovery", workflow.lower())

        # The Release Please tag push calls every canonical hosted E2E suite
        # against the exact tag SHA, after the attribution preflight. Nightly
        # builds call the same suites against their exact source_ref.
        gate_sha = (
            "${{ inputs.channel == 'nightly' && inputs.source_ref || inputs.rebuild_sha || github.sha }}"
        )
        gates = {
            "e2e-linux": ("e2e-rust-linux.yml", f"ref: {gate_sha}"),
            "e2e-windows": ("e2e-rust-windows.yml", f"ref: {gate_sha}"),
            "e2e-macos": ("e2e-rust-macos.yml", f"source_sha: {gate_sha}"),
            "e2e-standalone-browsers": (
                "e2e-rust-standalone-browsers.yml",
                f"ref: {gate_sha}",
            ),
        }
        for job, (called, sha_input) in gates.items():
            block = workflow.split(f"\n  {job}:\n", 1)[1].split("\n\n", 1)[0]
            self.assertIn("    needs: release-attribution-preflight\n", block)
            self.assertIn(f"    if: {tag_push} || inputs.channel == 'nightly'\n", block)
            self.assertIn(f"    uses: ./.github/workflows/{called}\n", block)
            self.assertIn(sha_input, block)
            self.assertIn("      actions: read\n", block)
            self.assertNotIn("secrets", block)
            called_workflow = self.read(f".github/workflows/{called}")
            trigger = called_workflow.split("\npermissions:", 1)[0]
            self.assertIn("  workflow_call:\n", trigger)
            self.assertIn("  workflow_dispatch:\n", trigger)

        # The release job runs on that same tag push only after every build,
        # release check, and E2E gate succeeds (no always() bypass).
        release = workflow.split("\n  release:\n", 1)[1]
        needs, steps = release.split("    steps:\n", 1)
        for job in (
            "build-linux",
            "build-windows",
            "build-macos-universal",
            "verify-windows-node-runtime",
            "verify-release-artifacts",
            "verify-mcp-client-discovery",
            "build-hyprland-plugin-source",
            *gates,
        ):
            self.assertIn(f"      - {job}\n", needs)
        self.assertIn(f"    if: {tag_push}\n", needs)
        self.assertNotIn("always()", needs)
        self.assertIn("ref: ${{ env.RELEASE_REF }}", steps)
        self.assertIn('if [[ "$SHA" != "$CERTIFIED_SHA" ]]; then', steps)

        # E2E evidence shares the run, so release-bound downloads are scoped.
        self.assertIn('pattern: "{cua-driver-rs-*,cua-hyprland-plugin-source}"', steps)
        verify = workflow.split("\n  verify-release-artifacts:\n", 1)[1].split(
            "\n  verify-mcp-client-discovery:\n", 1
        )[0]
        self.assertIn("pattern: cua-driver-rs-*", verify)

        linux = self.read(".github/workflows/e2e-rust-linux.yml")
        self.assertIn('name: "Linux / install-local.sh smoke"', linux)
        self.assertIn("bash libs/cua-driver/scripts/install-local.sh --release", linux)
        self.assertIn("CUA_DRIVER_LOCAL_HOME: ${{ runner.temp }}/cua-driver-local-home", linux)

        windows = self.read(".github/workflows/e2e-rust-windows.yml")
        self.assertIn('name: "Windows / installer and update smoke"', windows)
        self.assertIn("update-apply-windows-e2e.ps1", windows)
        self.assertIn("install-local.ps1 -NoAutoStart -NoPathUpdate", windows)
        self.assertIn('CUA_DRIVER_LOCAL_HOME = Join-Path $env:RUNNER_TEMP', windows)

    def test_driver_release_publishes_checksums_for_python_wheels(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        self.assertIn("name: Generate SHA256 checksums", workflow)
        self.assertIn(
            "shasum -a 256 cua-driver-rs-*.{tar.gz,zip}",
            workflow,
        )
        self.assertIn("} > checksums.txt", workflow)

    def test_driver_release_verifies_archives_before_publish(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        self.assertIn("verify-release-artifacts:", workflow)
        self.assertIn("name: release artifact contract", workflow)
        self.assertIn("verify_cua_driver_release_archives.py", workflow)
        self.assertIn("ref: ${{ github.workflow_sha }}", workflow)
        self.assertIn(
            "    needs:\n"
            "      - staging-gate\n"
            "      - build-linux\n"
            "      - build-windows\n"
            "      - build-macos-universal\n"
            "      - verify-windows-node-runtime\n"
            "      - verify-release-artifacts\n"
            "      - verify-mcp-client-discovery\n"
            "      - build-hyprland-plugin-source\n"
            "      - verify-macos-release-signatures\n"
            "      - verify-windows-release-signatures\n"
            "      - e2e-linux\n",
            workflow,
        )

    def test_full_archive_packaging_requires_repository_license(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        self.assertTrue((REPO_ROOT / "LICENSE.md").is_file())

        job_boundaries = (
            ("build-linux", "build-windows"),
            ("build-windows", "verify-windows-node-runtime"),
            ("build-macos-universal", "build-hyprland-plugin-source"),
        )
        expected_copies = (
            'cp ../../../LICENSE.md "release/${STAGE}/LICENSE"',
            'Copy-Item "../../../LICENSE.md" "release/$stage/LICENSE" -ErrorAction Stop',
            'cp ../../../LICENSE.md "release/${STAGE}/LICENSE"',
        )
        for (job, next_job), expected_copy in zip(job_boundaries, expected_copies):
            with self.subTest(job=job):
                job_block = workflow.split(f"  {job}:\n", 1)[1].split(
                    f"\n  {next_job}:\n", 1
                )[0]
                package_block = job_block.split("      - name: Package\n", 1)[1].split(
                    "\n      - uses: actions/upload-artifact", 1
                )[0]
                self.assertIn(expected_copy, package_block)
                self.assertNotIn("2>/dev/null", package_block)
                self.assertNotIn("|| true", package_block)
                self.assertNotIn("Test-Path", package_block)

    def test_driver_release_blocks_on_packaged_mcp_client_discovery(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        ci_workflow = self.read(
            ".github/workflows/ci-cua-driver-contract-clients.yml"
        )
        compatibility_probe = self.read(
            ".github/scripts/cua-driver-mcp-compat/verify.mjs"
        )
        package = json.loads(
            self.read(
                ".github/scripts/cua-driver-mcp-compat/package.json"
            )
        )
        expected = json.loads(
            self.read(
                ".github/scripts/cua-driver-mcp-compat/expected-tools.json"
            )
        )

        self.assertIn("verify-mcp-client-discovery:", workflow)
        self.assertIn("name: packaged MCP client discovery", workflow)
        self.assertIn("name: cua-driver-rs-linux-x86_64", workflow)
        self.assertIn("-binary.tar.gz", workflow)
        self.assertIn("CUA_DRIVER_BINARY", workflow)
        self.assertIn("npm run verify", workflow)
        self.assertIn("MCP discovery in pinned clients", ci_workflow)
        self.assertIn("Verify discovery without model or account calls", ci_workflow)
        self.assertNotIn("codex.cmd", compatibility_probe)
        self.assertIn(
            'run(process.execPath, [CODEX_SCRIPT, "--version"]',
            compatibility_probe,
        )
        self.assertIn(
            "const child = spawn(\n    process.execPath,\n    [\n      CODEX_SCRIPT,",
            compatibility_probe,
        )
        self.assertEqual(
            package["dependencies"],
            {
                "@anthropic-ai/claude-code": "2.1.322",
                "@modelcontextprotocol/sdk": "1.32.2",
                "@openai/codex": "0.146.1",
            },
        )
        self.assertEqual(
            expected["baseTools"], sorted(expected["baseTools"])
        )
        self.assertEqual(
            len(expected["baseTools"]), len(set(expected["baseTools"]))
        )
        self.assertEqual(len(expected["baseTools"]), 62)
        self.assertEqual(
            expected["outputSchemaCountByPlatform"],
            {"darwin": 34, "linux": 38, "win32": 34},
        )
        self.assertEqual(
            expected["platformTools"],
            {
                "darwin": ["agent_display"],
                "linux": [
                    "mouse_button_down",
                    "mouse_button_up",
                    "mouse_drag",
                    "parallel_mouse_drag",
                ],
                "win32": ["debug_window_info"],
            },
        )

    def test_installer_compatibility_runs_current_installers_on_releases(
        self,
    ) -> None:
        workflow = self.read(
            ".github/workflows/ci-cua-driver-installer-compat.yml"
        )

        self.assertIn("workflow_call:\n", workflow)
        self.assertIn("Installer compatibility summary", workflow)
        self.assertIn("ubuntu-latest, macos-26, windows-latest", workflow)
        # Versions come from the repository the installers download from.
        self.assertIn("RELEASE_REPOSITORY: trycua/cua", workflow)
        self.assertIn("repos/$RELEASE_REPOSITORY/releases?per_page=100", workflow)
        self.assertIn("libs/cua-driver/scripts/install.sh", workflow)
        self.assertIn("libs/cua-driver/scripts/install.ps1", workflow)
        self.assertIn("-NoAutoStart", workflow)
        self.assertIn('CUA_DRIVER_RS_TELEMETRY_ENABLED: "false"', workflow)

        release_metadata = self.read(
            ".github/workflows/ci-release-metadata.yml"
        )
        self.assertIn(
            "uses: ./.github/workflows/ci-cua-driver-installer-compat.yml",
            release_metadata,
        )
        self.assertIn(
            "validate:\n    needs: installer-compatibility",
            release_metadata,
        )
        self.assertIn(
            "needs: installer-compatibility\n    if: always()",
            release_metadata,
        )
        self.assertIn(
            'if [[ "$INSTALLER_CERTIFICATION_RESULT" != "success" ]]',
            release_metadata,
        )

    def test_installer_compatibility_never_cancels_a_superseded_caller(
        self,
    ) -> None:
        # A cancelled call fails the caller's required `validate` check, and
        # a failed duplicate on the same head commit blocks the merge.
        for path in (
            ".github/workflows/ci-cua-driver-installer-compat.yml",
            ".github/workflows/ci-release-metadata.yml",
        ):
            workflow = self.read(path)
            self.assertNotIn("\nconcurrency:", workflow, path)
            self.assertNotIn("cancel-in-progress: true", workflow, path)

    def test_lume_uses_the_same_draft_finalizer(self) -> None:
        workflow = self.read(".github/workflows/cd-swift-lume.yml")

        self.assertIn("github_release.py", workflow)
        self.assertNotIn("softprops/action-gh-release", workflow)
        self.assertNotIn("bake-lume-version", workflow)

    def test_lifecycle_telemetry_runs_outside_foreground_command(self) -> None:
        main = self.read("libs/cua-driver/rust/crates/cua-driver/src/main.rs")
        telemetry = self.read("libs/cua-driver/rust/crates/cua-driver/src/telemetry.rs")

        self.assertNotIn("telemetry::ensure_first_run_registration();", main)
        # One shared main: the lifecycle worker check, and registration in
        # both the finite-command wrapper and the command dispatch.
        self.assertGreaterEqual(main.count("telemetry::run_lifecycle_worker_if_requested()"), 1)
        self.assertGreaterEqual(main.count("telemetry::spawn_first_run_registration_worker()"), 2)
        self.assertIn("CUA_DRIVER_LIFECYCLE_TELEMETRY_WORKER", telemetry)
        self.assertIn(".stdin(Stdio::null())", telemetry)
        self.assertIn(".stdout(Stdio::null())", telemetry)
        self.assertIn(".stderr(Stdio::null())", telemetry)

    def test_released_linux_smoke_follows_publication_and_installs_xkbcommon(self) -> None:
        workflow = self.read(".github/workflows/ci-distro-compat-cua-driver.yml")

        self.assertIn("--retry 5 --retry-delay 2 --retry-all-errors", workflow)
        self.assertNotIn("for attempt in $(seq 1 90)", workflow)
        self.assertNotIn("release asset was still unavailable after 15 minutes", workflow)
        self.assertEqual(workflow.count("libxkbcommon0"), 4)
        self.assertEqual(workflow.count('libxkbcommon"'), 2)


if __name__ == "__main__":
    unittest.main()
