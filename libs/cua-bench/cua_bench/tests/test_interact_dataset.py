"""``cb interact`` on tasks with no environment (hermetic)."""

from __future__ import annotations

import io
import textwrap

import pytest
from cua_bench import sandboxes
from PIL import Image

from .test_cli_golden import cli_env, run_cb  # noqa: F401 - fixture
from .test_interact_display import browser  # noqa: F401 - fixture

TASK = textwrap.dedent(
    """
    import io

    import cua_bench as cb
    from PIL import Image

    @cb.tasks_config(split="train")
    def load():
        return [cb.Task(description="click the box", computer={"provider": "dataset"})]

    @cb.setup_task(split="train")
    async def setup(task, session):
        buf = io.BytesIO()
        Image.new("RGB", (40, 30), (1, 2, 3)).save(buf, format="PNG")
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
def task_dir(cli_env, browser, tmp_path, monkeypatch):  # noqa: F811
    def no_sandbox():
        raise AssertionError("a dataset task must not start a sandbox")

    monkeypatch.setattr(sandboxes, "_sdk", no_sandbox)
    path = tmp_path / "grounding"
    path.mkdir()
    (path / "main.py").write_text(TASK)
    return path


def test_dataset_task_is_solved_and_scored_without_a_sandbox(task_dir, tmp_path, capsys):
    shot, trace = tmp_path / "shot.png", tmp_path / "trace"
    argv = ["interact", str(task_dir), "--no-wait", "--oracle"]
    code = run_cb([*argv, "--screenshot", str(shot), "--trace-out", str(trace)])
    out = capsys.readouterr().out
    assert code == 0, out
    assert "Evaluation result: \x1b[1m[1.0]" in out
    with Image.open(io.BytesIO(shot.read_bytes())) as image:
        assert image.size == (40, 30)
    assert trace.exists()


def test_dataset_task_does_not_claim_a_sandbox_or_display(task_dir, browser, capsys):  # noqa: F811
    opened, probed = browser
    # No oracle: waits for Enter (the fixture's input) and scores no click.
    code = run_cb(["interact", str(task_dir)])
    out = capsys.readouterr().out
    assert code == 0, out
    assert "no environment (dataset)" in out
    assert "Evaluation result: \x1b[1m[0.0]" in out
    assert "Sandbox" not in out
    assert "Display: not available" in out
    assert opened == [] and probed == []
