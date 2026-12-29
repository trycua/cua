"""What an evaluation scores, and which failures ``--retries`` runs again."""

import asyncio
import json
import math
import textwrap

import pytest
from cua_bench import sandboxes
from cua_bench.apps.kicad import _compare_kicad_netlists
from cua_bench.netlist_compare import (
    compare_kicad_netlists,
    compare_schematic_to_netlist,
)
from cua_bench.runner import AgentOptions, BatchRunner, Job
from cua_bench.runner.episode import EpisodeError, reward_of
from cua_bench.targets import Target, resolve_env_spec

from .fakes import FakeSDK


class NumpyScalar:
    """The parts of a numpy scalar that ``reward_of`` reads."""

    ndim = 0

    def __init__(self, value):
        self.value = value

    def item(self):
        return self.value


@pytest.mark.parametrize(
    ("evaluation", "reward"),
    [
        (None, None),
        ([], None),
        ({}, None),
        ([None], None),
        ({"a": None}, None),
        (True, 1.0),
        ([1.0, 0.0], 0.5),
        ([1.0, "why"], 1.0),
        ([1.0, {"note": "ok"}, ["a", "b"]], 1.0),
        ({"reward": 0.25, "parts": 4}, 0.25),
        ({"reward": 1.0, "details": {"reason": "ok"}, "logs": ["step 1"]}, 1.0),
        ({"reward": None}, None),
        ({"reward": None, "details": {"reason": "skipped"}}, None),
        ({"files": 1.0, "text": 0.0, "why": "missing"}, 0.5),
        ({"files": 1.0, "text": 0.0, "details": {"note": "ok"}, "logs": ["a"]}, 0.5),
        ([{"reward": 1.0, "details": {"note": "ok"}}, {"reward": 0.0, "logs": ["a"]}], 0.5),
        (NumpyScalar(True), 1.0),
        ([NumpyScalar(0.5)], 0.5),
    ],
)
def test_reward_of(evaluation, reward):
    assert reward_of(evaluation) == reward


@pytest.mark.parametrize(
    "evaluation",
    [
        math.nan,
        [1.0, math.inf],
        {"reward": 1.0, "x": math.nan},
        {"reward": 1.0, "nested": {"bad": math.nan}},
        {"reward": 1.0, "nested": [NumpyScalar(math.inf)]},
        {"reward": 1.0, "nested": (-math.inf,)},
        {"reward": None, "nested": {"bad": math.nan}},
        {"reward": {"note": "ok"}},
        "passed",
        {"why": "x"},
        ["not", "scores"],
        {"details": {"note": "ok"}},
        {"details": ["a", "b"]},
        [[]],
        [{"reward": 1.0}, {"reward": "bad"}],
        object(),
    ],
)
def test_an_unusable_evaluation_is_an_error(evaluation):
    with pytest.raises(EpisodeError):
        reward_of(evaluation)


TASK = """
    from pathlib import Path

    import cua_bench as cb

    LOG = Path(__file__).with_name("log")

    def step(name, fails):
        with LOG.open("a") as log:
            log.write(name + " ")
        if fails:
            raise ConnectionError(name + " broke")

    @cb.tasks_config(split="train")
    def load():
        return [cb.Task(description="d", computer={{"provider": "native"}})]

    @cb.setup_task(split="train")
    async def start(task_cfg, session):
        step("setup", {phase!r} == "setup")

    @cb.solve_task(split="train")
    async def solve(task_cfg, session):
        step("solve", {phase!r} == "solve")

    @cb.evaluate_task(split="train")
    async def evaluate(task_cfg, session):
        step("evaluate", {phase!r} == "evaluate")
        return {result}
"""


def _run(tmp_path, monkeypatch, *, phase="", result="1.0"):
    task = tmp_path / "task"
    task.mkdir()
    (task / "main.py").write_text(textwrap.dedent(TASK).format(phase=phase, result=result))
    sdk = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", lambda: (sdk.Image, sdk.Sandbox))
    spec = resolve_env_spec({"provider": "native"}, Target())
    job = Job(task, 0, spec, "s", tmp_path / "out")
    runner = BatchRunner(Target(), AgentOptions(), retries=1, retry_backoff_s=0)
    outcome = asyncio.run(runner.run([job]))[0]
    return outcome, (task / "log").read_text().split()


def test_a_setup_failure_is_retried(tmp_path, monkeypatch):
    outcome, log = _run(tmp_path, monkeypatch, phase="setup")
    assert log == ["setup", "setup"]
    assert (outcome.status, outcome.retries) == ("failed", 1)


@pytest.mark.parametrize("phase", ["solve", "evaluate"])
def test_no_second_attempt_once_the_agent_started(tmp_path, monkeypatch, phase):
    outcome, log = _run(tmp_path, monkeypatch, phase=phase)
    assert log.count("solve") == 1
    assert (outcome.status, outcome.retries) == ("failed", 0)
    assert f"{phase} broke" in outcome.error


def test_a_nan_reward_fails_the_variant_and_keeps_its_json_valid(tmp_path, monkeypatch):
    outcome, _ = _run(tmp_path, monkeypatch, result='float("nan")')
    assert outcome.status == "failed" and outcome.reward is None

    def not_json(constant):
        raise AssertionError(constant)

    json.loads((tmp_path / "out" / "result.json").read_text(), parse_constant=not_json)


def test_nothing_matches_an_unreadable_kicad_reference():
    assert compare_kicad_netlists("", "") == 0.0
    assert compare_kicad_netlists("(export)", "not a netlist") == 0.0
    assert compare_schematic_to_netlist("", "") == 0.0
    assert _compare_kicad_netlists("", "") == 0.0
