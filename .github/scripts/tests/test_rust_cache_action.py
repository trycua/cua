"""Profile, restore, save and cold-build contracts of the Rust cache.

The action promises that cargo compiles without sccache when it cannot start.
On 9 Nov 2026 GitHub's release CDN answered the sccache download with 504s,
and every Rust job of the pull requests that ran then failed at "Install
sccache" (and again at its post step) before compiling.
"""

from __future__ import annotations

import os
import pathlib
import shutil
import subprocess
import sys

import pytest
import toml
import yaml

REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
ACTION = REPO_ROOT / ".github/actions/rust-cache/action.yml"


def steps() -> list[dict]:
    return yaml.safe_load(ACTION.read_text())["runs"]["steps"]


@pytest.mark.parametrize("runner", ["Linux", "macOS", "Windows"])
@pytest.mark.parametrize("existing", [None, "config.toml", "config"])
def test_fast_link_composes_with_the_runner_config(tmp_path, runner, existing):
    profile = next(s for s in steps() if s["name"] == "Configure Cargo profiles")
    assert profile["if"] == "inputs.fast-link == 'true' || inputs.dev-debug != ''"
    env = dict(os.environ, HOME=str(tmp_path / "home"), RUNNER_OS=runner,
               FAST_LINK="true", DEV_DEBUG="", GITHUB_ENV=str(tmp_path / "env"))
    env.pop("CARGO_HOME", None)
    env.pop("USERPROFILE", None)
    if runner == "Windows":
        env["USERPROFILE"] = str(tmp_path / "User Profile")
    home = pathlib.Path(env.get("USERPROFILE", env["HOME"])) / ".cargo"
    if existing:
        home = tmp_path / "custom Cargo home"
        env["CARGO_HOME"] = str(home)
        home.mkdir()
        original = '[net]\nretry = 10\n[profile.release]\nlto = true\ncodegen-units = 1\nstrip = "symbols"'
        (home / existing).write_text(original)

    for _ in range(2):
        subprocess.run(["bash", "-ec", profile["run"]], env=env, check=True)
        config = toml.load(home / (existing or "config.toml"))
        assert config["profile"]["release"] == {"lto": "off", "codegen-units": 16}
        if existing:
            while "include" in config:
                base, = config["include"]
                config = toml.load(home / base)
            assert config == toml.loads(original)
    assert not (tmp_path / "env").exists()
    assert not any("CARGO_PROFILE_" in s.get("run", "") for s in steps())


@pytest.mark.parametrize("debug,expected", [("0", 0), ("line-tables-only", "line-tables-only")])
def test_dev_profile_does_not_change_release(tmp_path, debug, expected):
    profile = next(s for s in steps() if s["name"] == "Configure Cargo profiles")
    env = dict(os.environ, CARGO_HOME=str(tmp_path), FAST_LINK="false", DEV_DEBUG=debug)
    subprocess.run(["bash", "-ec", profile["run"]], env=env, check=True)
    assert toml.load(tmp_path / "config.toml") == {"profile": {"dev": {"debug": expected}}}


@pytest.mark.parametrize("runner", ["Linux", "macOS", "Windows"])
@pytest.mark.parametrize("event,ref,allow,preload,save", [
    ("push", "refs/heads/main", "true", "false", "true"),
    ("schedule", "refs/heads/main", "", "false", "true"),
    ("push", "refs/heads/main", "false", "false", "false"),
    ("push", "refs/heads/main", "true", "true", "false"),
    ("pull_request", "refs/pull/42/merge", "true", "false", "false"),
    ("merge_group", "refs/heads/gh-readonly-queue/main/pr-42", "true", "false", "false"),
])
def test_fast_cache_has_a_separate_main_writer(tmp_path, runner, event, ref, allow, preload, save):
    plan = next(s for s in steps() if s.get("id") == "plan")
    out = tmp_path / "plan"
    env = dict(os.environ, GITHUB_OUTPUT=str(out), WORKSPACES="libs/cua-driver/rust -> target",
               SHARED="cua-driver-fast", REF=ref, EVENT=event, RUNNER_OS=runner,
               RUNNER_ARCH="X64", RUNNER_TEMP=str(tmp_path), PR_SAVE="false",
               SAVE_IF=allow, FAST_LINK="true", PRELOAD=preload)
    subprocess.run(["bash", "-ec", plan["run"]], env=env, check=True)
    outputs = dict(line.split("=", 1) for line in out.read_text().splitlines())
    assert outputs["save"] == save
    assert outputs["prefix"] == f"sccache-v2-{runner}-X64-cua-driver-fast_"
    assert outputs["key"].startswith(outputs["prefix"])


@pytest.mark.parametrize("components", [
    "cua", "cua-driver", "cua-spacesd", "cua cua-driver", "cua\ncua-spacesd cua-driver",
])
def test_under_test_reads_each_component_but_only_saves_single_builds(tmp_path, components):
    action = yaml.safe_load((ACTION.parent.parent / "build-cua-under-test/action.yml").read_text())
    inner = action["runs"]["steps"]
    plan = next(s for s in inner if s.get("id") == "components")
    out = tmp_path / "components"
    subprocess.run(["bash", "-ec", plan["run"]], check=True,
                   env=dict(os.environ, COMPONENTS=components, GITHUB_OUTPUT=str(out)))
    outputs = dict(line.split("=", 1) for line in out.read_text().splitlines())
    assert outputs.pop("components").split() == components.split()
    assert outputs == {f"component{i}": name for i, name in enumerate(components.split())}
    caches = [s for s in inner if s.get("uses") == "./.github/actions/rust-cache"]
    for index, step in enumerate(reversed(caches)):
        slot = f"steps.components.outputs.component{index}"
        assert step["with"]["shared-key"] == "cua-under-test-${{ " + slot + " }}"
        if index:
            assert step["if"] == f"{slot} != ''"
            assert step["with"]["preload"] == "true"
    assert len(caches) == 3
    assert caches[-1]["with"]["save-if"] == "${{ steps.components.outputs.component1 == '' }}"
    assert caches[-1]["with"]["save-always"] == "true"
    assert inner[-1]["uses"] == "./.github/actions/rust-cache-save"
    assert "steps.cache.outputs.save == 'true'" in inner[-1]["if"]


def test_the_sccache_install_may_fail():
    install = [s for s in steps() if str(s.get("uses", "")).startswith("mozilla-actions/sccache-action@")]
    assert len(install) == 1
    assert install[0].get("continue-on-error") is True


def test_cargo_runs_without_sccache_when_it_did_not_install():
    route = next(s for s in steps() if s.get("name") == "Route rustc through sccache")
    assert route["if"] == "inputs.preload != 'true'"
    assert "if sccache --start-server" in route["run"]


def test_save_reports_stats_before_stopping_the_server(tmp_path):
    action = REPO_ROOT / ".github/actions/rust-cache-save/action.yml"
    report, save = yaml.safe_load(action.read_text())["runs"]["steps"]
    # An unavailable stats server must not prevent the save.
    stub = 'sccache() { echo "$1" >>calls; echo "cache statistics"; return 1; }\n'
    output = subprocess.check_output(["bash", "-eu", "-c", stub + report["run"]], cwd=tmp_path, text=True)
    assert (tmp_path / "calls").read_text().splitlines() == ["--show-stats", "--stop-server"]
    assert "cache statistics" in output
    assert save["uses"].startswith("actions/cache/save@")


def test_a_job_that_saves_after_its_steps_saves_with_always():
    """A rust-cache step with save-always "true" leaves the save to a later rust-cache-save step. That step
    must run with always() and read the same step's outputs, or the warm compile is lost whenever a test
    fails (CI: cua SDK's Windows rust leg compiled cold on every run for this)."""
    for path in sorted((REPO_ROOT / ".github/workflows").glob("*.yml")):
        for name, job in (yaml.safe_load(path.read_text()).get("jobs") or {}).items():
            steps = job.get("steps") or []
            caches = [s for s in steps if str(s.get("uses", "")).endswith("/actions/rust-cache")
                      and str((s.get("with") or {}).get("save-always", "")) == "true"]
            for cache in caches:
                assert cache.get("id"), f"{path.name}: {name}"
                saves = [s for s in steps if str(s.get("uses", "")).endswith("/actions/rust-cache-save")]
                assert saves, f"{path.name}: {name} never saves"
                save = saves[-1]
                assert steps.index(save) == len(steps) - 1, f"{path.name}: {name}: the save is not the last step"
                assert str(save.get("if", "")).startswith("${{ always()"), f"{path.name}: {name}"
                for key in ("key", "dir", "exact-hit"):
                    assert save["with"][key] == f"${{{{ steps.{cache['id']}.outputs.{key} }}}}", f"{path.name}: {name}: {key}"


def test_cua_sdk_windows_rust_leg_keeps_its_compile():
    steps = yaml.safe_load((REPO_ROOT / ".github/workflows/ci-cua-sdk.yml").read_text())["jobs"]["rust"]["steps"]
    cache = next(s for s in steps if str(s.get("uses", "")).endswith("/actions/rust-cache"))
    assert cache["with"]["save-always"] == "true"
    # A job that hits its own timeout is cancelled and skips the save, so the long test step stops first
    # (a step timeout fails only that step).
    test = next(s for s in steps if s.get("name", "").startswith("Test (embedded"))
    job = yaml.safe_load((REPO_ROOT / ".github/workflows/ci-cua-sdk.yml").read_text())["jobs"]["rust"]
    assert test["timeout-minutes"] + 15 <= job["timeout-minutes"]


def test_nested_spaces_caches_save_the_restored_directory_after_the_build():
    # The combined cache action lost its path in these nested post steps.
    for action, build, save_if in (
        ("spaces-rust-slice", "Build the slice", "${{ inputs.compile-cache == 'seed' }}"),
        ("spaces-native", "Build the native layer", "${{ github.ref == 'refs/heads/main' }}"),
    ):
        path = REPO_ROOT / ".github/actions" / action / "action.yml"
        inner = yaml.safe_load(path.read_text())["runs"]["steps"]
        cache, = [s for s in inner if s.get("uses") == "./.github/actions/rust-cache"]
        save, = [s for s in inner if s.get("uses") == "./.github/actions/rust-cache-save"]
        compile_step = next(s for s in inner if s.get("name") == build)
        assert inner.index(cache) < inner.index(compile_step) < inner.index(save)
        assert cache["with"]["save-if"] == save_if
        assert cache["with"]["save-always"] == "true"
        assert save["if"] == f"steps.{cache['id']}.outputs.save == 'true' && env.SCCACHE_DIR != ''"
        assert save["with"] == {
            key: f"${{{{ steps.{cache['id']}.outputs.{key} }}}}" for key in ("dir", "key", "exact-hit")
        }


def test_swiftui_dependency_cache_uses_valid_cargo_settings_and_a_fresh_prefix():
    action = REPO_ROOT / ".github/actions/spaces-rust-slice/action.yml"
    inner = yaml.safe_load(action.read_text())["runs"]["steps"]
    deps = next(s for s in inner if s.get("uses", "").startswith("Swatinem/rust-cache@"))
    # All callers must hash the same values, and cargo metadata parses all four.
    assert {k: v for k, v in deps["env"].items() if k.startswith("CARGO_")} == {
        "CARGO_BUILD_JOBS": "4", "CARGO_NET_RETRY": "10",
        "CARGO_HTTP_TIMEOUT": "120", "CARGO_HTTP_MULTIPLEXING": "false",
    }
    assert deps["with"]["prefix-key"] not in ("", "v0-rust")
    assert deps["with"]["shared-key"] == "swiftui-rust-${{ inputs.triple }}"
    assert deps["with"]["save-if"] == "${{ github.ref == 'refs/heads/main' }}"


def test_driver_release_restores_each_target_and_only_branches_save():
    cd = yaml.safe_load((REPO_ROOT / ".github/workflows/cd-rust-cua-driver.yml").read_text())
    # A rebuild dispatched from main is also a tag build.
    assert cd["env"]["RELEASE_REF"] == "${{ inputs.rebuild_tag && format('refs/tags/{0}', inputs.rebuild_tag) || github.ref }}"
    branch = "startsWith(env.RELEASE_REF, 'refs/heads/')"
    assert cd["env"]["DRIVER_RUST_CACHE_PATHS"].splitlines() == [
        "~/.cargo/registry", "~/.cargo/git", "libs/cua-driver/rust/target",
    ]
    for job in cd["jobs"].values():
        for step in job.get("steps", []):
            uses = step.get("uses", "").split("@")[0]
            assert uses != "actions/cache"
            if uses == "actions/cache/save":
                assert step["if"] == f"{branch} && steps.rust-cache.outputs.cache-hit != 'true'"
            if uses == "actions/setup-node":
                assert step["with"]["cache"] == "${{ " + branch + " && 'npm' || '' }}"
    for job, platform in (("build-linux", "linux"), ("build-windows", "windows"), ("build-macos-arch", "darwin")):
        steps = cd["jobs"][job]["steps"]
        restore, = [s for s in steps if s.get("uses", "").startswith("actions/cache/restore@")]
        save, = [s for s in steps if s.get("uses", "").startswith("actions/cache/save@")]
        build = next(s for s in steps if s.get("name") == "Build (release)")
        assert steps.index(restore) < steps.index(build) < steps.index(save)
        assert "if" not in restore and restore["id"] == "rust-cache"
        prefix = f"rust-cua-driver-rs-{platform}-" + "${{ matrix.arch }}-"
        assert restore["with"]["restore-keys"].strip() == prefix
        assert restore["with"]["key"].startswith(prefix + "${{ hashFiles(")
        # The Node runtime shares the target directory and has a separate lockfile.
        for path in ("rust/Cargo.lock", "rust/**/Cargo.toml", "scripts/node-runtime-Cargo.lock"):
            assert f"'libs/cua-driver/{path}'" in restore["with"]["key"]
        assert save["with"]["key"] == "${{ steps.rust-cache.outputs.cache-primary-key }}"
        assert save["with"]["path"] == restore["with"]["path"] == "${{ env.DRIVER_RUST_CACHE_PATHS }}"


@pytest.mark.parametrize("macos", [False, True])
@pytest.mark.parametrize("mode", ["warm", "cold", "missing", "failed", "interrupted", "previous"])
def test_nightly_seed_is_only_used_on_a_miss_and_never_installed_partially(tmp_path, mode, macos):
    """Exercise the real lookup, including the source run and artifact requested."""
    cache = tmp_path / "sccache"
    if mode == "warm":
        cache.mkdir()
        (cache / "hit").write_text("cached")
    elif mode != "cold":
        cache.mkdir()
    action = yaml.safe_load(ACTION.read_text())
    restore = next(s for s in steps() if s.get("id") == "seed")
    assert action["inputs"]["seed-workflow"]["default"] == ""
    assert restore["if"] == "inputs.seed-workflow != ''" and restore["continue-on-error"]
    assert restore["env"]["SEED"] == action["outputs"]["seed-name"]["value"] == "${{ steps.plan.outputs.prefix }}seed"
    order = [s.get("id") or s.get("name") for s in steps()]
    assert max(order.index("restore"), order.index("restore-save")) < order.index("seed") < order.index("Route rustc through sccache")

    gh = tmp_path / "gh"
    gh.write_text(r"""#!/bin/bash
set -eu
echo "$*" >> calls
if [[ "$1" == api ]]; then
    if [[ "$MODE" == failed ]]; then exit 1; fi
    if [[ "$MODE" != missing ]]; then echo 123; fi
    if [[ "$MODE" == previous ]]; then echo 122; fi
    exit 0
fi
[[ "$1 $2" == 'run download' && "$8" == --dir ]]
mkdir -p "$9/ab/cd"
echo seed > "$9/ab/cd/object"
if [[ "$MODE" == interrupted || ( "$MODE" == previous && "$3" == 123 ) ]]; then
    touch "$9/partial"
    exit 1
fi
""")
    gh.chmod(0o755)
    seed = ("sccache-v2-macOS-ARM64-cua-driver-macos-e2e-browser_seed" if macos else
            "sccache-v2-Linux-X64-cua-e2e-images_seed")
    workflow = "nightly-cua-driver.yml" if macos else "e2e-cua-sdk.yml"
    env = dict(PATH=f"{tmp_path}:{os.environ['PATH']}", DIR=str(cache), SEED=seed, MODE=mode,
               GITHUB_REPOSITORY="owner/repo", WORKFLOW=workflow, RUNNER_TEMP=str(tmp_path),
               GITHUB_OUTPUT=str(tmp_path / "output"))
    if macos:
        # Run the composite with system utilities but no GNU timeout.
        for name in ("find", "mkdir", "mktemp", "mv", "rm", "rmdir", "touch"):
            (tmp_path / name).symlink_to(shutil.which(name))
        (tmp_path / "python3").symlink_to(sys.executable)
        env.update(PATH=str(tmp_path), BASH_ENV=str(REPO_ROOT / "scripts/ci/macos/cache-timeout.sh"))
        bounded = subprocess.run(["/bin/bash", "-c", "timeout 0 python3 -c 'import time; time.sleep(10)'"],
                                 env=env, timeout=5)
        assert bounded.returncode == 124
    result = subprocess.run(["/bin/bash", "-ec", restore["run"]], env=env, cwd=tmp_path,
                            capture_output=True, text=True, timeout=5)
    assert result.returncode == (1 if mode == "failed" else 0), result.stderr
    if mode == "warm":
        assert (cache / "hit").read_text() == "cached"
        assert not (tmp_path / "calls").exists()
        return
    calls = (tmp_path / "calls").read_text().splitlines()
    assert calls[0].startswith(f"api repos/owner/repo/actions/workflows/{workflow}/runs?"
                               "event=schedule&branch=main&status=completed&per_page=2 ")
    if mode in ("cold", "interrupted", "previous"):
        assert calls[1].startswith(f"run download 123 --repo owner/repo --name {seed} --dir ")
    else:
        assert len(calls) == 1
    assert not list(tmp_path.glob("seed.*"))
    if mode in ("cold", "previous"):
        expected = "122" if mode == "previous" else "123"
        assert (tmp_path / "output").read_text() == f"run={expected}\n"
        assert (cache / "ab/cd/object").read_text() == "seed\n"
        assert not (cache / "partial").exists()
    else:
        assert not list(cache.iterdir()) and not (tmp_path / "output").exists()
