"""The transfer optimization must keep the exact test surface and checkout."""

import json
from pathlib import Path
import re
import shutil
import subprocess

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


@pytest.mark.parametrize("windows", [True, False])
def test_batched_targets_match_the_runner(desktop, monkeypatch, windows):
    monkeypatch.setattr(desktop, "WINDOWS", windows)
    if windows:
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
    if windows:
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
    ("windows", "desktop-build", ["shared", "native", "capture"]),
])
def test_same_run_producers_required(desktop, platform, producer, consumers):
    jobs = yaml.safe_load((ROOT / f".github/workflows/e2e-rust-{platform}.yml").read_text())["jobs"]
    build = jobs[producer]
    assert build["strategy"]["matrix"]["part"] == ["driver", "tests"]
    upload = next(s["with"] for s in build["steps"] if "upload-artifact@" in s.get("uses", ""))
    assert upload["retention-days"] == 1
    assert upload["if-no-files-found"] == "error"
    assert upload["name"].startswith(f"desktop-{platform}-")
    assert upload["path"].endswith("desktop-${{ matrix.part }}.tar.zst")
    for name in consumers:
        job = jobs[name]
        assert producer in job["needs"]
        assert f"needs.{producer}.result == 'success'" in job["if"]
        download = next(s["with"] for s in job["steps"]
                        if s.get("uses") == "./.github/actions/download-fresh-artifact")
        assert download == dict(pattern=upload["name"].replace("${{ matrix.part }}", "*"),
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
    monkeypatch.setattr(desktop, "WINDOWS", True)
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
    monkeypatch.setattr(desktop, "WINDOWS", windows)
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "a" * 40)
    release = desktop.TARGET / "release"
    release.mkdir(parents=True)

    def build(args, **kwargs):
        if args[0] != "cargo":
            return real_run(args, **kwargs)
        assert kwargs["cwd"] == desktop.RUST
        expected = "cargo build --release --locked -p cua-driver".split()
        if not windows:
            expected.extend(["-p", "cursor-theme-cli"])
            (release / ("cua-cursor-theme" + desktop.EXE)).write_bytes(b"cursor")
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
        assert (release / ("cua-cursor-theme" + desktop.EXE)).read_bytes() == b"cursor"
    shutil.rmtree(release)
    monkeypatch.setattr(shutil, "copyfileobj", lambda src, dest: dest.write(b"corrupt"))
    with pytest.raises(ValueError, match="corrupt"):
        desktop.transfer("restore", "driver", "all")
    monkeypatch.setenv("CUA_E2E_SOURCE_SHA", "b" * 40)
    with pytest.raises(ValueError, match="checkout"):
        desktop.transfer("restore", "driver", "all")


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
