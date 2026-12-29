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

    def run_sdk_version_step(
        self, metadata: str, *, manual: bool = False, artifacts: str = "",
        tag: str = "cua-driver-rs-v0.23.2", release_status: int = 0,
        input_version: str = "0.23.2", release_error: str = "release not found",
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
    [ "$TEST_RELEASE_STATUS" = 0 ] || echo "$TEST_RELEASE_ERROR" >&2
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
                    "TEST_RELEASE_ERROR": release_error,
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

    def test_sdk_publish_fails_when_the_release_cannot_be_read(self) -> None:
        for manual in (False, True):
            with self.subTest(manual=manual):
                result, outputs = self.run_sdk_version_step(
                    "", manual=manual, release_status=1, release_error="HTTP 502: Bad Gateway",
                )
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("HTTP 502", result.stderr)
                self.assertNotIn("should_publish", outputs)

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

    def test_release_please_owns_driver_and_lume(self) -> None:
        config = self.read("release-please-config.json")
        workflow = self.read(".github/workflows/release-please.yml")

        self.assertIn('"component": "cua-driver-rs"', config)
        self.assertIn('"component": "lume"', config)
        self.assertIn('--force-with-lease="refs/heads/$BRANCH:$REMOTE_HEAD"', workflow)
        self.assertNotIn("git push --force ", workflow)

    def test_driver_breaking_changes_remain_pre_major(self) -> None:
        config = json.loads(self.read("release-please-config.json"))
        driver = config["packages"]["libs/cua-driver"]

        self.assertTrue(driver["bump-minor-pre-major"])
        self.assertNotIn("bump-minor-pre-major", config["packages"]["libs/lume"])

    def test_required_release_metadata_check_runs_for_every_pull_request(self) -> None:
        workflow = self.read(".github/workflows/ci-release-metadata.yml")

        trigger = workflow.split("permissions:", 1)[0]
        self.assertNotIn("    paths:", trigger)
        self.assertIn("--require-release", workflow)

    def test_legacy_release_routes_exclude_driver_and_lume(self) -> None:
        workflow = self.read(".github/workflows/release-bump-version.yml")
        self.assertNotIn("          - cua-driver-rs\n", workflow)
        self.assertNotIn("          - lume\n", workflow)
        self.assertNotIn("gh api -X DELETE", workflow)

        for path in (
            ".github/workflows/release-on-merge.yml",
            ".github/workflows/ci-release-reminder.yml",
            ".github/workflows/release-unreleased-digest.yml",
        ):
            legacy = self.read(path)
            self.assertNotIn('="cua-driver-rs"', legacy, path)
            self.assertNotIn('SERVICE_TAG_DIR["lume"]', legacy, path)

    def test_distro_compat_does_not_run_for_unreleased_source_changes(self) -> None:
        workflow = self.read(".github/workflows/ci-distro-compat-cua-driver.yml")

        self.assertNotIn('      - "libs/cua-driver/rust/**"', workflow)
        self.assertIn("    types: [published]", workflow)
        self.assertNotIn('      - "cua-driver-rs-v*"', workflow)

    def test_expensive_rust_workflows_do_not_watch_the_entire_tree(self) -> None:
        for relative_path in (
            ".github/workflows/ci-nix-linux.yml",
            ".github/workflows/ci-rust-linux.yml",
            ".github/workflows/ci-rust-windows.yml",
        ):
            workflow = self.read(relative_path)
            self.assertNotIn('      - "libs/cua-driver/rust/**"', workflow, relative_path)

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

    def test_agent_sdk_examples_use_implicit_sessions_and_per_call_targets(self) -> None:
        example_dir = REPO_ROOT / "libs/cua-driver/examples/agent-sdks"
        examples = "\n".join(
            path.read_text()
            for path in example_dir.iterdir()
            if path.suffix in {".py", ".ts", ".md"}
        )

        self.assertNotIn("StartSessionInput", examples)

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

    def test_driver_cd_builds_the_exact_tag_with_cross_targets(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        # Every candidate build checks out the tag (or the nightly source ref);
        # there is no dispatch path that retargets an older tag for publication.
        self.assertEqual(
            workflow.count("ref: ${{ inputs.rebuild_sha || inputs.source_ref || github.ref }}"), 7
        )
        self.assertNotIn("inputs.publish", workflow)
        self.assertNotIn("format('refs/tags/cua-driver-rs-v{0}', inputs.version)", workflow)
        self.assertIn('--tag "${{ steps.version.outputs.tag }}"', workflow)
        self.assertIn('--sha "${{ steps.version.outputs.sha }}"', workflow)

    def test_driver_attribution_preflight_gates_candidate_builds(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")

        preflight = workflow.index("  release-attribution-preflight:")
        linux = workflow.index("  build-linux:", preflight)
        windows = workflow.index("  build-windows:", linux)
        macos_arch = workflow.index("  build-macos-arch:", windows)
        macos = workflow.index("  build-macos-universal:", macos_arch)
        plugin = workflow.index("  build-hyprland-plugin-source:", macos)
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
        for block in (
            workflow[linux:windows],
            workflow[windows:macos_arch],
            workflow[macos_arch:macos],
        ):
            self.assertIn("needs: release-attribution-preflight", block)
        self.assertIn(
            "needs: [release-attribution-preflight, build-macos-arch]",
            workflow[macos:plugin],
        )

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
            "cua-driver-uia.exe",
            "cua_driver_sdk.dll",
            "cua_driver_node_runtime.node",
        ):
            self.assertIn(binary, block)

        login = block.index("- name: Azure login for Artifact Signing")
        signing = block.index("- name: Sign Windows binaries", login)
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

    def test_driver_release_is_independent_of_cloud_staging(self) -> None:
        workflow = self.read(".github/workflows/cd-rust-cua-driver.yml")
        for marker in (
            "trycua/cloud",
            "repositories: cloud",
            "staging-smoke",
            "staging-gate",
            "staging_smoke.sh",
            "STAGING_",
        ):
            self.assertNotIn(marker, workflow)
        # A separate status listener could still rerun CD after it completes.
        for path in (REPO_ROOT / ".github/workflows").glob("*.y*ml"):
            self.assertNotIn("staging-smoke/cua-driver", path.read_text(), path.name)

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

        # Only a verified preflight skips desktop E2E for a stable release.
        # Otherwise every lane targets the tag SHA or the nightly source_ref.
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
            dependencies = (
                "[release-attribution-preflight, build-linux, build-windows, build-browser-tests]"
                if job == "e2e-standalone-browsers" else "release-attribution-preflight"
            )
            self.assertIn(f"    needs: {dependencies}\n", block)
            self.assertIn(f"    if: ({tag_push} && needs.release-attribution-preflight.outputs.certified != 'true') "
                          "|| inputs.channel == 'nightly'\n", block)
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
        ):
            self.assertIn(f"      - {job}\n", needs)
        self.assertIn(f"      {tag_push} &&\n", needs)
        self.assertNotIn("always()", needs)
        self.assertIn("ref: ${{ env.RELEASE_REF }}", steps)
        self.assertIn('if [[ "$SHA" != "$CERTIFIED_SHA" ]]; then', steps)

        # E2E evidence shares the run, so release-bound downloads are scoped.
        self.assertIn('pattern: "{cua-driver-rs-*,cua-hyprland-plugin-source}"', steps)
        verify = workflow.split("\n  verify-release-artifacts:\n", 1)[1].split(
            "\n  verify-mcp-client-discovery:\n", 1
        )[0]
        self.assertIn('pattern: "{cua-driver-rs-*,cua-hyprland-plugin-source}"', verify)
        for job in gates:
            self.assertIn(job, verify.split("    steps:", 1)[0])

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
        expected = json.loads(
            self.read(
                ".github/scripts/cua-driver-mcp-compat/expected-tools.json"
            )
        )

        self.assertEqual(
            expected["baseTools"], sorted(expected["baseTools"])
        )
        self.assertEqual(
            len(expected["baseTools"]), len(set(expected["baseTools"]))
        )
        self.assertEqual(
            expected["packedTools"], ["apps", "browser", "computer"]
        )

    def test_installer_compatibility_runs_current_installers_on_releases(
        self,
    ) -> None:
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

if __name__ == "__main__":
    unittest.main()
