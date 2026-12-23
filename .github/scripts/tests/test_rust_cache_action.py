"""Profile, restore, save and cold-build contracts of the Rust cache.

The action promises that cargo compiles without sccache when it cannot start.
On 9 Nov 2026 GitHub's release CDN answered the sccache download with 504s,
and every Rust job of the pull requests that ran then failed at "Install
sccache" (and again at its post step) before compiling.
"""

from __future__ import annotations

import os
import pathlib
import subprocess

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
