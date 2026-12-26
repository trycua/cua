# SPDX-License-Identifier: FSL-1.1-Apache-2.0
"""Run the actual apt-install shell steps with no root, network or real dpkg."""

import os
from pathlib import Path
import subprocess

import pytest
import yaml

GITHUB = Path(__file__).resolve().parents[2]
ACTION = yaml.safe_load((GITHUB / "actions/apt-install/action.yml").read_text())
STEPS = ACTION["runs"]["steps"]
PLAN = next(s["run"] for s in STEPS if s.get("id") == "plan")
INSTALL = next(s["run"] for s in STEPS if s.get("name") == "Install packages")


PLAN_STUBS = r"""
sudo() { echo "$*" >> sudo.log; }
dpkg-query() {
  echo "$*" >> query.log
  echo installed
  case "$STATE" in
    installed) echo installed ;;
    unpacked) echo unpacked ;;
    missing) return 1 ;;
  esac
}
"""


def plan(tmp_path, packages, install_only="", os_name="ubuntu26", state="missing"):
    out = tmp_path / "output"
    out.write_text("")
    env = dict(os.environ, GITHUB_OUTPUT=str(out), RUNNER_ARCH="X64", ImageOS=os_name, STATE=state,
               ImageVersion="20261214.36.1", PACKAGES=packages, INSTALL_ONLY=install_only)
    subprocess.run(["bash", "-ec", PLAN_STUBS + PLAN], cwd=tmp_path, check=True, env=env)
    return dict(line.split("=", 1) for line in out.read_text().splitlines())


def test_runtime_install_uses_the_build_cache_read_only(tmp_path):
    prep = yaml.safe_load((GITHUB / "actions/linux-rust-prep/action.yml").read_text())
    deps = next(s["with"] for s in prep["runs"]["steps"] if s.get("uses") == "./.github/actions/apt-install")
    assert deps["install-only"] == "${{ inputs.runtime-packages }}"
    assert prep["inputs"]["runtime-packages"]["default"] == ""
    jobs = yaml.safe_load((GITHUB / "workflows/e2e-cua-sdk.yml").read_text())["jobs"]
    for job in ["build-sdk", "build-cli", "build-fixtures", "build-rust-tests"]:
        assert jobs[job]["runs-on"] == jobs["shard"]["runs-on"]
        step = next(s for s in jobs[job]["steps"] if s.get("uses") == "./.github/actions/linux-rust-prep")
        assert "runtime-packages" not in step.get("with", {})
    shard = next(s["with"] for s in jobs["shard"]["steps"] if s.get("uses") == "./.github/actions/linux-rust-prep")
    build = plan(tmp_path, deps["packages"])
    runtime = plan(tmp_path, deps["packages"], shard["runtime-packages"])
    assert build["key"] == runtime["key"] and build["prefix"] == runtime["prefix"]
    assert build["key"] != plan(tmp_path, deps["packages"], os_name="ubuntu24")["key"]
    assert "build-essential" in build["packages"].split()
    assert set(runtime["packages"].split()) == {
        "libx11-6", "libxi6", "libxtst6", "libxext6", "libwayland-client0", "libxkbcommon0",
    }
    save = next(s for s in STEPS if s.get("uses", "").startswith("actions/cache/save@"))
    assert "inputs.install-only == ''" in save["if"] and "inputs.save != 'false'" in save["if"]


@pytest.mark.parametrize("state", ["installed", "missing", "unpacked"])
def test_skip_restore_and_install_only_if_all_runtime_libraries_are_installed(tmp_path, state):
    build = plan(tmp_path, "libxi-dev libxtst-dev", "libxtst6 libxi6", state=state)
    assert (tmp_path / "query.log").read_text().strip().endswith(" -- libxi6 libxtst6")
    assert build["ready"] == ("true" if state == "installed" else "false")
    assert (tmp_path / "sudo.log").exists() == (state != "installed")
    for step in STEPS:
        if step.get("id") == "restore" or step.get("name") == "Install packages":
            assert step["if"] == "steps.plan.outputs.ready != 'true'"


def test_cache_key_stays_compatible_with_sorted_package_lists(tmp_path):
    build = plan(tmp_path, "  musl-tools\n musl-tools  ")
    assert build["ready"] == "false" and not (tmp_path / "query.log").exists()
    assert build["packages"] == "musl-tools"
    assert build["prefix"] == "apt-v1-ubuntu26-X64-4574c4bd7428dbdd-"
    assert build["key"] == build["prefix"] + "20261214.36.1"
    assert plan(tmp_path, "a b") == plan(tmp_path, "b\n a\t b")


# Each named failure fires once. After an interrupted unpack, apt commands
# stay blocked until dpkg processes the interruption, as on #10260.
STUBS = r"""
read -ra failures <<< "$FAILURES"
next=0
sleep() { :; }
timeout() {
  local limit=$1
  shift
  "$@"
}
sudo() {
  local phase
  case "$1 $2" in
    'apt-get update') phase=update ;;
    'apt-get install')
      case " $* " in
        *' --download-only '*) phase=download ;;
        *' --no-download '*) phase=unpack ;;
        *)
          if [[ "${ALLOW_LOCAL_UNPACK:-0}" == 1 && " $* " != *' --fix-broken '* ]]; then
            phase=unpack
          else
            echo 'unbounded install' >&2
            exit 99
          fi
          ;;
      esac
      if [[ " $* " == *' --fix-broken '* ]]; then
        [[ -f broken && " $* " == *' --no-remove '* ]] || exit 95
        phase="fix-$phase"
      elif [[ -f broken ]]; then
        exit 94
      fi ;;
    'dpkg --configure') [[ "$3" == -a ]] || exit 98; phase=repair ;;
    'apt-get autoclean') echo clean >> trace; return 0 ;;
    'sed -i') echo mirror >> trace; return 0 ;;
    'chown '*|'rm '*) return 0 ;;
    *) echo "unexpected sudo $*" >&2; exit 97 ;;
  esac
  echo "$phase $limit $*" >> trace
  if [[ -f interrupted && "$phase" != repair ]]; then
    echo "dpkg was interrupted" >&2
    return 100
  fi
  if [[ "$phase" == repair && "${failures[next]:-}" == missing-dependency ]]; then
    next=$((next + 1))
    rm -f interrupted
    touch broken
    return 1
  fi
  if [[ "$phase" == fix-unpack ]]; then rm -f broken; fi
  if [[ "$phase" == download ]]; then touch "$DIR/kept.deb"; fi
  if [[ "$phase" == "${failures[next]:-}" ]]; then
    next=$((next + 1))
    if [[ "$phase" == unpack ]]; then touch interrupted; fi
    return 124
  fi
  if [[ "$phase" == repair ]]; then rm -f interrupted; fi
  if [[ "$phase" == unpack ]]; then [[ -f "$DIR/kept.deb" ]] || exit 96; fi
  return 0
}
"""


def _run_install(tmp_path, failures="", success=True, packages="libei1 libxi6", allow_local_unpack=False):
    env = dict(os.environ, DIR=str(tmp_path / "archives"), PACKAGES=packages, FAILURES=failures,
               ALLOW_LOCAL_UNPACK="1" if allow_local_unpack else "0")
    result = subprocess.run(["bash", "-ec", STUBS + INSTALL], env=env, cwd=tmp_path,
                            capture_output=True, text=True, timeout=5)
    assert result.returncode == (0 if success else 1), result.stdout + result.stderr
    trace = (tmp_path / "trace").read_text().splitlines()
    first_pkg = packages.split()[0]
    for line in trace:
        if line.startswith(("download ", "unpack ", "fix-")):
            assert f"Dir::Cache::Archives={env['DIR']}" in line
            assert "--no-install-recommends" in line
            if line.startswith("fix-"):
                assert line.endswith(" --fix-broken --no-remove") and first_pkg not in line
            else:
                assert line.endswith(f" {packages}")
    return trace, result.stdout


def install(tmp_path, failures="", success=True):
    trace, output = _run_install(tmp_path, failures=failures, success=success)
    return [" ".join(line.split()[:2]) for line in trace], output


def test_download_and_local_unpack_have_separate_deadlines(tmp_path):
    steps, _ = install(tmp_path)
    assert steps == ["update 300", "download 300", "unpack 900", "clean"]


@pytest.mark.parametrize("failure", ["update", "download"])
def test_network_timeout_changes_mirror_and_retries_before_unpack(tmp_path, failure):
    steps, output = install(tmp_path, failure)
    first = ["update 300"] if failure == "update" else ["update 300", "download 300"]
    assert steps == first + ["mirror", "repair 900", "update 300", "download 300", "unpack 900", "clean"]
    assert f"{failure} failed" in output


def test_interrupted_unpack_recovers_before_next_apt_command(tmp_path):
    steps, output = install(tmp_path, "unpack repair")
    assert steps == ["update 300", "download 300", "unpack 900", "repair 900",
                     "repair 900", "update 300", "download 300", "unpack 900", "clean"]
    assert "unpack failed" in output and "dpkg recovery failed" in output


def test_missing_dependency_is_repaired_before_repeating_the_install(tmp_path):
    steps, _ = install(tmp_path, "unpack missing-dependency")
    assert steps == ["update 300", "download 300", "unpack 900", "repair 900", "update 300",
                     "fix-download 300", "fix-unpack 900", "download 300", "unpack 900", "clean"]


@pytest.mark.parametrize("failure", ["update", "download", "unpack"])
def test_exhaustion_fails_without_cleaning_or_saving(tmp_path, failure):
    steps, output = install(tmp_path, " ".join([failure] * 3), success=False)
    assert steps.count("repair 900") == 2
    assert steps.count("mirror") == (0 if failure == "unpack" else 1)
    assert "clean" not in steps
    assert f"::error::apt-install: {failure} failed after 3 attempts" in output


def test_remote_packages_unpack_with_no_download(tmp_path):
    trace, _ = _run_install(tmp_path, packages="libei1 libxi6")
    download = [line for line in trace if line.startswith("download 300 ")]
    unpack = [line for line in trace if line.startswith("unpack 900 ")]
    assert len(download) == 1 and " --download-only " in download[0]
    assert len(unpack) == 1 and " --no-download " in unpack[0]


@pytest.mark.parametrize("packages", [
    "/tmp/helium.deb",
    "./foo.deb",
    "local.deb",
    "libei1 /tmp/helium.deb",
])
def test_local_deb_downloads_then_unpacks_without_no_download(tmp_path, packages):
    if "local.deb" in packages.split():
        (tmp_path / "local.deb").write_bytes(b"")
    trace, _ = _run_install(tmp_path, packages=packages, allow_local_unpack=True)
    steps = [" ".join(line.split()[:2]) for line in trace]
    assert steps == ["update 300", "download 300", "unpack 900", "clean"]
    download = next(line for line in trace if line.startswith("download 300 "))
    unpack = next(line for line in trace if line.startswith("unpack 900 "))
    assert " --download-only " in download
    assert " --no-download " not in unpack
    assert " --download-only " not in unpack


def test_nonexistent_bare_deb_keeps_no_download(tmp_path):
    trace, _ = _run_install(tmp_path, packages="missing.deb")
    unpack = next(line for line in trace if line.startswith("unpack 900 "))
    assert " --no-download " in unpack


def test_local_deb_missing_dependency_repair_keeps_no_download(tmp_path):
    trace, _ = _run_install(tmp_path, failures="unpack missing-dependency",
                            packages="/tmp/helium.deb", allow_local_unpack=True)
    fix_unpack = [line for line in trace if line.startswith("fix-unpack 900 ")]
    unpacks = [line for line in trace if line.startswith("unpack 900 ")]
    assert len(fix_unpack) == 1 and " --no-download " in fix_unpack[0]
    assert len(unpacks) == 2 and all(" --no-download " not in line for line in unpacks)
