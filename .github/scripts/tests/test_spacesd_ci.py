# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Coverage and compiler cache wiring for the spacesd jobs."""

import os
from pathlib import Path
import shutil
import subprocess

import pytest
import yaml

ROOT = Path(__file__).resolve().parents[3]
WORKFLOW = yaml.safe_load((ROOT / ".github/workflows/ci-cua-spacesd.yml").read_text())
JOBS = WORKFLOW["jobs"]
CACHE = "./.github/actions/rust-cache"
HELPER = "scripts/ci/lib/docker-sccache.sh"
CORE = "libs/cua-spacesd/scripts/ci/linux-core-tests.sh"
RELAY = "libs/cua-spacesd/scripts/ci/relay-e2e.sh"
IMAGE = "libs/images/linux/build-spacesd-linux.sh"


def test_only_the_hosted_relay_checks_are_linux_only():
    test = {s.get("name"): s for s in JOBS["test"]["steps"]}
    lint = {s.get("name"): s for s in JOBS["clippy"]["steps"]}
    assert not any("cargo clippy" in s.get("run", "") for s in JOBS["test"]["steps"])
    for step in (test["Format"], test["Test"], test["Doctests"], lint["Clippy"]):
        assert "if" not in step
    assert "cargo nextest run --workspace --locked" in test["Test"]["run"]
    assert "cargo clippy --workspace --all-targets --locked -- -D warnings" in lint["Clippy"]["run"]
    hosted = test["Test (cua-relay hosted features)"]
    hosted_lint = lint["Clippy (cua-relay hosted features)"]
    for step in (test["Format (cua-relay hosted features)"], hosted, hosted_lint):
        assert step["if"] == "runner.os == 'Linux'"
    assert "-p cua-relay --features hosted" in hosted["run"]
    assert "-p cua-spacesd-server --features relay-hosted --test mesh_metering" in hosted["run"]
    assert "--features cua-relay/hosted,cua-spacesd-server/relay-hosted" in hosted_lint["run"]


def test_docker_shards_restore_one_cache_before_either_build():
    for event in ("pull_request", "push"):
        assert {HELPER, ".github/actions/rust-cache/**"} <= set(WORKFLOW[True][event]["paths"])
    steps = JOBS["relay-e2e"]["steps"]
    cache = next(s for s in steps if s.get("uses") == CACHE)
    assert "if" not in cache
    assert cache["with"]["shared-key"] == "libs-cua-spacesd-docker"
    assert "libs-cua-spacesd-clippy" == next(
        s["with"]["shared-key"] for s in JOBS["clippy"]["steps"] if s.get("uses") == CACHE
    )
    for script in (CORE, RELAY):
        assert any(Path(script).name in s.get("run", "") for s in steps[steps.index(cache) + 1:])


@pytest.mark.parametrize("script", [CORE, RELAY, IMAGE])
@pytest.mark.parametrize("mode,status", [("cached", 0), ("cached", 23), ("off", 0), ("local", 0)])
def test_docker_cache_mount_flush_and_host_cleanup(tmp_path, script, mode, status):
    # Exercise the real entry points and their EXIT traps without building images.
    for path in (script, HELPER):
        (tmp_path / path).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / path, tmp_path / path)
    cache = tmp_path / "runner cache"
    cache.mkdir()
    stubs = tmp_path / "bin"
    stubs.mkdir()
    for name, command in {
        "file": "echo 'ELF statically linked'",
        "sccache": "exit 0",
        "sleep": "exit 0",
        "sudo": r'printf "%s\0" "$@" >> "$RUNNER_TEMP/calls"',
        "docker": r"""
if [[ "$1" == run && " $* " == *" CARGO_TARGET_DIR=/target "* ]]; then
    bash -n -c "${!#}" || exit 99
    printf '%s\0' "$@" > "$RUNNER_TEMP/build"
    printf 'build\0' >> "$RUNNER_TEMP/calls"
    exit "$BUILD_STATUS"
fi
[[ "$*" != *"/sccache"* ]] || exit 98
""",
    }.items():
        (stubs / name).write_text("#!/usr/bin/env bash\n" + command + "\n")
        (stubs / name).chmod(0o755)
    env = dict(PATH=f"{stubs}:{os.environ['PATH']}", RUNNER_TEMP=str(tmp_path), SCCACHE_DIR=str(cache),
               GITHUB_ACTIONS="false" if mode == "local" else "true", BUILD_STATUS=str(status),
               DOCKER_SCCACHE_OFF="1" if mode == "off" else "0")
    run = subprocess.run(["bash", script], cwd=tmp_path, env=env, capture_output=True, text=True, timeout=10)
    assert run.returncode == status, run.stderr
    args = (tmp_path / "build").read_text().split("\0")[:-1]
    assert "docker_sccache_stop ()" in args[-1]
    assert args[-1].index("trap docker_sccache_stop EXIT") < args[-1].index("cargo ")
    for arg in (f"{stubs}/sccache:/usr/local/bin/sccache:ro", f"{cache}:/sccache",
                "SCCACHE_DIR=/sccache", "RUSTC_WRAPPER=/usr/local/bin/sccache", "CARGO_INCREMENTAL=0"):
        assert (arg in args) == (mode != "off")
    calls = (tmp_path / "calls").read_text().split("\0")[:-1]
    expected = ["chown", "-R", f"{os.getuid()}:{os.getgid()}", "--", str(cache)] if mode == "cached" else []
    assert calls == ["build", *expected]
