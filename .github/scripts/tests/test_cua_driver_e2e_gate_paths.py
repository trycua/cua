"""Path globs that put a pull request behind the release-gate E2E lanes."""

import importlib.util
import subprocess
import sys
from pathlib import Path

import pytest

MODULE_PATH = Path(__file__).resolve().parents[1] / "cua_driver_e2e_gate_paths.py"
SPEC = importlib.util.spec_from_file_location("cua_driver_e2e_gate_paths", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
paths = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(paths)

R = "libs/cua-driver/rust/crates/"


@pytest.mark.parametrize(
    "path",
    [
        R + "cursor-overlay/src/lib.rs",
        R + "app/docs/example.rs",
        R + "app/CMakeLists.txt",
        "libs/cua-driver/tests/fixtures/docs/inputs.txt",
        R + "app/CHANGELOG.rs",
        R + "app/CHANGELOG/data",
        R + "app/CHANGELOG\n",
        R + "app/notes.md\n",
        R + "app/README.MD",
        R + "cua-cursor-motion/src/lib.rs",
        R + "platform-macos/src/cursor/mod.rs",
        R + "platform-macos/src/key_focus_guard.rs",
        R + "platform-macos/src/focus_steal.rs",
        R + "platform-macos/src/background_mutation.rs",
        R + "platform-macos/src/browser/mod.rs",
        R + "platform-macos/src/input/click.rs",
        R + "platform-windows/src/overlay.rs",
        R + "platform-windows/src/browser_platform.rs",
        R + "platform-linux/src/overlay_capture.rs",
        R + "cua-driver-core/src/background_input.rs",
        R + "cua-driver-core/src/agent_cursor.rs",
        R + "cua-driver-core/src/browser/routes.rs",
        R + "cua-driver-e2e/tests/standalone_browser_behavior_test.rs",
        # The two files that shipped broken unseen (#8089, #8220).
        R + "platform-macos/src/tools/type_text.rs",
        R + "platform-macos/src/apps/mod.rs",
        R + "platform-macos/src/apps/nsworkspace.rs",
        R + "cua-perception/src/lib.rs",
        R + "cua-driver/src/updater.rs",
        "libs/cua-driver/rust/Cargo.lock",
        "libs/cua-driver/contract/tools.json",
        "scripts/ci/linux/build-standalone-browser-e2e.sh",
        "scripts/ci/windows/build-standalone-browser-e2e.ps1",
        "scripts/ci/macos/run-rust-e2e.sh",
        "scripts/ci/lib/e2e-retry-once.sh",
        ".github/workflows/e2e-rust-linux.yml",
        ".github/workflows/e2e-rust-standalone-browser-build.yml",
        ".github/workflows/e2e-rust-standalone-browsers.yml",
        ".github/scripts/cua_driver_e2e_gate_paths.py",
        ".github/scripts/cua_driver_certification.py",
        ".github/scripts/cua_driver_pr_gate.py",
        ".github/scripts/cua_driver_release_pr_skip.py",
    ],
)
def test_gated(path: str) -> None:
    assert paths.gated(path)


@pytest.mark.parametrize(
    "path",
    [
        "docs/guide.md",
        R + "app/CHANGELOG",
        R + "app/docs/guide.mdx",
        "libs/cua-driver/docs/test-harnesses-guide.md",
        "libs/cua-driver/rust/CHANGELOG.md",
        R + "platform-macos/README.md",
        "libs/cua-driver/rust/Skills/cua-driver/SKILL.md",
        "libs/lume/Package.swift",
    ],
)
def test_not_gated(path: str) -> None:
    assert not paths.gated(path)


@pytest.mark.parametrize("sample", [False, True])
def test_large_gate_output(sample: bool) -> None:
    lines = [f"{R}app/{i}.rs\n" for i in range(20000)]
    cmd = [sys.executable, str(MODULE_PATH)]
    if sample:
        cmd = ["bash", "-o", "pipefail", "-c", '"$@" | head -n 5', "gate", *cmd]
    result = subprocess.run(cmd, input="".join(lines), text=True, capture_output=True, timeout=15)
    assert result.returncode == 0, result.stderr
    assert result.stderr == ""
    assert result.stdout == "".join(lines[:5] if sample else lines)


def test_early_reader_exit_does_not_mask_input_failure() -> None:
    # Close the reader between a buffered write and an unrelated input error.
    script = """
import os, runpy, sys
reader, writer = os.pipe()
sys.stdout = os.fdopen(writer, "w")
def changes():
    yield "libs/cua-driver/rust/crates/example.rs"
    os.close(reader)
    raise ValueError("input failed")
sys.stdin = changes()
runpy.run_path(sys.argv[1], run_name="__main__")
"""
    result = subprocess.run(
        [sys.executable, "-c", script, str(MODULE_PATH)], capture_output=True, text=True, timeout=15
    )
    assert result.returncode != 0
    assert "ValueError: input failed" in result.stderr
