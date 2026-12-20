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


@pytest.mark.parametrize("platform", ["linux", "windows"])
def test_desktop_jobs_read_the_shared_cache_without_competing_for_writes(platform: str) -> None:
    jobs = yaml.safe_load((WORKFLOWS / f"e2e-rust-{platform}.yml").read_text())["jobs"]
    for name in ("shared", "native", "capture", "installer"):
        cache = next(step["with"] for step in jobs[name]["steps"]
                     if step.get("uses") == "./.github/actions/rust-cache")
        assert cache["shared-key"] == "cua-driver-e2e-shared"
        assert "key" not in cache
        if name != "shared" or platform == "windows":
            assert cache["save-if"] == "false"
        else:
            assert "matrix.shard.name != 'electron'" in cache["save-if"]
        assert cache["fast-link"] == "${{ github.event_name == 'pull_request' || github.event_name == 'merge_group' }}"
    for event in ("pull_request", "merge_group"):
        assert f"github.event_name != '{event}'" in jobs["certify"]["if"]


@pytest.mark.parametrize("platform,producer", [("linux", "installer"), ("windows", "desktop-build")])
def test_native_and_capture_consume_the_same_run_driver(platform: str, producer: str) -> None:
    jobs = yaml.safe_load((WORKFLOWS / f"e2e-rust-{platform}.yml").read_text())["jobs"]
    uploads = [s["with"] for s in jobs[producer]["steps"] if "upload-artifact@" in s.get("uses", "")]
    bundle = next(u for u in uploads if u["name"].startswith("desktop-"))
    prefix = f"desktop-{platform}-" + "${{ needs.source.outputs.sha }}"
    assert bundle["name"] == prefix + ("-${{ matrix.part }}" if platform == "windows" else "")
    assert bundle["retention-days"] == 1 and bundle["if-no-files-found"] == "error"
    assert bundle["overwrite"] is True
    for name in ("native", "capture"):
        job = jobs[name]
        assert producer in job["needs"]
        assert "!failure()" in job["if"] and "!cancelled()" in job["if"]
        download = next(s for s in job["steps"] if s.get("uses") == "./.github/actions/download-fresh-artifact")
        if platform == "linux":
            assert download["with"]["name"] == bundle["name"]
            assert download["with"]["path"] == str(Path(bundle["path"]).parent.as_posix())
            assert "inputs.lane == 'all'" in download["if"]
            assert download["if"] in job["env"]["CUA_E2E_PREBUILT_DRIVER"]
            assert any(s.get("run") == "chmod +x " + bundle["path"] for s in job["steps"])
        else:
            assert download["with"]["pattern"] == prefix + "-*"
            assert job["env"]["CUA_E2E_DESKTOP"] == "${{ needs.source.outputs.desktop }}"
            assert "needs.desktop-build.result == 'success'" in job["if"]
            assert "windows-latest" in str(jobs["source"]["steps"])
    shared = next(s["with"] for s in jobs["shared"]["steps"] if "upload-artifact@" in s.get("uses", ""))
    for folder in ("history-product-bin", "history-product-home/packages"):
        assert f"!artifacts/cua-driver/{platform}/{folder}/**" in shared["path"]


def test_fast_link_is_opt_in_and_macos_requires_a_quick_dispatch() -> None:
    action = yaml.safe_load((ROOT / ".github/actions/rust-cache/action.yml").read_text())
    assert action["inputs"]["fast-link"]["default"] == "false"
    step = next(s for s in action["runs"]["steps"] if "CARGO_PROFILE_RELEASE_LTO" in s.get("run", ""))
    assert step["if"] == "inputs.fast-link == 'true'"
    assert "CARGO_PROFILE_RELEASE_LTO=off" in step["run"]
    assert "CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16" in step["run"]
    jobs = yaml.safe_load((WORKFLOWS / "e2e-rust-macos.yml").read_text())["jobs"]
    cache = next(s["with"] for s in jobs["build"]["steps"] if s.get("id") == "rust-cache")
    assert cache["fast-link"] == "${{ github.event_name == 'workflow_dispatch' && inputs.quick && inputs.mode == 'hosted' }}"


def test_macos_reuses_only_the_verified_hosted_build() -> None:
    hosted = (ROOT / "scripts/ci/macos/run-hosted-rust-e2e.sh").read_text()
    assert hosted.index("refusing to reuse Cargo target directory") < hosted.index("scripts/install-local.sh")
    assert hosted.index("installed daemon did not report the requested source SHA") < hosted.index("export CUA_E2E_SKIP_BUILD=1")
    assert hosted.index("export CUA_E2E_SKIP_BUILD=1") < hosted.index("run-rust-standalone-browser-e2e.sh")
    runner = (ROOT / "scripts/ci/macos/run-rust-e2e.sh").read_text()
    assert runner.index("CUA_E2E_SKIP_BUILD") < runner.index("cargo build --release") < runner.index("tests/fixtures/build/macos.sh")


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


@pytest.mark.parametrize("platform,selection", [
    ("linux", "shared"), ("windows", "shared"), ("windows", "native,capture,installer"),
    ("linux", "all"), ("windows", "all"),
])
def test_matrix_summary_rejects_skipped_requested_jobs(platform: str, selection: str) -> None:
    jobs = yaml.safe_load((WORKFLOWS / f"e2e-rust-{platform}.yml").read_text())["jobs"]
    step = next(s for s in jobs["summary"]["steps"] if s.get("name") == "Require every requested lane")
    assert step["if"] == "always()"
    required = {"source", *(["shared", "native", "capture", "installer"] if selection == "all" else selection.split(","))}
    results = {key: {"result": "success" if key in required else "skipped"} for key in jobs["summary"]["needs"]}

    def check():
        env = dict(os.environ, RESULTS=json.dumps(results), REQUESTED=selection)
        return subprocess.run(["bash", "-c", step["run"]], env=env, capture_output=True).returncode

    assert check() == 0
    for lane in required:
        results[lane]["result"] = "skipped"
        assert check() != 0
        results[lane]["result"] = "success"


def test_quick_build_cannot_write_the_release_cache(tmp_path: Path) -> None:
    action = yaml.safe_load((ROOT / ".github/actions/rust-cache/action.yml").read_text())
    plan = next(s for s in action["runs"]["steps"] if s.get("id") == "plan")
    assert plan["env"]["FAST_LINK"] == "${{ inputs.fast-link }}"
    out = tmp_path / "plan"
    for fast, save in (("true", "false"), ("false", "true")):
        env = dict(os.environ, GITHUB_OUTPUT=str(out), WORKSPACES="", SHARED="cua-driver-e2e-shared",
                   REF="refs/heads/main", EVENT="workflow_dispatch", RUNNER_OS="Linux", RUNNER_ARCH="X64",
                   RUNNER_TEMP=str(tmp_path), PR_SAVE="false", SAVE_IF="true", FAST_LINK=fast)
        subprocess.run(["bash", "-c", plan["run"]], env=env, check=True)
        assert dict(row.split("=", 1) for row in out.read_text().splitlines())["save"] == save


def test_history_build_matches_windows_installer_flags_and_packages() -> None:
    runner = (ROOT / "scripts/ci/windows/run-rust-e2e.ps1").read_text()
    installer = (ROOT / "libs/cua-driver/scripts/install-local.ps1").read_text()
    packages = re.search(r"& cargo build --release (.*)", installer)[1].split()
    args = re.findall(r'"([^"]+)"', runner.split("$packages = @(", 1)[1].split("$previousPreference", 1)[0])
    assert args == packages
    assert runner.index("Push-Location -LiteralPath $rustRoot") < runner.index("& cargo build --release @packages")
    assert "target-feature=+crt-static" in (ROOT / RUST / ".cargo/config.toml").read_text()
