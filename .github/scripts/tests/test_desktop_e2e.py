"""The transfer optimization must keep the exact test surface and checkout."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
from types import SimpleNamespace

import pytest
import yaml


ROOT = Path(__file__).resolve().parents[3]


@pytest.fixture
def desktop(monkeypatch, tmp_path):
    monkeypatch.syspath_prepend(str(ROOT / "scripts/ci/lib"))
    import desktop_e2e

    monkeypatch.setattr(desktop_e2e, "TARGET", tmp_path / "target")
    monkeypatch.setenv("RUNNER_TEMP", str(tmp_path))
    monkeypatch.setenv("GITHUB_RUN_ID", "123")
    monkeypatch.setenv("CUA_E2E_DESKTOP", "all")
    monkeypatch.setenv("CUA_E2E_SOURCE_SHA", "a" * 40)
    monkeypatch.setenv("CUA_DRIVER_SOURCE_SHA", "")
    return desktop_e2e


@pytest.mark.parametrize("host", ["win32", "darwin", "linux"])
def test_batched_targets_match_the_runner(desktop, monkeypatch, host):
    monkeypatch.setattr(desktop, "HOST", host)
    if host == "linux":
        script = (ROOT / "scripts/ci/linux/run-rust-e2e.sh").read_text()
        required = {"cua-driver-sdk"}
        # The X11 bundles exclude the Wayland-only and model-backed cases.
        for target in ("wayland_overlay_idle_test", "wayland_presentation_latency_test",
                       "perception_s1_decision_loop_test"):
            assert target in script
            script = script.replace("--test " + target, "")
    elif host == "win32":
        script = (ROOT / "scripts/ci/windows/run-rust-e2e.ps1").read_text()
        script = script.replace('", "', " ")
        required = {"cua-driver-sdk"}
        assert script.count("& $testRunner @testPrefix") == 3
        assert "restore driver" in script and "local tests" in script
    else:
        script = (ROOT / "scripts/ci/macos/run-rust-e2e.sh").read_text()
        script += (ROOT / "scripts/ci/run-rust-standalone-browser-e2e.sh").read_text()
        required = {"cua-driver-sdk", "platform-macos", "cua-driver-testkit"}
        assert "fixture_args=(--skip tauri)" in script
        assert 'filter_contains_exact "${CUA_E2E_HARNESS_FILTER:-}" tauri' in script
    tests, libs = desktop.targets("all")
    assert set(tests) == set(re.findall(r"--test (\w+)", script))
    assert set(libs) == required
    if host == "linux":
        shared, native, capture, verify = (set(desktop.targets(lane)[0])
                                          for lane in ("shared", "native", "capture", "verify"))
        assert shared | native | capture == set(tests)
        assert verify == {"cross_platform_behavior_test", "e2e_environment_preflight_test"}
        assert verify <= shared
        assert "cua-driver" in desktop.test_paths("all")
        for lane in ("verify", "native", "capture"):
            assert "cua-driver" not in desktop.test_paths(lane)
    elif host == "win32":
        shared, queue = (set(desktop.targets(lane)[0]) for lane in ("shared", "queue"))
        assert shared | queue == set(tests)
        assert shared & queue == {"e2e_environment_preflight_test"}
        assert "cua-driver-sdk" in desktop.targets("queue")[1]
    else:
        quick = desktop.targets("quick")[0]
        assert "harness_appkit_test" in quick and "cross_platform_behavior_test" in quick
        assert "standalone_browser_behavior_test" not in quick


@pytest.mark.parametrize("platform,producer,consumers", [
    ("macos", "build", ["matrix"]),
    ("linux", "desktop-build", ["shared", "native", "capture", "verify-skill"]),
    ("windows", "desktop-driver", ["shared", "native", "capture"]),
    ("windows", "desktop-tests", ["shared", "native", "capture"]),
])
def test_same_run_producers_required(desktop, platform, producer, consumers):
    jobs = yaml.safe_load((ROOT / f".github/workflows/e2e-rust-{platform}.yml").read_text())["jobs"]
    build = jobs[producer]
    part = "${{ matrix.part }}"
    if platform == "windows":
        part = producer.removeprefix("desktop-")
        assert build["needs"] == "source" and build["runs-on"] == "windows-latest"
        assert build["if"] == "needs.source.outputs.desktop == 'all' || needs.source.outputs.desktop == 'queue'"
        assert f"python scripts/ci/lib/desktop_e2e.py build {part}" in [s.get("run") for s in build["steps"]]
    else:
        assert build["strategy"]["matrix"]["part"] == ["driver", "tests"]
    upload = next(s["with"] for s in build["steps"] if "upload-artifact@" in s.get("uses", ""))
    assert upload["retention-days"] == 1
    assert upload["if-no-files-found"] == "error"
    assert upload["name"].startswith(f"desktop-{platform}-")
    assert upload["path"].endswith(f"desktop-{part}.tar.zst")
    assert upload["name"].endswith("-" + part)
    for name in consumers:
        job = jobs[name]
        assert producer in job["needs"]
        assert f"needs.{producer}.result == 'success'" in job["if"]
        download = next(s["with"] for s in job["steps"]
                        if s.get("uses") == "./.github/actions/download-fresh-artifact")
        assert download == dict(pattern=upload["name"].removesuffix(part) + "*",
                                path="${{ runner.temp }}", **{"merge-multiple": "true"})
    if platform == "windows":
        assert producer not in jobs["installer"]["needs"]
        assert "CUA_E2E_DESKTOP" not in jobs["installer"]["env"]


@pytest.mark.parametrize("host,lanes,same,expected", [
    ("windows-latest", "all", True, "all"),
    ("windows-latest", "native,capture,installer", True, "queue"),
    ("windows-latest", "shared", True, "shared"),
    ("windows-latest", "installer", True, ""),
    ("windows-latest", "all", False, ""),
    ("other", "all", True, ""),
])
def test_windows_producer_scope(tmp_path, host, lanes, same, expected):
    workflow = yaml.safe_load((ROOT / ".github/workflows/e2e-rust-windows.yml").read_text())
    source = workflow["jobs"]["source"]["steps"][0]["run"]
    output = tmp_path / "output"
    subprocess.run(["bash", "-ec", source], check=True, env=dict(
        GITHUB_OUTPUT=str(output), HOST=host, LANES=lanes,
        REQUESTED_SHA="a" * 40, DISPATCH_SHA=("a" if same else "b") * 40,
    ))
    assert dict(line.split("=") for line in output.read_text().splitlines()).get("desktop", "") == expected


@pytest.mark.parametrize("bad", ["missing", "duplicate", "wrong-profile", None])
def test_cargo_build_uses_only_selected_executables(desktop, monkeypatch, bad):
    monkeypatch.setattr(desktop, "HOST", "win32")
    paths = desktop.test_paths("shared")
    events = []
    for name, path in paths.items():
        if name == "cua-e2e-report":
            continue
        path = path if name == "cua-driver" else path.with_suffix(".hashed")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(name)
        events.append(dict(reason="compiler-artifact", executable=str(path),
                           target=dict(name=name), profile=dict(test=name != "cua-driver")))
    if bad == "missing":
        events.pop()
    if bad == "duplicate":
        events.append(events[0])
    if bad == "wrong-profile":
        events[0]["profile"]["test"] = False

    def cargo(args, cwd, env):
        assert args[:3] == ["cargo", "test", "--no-run"]
        assert cwd == desktop.RUST and "--locked" in args and "--release" not in args
        assert args.count("--test") == len(desktop.targets("shared")[0])
        assert "cua-driver-sdk" in args and "--lib" in args
        assert args[-4:] == ["--config", "profile.test.debug=0", "--config", "profile.dev.debug=0"]
        assert env["CARGO_INCREMENTAL"] == "0"
        assert "CARGO_PROFILE_TEST_DEBUG" not in env and "CARGO_PROFILE_DEV_DEBUG" not in env
        return "\n".join(map(json.dumps, events)).encode()

    monkeypatch.delenv("CARGO_PROFILE_TEST_DEBUG", raising=False)
    monkeypatch.delenv("CARGO_PROFILE_DEV_DEBUG", raising=False)
    monkeypatch.setattr(subprocess, "check_output", cargo)
    monkeypatch.setattr(subprocess, "run", lambda *a, **kw: None)
    if bad:
        with pytest.raises(ValueError):
            desktop.compile_tests("shared")
    else:
        desktop.compile_tests("shared")
        assert paths["private_worker_test"].read_text() == "private_worker_test"


def test_libtest_arguments_exit_and_empty_selections(desktop, monkeypatch):
    args = "test -p cua-driver-sdk --lib tests::example -- --ignored --exact --nocapture".split()
    cmd, cwd = desktop.command(args)
    assert cwd == desktop.RUST / "crates/cua-driver-sdk"
    assert cmd[1:] == ["tests::example", "--ignored", "--exact", "--nocapture"]
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: b"0 tests, 0 benchmarks\n")
    with pytest.raises(ValueError, match="no tests selected"):
        desktop.run(args)
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: b"tests::example: test\r\n")
    monkeypatch.setattr(subprocess, "call", lambda cmd, cwd, env: 101)
    assert desktop.run(args) == 101
    report = "run -p cua-driver-testkit --bin cua-e2e-report -- --results out.jsonl".split()
    assert desktop.command(report)[0][1:] == ["--results", "out.jsonl"]


@pytest.mark.skipif(not shutil.which("zstd"), reason="requires hosted image compression tool")
@pytest.mark.parametrize("windows", [False, True])
def test_roundtrip_and_rejection_of_stale_or_corrupt_binaries(desktop, monkeypatch, windows):
    real_run = subprocess.run
    monkeypatch.setattr(desktop, "HOST", "win32" if windows else "darwin")
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "a" * 40)
    release = desktop.TARGET / "release"
    release.mkdir(parents=True)

    def build(args, **kwargs):
        if args[0] != "cargo":
            return real_run(args, **kwargs)
        assert kwargs["cwd"] == desktop.RUST
        expected = "cargo build --release --locked -p cua-driver".split()
        if not windows:
            (release / ("cua-launch-helper" + desktop.EXE)).write_bytes(b"helper")
        assert args == expected
        (release / ("cua-driver" + desktop.EXE)).write_bytes(b"binary")

    monkeypatch.setattr(subprocess, "run", build)
    desktop.transfer("build", "driver", "all")
    shutil.rmtree(release)
    monkeypatch.setenv("GITHUB_RUN_ID", "other")
    with pytest.raises(ValueError, match="provenance"):
        desktop.transfer("restore", "driver", "all")
    assert not release.exists()
    (release.parent.parent / "desktop-driver.tar").unlink()
    monkeypatch.setenv("GITHUB_RUN_ID", "123")
    desktop.transfer("restore", "driver", "all")
    assert (release / ("cua-driver" + desktop.EXE)).read_bytes() == b"binary"
    if not windows:
        assert (release / ("cua-launch-helper" + desktop.EXE)).read_bytes() == b"helper"
    shutil.rmtree(release)
    monkeypatch.setattr(shutil, "copyfileobj", lambda src, dest: dest.write(b"corrupt"))
    with pytest.raises(ValueError, match="corrupt"):
        desktop.transfer("restore", "driver", "all")
    monkeypatch.setenv("CUA_E2E_SOURCE_SHA", "b" * 40)
    with pytest.raises(ValueError, match="checkout"):
        desktop.transfer("restore", "driver", "all")


@pytest.fixture
def windows_gate(desktop, monkeypatch, tmp_path):
    """Exercise the real manifest, archive and staging code with a stand-in compiler."""
    if not shutil.which("zstd"):
        pytest.skip("requires hosted image compression tool")
    monkeypatch.setattr(desktop, "HOST", "win32")
    monkeypatch.setattr(desktop, "EXE", ".exe")
    monkeypatch.setattr(desktop, "sys", SimpleNamespace(platform="win32"))
    monkeypatch.setattr(desktop, "platform", SimpleNamespace(machine=lambda: "AMD64"))
    output = tmp_path / "output"
    for key, value in dict(GITHUB_SHA="a" * 40, GITHUB_OUTPUT=str(output), GITHUB_RUN_ATTEMPT="1",
                           GITHUB_EVENT_NAME="push", CUA_E2E_GATE_WINDOWS="1", CUA_E2E_PR_DRIVER="").items():
        monkeypatch.setenv(key, value)
    driver = desktop.TARGET / "release/cua-driver.exe"
    root = tmp_path / "standalone-browser-prebuilt"
    tests = ("tests/standalone_browser_behavior_test.exe", "report/cua-e2e-report.exe",
             "test-apps/harness-electron/CuaTestHarness.Electron.exe",
             "test-apps/harness-electron/resources/app/main.js")
    for name in tests:
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(name.encode())

    def identify(args, **kwargs):
        assert kwargs["cwd"] == desktop.RUST
        if args == ["rustc", "-vV"]:
            return "host: x86_64-pc-windows-msvc\nrelease: 1.97.1"
        assert args == ["git", "rev-parse", "HEAD"]
        return "a" * 40

    real_run = subprocess.run
    builds = []

    def build(args, **kwargs):
        if args[0] != "cargo":
            return real_run(args, **kwargs)
        assert kwargs == {"cwd": desktop.RUST, "check": True}
        assert args == "cargo build --release --locked -p cua-driver".split()
        assert os.environ["CUA_DRIVER_SOURCE_SHA"] == "a" * 40
        builds.append(args)
        driver.parent.mkdir(parents=True, exist_ok=True)
        driver.write_bytes(b"release")

    monkeypatch.setattr(subprocess, "check_output", identify)
    monkeypatch.setattr(subprocess, "run", build)
    for part in ("driver", "browser"):
        desktop.transfer("build", part, "all")
        proof = output.read_text().splitlines()[-1].removeprefix("proof=")
        assert re.fullmatch("1:[a-f0-9]{64}", proof)
        monkeypatch.setenv(f"CUA_E2E_GATE_{part.upper()}_PROOF", proof)
    driver.unlink()
    return SimpleNamespace(root=root, tests=tests, builds=builds, driver=driver,
                           archive=tmp_path / "desktop-driver.tar.zst")


def test_windows_gate_shares_exact_bytes_and_allows_only_its_producer_on_retry(desktop, windows_gate, monkeypatch):
    desktop.transfer("restore", "driver", "all")
    native = windows_gate.driver.read_bytes()
    windows_gate.driver.unlink()
    # A failed-shard rerun keeps the original producers' outputs.
    monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "2")
    desktop.transfer("restore", "browser", "all")
    assert (windows_gate.root / "driver/cua-driver.exe").read_bytes() == native == b"release"
    assert len(windows_gate.builds) == 1


@pytest.mark.parametrize("part,problem", [
    (part, problem) for part in ("driver", "browser") for problem in (
        "driver-digest", "run", "sha", "platform", "arch", "pr", "fast", "profile",
        "stale-driver", "future", "missing-proof",
    )
] + [("browser", problem) for problem in (
    "browser-digest", "resource", "driver-in-tests", "missing-test", "stale-tests",
)])
def test_windows_gate_refuses_unverified_inputs(desktop, windows_gate, monkeypatch, part, problem):
    w = windows_gate
    proof = "CUA_E2E_GATE_DRIVER_PROOF"
    if problem == "driver-digest":
        w.archive.write_bytes(b"bad archive")
    elif problem == "browser-digest":
        monkeypatch.setenv("CUA_E2E_GATE_BROWSER_PROOF", "1:" + "0" * 64)
    elif problem == "resource":
        (w.root / w.tests[-1]).write_bytes(b"changed")
    elif problem == "driver-in-tests":
        (w.root / "driver").mkdir()
        (w.root / "driver/cua-driver.exe").write_bytes(b"other")
    elif problem == "missing-test":
        (w.root / w.tests[0]).unlink()
    elif problem == "platform":
        monkeypatch.setattr(desktop.sys, "platform", "linux")
    elif problem == "arch":
        monkeypatch.setattr(desktop.platform, "machine", lambda: "ARM64")
    elif problem in ("stale-driver", "stale-tests"):
        if problem == "stale-tests":
            proof = "CUA_E2E_GATE_BROWSER_PROOF"
        monkeypatch.setenv("GITHUB_RUN_ATTEMPT", "2")
        # The producer reran but the download served the first attempt.
        monkeypatch.setenv(proof, "2:" + os.environ[proof].split(":")[1])
    elif problem == "future":
        monkeypatch.setenv(proof, "3:" + os.environ[proof].split(":")[1])
    elif problem == "missing-proof":
        monkeypatch.delenv(proof)
    elif problem != "profile":
        key, value = {"sha": ("GITHUB_SHA", "b" * 40), "run": ("GITHUB_RUN_ID", "456"),
                      "pr": ("GITHUB_EVENT_NAME", "pull_request"), "fast": ("CUA_E2E_PR_DRIVER", "pr.exe")}[problem]
        monkeypatch.setenv(key, value)
    with pytest.raises(ValueError):
        desktop.transfer("restore", part, "queue" if problem == "profile" else "all")
    assert not w.driver.exists()
    if problem != "driver-in-tests":
        assert not (w.root / "driver/cua-driver.exe").exists()


@pytest.mark.parametrize("part", ["driver", "browser"])
def test_windows_gate_rejects_an_incompatible_compiler_before_publishing(desktop, windows_gate, monkeypatch, part):
    def wrong_host(args, **kwargs):
        return "host: x86_64-pc-windows-gnu" if args[0] == "rustc" else "a" * 40

    monkeypatch.setattr(subprocess, "check_output", wrong_host)
    with pytest.raises(ValueError, match="MSVC toolchain"):
        desktop.transfer("build", part, "all")
    assert len(windows_gate.builds) == 1


def test_hosted_recording_and_retry_policy(tmp_path):
    for os_name in ("linux", "windows", "macos", "standalone-browsers"):
        workflow = yaml.safe_load((ROOT / f".github/workflows/e2e-rust-{os_name}.yml").read_text())
        assert workflow["env"]["CUA_E2E_VIDEO"] == "${{ vars.CUA_E2E_VIDEO || 'retry' }}"
        if os_name != "standalone-browsers":
            assert workflow["env"]["CUA_E2E_WARM_FIXTURES"] == "1"
        if os_name == "linux":
            assert workflow["jobs"]["verify-skill"]["env"]["CUA_E2E_VIDEO"] == "always"
    if not shutil.which("jq"):
        pytest.skip("retry bookkeeping needs jq")
    subprocess.run(["bash", "-euc", r"""
        source "$1"
        cd "$2"
        export CUA_E2E_RESULTS_FILE="$PWD/results.jsonl" CUA_E2E_DECLARATIONS_FILE="$PWD/cases.jsonl"
        export CUA_E2E_VIDEO=retry CUA_E2E_RETRY_ONCE=1 CUA_E2E_RECORDINGS_ROOT="$PWD/recordings"
        mkdir recordings
        touch results.jsonl cases.jsonl
        attempt() {
            echo "$CUA_E2E_VIDEO" >> results.jsonl
            mkdir "recordings/$CUA_E2E_VIDEO"
            test "$CUA_E2E_VIDEO" = always
        }
        cua_e2e_run_case example example.log "$PWD" attempt
        test "$CUA_E2E_VIDEO" = retry
        test "$(cat retried-attempts/example/results.jsonl)" = retry
        test -d retried-attempts/example/recordings/retry
        test "$(cat results.jsonl)" = always
        test -d recordings/always
    """, "_", ROOT / "scripts/ci/lib/e2e-retry-once.sh", tmp_path], check=True)


@pytest.mark.skipif(not shutil.which("jq"), reason="retry bookkeeping needs jq")
@pytest.mark.parametrize("retry_exit", [0, 101])
def test_hosted_browser_does_not_wait_for_inherited_stderr(tmp_path, retry_exit):
    hosted = (ROOT / "scripts/ci/macos/run-hosted-rust-e2e.sh").read_text()
    assert "CUA_E2E_BROWSER_STDERR=1" in hosted and "CUA_E2E_LOG_TO_FILE=1" in hosted
    # Model the updater holding the test's stderr open until *after* both
    # attempts finish. With a tee pipeline the first attempt cannot return.
    result = subprocess.run(["bash", "-euc", r"""
        source "$1"
        cd "$2"
        export CUA_E2E_RESULTS_FILE="$PWD/results.jsonl" CUA_E2E_LOG_TO_FILE=1
        export CUA_E2E_VIDEO=retry CUA_E2E_RETRY_ONCE=1
        touch results.jsonl
        attempt() {
            echo "test $CUA_E2E_VIDEO"
            (
                for _ in {1..200}; do
                    if [[ -e finished ]]; then
                        echo "late $CUA_E2E_VIDEO" >&2
                        touch "done-$CUA_E2E_VIDEO"
                        exit
                    fi
                    sleep 0.02
                done
            ) &
            echo "$CUA_E2E_VIDEO" >> results.jsonl
            [[ $CUA_E2E_VIDEO == always ]] || return 42
            return "$1"
        }
        status=0
        cua_e2e_run_case example example.log "$PWD" attempt "$3" || status=$?
        touch finished
        for _ in {1..200}; do
            [[ -e done-retry && -e done-always ]] && break
            sleep 0.02
        done
        exit "$status"
    """, "_", ROOT / "scripts/ci/lib/e2e-retry-once.sh", tmp_path, str(retry_exit)],
        capture_output=True, text=True, timeout=15)
    assert result.returncode == retry_exit, result.stderr
    assert "test retry" in result.stdout and "test always" in result.stdout
    assert (tmp_path / "retried-attempts/example/attempt1.log").read_text() == "test retry\nlate retry\n"
    assert (tmp_path / "example.log").read_text() == "test always\nlate always\n"
    assert (tmp_path / "results.jsonl").read_text() == "always\n"
    assert (tmp_path / "flaky-cases.jsonl").exists() == (retry_exit == 0)


def test_browser_shards_keep_each_product_and_case_once(tmp_path):
    jobs = yaml.safe_load((ROOT / ".github/workflows/e2e-rust-standalone-browsers.yml").read_text())["jobs"]
    windows = jobs["browser-windows"]
    assert windows["env"]["CUA_E2E_BROWSER_SHARD"] == "${{ matrix.products }}"
    assert [x["products"] for x in windows["strategy"]["matrix"]["include"]] == ["chrome", "edge"]
    ps = (ROOT / "scripts/ci/windows/run-rust-standalone-browser-e2e.ps1").read_text()
    assert '"chrome" { "edge" }' in ps and '"edge" { "chrome" }' in ps
    assert "github.run_attempt > 1 && 'always'" in windows["env"]["CUA_E2E_VIDEO"]
    assert "if ($testExit -ne 0)" in ps and "$failureCount++" in ps
    assert "No result for $testName" in ps

    # Exercise the actual Darwin loop without a desktop, including exact
    # selection, the mandatory report and the zero-match failure path.
    runner = (ROOT / "scripts/ci/run-rust-standalone-browser-e2e.sh").read_text()
    start = runner.index('if [[ "${HOST_OS}" == Linux && "${CUA_E2E_WAYLAND_SESSION:-}"')
    selection = runner[start:runner.index("# shellcheck source=lib/e2e-retry-once.sh")]
    loop = runner[runner.index("failure_count=0"):]
    script = r"""
        HOST_OS=Darwin
        ARTIFACT_DIR="$PWD"
        export CUA_E2E_BROWSER_SHARD="$1"
        export CUA_E2E_RESULTS_FILE="$PWD/results" CUA_E2E_DECLARATIONS_FILE="$PWD/cases"
        export CUA_E2E_ENVIRONMENT_FILE="$PWD/environment"
        : > results
        evidence_flag=--require-trajectory
        test_dir="$PWD"
        report_dir="$PWD"
        test_cmd=(test-bin)
        report_cmd=(report)
        report() { [[ " $* " == *" --require-trajectory "* ]]; }
        cua_e2e_run_case() {
            [[ "$*" == *" --ignored --exact --nocapture --test-threads=1" ]] || return 1
            if [[ "$2" != *"$skip"* ]]; then echo "$1 $CUA_E2E_BROWSER_PRODUCTS" >> results; fi
        }
        skip="$2"
    """ + selection + loop

    def invoke(product, skip="none", check=True):
        return subprocess.run(["bash", "-euc", script, "_", product, skip],
                              cwd=tmp_path, capture_output=True, text=True, check=check)

    rust = (ROOT / "libs/cua-driver/rust/crates/cua-driver-e2e/tests/standalone_browser_behavior_test.rs").read_text()
    # Check every common and macOS case against its Rust declaration. The
    # other cases require Linux features or exercise non-macOS policy.
    expected = set(re.findall(r"standalone_browser_test!\(\s*(\w+),", rust)) - {
        "standalone_browser_capture_bound_pixel_click_background_refusal",
        "standalone_browser_capture_bound_pixel_click_background_control",
        "standalone_browser_generic_wayland_existing_profile_refusal",
        "standalone_browser_existing_profile_standard_refusal",
    }
    assert "standalone_browser_cdp_modal" in expected
    rows = []
    for product in ("chrome", "edge"):
        invoke(product)
        group = [line.split() for line in (tmp_path / "results").read_text().splitlines()]
        assert group[0][1] == product
        assert {name for name, _ in group} == expected
        assert {p for _, p in group} == {"chrome", "edge"}
        rows.extend((name, p) for name, p in group)
    assert len(rows) == len(set(rows))
    assert set(rows) == {(name, p) for name, _ in rows for p in ("chrome", "edge")}
    assert invoke("safari", check=False).returncode != 0
    assert invoke("chrome", "standalone_browser_cdp_modal", check=False).returncode != 0


@pytest.mark.skipif(sys.platform != "linux" or not shutil.which("zstd"), reason="hosted Linux bundle")
def test_linux_lanes_execute_the_transferred_tests_without_rebuilding(desktop, tmp_path, monkeypatch):
    """Run the real packager, restore, libtest adapter, retry wrapper and launcher."""
    rust = tmp_path / "libs/cua-driver/rust"
    for package in ("cua-driver", "cua-driver-e2e", "cua-driver-sdk", "cua-driver-testkit"):
        (rust / "crates" / package).mkdir(parents=True)
    monkeypatch.setattr(desktop, "RUST", rust)
    monkeypatch.setattr(desktop, "TARGET", rust / "target")
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    for name in ("lib/desktop_e2e.py", "lib/e2e-retry-once.sh", "linux/run-rust-e2e.sh"):
        path = Path("scripts/ci") / name
        (tmp_path / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / path, tmp_path / path)

    def executable(path, script):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/bash\nset -eu\n" + script + "\n")
        path.chmod(0o755)

    monkeypatch.setenv("PATH", f"{tmp_path}/bin:{os.environ['PATH']}")
    executable(tmp_path / "bin/git", 'echo "$CUA_E2E_SOURCE_SHA"')
    executable(tmp_path / "bin/cargo", "exit 99")
    for tool in ("ffprobe", "ffmpeg"):
        executable(tmp_path / f"bin/{tool}", "exit 0")
    executable(rust.parent / "tests/fixtures/build/linux.sh", """
        for name in Electron Tauri Gtk3 Gtk4; do
            dir="$CUA_TEST_APPS_ROOT/harness-${name,,}"
            mkdir -p "$dir"
            touch "$dir/CuaTestHarness.$name"
            chmod +x "$dir/CuaTestHarness.$name"
        done
    """)
    executable(rust / "target/release/cua-driver", "exit 0")
    for name, path in desktop.test_paths("all").items():
        executable(path, """
            test "$PWD" = "$CARGO_MANIFEST_DIR"
            test -x "$CUA_TEST_DRIVER_BIN"
            if [[ "$*" == *--list ]]; then echo 'example: test'; exit 0; fi
            echo "${0##*/} $*" >> "$TRACE"
            if [[ "${0##*/}" == e2e_environment_preflight_test ]]; then
                mkdir -p "$CUA_E2E_RECORDINGS_ROOT/environment-preflight-test"
                touch "$CUA_E2E_RECORDINGS_ROOT/environment-preflight-test/recording.mp4"
            fi
        """)
    real_run = subprocess.run
    with monkeypatch.context() as patch:
        patch.setattr(desktop, "compile_tests", lambda _: None)
        patch.setattr(subprocess, "run", lambda cmd, **kw: None if cmd[0] == "cargo" else real_run(cmd, **kw))
        for part in ("driver", "tests"):
            desktop.transfer("build", part, "all")

    def launch(lane, shard=""):
        shutil.rmtree(desktop.TARGET)
        trace = tmp_path / (shard or lane)
        env = dict(os.environ, TRACE=str(trace), WAYLAND_DISPLAY="", CUA_E2E_INTERNAL_LANE=lane,
                   CUA_E2E_HARNESS_FILTER=shard, CUA_E2E_SHARED_SHARD=shard)
        subprocess.run([tmp_path / "scripts/ci/linux/run-rust-e2e.sh"], cwd=tmp_path, env=env, check=True)
        calls = trace.read_text().splitlines()
        assert calls[0].startswith("e2e_environment_preflight_test --ignored --exact canonical_e2e_environment_is_ready")
        assert calls[-1].startswith("cua-e2e-report --declarations ")
        return [call.split()[0] for call in calls[1:-1]]

    electron, tauri = launch("shared", "electron"), launch("shared", "tauri")
    native, capture, verify = launch("native"), launch("capture"), launch("verify")
    assert verify == ["cross_platform_behavior_test"]
    assert electron.count("cross_platform_behavior_test") == tauri.count("cross_platform_behavior_test") == 2
    assert "chromium_tree_wake_linux_test" in electron
    for name in ("cua_driver_sdk", "runtime_configuration"):
        assert native.count(name) == 1 and name not in electron + tauri + capture
    all_calls = electron + tauri + native + capture
    assert set(all_calls) == set(desktop.test_paths("all")) - {
        "cua-driver", "cua-e2e-report", "e2e_environment_preflight_test",
    }
    assert all(all_calls.count(name) == 1 for name in set(all_calls) - {"cross_platform_behavior_test"})


@pytest.mark.parametrize("host,signing,override,allowed", [
    ("Linux", "0", {}, True),
    ("Linux", "0", {"CUA_DRIVER_SOURCE_SHA": "b" * 40}, False),
    ("Linux", "0", {"GITHUB_ACTIONS": "false"}, False),
    ("Linux", "0", {"RUNNER_ENVIRONMENT": "self-hosted"}, False),
    ("Linux", "0", {"BUILD_CONFIG": "debug"}, False),
    ("Darwin", "0", {}, False),
    ("Darwin", "1", {}, True),
])
def test_desktop_installer_accepts_only_exact_hosted_release_builds(host, signing, override, allowed):
    installer = (ROOT / "libs/cua-driver/scripts/_install-local-rust.sh").read_text()
    guard = installer[installer.index('if [ -n "${CUA_E2E_DESKTOP:-}" ]'):installer.index('BUILT_BINARY=')]
    env = dict(OS=host, GITHUB_ACTIONS="true", RUNNER_ENVIRONMENT="github-hosted", BUILD_CONFIG="release",
               CUA_DRIVER_REQUIRE_STABLE_SIGNING=signing, REPO_ROOT="/rust", CUA_E2E_DESKTOP="all",
               CUA_DRIVER_SOURCE_SHA="a" * 40, CUA_E2E_SOURCE_SHA="a" * 40)
    # Exercise the real installer guard without modifying the host installation.
    script = 'cargo() { exit 99; }; python3() { echo "$@"; }\n' + guard
    res = subprocess.run(["bash", "-euc", script], env={**env, **override}, capture_output=True, text=True)
    if allowed:
        assert res.returncode == 0 and res.stdout.endswith("/desktop_e2e.py restore driver\n")
    else:
        assert res.returncode == 1 and "Desktop build transfer requires" in res.stderr


@pytest.mark.skipif(not shutil.which("zstd"), reason="requires hosted image compression tool")
def test_windows_fast_driver_only_rewraps_the_selected_pr_binary(desktop, monkeypatch):
    monkeypatch.setattr(desktop, "HOST", "win32")
    monkeypatch.setattr(desktop, "EXE", ".exe")
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "a" * 40)
    binary = desktop.TARGET / "release/cua-driver.exe"
    binary.parent.mkdir(parents=True)
    binary.write_bytes(b"verified")
    for event, sha, path in [("push", "a", binary), ("merge_group", "a", binary),
                             ("pull_request", "b", binary), ("pull_request", "a", binary.with_suffix(".other"))]:
        monkeypatch.setenv("GITHUB_EVENT_NAME", event)
        monkeypatch.setenv("GITHUB_SHA", sha * 40)
        monkeypatch.setenv("CUA_E2E_PR_DRIVER", str(path))
        with pytest.raises(ValueError, match="prebuilt PR driver"):
            desktop.transfer("build", "driver", "queue")
    monkeypatch.setenv("CUA_E2E_PR_DRIVER", str(binary))
    real_run = subprocess.run

    def compress(args, **kwargs):
        assert args[0] == "zstd"
        return real_run(args, **kwargs)

    monkeypatch.setattr(subprocess, "run", compress)
    desktop.transfer("build", "driver", "queue")
    binary.unlink()
    desktop.transfer("restore", "driver", "queue")
    assert binary.read_bytes() == b"verified"
