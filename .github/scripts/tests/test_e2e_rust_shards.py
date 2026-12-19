"""Offline contracts for the hosted Linux and Windows E2E jobs."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = ROOT / ".github/workflows"
RUST = Path("libs/cua-driver/rust")


@pytest.mark.parametrize("platform", ["linux", "windows"])
def test_shared_shards_cover_every_host_once(platform: str) -> None:
    jobs = yaml.safe_load((WORKFLOWS / f"e2e-rust-{platform}.yml").read_text())["jobs"]
    shared = jobs["shared"]
    assert shared["strategy"]["fail-fast"] is False
    expression = shared["strategy"]["matrix"]["shard"]
    filtered, full = map(json.loads, re.findall(r"'(\[.*?\])'", expression))
    assert "inputs.harness_filter != ''" in expression
    assert filtered == [{"name": "filtered", "filter": ""}]
    assert shared["env"]["CUA_E2E_HARNESS_FILTER"] == "${{ inputs.harness_filter || matrix.shard.filter }}"
    assert shared["env"]["CUA_E2E_SHARED_SHARD"] == "${{ matrix.shard.name }}"
    assert [shard["name"] for shard in full] == ["electron", "tauri"]
    hosts = [host for shard in full for host in shard["filter"].split(",")]
    source = (ROOT / RUST / "crates/cua-driver-e2e/tests/cross_platform_behavior_test.rs").read_text()
    known = source.split(f'#[cfg(target_os = "{platform}")]\nconst KNOWN_HARNESS_HOSTS:', 1)[1]
    assert sorted(hosts) == sorted(re.findall(r'"(\w+)"', known.split(";", 1)[0]))
    for shard in full:
        assert shard["name"] in shard["filter"].split(",")
    upload = next(step for step in shared["steps"] if "upload-artifact@" in step.get("uses", ""))
    assert upload["with"]["name"] == f"rust-{platform}-shared-" + "${{ matrix.shard.name }}"
    assert "shared" in jobs["certify"]["needs"]
    assert "inputs.harness_filter == ''" in jobs["certify"]["if"]
    if platform == "linux":
        assert "inputs.cell_filter != ''" in expression
        assert "inputs.cell_filter == ''" in jobs["certify"]["if"]


def test_linux_browsers_share_one_build() -> None:
    jobs = yaml.safe_load((WORKFLOWS / "e2e-rust-standalone-browsers.yml").read_text())["jobs"]
    build, browser = jobs["build-linux"], jobs["browser"]
    assert build["needs"] == "source"
    assert browser["needs"] == ["source", "build-linux"]
    assert [job["products"] for job in browser["strategy"]["matrix"]["include"]] == [
        "chrome", "brave", "helium"
    ]
    upload = next(step["with"] for step in build["steps"] if "upload-artifact@" in step.get("uses", ""))
    download = next(step["with"] for step in browser["steps"] if "download-artifact@" in step.get("uses", ""))
    assert upload["name"] == download["name"] == "standalone-browser-linux-prebuilt"
    assert upload["retention-days"] == 1 and upload["if-no-files-found"] == "error"
    steps = str(browser["steps"])
    assert "CUA_E2E_PREBUILT_DIR" in steps
    assert not any(tool in steps for tool in ("cargo ", "rust-toolchain", "rust-cache", "-dev "))


def executable(path: Path, script: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/usr/bin/env bash\nset -eu\n" + script)
    path.chmod(0o755)


@pytest.mark.skipif(sys.platform != "linux", reason="Linux tar and runner")
def test_linux_browser_bundle_runs_the_same_cases_without_cargo(tmp_path: Path) -> None:
    # Stage a fake Cargo build, then run the actual packager and both runner paths.
    ci = tmp_path / "scripts/ci"
    build = ci / "linux/build-standalone-browser-e2e.sh"
    runner = ci / "run-rust-standalone-browser-e2e.sh"
    for target in (build, runner, ci / "lib/e2e-retry-once.sh"):
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / target.relative_to(tmp_path), target)
    rust = tmp_path / RUST
    for crate in ("cua-driver-e2e", "cua-driver-testkit"):
        (rust / "crates" / crate).mkdir(parents=True)
    release = rust / "target/release"
    executable(release / "cua-driver", "exit 0")
    executable(release / "deps/standalone_browser_behavior_test-stale", "exit 1")
    executable(release / "deps/standalone_browser_behavior_test-current", """
        test "$PWD" = "$CARGO_MANIFEST_DIR"
        test -x "$CUA_TEST_DRIVER_BIN"
        test -L "$CUA_TEST_APPS_ROOT/harness-electron/link"
        test "$CUA_E2E_FORBID_SKIPS" = 1
        echo "$*" >> "$TRACE"
    """)
    executable(release / "cua-e2e-report", """
        test "$PWD" = "$CARGO_MANIFEST_DIR"
        [[ " $* " == *" --require-video "* ]]
        echo report >> "$TRACE"
    """)
    executable(rust.parent / "tests/fixtures/apps/cross-platform/electron/build.sh", """
        mkdir -p test-apps/harness-electron
        cd test-apps/harness-electron
        touch CuaTestHarness.Electron CuaTestHarness.Electron.bin
        chmod +x CuaTestHarness.Electron*
        ln -s CuaTestHarness.Electron.bin link
    """)
    cargo = tmp_path / "bin/cargo"
    executable(cargo, """
        case "$1" in
          build) [[ "$*" == *"cua-driver-testkit"* || "$*" == *"--features portal-input"* ]] ;;
          test)
            [[ "$*" == *"--features portal-input"* ]]
            if [[ "$*" == *"--no-run"* ]]; then
              jq -cn --arg exe "$PWD/target/release/deps/standalone_browser_behavior_test-current" \\
                '{reason:"compiler-artifact",target:{name:"standalone_browser_behavior_test"},executable:$exe}'
              echo '{"reason":"build-finished"}'
            else
              args="$*"
              echo "${args#* -- }" >> "$TRACE"
            fi ;;
          run) echo report >> "$TRACE" ;;
        esac
    """)
    env = {"PATH": f"{cargo.parent}:{os.environ['PATH']}", "TRACE": str(tmp_path / "local")}
    archive = tmp_path / "bundle.tar"
    subprocess.run([build, archive], env=env, check=True)
    subprocess.run([runner], env=env, check=True)
    expected = (tmp_path / "local").read_text().splitlines()
    assert len(set(expected[:-1])) >= 25 and expected[-1] == "report"
    assert all(case.endswith(" --ignored --exact --nocapture --test-threads=1") for case in expected[:-1])

    bundle = tmp_path / "prebuilt"
    bundle.mkdir()
    subprocess.run(["tar", "-xf", archive, "-C", bundle], check=True)
    shutil.rmtree(rust / "test-apps")
    shutil.rmtree(release)
    executable(cargo, "exit 99")
    env.update(
        CUA_E2E_PREBUILT_DIR=str(bundle),
        CUA_E2E_ARTIFACT_DIR=str(tmp_path / "evidence"),
        TRACE=str(tmp_path / "direct"),
    )
    subprocess.run([runner], env=env, check=True)
    assert (tmp_path / "direct").read_text().splitlines() == expected
    (bundle / "test-apps/harness-electron/CuaTestHarness.Electron.bin").unlink()
    env["CUA_E2E_ARTIFACT_DIR"] = str(tmp_path / "missing")
    assert subprocess.run([runner], env=env).returncode != 0
