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
        history = (ROOT / "libs/cua-driver/scripts/install-local.ps1").read_text()
        assert "verify driver" in history and "-not $NoAutoStart -or -not $NoPathUpdate" in history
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
        assert "computer_history_cross_platform_test" in shared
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
        assert env["CARGO_PROFILE_TEST_DEBUG"] == "0"
        return "\n".join(map(json.dumps, events)).encode()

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
def test_roundtrip_and_rejection_of_stale_or_corrupt_binaries(desktop, monkeypatch):
    real_run = subprocess.run
    monkeypatch.setattr(desktop, "WINDOWS", True)
    monkeypatch.setattr(subprocess, "check_output", lambda *a, **kw: "a" * 40)
    release = desktop.TARGET / "release"
    release.mkdir(parents=True)

    def build(args, **kwargs):
        if args[0] != "cargo":
            return real_run(args, **kwargs)
        assert kwargs["cwd"] == desktop.RUST
        assert args == "cargo build --release --locked -p cua-driver -p cua-driver-uia -p cursor-theme-cli".split()
        for name in ("cua-driver", "cua-driver-uia", "cua-cursor-theme"):
            (release / (name + desktop.EXE)).write_bytes(b"binary")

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
    desktop.transfer("verify", "driver", "all")
    (release / ("cua-driver" + desktop.EXE)).write_bytes(b"corrupt")
    with pytest.raises(ValueError, match="corrupt"):
        desktop.transfer("verify", "driver", "all")
    monkeypatch.setenv("CUA_E2E_SOURCE_SHA", "b" * 40)
    with pytest.raises(ValueError, match="checkout"):
        desktop.transfer("restore", "driver", "all")
