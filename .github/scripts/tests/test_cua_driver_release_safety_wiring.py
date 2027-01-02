"""Release-safety wiring for Cua Driver (#4109).

0.28.3 was published with an unsigned macOS app and then baked into the
canonical installers, breaking every fresh macOS install. These tests pin the
gates that make that sequence impossible:

1. a run that can publish must notarize, and says so before building;
2. the release job cannot start until the exact candidate archives pass the
   macOS and Windows signature verification jobs;
3. the installer bake runs only after the published assets pass signature
   verification and the canonical installers install them on every platform;
4. an intentional desktop skip can propagate only through explicit success
   checks on every direct prerequisite, including the installer bake.
"""

from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess

import pytest
import yaml


REPO_ROOT = Path(__file__).resolve().parents[3]
CD = REPO_ROOT / ".github/workflows/cd-rust-cua-driver.yml"
SIGNATURES = REPO_ROOT / ".github/workflows/cua-driver-release-signatures.yml"
SELF_TEST = REPO_ROOT / ".github/workflows/ci-cua-driver-release-signatures.yml"
# Publishing happens only on the Release Please tag push, or on a workflow_dispatch
# from main that rebuilds an existing stable tag (rebuild_tag); there is no publish input.
TAG_PUSH = (
    "((github.event_name == 'push' && startsWith(github.ref, 'refs/tags/cua-driver-rs-v')) "
    "|| (github.event_name == 'workflow_dispatch' && inputs.rebuild_tag != ''))"
)
DO_NOTARIZE = "${{ " + TAG_PUSH + " || inputs.notarize == true }}"
CAN_PUBLISH = "${{ " + TAG_PUSH + " }}"
E2E_GATES = {"e2e-linux", "e2e-windows", "e2e-macos", "e2e-standalone-browsers"}
E2E_GATE_IF = f"({TAG_PUSH} && needs.release-attribution-preflight.outputs.certified != 'true') || inputs.channel == 'nightly'"
SIGNATURE_GATES = {"verify-macos-release-signatures", "verify-windows-release-signatures"}


def load(path: Path) -> dict:
    return yaml.safe_load(path.read_text(encoding="utf-8"))


@pytest.fixture(scope="module")
def cd() -> dict:
    return load(CD)


def needs(job: dict) -> set[str]:
    value = job.get("needs", [])
    return {value} if isinstance(value, str) else set(value)


def require_all_success(job: dict, *conditions: str) -> str:
    """A skipped ancestor suppresses implicit success(). Pin every direct result instead."""
    required = job["needs"]
    if isinstance(required, str):
        required = [required]
    checks = [f"needs.{dep}.result == 'success'" for dep in required]
    return " && ".join(["!cancelled()", "!failure()", *conditions, *checks])


def step(job: dict, name: str) -> dict:
    matches = [entry for entry in job["steps"] if entry.get("name") == name]
    assert len(matches) == 1, f"expected one step named {name!r}"
    return matches[0]


def publishing_jobs(workflow: dict) -> list[str]:
    """Jobs that upload a release or move the public installers."""
    names = []
    for name, job in workflow["jobs"].items():
        text = yaml.safe_dump(job)
        if "github_release.py" in text or "update_cua_driver_installer_version.py" in text:
            names.append(name)
    return names


def ancestors(workflow: dict, name: str) -> set[str]:
    seen: set[str] = set()
    pending = list(needs(workflow["jobs"][name]))
    while pending:
        current = pending.pop()
        if current not in seen:
            seen.add(current)
            pending.extend(needs(workflow["jobs"][current]))
    return seen


def test_macos_build_notarizes_every_tag_build(cd: dict) -> None:
    build = cd["jobs"]["build-macos-universal"]
    assert build["env"]["DO_NOTARIZE"] == DO_NOTARIZE
    first = build["steps"][0]
    assert first["name"] == "Assert notarization for publishable builds"
    assert first["env"]["CAN_PUBLISH"] == CAN_PUBLISH
    assert '"$RELEASE_REF" == refs/tags/cua-driver-rs-v* && "$DO_NOTARIZE" != "true"' in first["run"]
    assert '"$CAN_PUBLISH" == "true" && "$DO_NOTARIZE" != "true"' in first["run"]
    # Signing and notarization steps are all keyed on the same switch.
    for name in (
        "Import code-signing certificate",
        "Codesign bare universal binary (hardened runtime)",
        "Codesign + notarize CuaDriver.app and notarize the bare binaries",
    ):
        assert step(build, name)["if"] == "env.DO_NOTARIZE == 'true'"


def bare_files_per_variant(script: str) -> set[str]:
    """Files named by the `for FILE in ...` loop that stages the bare submission."""
    return set(re.search(r"for FILE in ([^;$\"]+); do", script).group(1).split())


def test_every_bare_binary_is_notarized_and_never_modified_afterwards(cd: dict) -> None:
    """0.92.0 signed the files outside CuaDriver.app but never notarized them."""
    build = cd["jobs"]["build-macos-universal"]
    sign = step(build, "Codesign bare universal binary (hardened runtime)")
    notarize = step(build, "Codesign + notarize CuaDriver.app and notarize the bare binaries")
    package = step(build, "Package")
    script = notarize["run"]

    # The submitted set is the signed set and the packaged set, per variant.
    shipped = {"cua-driver", "libcua_driver_sdk.dylib", "cua_driver_node_runtime.node"}
    assert bare_files_per_variant(script) == shipped
    assert set(re.findall(r'--sign "\$IDENTITY" "release/\$\{VARIANT\}/([^"]+)"', sign["run"])) == shipped
    assert set(re.findall(r"cp release/universal/(\S+)", package["run"])) == shipped
    archived = re.search(r'-C "release/\$\{VARIANT\}" (.+) \\\n', package["run"]).group(1)
    assert set(archived.split()) == shipped
    for text in (sign["run"], script, package["run"]):
        assert "for VARIANT in universal arm64 x86_64; do" in text

    # All four submissions are waited for, and each must say Accepted.
    assert "SUBMISSIONS=(universal.app arm64.app x86_64.app bare)" in script
    assert "release/notarize-bare release/CuaDriver-bare.zip" in script
    assert 'notarytool submit "release/CuaDriver-${SUBMISSION}.zip"' in script
    assert "status: Accepted" in script
    assert 'codesign -vvv -R="notarized" --check-notarization "$FILE"' in script

    # Nothing changes a bare file between its submission and the upload.
    steps = build["steps"]
    assert steps.index(sign) < steps.index(notarize) < steps.index(package)
    after_submit = script.split("notarytool submit", 1)[1]
    later = [entry.get("run", "") for entry in steps[steps.index(notarize) + 1:]]
    for text in (after_submit, *later):
        code = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
        assert not re.search(
            r"--sign\b|--force\b|--remove-signature|\b(strip|lipo|install_name_tool|vtool|bitcode_strip)\b",
            code,
        )
    assert "sign_and_stage_app" not in after_submit


@pytest.mark.parametrize(
    ("bare_log", "submit_status", "unnotarized", "passes"),
    [
        ("  status: Accepted", 0, "", True),
        ("  status: Invalid", 0, "", False),  # notarytool can exit 0 here
        ("Current status: In Progress...", 0, "", False),
        ("  status: Accepted", 1, "", False),
        ("  status: Accepted", 0, "release/arm64/libcua_driver_sdk.dylib", False),
    ],
)
def test_notarization_step_fails_closed(
    cd: dict, tmp_path: Path, bare_log: str, submit_status: int, unnotarized: str, passes: bool
) -> None:
    """Run the submission half of the step with fake Apple tools."""
    build = cd["jobs"]["build-macos-universal"]
    script = step(build, "Codesign + notarize CuaDriver.app and notarize the bare binaries")["run"]
    script = "set -o pipefail\n" + script[script.index("BARE_FILES=()"):]
    script = script.replace("/usr/bin/ditto", "ditto")
    for variant in ("universal", "arm64", "x86_64"):
        folder = tmp_path / "release" / variant
        folder.mkdir(parents=True)
        for name in ("cua-driver", "libcua_driver_sdk.dylib", "cua_driver_node_runtime.node"):
            (folder / name).write_text(f"{variant}/{name}")
    tools = """
ditto() { find release/notarize-bare -type f | sort > "${@: -1}"; cp "${@: -1}" submitted.txt; }
xcrun() {
  case "$1 $2 $3" in
    "notarytool submit release/CuaDriver-bare.zip") echo "$BARE_LOG"; return "$SUBMIT_STATUS" ;;
    "notarytool submit "*) echo "  status: Accepted" ;;
  esac
}
spctl() { :; }
sleep() { :; }
codesign() { [ "${@: -1}" != "$UNNOTARIZED" ]; }
"""
    result = subprocess.run(
        ["bash", "-ec", tools + script],
        cwd=tmp_path,
        env={
            "PATH": "/usr/bin:/bin",
            "BARE_LOG": bare_log,
            "SUBMIT_STATUS": str(submit_status),
            "UNNOTARIZED": unnotarized,
            "APPLE_ID": "x", "TEAM_ID": "x", "APP_SPECIFIC_PASSWORD": "x",
        },
        capture_output=True,
        text=True,
    )
    assert (result.returncode == 0) == passes, result.stdout + result.stderr
    assert len((tmp_path / "submitted.txt").read_text().splitlines()) == 9
    if unnotarized:
        assert f"{unnotarized} is not notarized" in result.stdout


def test_publishing_without_notarization_fails_before_any_build(cd: dict) -> None:
    preflight = cd["jobs"]["release-attribution-preflight"]
    guard = preflight["steps"][0]
    assert guard["name"] == "Refuse to publish without macOS notarization"
    assert guard["env"] == {"CAN_PUBLISH": CAN_PUBLISH, "DO_NOTARIZE": DO_NOTARIZE}
    assert "exit 1" in guard["run"]
    for name in ("build-linux", "build-windows", "build-macos-arch", "build-macos-universal"):
        assert "release-attribution-preflight" in needs(cd["jobs"][name])


def test_macos_arch_builds_feed_only_the_universal_packager(cd: dict) -> None:
    jobs = cd["jobs"]
    build = jobs["build-macos-arch"]
    universal = jobs["build-macos-universal"]
    assert build["runs-on"] == universal["runs-on"] == "macos-26"
    assert needs(build) == {"release-attribution-preflight"}
    assert build["strategy"]["fail-fast"] is False
    assert build["strategy"].get("max-parallel", 2) >= 2
    targets = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}
    assert build["strategy"]["matrix"] == {
        "include": [{"arch": arch, "target": target} for arch, target in targets.items()]
    }
    for job in (build, universal):
        assert "if" not in job
        assert not job.get("continue-on-error")
        checkout = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        assert checkout["with"]["ref"] == "${{ inputs.rebuild_sha || inputs.source_ref || github.ref }}"
    assert step(build, "Stage nightly artifact version")["if"] == "inputs.channel == 'nightly'"
    assert build["env"]["MACOSX_DEPLOYMENT_TARGET"] == "13.0"
    assert "--release --target ${{ matrix.target }}" in step(build, "Build (release)")["run"]
    assert '--target "${{ matrix.target }}"' in step(build, "Build Electron-compatible Node runtime")["run"]

    upload, = [s["with"] for s in build["steps"] if s.get("uses", "").startswith("actions/upload-artifact@")]
    assert upload["retention-days"] == 1
    assert upload["if-no-files-found"] == "error"
    # The release and archive verification jobs download every cua-driver-rs-* artifact.
    assert not upload["name"].startswith("cua-driver-rs-")
    binaries = {
        "cua-driver",
        "cua-launch-helper",
        "libcua_driver_sdk.dylib",
        "cua_driver_node_runtime.node",
    }
    root = "libs/cua-driver/rust/target/${{ matrix.target }}/release"
    assert set(upload["path"].splitlines()) == {f"{root}/{binary}" for binary in binaries}

    assert universal["name"] == "darwin-universal"
    assert needs(universal) == {"release-attribution-preflight", "build-macos-arch"}
    lipo = step(universal, "Create universal binary (lipo)")
    before_lipo = universal["steps"][:universal["steps"].index(lipo)]
    downloads = {
        s["with"]["name"]: s["with"]["path"]
        for s in before_lipo if s.get("uses", "").startswith("actions/download-artifact@")
    }
    assert len(downloads) == 2
    for arch, target in targets.items():
        name = upload["name"].replace("${{ matrix.arch }}", arch)
        assert downloads[name] == root.replace("${{ matrix.target }}", target)
    assert (
        'chmod +x "$ARM64" "$X86" "$HELPER_ARM64" "$HELPER_X86"'
        in lipo["run"].split("lipo -create")[0]
    )
    for binary in binaries:
        assert f"-output release/universal/{binary}" in lipo["run"]
    sign = step(universal, "Codesign + notarize CuaDriver.app and notarize the bare binaries")["run"]
    helper_sign = sign.index("--identifier com.trycua.driver.launch-helper")
    app_sign = sign.index("--entitlements scripts/CuaDriver.entitlements")
    assert helper_sign < app_sign
    helper_block = sign[:app_sign]
    assert "--options runtime,library" in helper_block
    assert "--entitlements" not in helper_block
    for job in ("verify-release-artifacts", "verify-macos-release-signatures", "release"):
        assert "build-macos-universal" in needs(jobs[job])


def test_every_publishing_path_is_a_notarized_path(cd: dict) -> None:
    """The release job's trigger must imply CAN_PUBLISH, which implies DO_NOTARIZE via the guard."""
    release = cd["jobs"]["release"]
    assert release["if"] == require_all_success(release, TAG_PUSH)
    dispatch = cd[True]["workflow_dispatch"]["inputs"]
    assert "publish" not in dispatch
    assert "inputs.publish" not in CD.read_text(encoding="utf-8")
    guard = release["steps"][0]
    assert guard["name"] == "Refuse to publish unverified or unnotarized artifacts"
    assert guard["env"]["DO_NOTARIZE"] == DO_NOTARIZE
    assert guard["env"]["MACOS_SIGNATURES"] == "${{ needs.verify-macos-release-signatures.result }}"
    assert guard["env"]["WINDOWS_SIGNATURES"] == "${{ needs.verify-windows-release-signatures.result }}"
    assert '"$DO_NOTARIZE" != "true"' in guard["run"]


def test_signature_jobs_verify_exact_candidate_archives(cd: dict) -> None:
    macos = cd["jobs"]["verify-macos-release-signatures"]
    windows = cd["jobs"]["verify-windows-release-signatures"]
    for job in (macos, windows):
        assert job["uses"] == "./.github/workflows/cua-driver-release-signatures.yml"
        assert job["with"]["source"] == "artifacts"
        assert job["with"]["version"] == "${{ needs.release-attribution-preflight.outputs.version }}"
        assert "expect_macos" not in job["with"] and "expect_windows" not in job["with"]
        # Candidate archives must carry signed (#4168), notarized bare binaries.
        assert "legacy_bare_binaries" not in job["with"]
    assert needs(macos) == {"release-attribution-preflight", "build-macos-universal"}
    assert needs(windows) == {"release-attribution-preflight", "build-windows"}
    assert macos["with"]["verify_macos"] is True and macos["with"]["verify_windows"] is False
    assert windows["with"]["verify_macos"] is False and windows["with"]["verify_windows"] is True
    # The macOS gate runs for exactly the builds that notarize.
    assert "${{ " + macos["if"] + " }}" == DO_NOTARIZE
    assert "if" not in windows


def test_release_depends_directly_on_driver_builds_and_verification(cd: dict) -> None:
    release = cd["jobs"]["release"]
    assert needs(release) == SIGNATURE_GATES | {
        "build-linux",
        "build-windows",
        "build-macos-universal",
        "verify-release-artifacts",
        "verify-windows-node-runtime",
        "verify-mcp-client-discovery",
        "build-hyprland-plugin-source",
    }
    for prerequisite in needs(release):
        assert not cd["jobs"][prerequisite].get("continue-on-error"), prerequisite
    assert E2E_GATES <= needs(cd["jobs"]["verify-release-artifacts"])
    assert E2E_GATES <= ancestors(cd, "release")
    for gate in E2E_GATES:
        assert cd["jobs"][gate]["if"] == E2E_GATE_IF
    assert not release.get("continue-on-error")
    publish = step(release, "Publish the verified Release Please draft")
    assert release["steps"].index(step(release, "Refuse to publish unverified or unnotarized artifacts")) < release["steps"].index(publish)
    assert release["outputs"]["version"] == "${{ steps.version.outputs.version }}"


def test_release_checks_the_downloaded_bytes_against_the_verified_archives(cd: dict) -> None:
    verify = cd["jobs"]["verify-release-artifacts"]
    assert verify["outputs"]["digest"] == "${{ steps.verify.outputs.digest }}"
    archive = step(verify, "Verify installer-facing archive contract")
    assert archive["id"] == "verify"
    digest = "${{ hashFiles('artifacts/**') }}"
    assert archive["env"]["CANDIDATE_DIGEST"] == digest

    release = cd["jobs"]["release"]
    check = step(release, "Require the same candidate bytes that passed archive verification")
    assert check["env"] == {
        "VERIFIED": "${{ needs.verify-release-artifacts.outputs.digest }}",
        "DOWNLOADED": digest,
    }
    assert "if" not in check and not check.get("continue-on-error")
    steps = release["steps"]
    assert steps.index(step(release, "Download candidate release artifacts")) < steps.index(check)
    assert steps.index(check) < steps.index(step(release, "Stage release files"))
    for verified, downloaded, success in [
        ("", "", False),
        ("a" * 40, "a" * 40, False),
        ("a" * 64, "b" * 64, False),
        ("b" * 64, "b" * 64, True),
    ]:
        result = subprocess.run(
            ["bash", "-euc", check["run"]],
            env={"VERIFIED": verified, "DOWNLOADED": downloaded},
            capture_output=True,
        )
        assert (result.returncode == 0) == success, (verified, downloaded)


def test_required_archive_job_checks_both_paths_before_downloading(cd: dict) -> None:
    job = cd["jobs"]["verify-release-artifacts"]
    builds = {"build-linux", "build-windows", "build-macos-universal", "release-attribution-preflight"}
    assert needs(job) == builds | E2E_GATES | {"build-browser-tests", "build-hyprland-plugin-source"}
    assert job["if"].startswith("!cancelled() && !failure() && ")
    for build in builds:
        assert f"needs.{build}.result == 'success'" in job["if"]
    assert "||" not in job["if"] and not job.get("continue-on-error")
    guard = job["steps"][0]
    assert guard["name"] == "Require complete desktop evidence"
    assert not guard.get("if") and not guard.get("continue-on-error")
    assert guard["env"] == {
        "CAN_PUBLISH": CAN_PUBLISH,
        "CERTIFIED": "${{ needs.release-attribution-preflight.outputs.certified }}",
        "CHANNEL": "${{ inputs.channel }}",
        "JOBS": "${{ toJSON(needs) }}",
    }
    assert "verify_cua_driver_release_archives.py" in job["steps"][-1]["run"]


@pytest.mark.parametrize("publish,channel,certified,expected", [
    ("true", "", "true", "skipped"),
    ("true", "", "false", "success"),
    ("true", "", "", "success"),
    ("true", "", "unknown", "success"),
    ("false", "nightly", "true", "success"),
    ("false", "nightly", "", "success"),
    ("false", "", "", "skipped"),
    ("true", "nightly", "true", "success"),
    ("", "", "true", None),
])
def test_every_desktop_job_must_match_the_evidence(cd, publish, channel, certified, expected):
    script = step(cd["jobs"]["verify-release-artifacts"], "Require complete desktop evidence")["run"]
    results = {name: {"result": expected} for name in E2E_GATES | {"build-browser-tests"}}

    def passes(jobs):
        return subprocess.run(["bash", "-c", script], env={
            "CAN_PUBLISH": publish, "CHANNEL": channel, "CERTIFIED": certified, "JOBS": json.dumps(jobs),
        }, capture_output=True).returncode == 0

    if expected is None:
        for status in ("skipped", "success"):
            assert not passes({name: {"result": status} for name in results})
        return
    assert passes(results)
    for name in results:
        assert not passes({k: v for k, v in results.items() if k != name})
        for bad in {"success", "failure", "cancelled", "skipped"} - {expected}:
            assert not passes({**results, name: {"result": bad}}), (name, bad)


def test_browser_shards_wait_for_both_shipping_drivers_and_matching_tests(cd: dict) -> None:
    jobs = cd["jobs"]
    tests, browser = jobs["build-browser-tests"], jobs["e2e-standalone-browsers"]
    assert needs(tests) == {"release-attribution-preflight"}
    assert tests["if"] == browser["if"] == E2E_GATE_IF
    assert tests["strategy"]["matrix"] == {"platform": ["linux", "windows"]}
    assert tests["uses"] == "./.github/workflows/e2e-rust-standalone-browser-build.yml"
    assert tests["with"] == {
        "ref": browser["with"]["ref"], "platform": "${{ matrix.platform }}", "driver_from_cd": True,
    }
    assert browser["with"]["from_cd"] is True
    assert needs(browser) == {"release-attribution-preflight", "build-linux", "build-windows", "build-browser-tests"}
    assert "build-browser-tests" in ancestors(cd, "release")
    for platform, suffix in (("linux", ""), ("windows", ".exe")):
        job = jobs[f"build-{platform}"]
        checkout = next(s for s in job["steps"] if s.get("id") == "source")
        assert checkout["uses"].startswith("actions/checkout@")
        assert checkout["with"]["ref"] == "${{ inputs.rebuild_sha || inputs.source_ref || github.ref }}"
        share = step(job, "Share browser driver")
        assert share["if"] == f"matrix.arch == 'x86_64' && ({E2E_GATE_IF})"
        assert share["uses"].startswith("actions/upload-artifact@")
        assert share["with"] == {
            "name": f"browser-driver-{platform}-" + "${{ steps.source.outputs.commit }}",
            "path": "libs/cua-driver/rust/target/${{ matrix.target }}/release/cua-driver" + suffix,
            "if-no-files-found": "error", "retention-days": 1, "overwrite": True,
        }
        if platform == "windows":
            assert job["steps"].index(step(job, "Verify Authenticode signatures")) < job["steps"].index(share)
        else:
            features = "--features cua-driver/portal-input,cua-driver/portal-capture "
            assert features in step(job, "Build (release)")["run"]


def test_installer_bake_needs_post_publication_verification(cd: dict) -> None:
    jobs = cd["jobs"]
    signatures = jobs["verify-published-signatures"]
    installers = jobs["verify-published-installers"]
    bake = jobs["advance-installer-version"]

    assert signatures["uses"] == "./.github/workflows/cua-driver-release-signatures.yml"
    assert signatures["with"] == {"version": "${{ needs.release.outputs.version }}", "source": "release"}
    assert installers["uses"] == "./.github/workflows/ci-cua-driver-installer-compat.yml"
    assert installers["with"] == {"versions": "${{ needs.release.outputs.version }}"}
    for job in (signatures, installers):
        assert needs(job) == {"release"}
        assert job["if"] == require_all_success(job)

    assert needs(bake) == {"release", "verify-published-signatures", "verify-published-installers"}
    assert bake["if"] == require_all_success(bake)
    advance = step(bake, "Advance public installer version through a pull request")
    assert advance["env"]["VERSION"] == "${{ needs.release.outputs.version }}"
    assert "--withdrawn-path \"$UPDATE_ROOT/.github/release-state/cua-driver-rs-withdrawn-versions\"" in advance["run"]
    assert "validate_release_versions.py" in advance["run"]


def test_only_the_gated_bake_job_moves_the_public_installers(cd: dict) -> None:
    assert sorted(publishing_jobs(cd)) == ["advance-installer-version", "release"]
    release_text = yaml.safe_dump(cd["jobs"]["release"])
    assert "--state-path" not in release_text
    assert "refs/heads/main" not in release_text
    staged = step(cd["jobs"]["release"], "Stage release files")["run"]
    assert "--withdrawn-path release-control/.github/release-state/cua-driver-rs-withdrawn-versions" in staged
    assert {
        "verify-macos-release-signatures",
        "verify-windows-release-signatures",
        "verify-published-signatures",
        "verify-published-installers",
    } <= ancestors(cd, "advance-installer-version")


def test_no_gate_is_bypassed_when_desktop_jobs_are_intentionally_skipped(cd: dict) -> None:
    jobs = cd["jobs"]
    for name in SIGNATURE_GATES:
        assert not re.search(r"(always|failure|cancelled|success)\(\)", jobs[name].get("if", ""))
    for name in ("release", "verify-published-signatures", "verify-published-installers", "advance-installer-version"):
        job = jobs[name]
        assert "verify-release-artifacts" in ancestors(cd, name)
        assert not job.get("continue-on-error")
        conditions = [TAG_PUSH] if name == "release" else []
        assert job["if"] == require_all_success(job, *conditions), name


def test_signature_workflow_checks_what_the_operating_systems_check() -> None:
    workflow = load(SIGNATURES)
    trigger = workflow[True]["workflow_call"]["inputs"]  # PyYAML parses `on` as True
    assert set(trigger) == {
        "version",
        "source",
        "release_repository",
        "verify_macos",
        "verify_windows",
        "expect_macos",
        "expect_windows",
        "legacy_bare_binaries",
    }
    # Published releases default to this repository (the release pipeline).
    assert trigger["release_repository"]["default"] == ""
    assert trigger["expect_macos"]["default"] == "pass"
    assert trigger["expect_windows"]["default"] == "pass"
    assert trigger["legacy_bare_binaries"]["default"] is False
    assert workflow["permissions"] == {"contents": "read"}

    macos = workflow["jobs"]["macos"]
    windows = workflow["jobs"]["windows"]
    assert macos["runs-on"].startswith("macos-")
    assert windows["runs-on"].startswith("windows-")
    macos_verify = step(macos, "Verify macOS signatures, notarization, and stapling")["run"]
    assert "verify_cua_driver_release_signatures.py macos" in macos_verify
    assert "--team-id YCK386LBJ7" in macos_verify
    windows_verify = step(windows, "Verify Windows Authenticode signatures")["run"]
    assert "verify_cua_driver_release_signatures.py windows" in windows_verify
    assert '--signer "Cua AI, Inc."' in windows_verify
    assert (
        'if [[ "$LEGACY_BARE_BINARIES" == "true" ]]; then\n'
        "  OPTIONS+=(--legacy-bare-binaries)\n"
        "fi"
    ) in macos_verify
    for run, options in ((macos_verify, "OPTIONS"), (windows_verify, "ANNOTATE")):
        # GitHub runs `bash -e`; the status must be captured, not aborted on.
        assert '${%s[@]+"${%s[@]}"} || STATUS=$?' % (options, options) in run
        assert run.index("STATUS=0") < run.index("|| STATUS=$?")
        assert "expect_verification_result.sh \"$EXPECT\" \"$STATUS\"" in run


def test_signature_team_matches_the_pinned_signing_team() -> None:
    cd_text = CD.read_text(encoding="utf-8")
    pinned = re.search(r"test \"\$TEAM_ID\" = '([A-Z0-9]{10})'", cd_text).group(1)
    assert pinned == "YCK386LBJ7"
    assert f"--team-id {pinned}" in SIGNATURES.read_text(encoding="utf-8")
    script = (REPO_ROOT / ".github/scripts/verify_cua_driver_release_signatures.py").read_text()
    assert f'RELEASE_TEAM_ID = "{pinned}"' in script


def test_self_test_proves_the_gate_in_both_directions() -> None:
    workflow = load(SELF_TEST)
    jobs = workflow["jobs"]
    # The fixture releases live on trycua/cua, including when a fork runs this.
    # 0.28.2 predates the signed Node runtime (#4168): it passes only in
    # legacy mode, and the strict gate must reject its real archives.
    assert jobs["signed-release"]["with"] == {
        "version": "0.28.2",
        "source": "release",
        "release_repository": "trycua/cua",
        "legacy_bare_binaries": True,
    }
    assert jobs["unsigned-node-runtime"]["with"] == {
        "version": "0.28.2",
        "source": "release",
        "release_repository": "trycua/cua",
        "verify_windows": False,
        "expect_macos": "fail",
    }
    # 0.92.0 is fully signed, but its bare binaries were never notarized.
    unnotarized = {
        "version": "0.92.0",
        "source": "release",
        "release_repository": "trycua/cua",
        "verify_windows": False,
    }
    assert jobs["unnotarized-binaries-legacy"]["with"] == {**unnotarized, "legacy_bare_binaries": True}
    assert jobs["unnotarized-binaries"]["with"] == {**unnotarized, "expect_macos": "fail"}
    assert jobs["unsigned-release"]["with"] == {
        "version": "0.28.3",
        "source": "release",
        "release_repository": "trycua/cua",
        "expect_macos": "fail",
        "expect_windows": "pass",
    }
    withdrawn = (REPO_ROOT / ".github/release-state/cua-driver-rs-withdrawn-versions").read_text()
    assert re.search(r"^0\.28\.3 #", withdrawn, re.MULTILINE)
