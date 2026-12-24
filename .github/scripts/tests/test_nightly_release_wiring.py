from __future__ import annotations

import json
from pathlib import Path


ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
TAG_PUSH = (
    "((github.event_name == 'push' && startsWith(github.ref, 'refs/tags/cua-driver-rs-v')) "
    "|| (github.event_name == 'workflow_dispatch' && inputs.rebuild_tag != ''))"
)


def source(name: str) -> str:
    return (WORKFLOWS / name).read_text()


def test_driver_stable_publish_gate_and_workflow_name_are_frozen():
    driver = source("cd-rust-cua-driver.yml")
    assert driver.startswith('name: "CD: Cua Driver (cross-platform)"')
    release = driver.split("\n  release:\n", 1)[1].split("    steps:\n", 1)[0]
    # Only the stable tag push, or a main-dispatched rebuild of an existing stable tag, publishes. Nightly workflow_call runs inherit
    # the caller's schedule/workflow_dispatch event and can never match.
    assert f"    if: >-\n      !cancelled() && !failure() &&\n      {TAG_PUSH} &&\n" in release
    assert "needs.verify-release-artifacts.result == 'success'" in release
    assert "inputs.publish" not in driver
    sdk = source("cd-py-cua-driver.yml")
    assert 'workflows: ["CD: Cua Driver (cross-platform)"]' in sdk


def test_driver_nightly_publishes_only_after_the_desktop_e2e_gate():
    nightly = source("nightly-cua-driver.yml")
    driver = source("cd-rust-cua-driver.yml")
    # The builder's E2E gate jobs need actions: read from the nightly caller.
    assert "permissions:\n  # actions: read" in nightly
    assert "\n  actions: read\n" in nightly
    # The builder's tag-only `staging-gate` job asks for statuses: read. The
    # caller must grant it or the run ends as startup_failure (20 to 24 Oct).
    assert "\n  statuses: read\n" in nightly
    # Nightly builds run the same suites as the stable tag push, against the
    # exact nightly source rather than the caller's workflow revision.
    build = nightly.split("\n  build:\n", 1)[1].split("\n\n", 1)[0]
    assert "      channel: nightly\n" in build
    assert "      source_ref: ${{ inputs.source_sha || github.sha }}\n" in build
    gate_sha = (
            "${{ inputs.channel == 'nightly' && inputs.source_ref || inputs.rebuild_sha || github.sha }}"
        )
    for job, sha_input in (
        ("e2e-linux", "ref"),
        ("e2e-windows", "ref"),
        ("e2e-macos", "source_sha"),
        ("build-browser-tests", "ref"),
        ("e2e-standalone-browsers", "ref"),
    ):
        block = driver.split(f"\n  {job}:\n", 1)[1].split("\n\n", 1)[0]
        assert (f"    if: ({TAG_PUSH} && needs.release-attribution-preflight.outputs.certified != 'true') "
                "|| inputs.channel == 'nightly'\n") in block
        assert f"\n      {sha_input}: {gate_sha}" in block
    # A failed suite fails the reusable build, and publish requires a
    # successful build with no status-function bypass.
    publish = nightly.split("\n  publish:\n", 1)[1].split("    steps:\n", 1)[0]
    assert "    needs: [plan, build]\n" in publish
    assert "needs.build.result == 'success'" in publish
    for override in ("always()", "failure()", "cancelled()", "continue-on-error"):
        assert override not in publish
        assert override not in build


def test_lume_stable_publish_gate_remains_tag_only():
    lume = source("cd-swift-lume.yml")
    assert "if: startsWith(github.ref, 'refs/tags/lume-v')" in lume


def test_driver_nightly_reuses_builder_without_stable_state_mutation():
    nightly = source("nightly-cua-driver.yml")
    assert "uses: ./.github/workflows/cd-rust-cua-driver.yml" in nightly
    assert "--prerelease" in nightly
    assert "--make-latest" not in nightly
    assert "update_cua_driver_installer_version.py" not in nightly
    assert ".github/release-state" not in nightly


def test_lume_nightly_reuses_notarized_builder_and_never_becomes_latest():
    nightly = source("nightly-lume.yml")
    builder = source("cd-swift-lume.yml")
    assert "uses: ./.github/workflows/cd-swift-lume.yml" in nightly
    assert "--prerelease" in nightly
    assert "--make-latest" not in nightly
    assert builder.index("- name: Set version") < builder.index(
        "- name: Stage nightly artifact version"
    )
    set_version = builder[
        builder.index("- name: Set version") : builder.index(
            "- name: Stage nightly artifact version"
        )
    ]
    assert set_version.index('inputs.channel }}" == "nightly"') < set_version.index(
        "SOURCE_VERSION=$(tr -d"
    )


def test_planner_requires_main_ancestry_and_preserves_immutable_evidence():
    planner = source("nightly-component-plan.yml")
    assert 'git merge-base --is-ancestor "$SOURCE_SHA" origin/main' in planner
    # One rolling issue; a failed report must never fail the reusable planner.
    assert "name: Refresh the rolling unresolved-attribution issue\n        continue-on-error: true" in planner
    assert "cancel-in-progress: false" in source("nightly-cua-driver.yml")
    assert "cancel-in-progress: false" in source("nightly-lume.yml")


def test_registered_builder_workflows_match_the_orchestrators():
    components = json.loads((ROOT / ".github/releases/components.json").read_text())["components"]
    for component in components.values():
        assert (ROOT / component["builderWorkflow"]).is_file()


def test_nightly_workflow_names_cannot_trigger_stable_driver_sdk_publish():
    for name in ("nightly-cua-driver.yml", "nightly-lume.yml"):
        first_line = source(name).splitlines()[0]
        assert "CD: Cua Driver (cross-platform)" not in first_line
