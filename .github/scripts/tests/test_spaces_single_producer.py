# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Main produces SwiftUI slices once per tree. Electron macOS builds on demand."""

from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[3]
WF = ROOT / ".github/workflows"


def load(name):
    return yaml.safe_load((WF / name).read_text())


BUILD = load("cd-cua-spaces-build.yml")
SLICE = load("ci-cua-spaces-rust-slice.yml")
NATIVES = load("cd-cua-spaces-natives-main.yml")


def test_only_swiftui_has_a_macos_producer_on_main():
    assert "workflow_call" in SLICE[True] and "push" not in SLICE[True]
    assert "concurrency" not in SLICE
    jobs = BUILD["jobs"]
    assert jobs["slice"]["uses"] == "./.github/workflows/ci-cua-spaces-rust-slice.yml"
    assert "plan" in jobs["slice"]["needs"]
    assert "needs.plan.outputs.skip != 'true'" in jobs["slice"]["if"]
    assert "natives-mac" not in jobs
    assert not any("cd-cua-spaces-natives-main" in j.get("uses", "") for j in jobs.values())
    # A change to the manual helper must not invalidate a nightly or trigger main.
    helper = ".github/workflows/cd-cua-spaces-natives-main.yml"
    assert helper not in BUILD[True]["push"]["paths"]
    assert helper not in (ROOT / ".github/scripts/spaces_inputs_tree.sh").read_text()
    targets = jobs["electron-native"]["strategy"]["matrix"]["include"]
    assert {row["label"] for row in targets} == {"win32-x64", "win32-arm64", "linux-x64", "linux-arm64"}


def test_electron_dry_runs_and_the_manual_warmup_build_their_own_natives():
    assert set(NATIVES[True]) == {"workflow_dispatch"}
    jobs = load("cd-cua-spaces.yml")["jobs"]
    mac = jobs["electron-native-mac"]
    assert mac["if"] == "needs.electron-plan.outputs.build == 'true'"
    assert "electron-native-mac" in jobs["electron-mac"]["needs"]
    for job in (NATIVES["jobs"]["electron-native"], mac):
        assert {(t["label"], t["target"]) for t in job["strategy"]["matrix"]["include"]} == {
            ("darwin-arm64", "aarch64-apple-darwin"), ("darwin-x64", "x86_64-apple-darwin"),
        }
        use = next(s for s in job["steps"] if s.get("uses") == "./.github/actions/spaces-native")
        assert use["with"]["target"] == "${{ matrix.target }}"
        assert use["with"]["label"] == "${{ matrix.label }}"
        assert "libcua_spaces_ffi.dylib" in use["with"]["extra-paths"]


def test_the_consumer_takes_the_producers_artifact_and_never_builds():
    macos = BUILD["jobs"]["macos-rust"]
    assert "slice" in macos["needs"]
    steps = macos["steps"]
    download = next(s for s in steps if str(s.get("uses", "")).startswith("actions/download-artifact@"))
    assert download["with"]["name"] == "swiftui-rust-slice-${{ matrix.arch }}"
    use = next(s for s in steps if s.get("uses") == "./.github/actions/spaces-rust-slice")
    assert use["with"]["build"] == "false"  # the cache is only the fallback
    miss = next(s for s in steps if s.get("name", "").startswith("The producer left the slice"))
    assert "cache-hit != 'true'" in miss["if"] and "exit 1" in miss["run"]


def test_the_producer_uploads_the_slice_as_an_artifact_of_the_run():
    steps = SLICE["jobs"]["slice"]["steps"]
    up = next(s for s in steps if str(s.get("uses", "")).startswith("actions/upload-artifact"))
    assert up["with"]["name"] == "swiftui-rust-slice-${{ matrix.arch }}"
    assert up["with"]["if-no-files-found"] == "error"


def test_the_slice_is_saved_right_after_the_build_not_in_a_post_step():
    # Swatinem/rust-cache's post step cleans target/, which deleted the slice
    # before actions/cache's post-step save ran ("Path Validation Error").
    steps = yaml.safe_load((ROOT / ".github/actions/spaces-rust-slice/action.yml").read_text())["runs"]["steps"]
    uses = [s.get("uses", "").split("@")[0] for s in steps]
    assert "actions/cache" not in uses
    assert "actions/cache/save" in uses
    assert uses.index("actions/cache/save") > max(i for i, s in enumerate(steps) if s.get("name") == "Build the slice")
