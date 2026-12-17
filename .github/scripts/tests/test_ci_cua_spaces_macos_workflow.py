"""The SwiftUI app's CI builds the Rust library once and checks it in parallel.

`ci-cua-spaces-macos.yml` used to be one 60 minute job: compile
libcua_spaces_ffi, then run every Swift check one after the other, behind a
`core` job it waited for. It is now `ffi` (build once, or take main's compiled
library) plus three jobs that download the library and run side by side. These
tests keep the split honest: every check still runs, none compiles the library
again, and none waits for `core`.
"""

from pathlib import Path

import yaml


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

