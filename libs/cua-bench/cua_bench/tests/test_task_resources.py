"""A task's ``setup_config.cpu`` and ``memory`` size its sandbox."""

from __future__ import annotations

import argparse

import pytest
from cua_bench import make, sandboxes
from cua_bench.cli.commands.run import add_target_args, build_jobs, target_from_args
from cua_bench.runner import AgentOptions, BatchRunner
from cua_bench.targets import Target, TargetError, resolve_env_spec

from .fakes import FakeSDK

TASK = """
import cua_bench as cb

@cb.tasks_config(split="train")
def tasks():
    return [
        cb.Task(description="sized", computer={"provider": "native", "setup_config": {
            "os_type": "linux", "image": "registry.example/desktop:1",
            "memory": "8GB", "cpu": "6"}}),
        cb.Task(description="plain", computer={"provider": "native", "setup_config": {
            "os_type": "linux", "image": "registry.example/desktop:1"}}),
    ]

@cb.evaluate_task(split="train")
def evaluate(task, session):
    return [1.0]
"""


@pytest.fixture
def sdk(monkeypatch):
    fake = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", fake.pair)
    monkeypatch.setenv("CUA_BENCH_DESKTOP_READY_S", "0")
    for name in ("CUA_DEFAULT_ON", "CUA_DEFAULT_KIND", "CUA_DEFAULT_RUNTIME", "CUA_BENCH_IMAGE"):
        monkeypatch.delenv(name, raising=False)
    return fake


@pytest.fixture
def task_dir(tmp_path):
    path = tmp_path / "sized_env"
    path.mkdir()
    (path / "main.py").write_text(TASK)
    return path


def size(call):
    return call.get("cpu"), call.get("memory_mb")


@pytest.mark.parametrize(
    "flags, expected",
    [
        pytest.param([], [(6, 8192), (None, None)], id="task"),
        pytest.param(["--memory", "4G"], [(6, 4096), (None, 4096)], id="memory-flag"),
        pytest.param(["--cpu", "2"], [(2, 8192), (2, None)], id="cpu-flag"),
    ],
)
async def test_cb_run_sizes_each_sandbox(sdk, task_dir, tmp_path, flags, expected):
    parser = argparse.ArgumentParser()
    add_target_args(parser)
    args = parser.parse_args(["--on", "local", *flags])
    args.dataset_path = str(task_dir)
    target = target_from_args(args)
    jobs = build_jobs(args, "r1", tmp_path / "out", target, "dataset", lambda ref, os_type: None)

    results = await BatchRunner(target, AgentOptions(dump=True)).run(jobs)

    assert [r.status for r in results] == ["completed", "completed"]
    assert [size(call) for call in sdk.calls] == expected


async def test_environment_reset_sizes_the_sandbox(sdk, task_dir):
    env = make(str(task_dir))
    env.target = Target()
    try:
        await env.reset(task_id=0)
    finally:
        await env.close()
    assert [size(call) for call in sdk.calls] == [(6, 8192)]


@pytest.mark.parametrize("provider", ["native", "simulated"])
def test_the_spec_carries_the_declared_size(provider):
    setup = {"cpu": 4, "memory": 2048}
    spec = resolve_env_spec({"provider": provider, "setup_config": setup}, Target(), environ={})
    assert (spec.cpu, spec.memory_mb) == (4, 2048)


@pytest.mark.parametrize(
    "setup, message",
    [
        ({"cpu": "two"}, "setup_config.cpu must be an integer"),
        ({"cpu": 0}, "setup_config.cpu must be at least 1"),
        ({"memory": "lots"}, "invalid memory size"),
        ({"memory": "12"}, "at least 256 MiB"),
    ],
)
def test_a_bad_size_is_refused_before_a_sandbox_starts(setup, message):
    with pytest.raises(TargetError, match=message):
        resolve_env_spec({"provider": "native", "setup_config": setup}, Target())
