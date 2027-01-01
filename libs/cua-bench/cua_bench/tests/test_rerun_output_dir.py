"""A run that reuses an ``--output-dir`` never shows an earlier run's evidence."""

import asyncio
import json
import types
from contextlib import asynccontextmanager
from pathlib import Path

import pytest
from cua_bench.agents.base import FailureMode
from cua_bench.cli.commands.trace import _collect_run_traces, _collect_run_trajectories
from cua_bench.environment import Environment
from cua_bench.runner import AgentOptions, BatchRunner, Job
from cua_bench.targets import EnvSpec, Target
from cua_bench.tests.fakes import png_bytes


class _Session:
    async def screenshot(self):
        return png_bytes()

    async def close(self):
        pass


class _Agent:
    """Saves one trajectory, named after the run, like cua-agent does."""

    run = ""

    def name(self):
        return "stub"

    async def perform_task(self, task_description, session, logging_dir, tracer):
        saved = logging_dir / "trajectories" / self.run
        saved.mkdir(parents=True)
        (saved / "turn.json").write_text("{}")
        tracer.record("agent_step", {"run": self.run, "output": []}, [png_bytes()])
        return types.SimpleNamespace(failure_mode=FailureMode.NONE)


@pytest.fixture
def run_variant(monkeypatch, tmp_path):
    """Runs variant 1 of a task in the same output directory every time."""
    monkeypatch.setattr("cua_bench.runner.episode.load_agent_class", lambda opts: _Agent)

    async def evaluate(task_cfg, session):
        return 1.0

    def run(name, *, sandbox_error=None):
        monkeypatch.setattr(_Agent, "run", name)

        @asynccontextmanager
        async def opener(spec, target, on_progress=None):
            if sandbox_error is not None:
                raise sandbox_error
            yield types.SimpleNamespace(name="sandbox")

        tasks = [types.SimpleNamespace(description=f"variant {i}") for i in range(2)]
        runner = BatchRunner(
            Target(on="local"),
            AgentOptions(oracle=False, agent="stub"),
            opener=opener,
            env_factory=lambda path: Environment(
                tasks_config_fn=lambda: tasks, evaluate_task_fn=evaluate
            ),
            attach=lambda sandbox, spec: _Session(),
        )
        spec = EnvSpec(provider="native", image="registry.example/desktop:1")
        job = Job(tmp_path / "task", 1, spec, f"s-{name}", tmp_path / "out" / "task_v1")
        (result,) = asyncio.run(runner.run([job]))
        return result, job.output_dir

    return run


def test_a_rerun_whose_sandbox_does_not_start_has_no_evidence(run_variant):
    first, variant_dir = run_variant("first")
    assert first.reward == 1.0
    run_dir = variant_dir.parent
    assert [name for name, _ in _collect_run_traces(run_dir)] == ["task_v1"]
    assert len(_collect_run_trajectories(run_dir)) == 1
    assert list((variant_dir / "imgs").iterdir())

    second, _ = run_variant("second", sandbox_error=RuntimeError("no sandbox"))
    assert (second.status, second.reward) == ("failed", None)
    assert json.loads((variant_dir / "result.json").read_text())["reward"] is None
    # The earlier trajectory.json says reward 1.0.
    assert not (variant_dir / "trajectory.json").exists()
    assert _collect_run_traces(run_dir) == []
    assert _collect_run_trajectories(run_dir) == []
    assert not (variant_dir / "imgs").exists()


def test_a_rerun_has_only_its_own_trajectories(run_variant):
    run_variant("first")
    second, variant_dir = run_variant("second")
    assert second.reward == 1.0
    sessions = _collect_run_trajectories(variant_dir.parent)
    assert [session.name for _, session in sessions] == ["second"]
    ((_, trace),) = _collect_run_traces(variant_dir.parent)
    from datasets import load_from_disk

    steps = [json.loads(row["data_json"]) for row in load_from_disk(str(trace))]
    assert [step["run"] for step in steps if "run" in step] == ["second"]


def test_a_rerun_keeps_the_log_and_files_it_did_not_write(run_variant):
    _, variant_dir = run_variant("first")
    (variant_dir / "notes.txt").write_text("mine")
    (variant_dir / "task_0_trace").mkdir()  # not this variant's
    run_variant("second", sandbox_error=RuntimeError("no sandbox"))
    assert (variant_dir / "notes.txt").read_text() == "mine"
    assert (variant_dir / "task_0_trace").is_dir()
    assert (variant_dir / "run.log").read_text().count("== task v1 on local") == 2


def test_a_linked_evidence_directory_is_unlinked_not_emptied(run_variant, tmp_path):
    _, variant_dir = run_variant("first")
    elsewhere = tmp_path / "elsewhere"
    (variant_dir / "imgs").rename(elsewhere)
    (variant_dir / "imgs").symlink_to(elsewhere, target_is_directory=True)
    kept = sorted(elsewhere.iterdir())
    run_variant("second", sandbox_error=RuntimeError("no sandbox"))
    assert not (variant_dir / "imgs").is_symlink()
    assert kept and sorted(elsewhere.iterdir()) == kept


def test_evidence_that_cannot_be_removed_fails_the_variant(run_variant, monkeypatch):
    _, variant_dir = run_variant("first")

    def denied(path: Path, *args, **kwargs):
        raise PermissionError(f"cannot remove {path}")

    monkeypatch.setattr("shutil.rmtree", denied)
    second, _ = run_variant("second")
    assert (second.status, second.reward) == ("failed", None)
    assert "cannot remove" in second.error
    assert json.loads((variant_dir / "result.json").read_text())["status"] == "failed"
