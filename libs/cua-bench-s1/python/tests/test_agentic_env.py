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


async def _finish(observation):
    return DoneAction()


@pytest.mark.parametrize("answer", [float("nan"), [1.0, float("inf")], {"reward": float("nan")}])
def test_a_reward_that_is_not_finite_is_a_grader_error(make_env, tmp_path, answer):
    env = make_env()

    async def evaluate():
        return answer

    env.evaluate = evaluate
    result = asyncio.run(rollout("env", policy=_finish, dataset_dir=tmp_path))

    assert result.reward is None
    assert not result.success
    assert "not finite" in result.error


def test_a_failed_close_is_reported_without_losing_the_result(make_env, tmp_path):
    env = make_env()

    async def close():
        raise RuntimeError("sandbox is gone")

    env.close = close
    result = asyncio.run(rollout("env", policy=_finish, dataset_dir=tmp_path))

    assert (result.success, result.reward) == (True, 1.0)
    assert result.error == "RuntimeError: sandbox is gone"


def test_a_failed_close_does_not_hide_the_first_error(make_env, tmp_path):
    env = make_env("evaluate")

    async def close():
        raise RuntimeError("sandbox is gone")

    env.close = close
    result = asyncio.run(rollout("env", policy=_finish, dataset_dir=tmp_path))

    assert not result.success
    assert result.error == "RuntimeError: grader failed; RuntimeError: sandbox is gone"


class LiveSession:
    """A session as `cua_bench` providers expose it: windows come from a snapshot."""

    def __init__(self, *pids: str) -> None:
        self.pids = pids

    async def get_snapshot(self):
        return SimpleNamespace(windows=[SimpleNamespace(pid=pid) for pid in self.pids])

    async def execute_javascript(self, pid, script):
        assert pid == "42"
        return [
            {"tag": "BUTTON", "text": "Save", "x": 1, "y": 2, "width": 30, "height": 40, "id": "s"}
        ]

    async def get_element_rect(self, pid, selector, *, space):
        return {"x": 100, "y": 50} if space == "screen" else {"x": 0, "y": 0}


@pytest.mark.parametrize(
    "session, frames",
    [
        (LiveSession("-1", "42"), [[101, 52, 131, 92]]),
        (LiveSession("-1"), []),
        (object(), []),
    ],
)
def test_elements_come_from_the_live_task_window(make_env, tmp_path, session, frames):
    make_env().session = session

    async def run():
        async with CuaBenchBasicEnv("env", dataset_dir=tmp_path) as env:
            await env.reset()
            return await env.elements()

    assert [element["frame"] for element in asyncio.run(run())] == frames
