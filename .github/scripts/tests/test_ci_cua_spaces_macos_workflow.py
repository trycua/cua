"""The SwiftUI app's CI builds the Rust library once and checks it in parallel.

`ci-cua-spaces-macos.yml` used to be one 60 minute job: compile
libcua_spaces_ffi, then run every Swift check one after the other, behind a
`core` job it waited for. It is now `ffi` (build once, or take main's compiled
library) plus three jobs that download the library and run side by side. These
tests keep the split honest: every check still runs, none compiles the library
again, and none waits for `core`.
"""

import os
from pathlib import Path
import re
import subprocess
import sys

import pytest
import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import ci_gate_scope as scope


ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = yaml.safe_load((ROOT / ".github/workflows/ci-cua-spaces-macos.yml").read_text())
JOBS = WORKFLOW["jobs"]
SWIFT_JOBS = ("swift-tests", "bindings", "app-bundle")
ARTIFACT = "cua-spaces-ffi-dylib"

# Every check the single SwiftUI job ran, and the job that now runs it.
CHECKS = {
    "libs/spaces-app-swift/scripts/test.sh": "swift-tests",
    "libs/spaces-notch-swift/scripts/test.sh": "swift-tests",
    "scripts/test.sh\n": "swift-tests",
    "scripts/tests/install-local-test.sh": "swift-tests",
    "--filter BridgeContractTests": "swift-tests",
    "npx vitest run src/bridge/__tests__/contract.test.ts": "swift-tests",
    "generate-bindings.mjs --check --skip-build": "bindings",
    "pnpm native -- --skip-build --check-bindings": "bindings",
    "scripts/build-app.sh release": "app-bundle",
    "scripts/appcast-dry-run.sh": "app-bundle",
    "xcodebuild test": "app-bundle",
}


def run_text(job: str) -> str:
    return "\n".join(step.get("run", "") + "\n" for step in JOBS[job].get("steps", []))


def uses(job: str) -> list[str]:
    return [step["uses"] for step in JOBS[job].get("steps", []) if "uses" in step]


def test_every_swift_check_still_runs_in_exactly_one_job():
    for needle, owner in CHECKS.items():
        holders = [name for name in JOBS if needle in run_text(name)]
        assert holders == [owner], f"{needle!r} runs in {holders}, expected [{owner!r}]"


def test_the_library_is_compiled_once_and_downloaded_by_the_rest():
    # The build is the spaces-rust-slice action's (restore main's library or
    # build it); no other job compiles it.
    builders = [n for n in JOBS if "cargo build" in run_text(n) and "cua-spaces-ffi" in run_text(n)]
    assert builders == []
    assert [n for n in JOBS if "./.github/actions/spaces-rust-slice" in uses(n)] == ["ffi"]
    for name in SWIFT_JOBS:
        job = JOBS[name]
        needs = [job["needs"]] if isinstance(job["needs"], str) else job["needs"]
        # Downloads the library from `ffi`; `changes` (the packaging-path filter) and `quick` (the shared
        # stage and its scope decision) are the only other jobs it may wait for.
        assert "ffi" in needs and set(needs) <= {"ffi", "changes", "quick"}, name
        download = [s for s in job["steps"] if str(s.get("uses", "")).startswith("actions/download-artifact")]
        assert len(download) == 1 and download[0]["with"]["name"] == ARTIFACT, name
        assert download[0]["with"]["path"] == "libs/cua/target/release", name
    upload = [s for s in JOBS["ffi"]["steps"] if str(s.get("uses", "")).startswith("actions/upload-artifact")]
    assert len(upload) == 1 and upload[0]["with"]["name"] == ARTIFACT
    assert upload[0]["with"]["if-no-files-found"] == "error"


def test_the_swift_checks_do_not_wait_for_core():
    # `core` is a 4 minute Linux job; waiting for it put 4 minutes in front of
    # the 60 minute macOS path. It still runs, and ci-gate still waits for it.
    assert "core" in JOBS
    for name in ("ffi", *SWIFT_JOBS):
        assert "core" not in str(JOBS[name].get("needs", "")), name


def test_release_please_pull_requests_still_skip_the_macos_jobs():
    # `swift` used to inherit core's skip through `needs`; `ffi` carries it now
    # and the rest are skipped with it.
    assert "release-please--branches--" in JOBS["ffi"]["if"]
    assert "release-please--branches--" in JOBS["core"]["if"]


# Read the real fixture inputs, excluding the fake build, Lume and Swift scripts
# which the test writes under FAKE_REPO itself.
SCRIPTS = "apps/cua-spaces-macos/scripts/"
INSTALL_TEST = SCRIPTS + "tests/install-local-test.sh"
FIXTURE = (ROOT / INSTALL_TEST).read_text()
EXTERNAL = {
    "libs/cua-driver/scripts/_local-signing.sh",
    "apps/cua-spaces-web/scripts/build-core-wasm.mjs",
    "apps/cua-spaces/rust-toolchain.toml",
}
INSTALL_INPUTS = {
    INSTALL_TEST, ".github/workflows/ci-cua-spaces-macos.yml",
    *re.findall(r'"\$REPO_ROOT/([^"]+)"', FIXTURE),
    *(SCRIPTS + p for p in re.findall(r'"\$SCRIPTS_DIR/([^".][^"]*)"', FIXTURE)),
}


def test_installer_inputs_reach_the_workflow_and_the_swift_step():
    cfg, graph = scope.load_map(), scope.load_graph()
    for path in INSTALL_INPUTS:
        assert (ROOT / path).is_file()
        for event in ("pull_request", "push"):
            assert scope.matches(path, WORKFLOW[True][event]["paths"]), path
        assert "ci-cua-spaces-macos.yml" not in scope.scope([path], cfg, graph)[1], path
    for output in ("install_local", "installer_only"):
        assert JOBS["changes"]["outputs"][output] == "${{ steps.scope.outputs." + output + " }}"
    assert "changes" in JOBS["swift-tests"]["needs"]
    step = next(s for s in JOBS["swift-tests"]["steps"] if s.get("run") == "scripts/tests/install-local-test.sh")
    assert step["if"] == "needs.changes.outputs.install_local != 'false'"


def test_external_inputs_use_the_same_runner_without_starting_app_builds():
    assert EXTERNAL <= INSTALL_INPUTS
    for job in ("core", "ffi"):
        assert "changes" in JOBS[job]["needs"]
        assert "needs.changes.outputs.installer_only != 'true'" in JOBS[job]["if"]
    for job in ("bindings", "app-bundle"):
        assert "needs.ffi.result == 'success'" in JOBS[job]["if"]
    swift = JOBS["swift-tests"]
    assert "needs.ffi.result == 'success' || needs.changes.outputs.installer_only == 'true'" in swift["if"]
    assert "release-please--branches--" in swift["if"]
    for step in swift["steps"]:
        if step.get("uses", "").startswith("actions/checkout@") or step.get("run") == "scripts/tests/install-local-test.sh":
            continue
        assert "needs.ffi.result == 'success'" in step["if"]


def run_scope(tmp_path, event, new, old=None, base=None):
    """Run the workflow shell against two real Git trees without network access."""
    def git(*args, data=""):
        return subprocess.check_output(["git", *args], cwd=tmp_path, text=True, input=data).strip()

    git("init", "--bare", "--quiet")
    git("config", "user.name", "Test")
    git("config", "user.email", "test@example.com")
    git("config", "uploadpack.allowfilter", "true")
    git("remote", "add", "origin", ".")
    blob = git("hash-object", "-w", "--stdin", data="fixture")
    if old:
        git("update-index", "--add", "--cacheinfo", f"100644,{blob},{old}")
    before = git("commit-tree", git("write-tree"), "-m", "before")
    git("read-tree", "--empty")
    git("update-index", "--add", "--cacheinfo", f"100644,{blob},{new}")
    git("update-ref", "HEAD", git("commit-tree", git("write-tree"), "-p", before, "-m", "after"))
    script = next(s["run"] for s in JOBS["changes"]["steps"] if s.get("id") == "scope")
    output = tmp_path / "output"
    env = {**os.environ, "BASE": before if base is None else base, "GITHUB_EVENT_NAME": event,
           "GITHUB_OUTPUT": str(output), "GITHUB_STEP_SUMMARY": str(tmp_path / "summary")}
    subprocess.run(["bash", "-ec", script], cwd=tmp_path, env=env, check=True)
    return dict(line.split("=") for line in output.read_text().splitlines())


@pytest.mark.parametrize("path", sorted(INSTALL_INPUTS))
def test_each_installer_input_enables_the_test(tmp_path, path):
    outputs = run_scope(tmp_path, "pull_request", path)
    assert outputs["install_local"] == "true"
    assert outputs["installer_only"] == ("true" if path in EXTERNAL else "false")


@pytest.mark.parametrize(("event", "path", "packaging"), [
    ("pull_request", "apps/cua-spaces-macos/Sources/View.swift", "false"),
    ("pull_request", "libs/cua/crates/cua-home/src/lib.rs", "false"),
    ("pull_request", "apps/cua-spaces-macos/Package.swift", "true"),
    ("pull_request", SCRIPTS + "build-app.sh", "true"),
    ("push", "libs/cua/crates/cua-spaces-ffi/src/lib.rs", "true"),
    ("merge_group", "libs/spaces-app-swift/Sources/View.swift", "true"),
])
def test_unrelated_changes_skip_only_the_installer(tmp_path, event, path, packaging):
    assert run_scope(tmp_path, event, path) == {
        "install_local": "false", "installer_only": "false", "packaging": packaging,
    }


def test_renaming_an_installer_away_still_runs_both_checks(tmp_path):
    assert run_scope(tmp_path, "pull_request", "elsewhere.sh", old=INSTALL_TEST) == {
        "install_local": "true", "installer_only": "false", "packaging": "true",
    }


def test_mixed_external_and_app_change_runs_both(tmp_path):
    outputs = run_scope(tmp_path, "push", "libs/cua-driver/scripts/_local-signing.sh", old=SCRIPTS + "build-app.sh")
    assert outputs == {"install_local": "true", "installer_only": "false", "packaging": "true"}


@pytest.mark.parametrize(("event", "base"), [("workflow_dispatch", ""), ("push", "0" * 40), ("pull_request", "a" * 40)])
def test_no_comparison_keeps_full_coverage(tmp_path, event, base):
    assert run_scope(tmp_path, event, "elsewhere.sh", base=base) == {
        "install_local": "true", "installer_only": "false", "packaging": "true",
    }
