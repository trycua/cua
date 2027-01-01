"""Dataset tasks through ``make()`` and the gym interface (hermetic)."""

from __future__ import annotations

import asyncio
import textwrap

import pytest
from cua_bench import ClickAction, make
from cua_bench.computers.dataset import DatasetSession
from cua_bench.runner.episode import AgentOptions, run_episode

TASK = textwrap.dedent(
    """
    import io

    import cua_bench as cb
    from PIL import Image

    @cb.tasks_config(split="train")
    def load():
        return [
            cb.Task(
                description=f"item {i}",
                metadata={"size": size},
                computer={"provider": "dataset", "setup_config": {"width": 5, "height": 6}},
            )
            for i, size in enumerate([(40, 30), (64, 48)])
        ]

    @cb.setup_task(split="train")
    async def setup(task, session):
        buf = io.BytesIO()
        Image.new("RGB", task.metadata["size"]).save(buf, format="PNG")
        session.show(buf.getvalue())

    @cb.solve_task(split="train")
    async def solve(task, session):
        await session.click(15, 12)

    @cb.evaluate_task(split="train")
    async def evaluate(task, session):
        return [1.0 if session.points == [(15, 12)] else 0.0]
    """
)


@pytest.fixture
def task_dir(tmp_path, monkeypatch):
    from cua_bench import sandboxes

    def no_sandbox():
        raise AssertionError("a dataset task must not start a sandbox")

    monkeypatch.setattr(sandboxes, "_sdk", no_sandbox)
    path = tmp_path / "grounding"
    path.mkdir()
    (path / "main.py").write_text(TASK)
    return path


def test_reset_step_and_evaluate_need_no_sandbox(task_dir):
    async def run():
        env = make(str(task_dir))
        try:
            screenshot, task = await env.reset(task_id=0)
            assert task.description == "item 0"
            assert isinstance(env.session, DatasetSession)
            assert (env.session.width, env.session.height) == (40, 30)
            assert await env.step(ClickAction(x=15, y=12)) == screenshot
            assert await env.evaluate() == [1.0]

            # The next item gets a session of its own.
            first = env.session
            await env.reset(task_id=1)
            assert first.closed and env.session is not first
            assert (env.session.width, env.session.height) == (64, 48)
            assert await env.evaluate() == [0.0]
        finally:
            await env.close()
        assert env.session is None

    asyncio.run(run())


def test_create_sandbox_uses_the_declared_screen_size(task_dir):
    async def run():
        env = make(str(task_dir))
        await env.create_sandbox("dataset", setup_config={"width": 5, "height": 6})
        assert await env.session.get_dimensions() == (5, 6)
        assert env.page is None
        await env.close()

    asyncio.run(run())


def test_an_episode_without_a_session_opens_the_dataset(task_dir, tmp_path):
    async def run():
        env = make(str(task_dir))
        try:
            return await run_episode(env, 0, AgentOptions(oracle=True), tmp_path / "out")
        finally:
            await env.close()

    assert asyncio.run(run()).reward == 1.0
