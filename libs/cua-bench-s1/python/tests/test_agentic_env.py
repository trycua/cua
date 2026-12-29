"""Sandbox ownership of the agentic wrapper, on a fake `cua_bench`."""

from __future__ import annotations

import asyncio
import sys
from types import ModuleType, SimpleNamespace

import pytest
from cua_bench_s1.agentic import CuaBenchBasicEnv, rollout


class DoneAction:
    pass


class FakeEnvironment:
    def __init__(self, fail: str) -> None:
        self.fail = fail
        self.closed = 0
        self.session = object()

    def tasks_config_fn(self):
        return [SimpleNamespace(description="task", metadata=None, computer=None)]

    async def reset(self, task_id):
        if self.fail == "reset":
            raise RuntimeError("setup failed")
        return b"png", self.current_task

    async def step(self, action):
        return b"png"

    async def evaluate(self):
        if self.fail == "evaluate":
            raise RuntimeError("grader failed")
        return [1.0]

    async def close(self):
        self.closed += 1


@pytest.fixture
def make_env(monkeypatch, tmp_path):
    (tmp_path / "main.py").touch()

    def install(fail: str = "") -> FakeEnvironment:
        env = FakeEnvironment(fail)
        core = ModuleType("cua_bench.core")
        core.make = lambda path, split: env
        monkeypatch.setitem(sys.modules, "cua_bench", ModuleType("cua_bench"))
        monkeypatch.setitem(sys.modules, "cua_bench.core", core)
        return env

    return install


def test_failed_reset_releases_the_sandbox(make_env, tmp_path):
    env = make_env("reset")

    with pytest.raises(RuntimeError, match="setup failed"):
        asyncio.run(CuaBenchBasicEnv("env", dataset_dir=tmp_path).reset())

    assert env.closed == 1


def test_rollout_releases_the_sandbox_when_the_grader_fails(make_env, tmp_path):
    env = make_env("evaluate")
    # An evaluator that reports nothing mid-episode is asked again at the end.
    answers = iter([None])

    async def evaluate():
        for answer in answers:
            return answer
        raise RuntimeError("grader failed")

    env.evaluate = evaluate

    async def policy(observation):
        return DoneAction()

    result = asyncio.run(rollout("env", policy=policy, dataset_dir=tmp_path))

    assert env.closed == 1
    assert not result.success
    assert result.error == "RuntimeError: grader failed"
