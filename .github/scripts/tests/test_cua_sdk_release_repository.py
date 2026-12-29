"""The cua SDK / cua-spacesd / Cua Spaces release workflows run the same on
trycua/cua and on trycua/cua-staging.

Staging must build, sign what it can, and publish GitHub prereleases from its
own repository, while never reaching PyPI, npm or real registry names, and
trycua/cua must keep failing closed on missing signing secrets.
"""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
RELEASE_WORKFLOWS = ("cd-cua-sdk.yml", "cd-cua-spacesd.yml", "cd-cua-spaces.yml")
CANONICAL = "github.repository == 'trycua/cua'"


def text(name: str) -> str:
    return (WORKFLOWS / name).read_text()


def workflow(name: str) -> dict:
    return yaml.safe_load(text(name))


def steps(name: str, job: str) -> list[dict]:
    return workflow(name)["jobs"][job]["steps"]


def step(name: str, job: str, title: str) -> dict:
    matches = [s for s in steps(name, job) if s.get("name", "").startswith(title)]
    assert len(matches) == 1, f"{name}:{job}: {title!r} matched {len(matches)} steps"
    return matches[0]


@pytest.mark.parametrize("name", RELEASE_WORKFLOWS)
def test_release_urls_derive_from_the_repository(name: str) -> None:
    source = text(name)
    # No release URL, feed or identity is pinned to trycua/cua.
    assert "github.com/trycua/cua/" not in source
    assert "--repo trycua/cua" not in source
    assert CANONICAL in source


@pytest.mark.parametrize("name", ("cd-cua-sdk.yml", "cd-cua-spaces.yml"))
def test_published_installers_are_stamped_with_the_repository(name: str) -> None:
    source = text(name)
    assert 'stamp_installers.py --repo "$GITHUB_REPOSITORY"' in source
    assert "scripts/install/install.sh" not in source.split("stamp_installers.py", 1)[1]
    assert "stamped/install.sh stamped/install.ps1" in source


@pytest.mark.parametrize("name", ("cd-cua-sdk.yml", "cd-cua-spaces.yml"))
def test_the_cli_is_built_against_this_repository(name: str) -> None:
    assert workflow(name)["env"]["CUA_RELEASE_REPOSITORY"] == "${{ github.repository }}"


def test_spaces_signing_fails_closed_only_on_trycua_cua() -> None:
    wf = workflow("cd-cua-spaces.yml")
    assert wf["env"]["REQUIRE_SIGNING"] == (
        "${{ github.repository == 'trycua/cua' && (startsWith(github.ref, 'refs/tags/') "
        "|| (github.event_name == 'workflow_dispatch' && inputs.rebuild_tag != '')) }}"
    )
    gate = step("cd-cua-spaces.yml", "build-macos", "Signing configuration")["run"]
    assert 'elif [ "$REQUIRE_SIGNING" = true ]; then' in gate
    assert "refusing to publish an unsigned Cua Spaces release" in gate
    # One build step: ad-hoc signed ("-") unless the Apple secrets are all set.
    build = step("cd-cua-spaces.yml", "build-macos", "Build and sign Cua Spaces.app")
    assert "if" not in build
    assert build["env"]["SIGNED"] == "${{ steps.signing.outputs.apple }}"
    assert 'identity="-"' in build["run"]
    assert '[ "$SIGNED" = true ] && identity="Developer ID Application:' in build["run"]
    assert not [k for k in build["env"] if k.startswith("APPLE_")]
    notarize = step("cd-cua-spaces.yml", "build-macos", "Notarize and staple the app")
    assert notarize["if"] == "steps.signing.outputs.apple == 'true'"
    windows = step("cd-cua-spaces.yml", "build-linux-windows", "Signing configuration")["run"]
    assert 'elif [ "$REQUIRE_SIGNING" = true ]; then' in windows
    verify = step("cd-cua-spaces.yml", "build-linux-windows", "Verify Authenticode")["run"]
    assert "$env:REQUIRE_SIGNING -eq 'true'" in verify


def test_spaces_releases_macos_only_for_now() -> None:
    jobs = workflow("cd-cua-spaces.yml")["jobs"]
    # The Tauri Linux/Windows job is kept but off unless explicitly enabled.
    assert jobs["build-linux-windows"]["if"] == "vars.CUA_SPACES_LINUX_WINDOWS == 'true'"
    # The SwiftUI app builds on every release; only an Electron dry run skips it.
    # A release without macOS (a Windows or Linux patch) skips it too.
    assert jobs["build-macos"]["if"] == (
        "(github.event_name != 'workflow_dispatch' || !inputs.electron_dry_run) "
        "&& needs.electron-plan.outputs.macos == 'true'"
    )
    # Publishing runs with the Tauri job skipped, never after it failed.
    gate = jobs["installer-manifest"]["if"]
    assert "!cancelled()" in gate
    assert "needs.build-macos.result == 'success'" in gate
    assert "needs.build-linux-windows.result == 'skipped'" in gate
    assert "startsWith(github.ref, 'refs/tags/cua-spaces-v')" in gate
    # latest.json (the Tauri feed) only when Linux/Windows artifacts exist.
    sign = step("cd-cua-spaces.yml", "installer-manifest", "Sign, checksum and build release-artifacts.json")["run"]
    assert 'if [ "$TAURI" = success ]; then' in sign
    assert "cosign sign-blob" in sign and "checksums.txt" in sign


def test_spaces_electron_builds_only_for_prereleases_and_dry_runs() -> None:
    wf = workflow("cd-cua-spaces.yml")
    jobs = wf["jobs"]
    dispatch = wf.get("on", wf.get(True))["workflow_dispatch"]["inputs"]
    assert dispatch["electron_dry_run"]["default"] is False
    plan = step("cd-cua-spaces.yml", "electron-plan", "Plan")["run"]
    assert 'beta=false; [[ "$VERSION" == *-* ]] && beta=true' in plan
    assert '[ "$DRY_RUN" != true ]' in plan and "refs/tags/cua-spaces-v*" in plan
    assert jobs["electron-mac"]["if"] == "needs.electron-plan.outputs.build == 'true'"
    # Windows and Linux build for every release tag, stable included.
    # (a partial release builds only the platforms it changed).
    assert jobs["electron-native"]["if"] == "needs.electron-plan.outputs.desktop == 'true'"
    for name, platform in (("electron-windows", "windows"), ("electron-linux", "linux")):
        want = f"needs.electron-plan.outputs.desktop == 'true' && needs.electron-plan.outputs.{platform} == 'true'"
        assert jobs[name]["if"] == want, name
    publish_gate = jobs["electron-publish"]["if"]
    assert "needs.electron-plan.outputs.publish_electron == 'true'" in publish_gate
    assert "(needs.electron-plan.outputs.windows != 'true' || needs.electron-windows.result == 'success')" in publish_gate
    assert "(needs.electron-plan.outputs.linux != 'true' || needs.electron-linux.result == 'success')" in publish_gate
    mac = "\n".join(s.get("run", "") for s in steps("cd-cua-spaces.yml", "electron-mac"))
    # Signed with the Developer ID identity of a keychain the job imports
    # (electron-builder's own CSC_LINK keychain fails on macos-26).
    assert "security import" in mac and "set-key-partition-list" in mac
    assert 'CSC_NAME="$SIGNING_NAME" CSC_KEYCHAIN="$SIGNING_KEYCHAIN"' in mac and 'APPLE_TEAM_ID="$TEAM_ID"' in mac
    assert "CSC_LINK" not in mac
    assert mac.index("security import") < mac.index("pnpm dist:mac") < mac.index("security delete-keychain")
    # The disk images are signed, notarized and stapled after electron-builder,
    # their feed entries made again, and then checked like the SwiftUI app's.
    assert mac.index("pnpm dist:mac") < mac.index("/notarize.sh") < mac.index("xcrun stapler staple")
    assert mac.index("xcrun stapler staple") < mac.index("refresh-update-info.mjs") < mac.index("spctl -a -vv -t install")
    windows = "\n".join(s.get("run", "") for s in steps("cd-cua-spaces.yml", "electron-windows-pkg"))
    assert 'AZURE_SIGNING_ENDPOINT="$ENDPOINT"' in windows
    assert jobs["electron-windows-pkg"]["environment"] == "cua-driver-release-signing"
    for name in ("electron-mac", "electron-windows-pkg"):
        sign = step("cd-cua-spaces.yml", name, "Signing configuration")["run"]
        assert 'elif [ "$REQUIRE_SIGNING" = true ]; then' in sign, name
    # The release waits for the Electron installers; the feed goes up after it is published.
    gate = jobs["installer-manifest"]["if"]
    assert "needs.electron-plan.outputs.publish_electron != 'true' || needs.electron-publish.result == 'success'" in gate
    names = [s.get("name") for s in steps("cd-cua-spaces.yml", "installer-manifest")]
    assert names.index("Publish the release") < names.index("Upload the Electron feed to cua-spaces-latest")
    publish = step("cd-cua-spaces.yml", "electron-publish", "Upload the installers and ready the feed")["run"]
    assert "--prerelease" in publish


def test_spaces_sparkle_cutover_is_off_and_guarded() -> None:
    wf = workflow("cd-cua-spaces.yml")
    dispatch = wf.get("on", wf.get(True))["workflow_dispatch"]["inputs"]
    assert dispatch["sparkle_electron"]["default"] is False
    plan = step("cd-cua-spaces.yml", "electron-plan", "Plan")
    assert plan["env"]["SPARKLE_VERSION"] == "${{ vars.CUA_SPACES_SPARKLE_ELECTRON_VERSION }}"
    assert "^export const STABLE_FEED = true;" in plan["run"]
    # Exactly one of the two jobs makes the release's Sparkle item.
    swift = step("cd-cua-spaces.yml", "build-macos", "Sparkle appcast")
    assert "needs.electron-plan.outputs.cutover != 'true'" in swift["if"]
    electron = step("cd-cua-spaces.yml", "electron-mac", "Sparkle appcast (cutover")
    assert electron["if"] == "needs.electron-plan.outputs.cutover == 'true'"
    assert "make-appcast.sh --electron" in electron["run"]
    # Today the switch is off in the code the cutover checks.
    updater = (ROOT / "apps/cua-spaces-desktop/src/updater.ts").read_text()
    assert "export const STABLE_FEED = false;" in updater


def test_spaces_prereleases_never_become_latest_or_move_canonical_feeds() -> None:
    publish = step("cd-cua-spaces.yml", "installer-manifest", "Publish the release")["run"]
    assert "--latest=false" in publish and "--prerelease" in publish
    assert "UNSIGNED" in publish
    feeds = step("cd-cua-spaces.yml", "installer-manifest", "Update the rolling feeds")
    assert feeds["if"] == "needs.electron-plan.outputs.prerelease != 'true' || github.repository != 'trycua/cua'"


def test_sdk_registries_publish_only_from_trycua_cua() -> None:
    wf = workflow("cd-cua-sdk.yml")
    assert wf["env"]["CANONICAL"] == "${{ github.repository == 'trycua/cua' }}"
    # PyPI uploads happen only in pypi-promote.yml; staging may use TestPyPI.
    assert "twine upload" not in step("cd-cua-sdk.yml", "publish", "Check the cua wheels")["run"]
    testpypi = step("cd-cua-sdk.yml", "publish", "Upload to TestPyPI")
    assert testpypi["if"] == "env.CANONICAL != 'true'"
    assert "--repository-url https://test.pypi.org/legacy/" in testpypi["run"]
    npm = step("cd-cua-sdk.yml", "publish", "Publish npm packages")["run"]
    assert "flags+=(--dry-run)" in npm
    assert "flags+=(--tag next)" in npm
    assert npm.count('npm publish "') == 2
    assert all('"${flags[@]}"' in line for line in npm.splitlines() if 'npm publish "' in line)


def test_sdk_signing_fails_closed_only_on_trycua_cua() -> None:
    native = workflow("cd-cua-sdk.yml")["jobs"]["native"]
    assert native["env"]["REQUIRE_SIGNING"] == (
        "${{ needs.version.outputs.publish == 'true' && github.repository == 'trycua/cua' }}"
    )
    mac = step("cd-cua-sdk.yml", "native", "Developer ID sign and notarize")["run"]
    assert 'if [ "$REQUIRE_SIGNING" = true ]; then' in mac
    win = step("cd-cua-sdk.yml", "native", "Verify Authenticode")["run"]
    assert "$env:REQUIRE_SIGNING -eq 'true'" in win


def test_spacesd_signing_fails_closed_only_on_trycua_cua() -> None:
    mac = workflow("cd-cua-spacesd.yml")["jobs"]["macos"]
    assert mac["env"]["REQUIRE_SIGNING"] == (
        "${{ needs.version.outputs.publish == 'true' && github.repository == 'trycua/cua' }}"
    )
    gate = step("cd-cua-spacesd.yml", "windows", "Require Authenticode")
    assert CANONICAL in gate["if"]


def test_driver_packages_publish_only_from_trycua_cua() -> None:
    source = text("cd-py-cua-driver.yml")
    assert workflow("cd-py-cua-driver.yml")["env"]["CANONICAL"] == "${{ github.repository == 'trycua/cua' }}"
    assert source.count("--access public --dry-run") == 2
    # PyPI: only pypi-promote.yml uploads (test_pypi_promote.py).
    assert "twine upload" not in source


@pytest.mark.parametrize("name", ("cd-image-linux.yml", "cd-image-omarchy.yml", "cd-image-macos.yml"))
def test_images_never_push_off_trycua_cua(name: str) -> None:
    assert 'if [ "$publish" = true ] && [ "$GITHUB_REPOSITORY" != trycua/cua ]; then' in text(name)


def test_docker_hub_pushes_only_from_trycua_cua() -> None:
    wf = workflow("docker-reusable-publish.yml")
    build = wf["jobs"]["build-and-push"]["steps"]
    pushes = [s for s in build if s.get("with", {}).get("push") is True]
    assert len(pushes) == 2
    assert all(CANONICAL in s["if"] for s in pushes)
    merge = [j for n, j in wf["jobs"].items() if n != "build-and-push"]
    assert all(CANONICAL in j["if"] for j in merge)


RELEASE_CONFIG = ROOT / "apps/cua-spaces/scripts/release-config.py"


def release_config(tmp_path: Path, version: str, repo: str) -> tuple[int, dict | None, str]:
    out = tmp_path / "conf.json"
    result = subprocess.run(
        [sys.executable, str(RELEASE_CONFIG), "--version", version, "--repo", repo, "--out", str(out)],
        capture_output=True,
        text=True,
    )
    return result.returncode, json.loads(out.read_text()) if out.exists() else None, result.stderr


def test_release_config_points_the_updater_at_the_building_repository(tmp_path: Path) -> None:
    code, conf, err = release_config(tmp_path, "0.2.0-staging.1", "trycua/cua-staging")
    assert code == 0, err
    assert conf["plugins"]["updater"]["endpoints"] == [
        "https://github.com/trycua/cua-staging/releases/download/cua-spaces-latest/latest.json"
    ]
    base = json.loads((ROOT / "apps/cua-spaces/src-tauri/tauri.conf.json").read_text())
    assert conf["plugins"]["updater"]["pubkey"] == base["plugins"]["updater"]["pubkey"]
    assert conf["bundle"]["externalBin"] == ["binaries/cua"]
    assert conf["version"] == "0.2.0-staging.1"
    assert conf["bundle"]["windows"]["wix"]["version"] == "0.2.0"


def test_release_config_requires_a_stable_tag_to_match_the_app_version(tmp_path: Path) -> None:
    base = json.loads((ROOT / "apps/cua-spaces/src-tauri/tauri.conf.json").read_text())
    code, conf, err = release_config(tmp_path, base["version"], "trycua/cua")
    assert code == 0, err
    assert conf["plugins"]["updater"]["endpoints"] == base["plugins"]["updater"]["endpoints"]
    assert "wix" not in conf["bundle"].get("windows", {})
    code, _, err = release_config(tmp_path / "x", "99.0.0", "trycua/cua")
    assert code == 1 and "does not match" in err
    for bad_version, bad_repo in (("1.2", "trycua/cua"), ("1.2.3", "trycua"), ("1.2.3", "a/b'c")):
        assert release_config(tmp_path, bad_version, bad_repo)[0] == 1


def test_spacesd_releases_never_become_latest() -> None:
    # Only cua-spaces is the repository Latest; a stable cua-spacesd release
    # took it on 5 Nov 2026.
    publish = step("cd-cua-spacesd.yml", "release", "Upload to the GitHub release")["run"]
    assert "FLAGS=(--draft=false --latest=false)" in publish


@pytest.mark.parametrize(
    ("ref", "version", "dry_run", "ok"),
    [
        ("refs/tags/cua-spacesd-v1.2.3", "", "", True),
        ("refs/tags/cua-spacesd-v1.2.3", "1.2.3", "false", True),
        ("refs/tags/cua-spacesd-v1.2.3", "1.2.3", "true", True),
        ("refs/tags/cua-spacesd-v1.2.2", "1.2.3", "false", False),
        ("refs/heads/main", "1.2.3", "true", True),
        ("refs/heads/main", "1.2.3", "false", False),
    ],
)
def test_spacesd_publishes_only_at_its_tag(
    tmp_path: Path, ref: str, version: str, dry_run: str, ok: bool
) -> None:
    # fetch_static_spacesd.sh pins the Sigstore identity to the release tag;
    # assets signed by a run on a branch or another tag would be refused by
    # every consumer.
    output = tmp_path / "output"
    result = subprocess.run(
        ["bash", "-c", workflow("cd-cua-spacesd.yml")["jobs"]["version"]["steps"][0]["run"]],
        env={
            "PATH": "/usr/bin:/bin",
            "GITHUB_REF": ref,
            "GITHUB_SHA": "0" * 40,
            "GITHUB_OUTPUT": str(output),
            "INPUT_VERSION": version,
            "INPUT_DRY_RUN": dry_run,
            "CANONICAL": "true",
        },
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) is ok, result.stdout + result.stderr
    if ok:
        publish = "false" if dry_run == "true" else "true"
        lines = output.read_text().splitlines()
        assert f"publish={publish}" in lines
        assert "version=1.2.3" in lines
    else:
        assert "must run at its tag" in result.stdout


def test_spacesd_workflow_dispatch_at_tag_honors_event_and_requires_version(
    tmp_path: Path,
) -> None:
    run = workflow("cd-cua-spacesd.yml")["jobs"]["version"]["steps"][0]["run"]
    base_env = {
        "PATH": "/usr/bin:/bin",
        "GITHUB_EVENT_NAME": "workflow_dispatch",
        "GITHUB_REF": "refs/tags/cua-spacesd-v1.2.3",
        "GITHUB_SHA": "0" * 40,
        "CANONICAL": "true",
    }

    missing_out = tmp_path / "missing"
    missing = subprocess.run(
        ["bash", "-c", run],
        env={**base_env, "GITHUB_OUTPUT": str(missing_out), "INPUT_VERSION": "", "INPUT_DRY_RUN": "true"},
        capture_output=True,
        text=True,
    )
    assert missing.returncode != 0
    assert "requires a version" in missing.stdout
    assert not missing_out.exists() or missing_out.read_text() == ""

    dry_out = tmp_path / "dry"
    dry = subprocess.run(
        ["bash", "-c", run],
        env={
            **base_env,
            "GITHUB_REF": "refs/tags/cua-spacesd-v1.2.2",
            "GITHUB_OUTPUT": str(dry_out),
            "INPUT_VERSION": "1.2.3",
            "INPUT_DRY_RUN": "true",
        },
        capture_output=True,
        text=True,
    )
    assert dry.returncode == 0, dry.stdout + dry.stderr
    dry_lines = dry_out.read_text().splitlines()
    assert "version=1.2.3" in dry_lines
    assert "publish=false" in dry_lines


def test_sdk_publish_sparse_checkout_does_not_wipe_the_workspace():
    # A sparse re-checkout into the workspace removed scripts/install and the
    # downloaded release-artifacts.json, so "Update the rolling installer
    # manifest" failed on stamp_installers.py in every release 7-10 Nov 2026.
    steps = workflow("cd-cua-sdk.yml")["jobs"]["publish"]["steps"]
    names = [s.get("name", "") for s in steps]
    feed = names.index("Update the rolling installer manifest (cua-install-latest)")
    for step in steps[:feed]:
        with_ = step.get("with") or {}
        if str(step.get("uses", "")).startswith("actions/checkout") and "sparse-checkout" in with_:
            assert with_.get("path"), "sparse checkout before the installer feed must use its own path"
    run = next(s["run"] for s in steps if s.get("name") == "Keep Latest on Cua Spaces")
    assert "latest-guard/.github/scripts/pin_latest_release.py" in run


def test_driver_installer_bump_pr_queue_has_no_delete_branch():
    # `gh pr merge --delete-branch` is refused when the merge queue is on, so
    # the post-publish installer bump failed five times in a row.
    run = text("cd-rust-cua-driver.yml")
    assert "--auto --squash --delete-branch" not in run
    assert 'gh pr merge "$PR_URL" --auto --squash' in run
