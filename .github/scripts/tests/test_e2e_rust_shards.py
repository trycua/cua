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
    quick = "github.event_name == 'pull_request' || github.event_name == 'merge_group'"
    for name in ("shared", "native", "capture", "installer"):
        caches = [step["with"] for step in jobs[name]["steps"]
                  if step.get("uses") == "./.github/actions/rust-cache"]
        if platform == "linux":
            if name != "shared":
                assert not caches
                continue
            assert len(caches) == 1
            assert "matrix.shard.name != 'electron'" in next(
                step["if"] for step in jobs[name]["steps"] if step.get("uses") == "./.github/actions/rust-cache")
        elif name == "shared":
            assert caches[:-1] == [{"shared-key": "cua-driver-fast", "preload": "true"}]
        cache = caches[-1]
        if name == "installer":
            assert cache["shared-key"] == "${{ (" + quick + ") && 'cua-driver-fast' || 'cua-driver-e2e-browser' }}"
        else:
            assert cache["shared-key"] == "cua-driver-e2e-shared"
        assert "key" not in cache
        assert cache["save-if"] == "false"
        assert cache["fast-link"] == "${{ " + quick + " }}"
    def caches_for(job):
        return [s for s in jobs[job]["steps"] if s.get("uses") == "./.github/actions/rust-cache"]

    if platform == "windows":
        driver, = caches_for("desktop-driver")
        tests, = caches_for("desktop-tests")
        assert driver["if"] == "github.event_name != 'pull_request'"
        assert "inputs.gate_browsers" in driver["with"]["save-if"]
        assert "github.ref == 'refs/heads/main'" in driver["with"]["save-if"]
        assert "needs.source.outputs.sha == github.sha" in driver["with"]["save-if"]
        assert "if" not in tests
    else:
        driver, tests = caches_for("desktop-build")
        assert driver["if"] == "matrix.part == 'driver'"
        assert driver["with"]["save-if"] == "false"
        assert tests["if"] == "matrix.part == 'tests'"
    assert driver["with"]["shared-key"] == (
        "${{ (" + quick + ") && 'cua-driver-fast' || 'cua-driver-e2e-browser' }}"
    )
    assert driver["with"]["fast-link"] == "${{ " + quick + " }}"
    assert tests["with"]["shared-key"] == "cua-driver-e2e-shared"
    assert "fast-link" not in tests["with"]
    assert "needs.source.outputs.sha == github.sha" in tests["with"]["save-if"]
    for event in ("pull_request", "merge_group"):
        assert f"github.event_name != '{event}'" in tests["with"]["save-if"]
        assert f"github.event_name != '{event}'" in jobs["certify"]["if"]


@pytest.mark.parametrize("platform", ["linux", "windows"])
def test_native_and_capture_consume_the_same_run_driver(platform: str) -> None:
    jobs = yaml.safe_load((WORKFLOWS / f"e2e-rust-{platform}.yml").read_text())["jobs"]
    prefix = f"desktop-{platform}-" + "${{ needs.source.outputs.sha }}"
    producers = {"desktop-build": "${{ matrix.part }}"} if platform == "linux" else {
        "desktop-driver": "driver", "desktop-tests": "tests",
    }
    for producer, part in producers.items():
        build = jobs[producer]
        bundle = next(s["with"] for s in build["steps"] if "upload-artifact@" in s.get("uses", ""))
        assert bundle["name"] == prefix + "-" + part
        assert bundle["retention-days"] == 1 and bundle["if-no-files-found"] == "error"
        assert bundle["overwrite"] is True
    for name in ("native", "capture"):
        job = jobs[name]
        for producer in producers:
            assert producer in job["needs"]
            assert f"needs.{producer}.result == 'success'" in job["if"]
        assert "!failure()" in job["if"] and "!cancelled()" in job["if"]
        download = next(s for s in job["steps"] if s.get("uses") == "./.github/actions/download-fresh-artifact")
        assert download["with"]["pattern"] == prefix + "-*"
        if platform == "windows":
            assert job["env"]["CUA_E2E_DESKTOP"] == "${{ needs.source.outputs.desktop }}"
            assert "windows-latest" in str(jobs["source"]["steps"])
    if platform == "linux":
        assert "desktop-build" in jobs["installer"]["needs"]
        installer = next(s for s in jobs["installer"]["steps"]
                         if s.get("uses") == "./.github/actions/download-fresh-artifact")
        assert installer["with"] == {"name": prefix + "-driver", "path": "${{ runner.temp }}"}
        assert all("rust-cache" not in str(jobs[key]) for key in ("verify-skill", "installer", "native", "capture"))
        assert "inputs.lane == 'installer' && !inputs.verify_skill" in build["strategy"]["matrix"]["exclude"][0]["part"]


def test_fast_link_is_opt_in_and_macos_requires_a_quick_dispatch() -> None:
    action = yaml.safe_load((ROOT / ".github/actions/rust-cache/action.yml").read_text())
    assert action["inputs"]["fast-link"]["default"] == "false"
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


@pytest.mark.parametrize("platform,job,products", [
    ("linux", "browser", ["chrome", "brave", "helium"]),
    ("windows", "browser-windows", ["chrome", "edge"]),
])
def test_browsers_share_one_build(platform: str, job: str, products: list[str]) -> None:
    workflow = yaml.safe_load((WORKFLOWS / "e2e-rust-standalone-browsers.yml").read_text())
    assert workflow[True]["workflow_call"]["inputs"]["from_cd"]["default"] is False
    assert "from_cd" not in workflow[True]["workflow_dispatch"]["inputs"]
    gate = yaml.safe_load((WORKFLOWS / "e2e-cua-driver-release-gate.yml").read_text())
    assert "from_cd" not in gate["jobs"]["browsers"]["with"]
    build, browser = workflow["jobs"][f"build-{platform}"], workflow["jobs"][job]
    assert build["needs"] == "source"
    assert build["if"] == (
        "${{ !inputs.from_cd && !inputs.gate_platform }}" if platform == "windows" else
        "${{ !inputs.from_cd && inputs.gate_platform != 'windows' }}"
    )
    assert build["uses"] == "./.github/workflows/e2e-rust-standalone-browser-build.yml"
    assert build["with"] == {"ref": "${{ needs.source.outputs.sha }}", "platform": platform}
    bundle = yaml.safe_load((ROOT / build["uses"]).read_text())
    assert bundle[True]["workflow_call"]["inputs"]["driver_from_cd"]["default"] is False
    build_steps = bundle["jobs"]["build"]["steps"]
    assert build_steps[0]["with"]["ref"] == "${{ inputs.ref }}"
    assert build_steps[0]["id"] == "source"
    packager = next(s for s in build_steps if f"{platform}/build-standalone" in s.get("run", "").replace("\\", "/"))
    assert packager["env"]["CUA_E2E_BROWSER_DRIVER_FROM_CD"] == "${{ inputs.driver_from_cd && '1' || '0' }}"
    assert browser["needs"] == ["source", f"build-{platform}"]
    assert "!failure() && !cancelled() && needs.source.result == 'success'" in browser["if"]
    external = "inputs.from_cd || " + ("inputs.gate_platform == 'windows' || " if platform == "windows" else "")
    assert f"({external}needs.build-{platform}.result == 'success')" in browser["if"]
    other = "windows" if platform == "linux" else "linux"
    assert f"inputs.gate_platform != '{other}'" in browser["if"]
    assert [row["products"] for row in browser["strategy"]["matrix"]["include"]] == products
    assert browser["outputs"] == {
        name: "${{ matrix.products == '" + name + "' && steps.suite.outcome || '' }}" for name in products
    }
    suite, = [s for s in browser["steps"] if s.get("id") == "suite"]
    assert "standalone-browser-e2e" in suite["run"] and not suite.get("continue-on-error")
    result = workflow[True]["workflow_call"]["outputs"][f"{platform}_browsers"]["value"]
    passed = " && ".join(f"jobs.{job}.outputs.{name} == 'success'" for name in products)
    assert " ".join(result.split()) == "${{ " + passed + " && 'success' || 'incomplete' }}"
    upload = next(step["with"] for step in build_steps if "upload-artifact@" in step.get("uses", ""))
    assert upload["name"] == "standalone-browser-${{ inputs.platform }}-${{ steps.source.outputs.commit }}"
    assert upload["retention-days"] == 1 and upload["if-no-files-found"] == "error"
    tests, driver, *gate_driver = [s for s in browser["steps"]
                                   if s.get("uses") == "./.github/actions/download-fresh-artifact"]
    assert len(gate_driver) == int(platform == "windows")
    assert "if" not in tests
    assert tests["with"]["name"] == f"standalone-browser-{platform}-" + "${{ needs.source.outputs.sha }}"
    assert driver["if"] == "inputs.from_cd"
    assert driver["with"]["name"] == f"browser-driver-{platform}-" + "${{ needs.source.outputs.sha }}"
    assert driver["with"]["path"] == "${{ runner.temp }}/standalone-browser-prebuilt/driver"
    steps = str(browser["steps"])
    assert ("CUA_E2E_PREBUILT_DIR" if platform == "linux" else "-PrebuiltDir") in steps
    assert not any(tool in steps for tool in ("cargo ", "rust-toolchain", "rust-cache", "-dev "))


def test_full_gate_windows_browser_dependencies_and_evidence():
    def workflow(name):
        return yaml.safe_load((WORKFLOWS / f"{name}.yml").read_text())

    gate = workflow("e2e-cua-driver-release-gate")["jobs"]
    windows = workflow("e2e-rust-windows")
    jobs = windows["jobs"]
    browsers = workflow("e2e-rust-standalone-browsers")
    builder = workflow("e2e-rust-standalone-browser-build")
    assert gate["windows"]["with"]["gate_browsers"] == "${{ needs.decide.outputs.lanes == 'full' }}"
    assert gate["browsers"]["with"] == {"ref": "${{ github.sha }}", "gate_platform": "linux"}
    assert gate["browsers"]["needs"] == gate["windows"]["needs"] == ["quick", "decide"]
    assert "inputs.gate_platform" in browsers["concurrency"]["group"]
    assert browsers["concurrency"]["cancel-in-progress"] is False
    assert windows[True]["workflow_call"]["inputs"]["gate_browsers"]["default"] is False
    assert "gate_browsers" not in windows[True]["workflow_dispatch"]["inputs"]
    assert windows["env"]["CUA_E2E_GATE_WINDOWS"] == "${{ inputs.gate_browsers && '1' || '0' }}"
    assert set(browsers[True]["workflow_dispatch"]["inputs"]) == {"ref"}
    assert builder[True]["workflow_call"]["inputs"]["driver_from_gate"]["default"] is False
    assert all(jobs[name]["needs"] == "source"
               for name in ("desktop-driver", "desktop-tests", "browser-tests", "installer"))
    tests = jobs["browser-tests"]
    assert tests["if"] == "inputs.gate_browsers && needs.source.outputs.desktop == 'all'"
    assert tests["uses"] == "./.github/workflows/e2e-rust-standalone-browser-build.yml"
    assert tests["with"] == {"ref": "${{ needs.source.outputs.sha }}", "platform": "windows",
                             "driver_from_gate": True}
    build = builder["jobs"]["build"]
    assert build["outputs"]["proof"] == "${{ steps.manifest.outputs.proof }}"
    assert builder[True]["workflow_call"]["outputs"]["proof"]["value"] == "${{ jobs.build.outputs.proof }}"
    bundle, manifest, upload = build["steps"][-3:]
    assert bundle["env"]["CUA_DRIVER_SOURCE_SHA"] == "${{ steps.source.outputs.commit }}"
    assert bundle["env"]["CUA_E2E_BROWSER_DRIVER_FROM_GATE"] == "${{ inputs.driver_from_gate && '1' || '0' }}"
    assert manifest["id"] == "manifest" and manifest["if"] == "inputs.driver_from_gate"
    assert manifest["run"] == "python scripts/ci/lib/desktop_e2e.py build browser"
    assert upload["with"]["overwrite"] is True
    driver = jobs["desktop-driver"]
    assert driver["outputs"]["proof"] == "${{ steps.driver.outputs.proof }}"
    assert driver["steps"][-2]["id"] == "driver"
    assert driver["steps"][1] == build["steps"][2]
    for name in ("shared", "native", "capture"):
        assert jobs[name]["env"]["CUA_E2E_GATE_DRIVER_PROOF"] == "${{ needs.desktop-driver.outputs.proof }}"
    run = jobs["browser-windows"]
    assert set(run["needs"]) == {"source", "desktop-driver", "browser-tests"}
    assert "inputs.gate_browsers" in run["if"]
    assert all(f"needs.{name}.result == 'success'" in run["if"] for name in ("desktop-driver", "browser-tests"))
    assert run["uses"] == gate["browsers"]["uses"]
    assert run["with"] == {"ref": tests["with"]["ref"], "gate_platform": "windows",
                           "gate_driver_proof": "${{ needs.desktop-driver.outputs.proof }}",
                           "gate_browser_proof": "${{ needs.browser-tests.outputs.proof }}"}
    steps = browsers["jobs"]["browser-windows"]["steps"]
    download, verify = [step for step in steps if step.get("if") == "inputs.gate_platform == 'windows'"]
    assert download["with"]["name"] == driver["steps"][-1]["with"]["name"]
    assert download["uses"] == "./.github/actions/download-fresh-artifact"
    assert verify["env"] == {"CUA_E2E_DESKTOP": "all", "CUA_E2E_GATE_WINDOWS": "1",
                             "CUA_E2E_GATE_DRIVER_PROOF": "${{ inputs.gate_driver_proof }}",
                             "CUA_E2E_GATE_BROWSER_PROOF": "${{ inputs.gate_browser_proof }}"}
    assert verify["run"] == "python scripts/ci/lib/desktop_e2e.py restore browser"
    assert steps.index(verify) < next(i for i, s in enumerate(steps) if s.get("id") == "suite")
    assert windows[True]["workflow_call"]["outputs"]["windows_browsers"]["value"] == (
        "${{ jobs.browser-windows.outputs.windows_browsers }}"
    )


def test_only_the_windows_gate_can_request_both_producers(tmp_path):
    workflow = yaml.safe_load((WORKFLOWS / "e2e-rust-standalone-browsers.yml").read_text())
    step = workflow["jobs"]["source"]["steps"][0]
    proof = "1:" + "b" * 64
    for platform, cd, driver, tests, sha, valid in (
        ("", "", "", "", "", True), ("", "", "", "", "c" * 40, True),
        ("", "true", "", "", "d" * 40, True), ("linux", "false", "", "", "a" * 40, True),
        ("windows", "false", proof, proof, "a" * 40, True),
        ("windows", "false", proof, "", "a" * 40, False),
        ("windows", "false", "", proof, "a" * 40, False),
        ("windows", "false", proof, "bad", "a" * 40, False),
        ("windows", "false", proof, proof, "b" * 40, False),
        ("windows", "true", proof, proof, "a" * 40, False),
        ("linux", "true", "", "", "a" * 40, False),
        ("", "false", proof, proof, "a" * 40, False), ("other", "false", "", "", "a" * 40, False),
    ):
        env = dict(os.environ, PLATFORM=platform, FROM_CD=cd, DRIVER_PROOF=driver, BROWSER_PROOF=tests,
                   DISPATCH_SHA="a" * 40, REQUESTED_SHA=sha, GITHUB_OUTPUT=str(tmp_path / "out"))
        assert (subprocess.run(["bash", "-ec", step["run"]], env=env).returncode == 0) is valid


def test_browser_build_checks_the_exact_source(tmp_path: Path) -> None:
    workflow = yaml.safe_load((WORKFLOWS / "e2e-rust-standalone-browser-build.yml").read_text())
    check = next(s for s in workflow["jobs"]["build"]["steps"] if "EXPECTED" in s.get("env", {}))
    assert check["env"] == {"EXPECTED": "${{ inputs.ref }}", "PLATFORM": "${{ inputs.platform }}",
                            "GATE": "${{ inputs.driver_from_gate }}", "CD": "${{ inputs.driver_from_cd }}"}
    executable(tmp_path / "git", 'test "$*" = "rev-parse HEAD"\necho ' + "a" * 40)
    for platform, sha, valid in (
        ("linux", "a" * 40, True), ("windows", "A" * 40, True), ("linux", "b" * 40, False),
        ("linux", "main", False), ("linux", "a" * 7, False), ("unknown", "a" * 40, False),
    ):
        env = dict(os.environ, PATH=f"{tmp_path}:{os.environ['PATH']}", PLATFORM=platform, EXPECTED=sha,
                   GATE="false", CD="false")
        assert (subprocess.run(["bash", "-c", check["run"]], env=env).returncode == 0) is valid
    for platform, cd, head, valid in (
        ("windows", "false", "a", True), ("linux", "false", "a", False),
        ("windows", "true", "a", False), ("windows", "false", "b", False),
    ):
        env.update(GATE="true", CD=cd, GITHUB_SHA=head * 40, PLATFORM=platform, EXPECTED="a" * 40)
        assert (subprocess.run(["bash", "-c", check["run"]], env=env).returncode == 0) is valid


def test_windows_browser_bundle_skips_only_the_driver_for_cd_and_the_full_gate() -> None:
    script = (ROOT / "scripts/ci/windows/build-standalone-browser-e2e.ps1").read_text()
    assert ('$externalDriver = $env:CUA_E2E_BROWSER_DRIVER_FROM_CD -eq "1" -or '
            '$env:CUA_E2E_BROWSER_DRIVER_FROM_GATE -eq "1"') in script
    guarded = re.findall(r"if \(-not \$externalDriver\) \{(.*?)\n\}", script, re.S)
    assert len(guarded) == 2
    assert 'Invoke-Cargo @("build", "--locked", "--release", "-p", "cua-driver")' in guarded[0]
    assert r'"driver\cua-driver.exe"' in guarded[1]
    for block in guarded:
        script = script.replace(block, "")
    assert '"cua-driver"' not in script and 'cua-driver.exe")' not in script
    assert all(name in script for name in ("cua-driver-testkit", "standalone_browser_behavior_test", "build-harnesses.ps1"))


def executable(path: Path, script: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/usr/bin/env bash\nset -eu\n" + script)
    path.chmod(0o755)


@pytest.mark.skipif(sys.platform != "linux", reason="Linux tar and runner")
@pytest.mark.parametrize("from_cd", [False, True])
def test_linux_browser_bundle_runs_the_same_cases_without_cargo(tmp_path: Path, from_cd: bool) -> None:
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
        echo "$*" >> "$CARGO_LOG"
        case "$1" in
          build) [[ "$*" == *"cua-driver-testkit"* || "$*" == *"--features portal-input,portal-capture"* ]] ;;
          test)
            [[ "$*" == *"--features portal-input,portal-capture"* ]]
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
    env = {
        "PATH": f"{cargo.parent}:{os.environ['PATH']}", "TRACE": str(tmp_path / "local"),
        "CARGO_LOG": str(tmp_path / "cargo.log"), "RUNNER_TEMP": str(tmp_path),
    }
    archive = tmp_path / "standalone-browser-prebuilt.tar"
    subprocess.run([build, archive], env=dict(env, CUA_E2E_BROWSER_DRIVER_FROM_CD=str(int(from_cd))), check=True)
    commands = (tmp_path / "cargo.log").read_text()
    assert ("-p cua-driver --features portal-input,portal-capture" in commands) is not from_cd
    assert "cua-driver-testkit" in commands and "standalone_browser_behavior_test" in commands
    subprocess.run([runner], env=env, check=True)
    expected = (tmp_path / "local").read_text().splitlines()
    # Match the regular Linux lane to the declared tests, excluding the
    # dedicated generic-Wayland lane and the macOS-only native scenarios.
    rust_tests = (ROOT / RUST / "crates/cua-driver-e2e/tests/standalone_browser_behavior_test.rs").read_text()
    declared = set(re.findall(r"standalone_browser_test!\(\s*(\w+),", rust_tests))
    mac_only = set(re.findall(r'#\[cfg\(target_os = "macos"\)\]\s*standalone_browser_test!\(\s*(\w+),', rust_tests))
    cases = [case.split()[0] for case in expected[:-1]]
    assert expected[-1] == "report" and len(set(cases)) == len(cases)
    assert set(cases) == declared - mac_only - {"standalone_browser_generic_wayland_existing_profile_refusal"}
    assert all(case.endswith(" --ignored --exact --nocapture --test-threads=1") for case in expected[:-1])

    workflow = yaml.safe_load((WORKFLOWS / "e2e-rust-standalone-browsers.yml").read_text())
    steps = {s.get("name"): s for s in workflow["jobs"]["browser"]["steps"]}
    bundle = tmp_path / "standalone-browser-prebuilt"
    unpack = steps["Restore executables and Electron resources"]
    subprocess.run(["bash", "-ec", unpack["run"]], env=env, check=True)
    driver = bundle / "driver/cua-driver"
    if from_cd:
        # A local driver was present in target. It must never fill in for a missing CD artifact.
        assert not driver.exists()
        restore = steps["Restore driver executable mode"]
        assert restore["if"] == "inputs.from_cd"
        assert subprocess.run(["bash", "-ec", restore["run"]], env=env).returncode != 0
        shutil.copyfile(release / "cua-driver", driver)
        subprocess.run(["bash", "-ec", restore["run"]], env=env, check=True)
    assert os.access(driver, os.X_OK)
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
                   RUNNER_TEMP=str(tmp_path), PR_SAVE="false", SAVE_IF="true", FAST_LINK=fast, PRELOAD="false")
        subprocess.run(["bash", "-c", plan["run"]], env=env, check=True)
        assert dict(row.split("=", 1) for row in out.read_text().splitlines())["save"] == save
