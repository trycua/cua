"""Scores and run records that used to be wrong without anybody noticing."""

from __future__ import annotations

import asyncio
import json
import shutil
import types
from pathlib import Path

import pytest
from cua_bench import retention, sandboxes
from cua_bench.agents import FailureMode
from cua_bench.agents.gemini import GeminiAgent
from cua_bench.agents.harness_agent import HarnessAgent
from cua_bench.environment import Environment
from cua_bench.netlist_compare import (
    compare_kicad_netlists,
    compare_schematic_to_netlist,
    parse_kicad_netlist,
)
from cua_bench.results import build_atif
from cua_bench.retention import Retention
from cua_bench.runner import AgentOptions, BatchRunner, Job
from cua_bench.runner.episode import EpisodeError, run_episode
from cua_bench.sessions import manager, process
from cua_bench.targets import Target, resolve_env_spec
from cua_bench.tracing import Tracing

from .fakes import FakeSDK, png_bytes
from .test_cli_golden import HELLO, cli_env, run_cb  # noqa: F401 - cli_env is a fixture
from .test_export_schema import _synthetic_outputs
from .test_harness_agent import (  # noqa: F401
    FakeAgents,
    FakeRun,
    FakeSession,
    Result,
    fake_cua,
)
from .test_run_process import add_run, runs  # noqa: F401 - runs is a fixture

KICAD = Path(__file__).resolve().parents[2] / "datasets" / "cua-bench-kicad"
EMPTY = '(export (version "E") (design (tool "Eeschema 9.0.7")) (components) (libparts) (nets))'


def _netlist(ref="R1", value="1k", part="R", nets='(net (name "A") (node (ref "R1") (pin "1")))'):
    return (
        f'(export (components (comp (ref "{ref}") (value "{value}")'
        f' (libsource (lib "Device") (part "{part}")))) (nets {nets}))'
    )


# ------------------------------------------------------------ KiCad netlists


@pytest.mark.parametrize("task", sorted(p.parent.name for p in KICAD.glob("*/reference.net")))
def test_the_reference_solution_of_every_kicad_task_scores_1(task):
    reference = (KICAD / task / "reference.net").read_text()
    assert compare_kicad_netlists(reference, reference) == 1.0
    assert compare_kicad_netlists("", reference) == 0.0
    assert compare_kicad_netlists("not a netlist", reference) == 0.0


def test_only_an_empty_netlist_matches_an_empty_reference():
    assert compare_kicad_netlists(EMPTY.replace("9.0.7", "9.0.1"), EMPTY) == 1.0
    for wrong in ("", "(export)", "(export (components))", "(components) (nets)", _netlist()):
        assert compare_kicad_netlists(wrong, EMPTY) == 0.0
    # A reference that is no netlist still matches nothing.
    assert compare_kicad_netlists(EMPTY, "(export)") == 0.0


@pytest.mark.parametrize(
    "candidate",
    [
        "(" * 50_000,
        "(" * 50_000 + ")" * 50_000,
        "(export (components " + "(" * 50_000 + ")" * 50_000 + ") (nets))",
        _netlist().replace('"1k"', "(" * 50_000 + ")" * 50_000),
        _netlist().replace('(ref "R1")', "(ref " + "(" * 50_000 + ")" * 50_000 + ")"),
        _netlist(value="1e999999999999"),
    ],
    ids=["unclosed", "nested", "in components", "in value", "in ref", "exponent"],
)
def test_a_hostile_netlist_is_graded_not_an_error(candidate):
    assert compare_kicad_netlists(candidate, _netlist()) < 1.0


def test_nesting_does_not_hide_components():
    netlist = parse_kicad_netlist(_netlist())
    assert netlist["components"] == [{"ref": "R1", "value": "1k", "lib": "Device", "part": "R"}]
    assert netlist["nets"] == [(("R1", "1"),)] and netlist["net_names"] == ["A"]


SCHEMATIC = (
    '(kicad_sch (symbol (lib_id "Device:R")'
    ' (property "Reference" "R1") (property "Value" "1k")))'
)


def test_a_schematic_is_scored_on_components_alone():
    assert compare_schematic_to_netlist(SCHEMATIC, _netlist()) == 1.0
    assert compare_schematic_to_netlist(SCHEMATIC, _netlist("C1", "1u", "C", nets="")) == 0.0


def test_the_units_of_a_part_are_one_component():
    def sheet(*units, ref="U1"):
        placed = (
            f'(symbol (lib_id "Amplifier_Operational:TL072") (unit {unit})'
            f' (property "Reference" "{ref}") (property "Value" "TL072"))'
            for unit in units
        )
        return f"(kicad_sch {' '.join(placed)})"

    reference = _netlist("U1", "TL072", "TL072", nets="").replace("Device", "Amplifier_Operational")
    assert compare_schematic_to_netlist(sheet(1, 2, 3), reference) == 1.0
    # The same unit twice is two parts, and "U?" may be any part.
    assert compare_schematic_to_netlist(sheet(1, 1), reference) < 1.0
    assert compare_schematic_to_netlist(sheet(1, 2, ref="U?"), reference) < 1.0


@pytest.mark.parametrize("old", ['"Device:R"', '"R1"', '"1k"'])
def test_a_malformed_schematic_is_graded_not_an_error(old):
    assert compare_schematic_to_netlist(SCHEMATIC.replace(old, "(x)"), _netlist()) == 0.0


# ------------------------------------------------- what agents leave to grade


class _Types:
    """The parts of ``google.genai.types`` the agent uses."""

    def __getattr__(self, name):
        return types.SimpleNamespace

    class ThinkingLevel:
        MINIMAL = LOW = MEDIUM = HIGH = "x"

    class MediaResolution:
        MEDIA_RESOLUTION_LOW = MEDIA_RESOLUTION_MEDIUM = MEDIA_RESOLUTION_HIGH = "x"

    class Part(types.SimpleNamespace):
        @classmethod
        def from_bytes(cls, **kwargs):
            return cls(**kwargs)


def _text(text):
    return types.SimpleNamespace(text=text)


def _call(name, **args):
    return types.SimpleNamespace(function_call=types.SimpleNamespace(name=name, args=args))


async def _gemini(monkeypatch, *turns, tracer=None):
    replies = iter(turns)

    async def generate_content(**_):
        turn = next(replies)
        if isinstance(turn, Exception):
            raise turn
        content = types.SimpleNamespace(parts=turn)
        return types.SimpleNamespace(candidates=[types.SimpleNamespace(content=content)])

    models = types.SimpleNamespace(generate_content=generate_content)
    client = types.SimpleNamespace(aio=types.SimpleNamespace(models=models))
    genai = types.SimpleNamespace(Client=lambda **_: client)
    agent = GeminiAgent(api_key="k", max_steps=len(turns))
    monkeypatch.setattr(agent, "_lazy_import_genai", lambda: (genai, _Types()))

    async def screenshot():
        return png_bytes(20, 10)

    async def execute_action(action):
        return None

    session = types.SimpleNamespace(
        screenshot=screenshot, execute_action=execute_action, width=20, height=10
    )
    return await agent.perform_task("find the price", session, tracer=tracer), session


async def test_gemini_action_without_narration_is_an_atif_tool_call(monkeypatch, tmp_path):
    tracer = Tracing(None)
    tracer.start("s")
    tracer.record("reset", {})
    await _gemini(monkeypatch, [_call("click", x=10, y=9)], [_call("done")], tracer=tracer)

    doc = build_atif(
        tracer._rows,
        tmp_path,
        session_id="s",
        agent_name="gemini",
        model_name=None,
        description="find the price",
    )
    assert doc["final_metrics"]["total_steps"] == 1
    _, step = doc["steps"]
    assert step["source"] == "agent"
    assert step["model_name"] == json.loads(tracer._rows[-1]["data_json"])["model"]
    (call,) = step["tool_calls"]
    assert call["function_name"] == "click"
    assert call["arguments"] == {"x": 10, "y": 9}
    image = step["observation"]["results"][0]["content"][0]
    assert (tmp_path / image["source"]["path"]).is_file()


async def test_gemini_leaves_its_answer_and_actions_for_the_grader(monkeypatch):
    result, session = await _gemini(
        monkeypatch,
        [_text("Opening the page."), _call("click", x=1, y=2)],
        [_text("The price is 12 EUR."), _text("DONE")],
    )
    assert result.failure_mode is FailureMode.NONE
    assert session.final_answer == "The price is 12 EUR.\nDONE"
    assert [json.loads(a) for a in session.action_history] == [{"x": 1, "y": 2, "type": "click"}]


async def test_gemini_keeps_the_answer_of_a_run_that_broke(monkeypatch):
    result, session = await _gemini(
        monkeypatch, [_text("I see 12 EUR."), _call("click", x=1, y=2)], RuntimeError("503")
    )
    assert result.failure_mode is not FailureMode.NONE
    assert session.final_answer == "I see 12 EUR." and len(session.action_history) == 1


async def test_gemini_is_done_when_it_says_done(monkeypatch):
    result, _ = await _gemini(monkeypatch, [_text("ABANDONED: the site is down")])
    assert result.failure_mode is not FailureMode.NONE


async def test_the_harness_leaves_its_answer_for_the_grader():
    session = FakeSession(FakeAgents(FakeRun(Result(text="The price is 12 EUR."))))
    await HarnessAgent().perform_task("find the price", session)
    assert session.final_answer == "The price is 12 EUR."


# ----------------------------------------------------------------- the batch


def _job(tmp_path, name, evaluate):
    task = tmp_path / name
    task.mkdir()
    (task / "main.py").write_text(
        "import sys, threading\n"
        "import cua_bench as cb\n"
        '@cb.tasks_config(split="train")\n'
        "def load():\n"
        '    return [cb.Task(description="d", computer={"provider": "native"})]\n'
        '@cb.evaluate_task(split="train")\n'
        "async def evaluate(task_cfg, session):\n"
        f"    {evaluate}\n"
    )
    return Job(
        task, 0, resolve_env_spec({"provider": "native"}, Target()), name, tmp_path / f"{name}-out"
    )


@pytest.mark.parametrize(
    ("evaluate", "status", "reward"),
    [
        ("sys.exit(3)", "failed", None),
        ('return {"reward": 1.0, "details": threading.Lock()}', "completed", 1.0),
    ],
)
def test_one_variant_never_stops_the_batch(tmp_path, monkeypatch, evaluate, status, reward):
    sdk = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", lambda: (sdk.Image, sdk.Sandbox))
    jobs = [_job(tmp_path, "odd", evaluate), _job(tmp_path, "good", "return 1.0")]
    odd, good = asyncio.run(BatchRunner(Target(), AgentOptions()).run(jobs))
    assert (odd.status, odd.reward) == (status, reward)
    assert (good.status, good.reward) == ("completed", 1.0)
    assert json.loads((tmp_path / "odd-out" / "result.json").read_text())["status"] == status


async def test_task_functions_may_be_plain_functions(tmp_path):
    called = []
    env = types.SimpleNamespace(
        tasks_config_fn=lambda: [types.SimpleNamespace(description="d", metadata={})],
        setup_task_fn=lambda task_cfg, session: called.append("setup"),
        solve_task_fn=lambda task_cfg, session: called.append("solve"),
        evaluate_task_fn=lambda task_cfg, session: 1.0,
    )
    result = await run_episode(env, 0, AgentOptions(oracle=True), tmp_path, session=object())
    assert (result.success, result.reward, result.error) == (True, 1.0, None)
    assert called == ["setup", "solve"]


async def test_a_negative_variant_is_out_of_range(tmp_path):
    env = types.SimpleNamespace(tasks_config_fn=lambda: ["first", "last"])
    with pytest.raises(EpisodeError, match="out of range"):
        await run_episode(env, -1, AgentOptions(), tmp_path, session=object())


@pytest.mark.parametrize("command", ["run", "interact"])
def test_the_cli_refuses_a_negative_variant(cli_env, capsys, command):  # noqa: F811
    assert run_cb([command, str(HELLO), "--variant-id", "-1"]) == 1
    captured = capsys.readouterr()
    assert "out of range" in captured.out + captured.err


@pytest.mark.parametrize(
    "argv",
    [
        ["interact", "missing"],
        ["task", "info", "missing"],
        ["dataset", "build", "missing"],
        ["agent", "init", "1-bad-name"],
        ["image", "info", "missing"],
        ["trace", "view", "missing"],
    ],
    ids=lambda argv: argv[0],
)
def test_a_command_that_fails_exits_with_1(cli_env, tmp_path, monkeypatch, argv):  # noqa: F811
    monkeypatch.chdir(tmp_path)
    assert run_cb(argv) == 1


# --------------------------------------------------------------- run records


def _record_result(run, **result):
    (run / "task_v0" / "result.json").write_text(json.dumps(result))


def test_stop_keeps_the_result_of_a_variant_that_finished(runs):  # noqa: F811
    run = add_run(runs, "r1")
    _record_result(run, status="completed", reward=1.0)
    assert run_cb(["run", "stop", "r1"]) == 0
    session = manager.get_session("s-r1")
    assert (session["status"], session["reward"]) == ("completed", 1.0)


def test_stop_keeps_what_the_run_recorded_while_it_was_stopping(runs, monkeypatch):  # noqa: F811
    add_run(runs, "r1")
    check = process.check

    def finishes_meanwhile(run_dir):
        manager.update_session("s-r1", {"status": "failed", "error": "agent failure"})
        return check(run_dir)

    monkeypatch.setattr(process, "check", finishes_meanwhile)
    assert run_cb(["run", "stop", "r1"]) == 0
    assert manager.get_session("s-r1")["status"] == "failed"


def test_retention_survives_another_run_pruning_at_the_same_time(tmp_path, monkeypatch):
    for name in ("a", "b", "c"):
        (tmp_path / name).mkdir()
    must_keep = retention.must_keep

    def pruned_meanwhile(run, protected=()):
        shutil.rmtree(tmp_path / "b", ignore_errors=True)
        return must_keep(run, protected)

    monkeypatch.setattr(retention, "must_keep", pruned_meanwhile)
    retention.apply(tmp_path, Retention(keep_runs=0, max_age_days=1))
    assert list(tmp_path.iterdir()) == []


# ------------------------------------------------------------ dataset builds


@pytest.mark.parametrize("mode", ["aguvis-stage-1", "gui-r1"])
def test_dataset_build_writes_jsonl_by_default(tmp_path, mode):
    from PIL import Image

    outputs = _synthetic_outputs(tmp_path)
    save_dir = tmp_path / "built"
    assert (
        run_cb(["dataset", "build", str(outputs), "--mode", mode, "--save-dir", str(save_dir)]) == 0
    )
    (built,) = save_dir.glob("*.jsonl")
    rows = [json.loads(line) for line in built.read_text().splitlines()]
    assert rows
    for path in rows[0]["images"] + rows[0]["annotated_images"]:
        with Image.open(path) as image:
            assert image.size == (200, 100)


# ----------------------------------------------------------- run traces


def _run_with_failing(monkeypatch, tmp_path, stage, error):
    """One variant whose agent or evaluator raises after a recorded step."""

    async def perform_task(self, task_description, session, logging_dir=None, tracer=None):
        tracer.record("agent_step", {"step": 1, "output": []}, [png_bytes()])
        if stage == "agent":
            raise error
        return types.SimpleNamespace(failure_mode=FailureMode.NONE)

    async def evaluate(task_cfg, session):
        raise error

    async def no_wait(_seconds):
        pass

    agent = type("Agent", (), {"perform_task": perform_task, "name": lambda self: "stub"})
    monkeypatch.setattr("cua_bench.runner.episode.load_agent_class", lambda opts: agent)
    monkeypatch.setattr("cua_bench.runner.episode.asyncio.sleep", no_wait)
    task = types.SimpleNamespace(description="d")
    env = Environment(tasks_config_fn=lambda: [task], evaluate_task_fn=evaluate)
    session = types.SimpleNamespace(_cb_no_screen=True)
    with pytest.raises(type(error)):
        asyncio.run(
            run_episode(env, 0, AgentOptions(oracle=False, agent="stub"), tmp_path, session=session)
        )


@pytest.mark.parametrize("stage", ["agent", "evaluate"])
@pytest.mark.parametrize("error", [RuntimeError("boom"), asyncio.CancelledError()])
def test_a_failed_episode_keeps_the_steps_it_recorded(monkeypatch, tmp_path, stage, error):
    from datasets import load_from_disk

    _run_with_failing(monkeypatch, tmp_path, stage, error)
    trace = load_from_disk(str(tmp_path / "task_0_trace"))
    assert [row["event_name"] for row in trace] == ["reset", "agent_step"]
    trajectory = json.loads((tmp_path / "trajectory.json").read_text())
    assert [step["source"] for step in trajectory["steps"]] == ["user", "agent"]


@pytest.mark.parametrize("save_pngs", [False, True])
def test_half_an_emoji_in_the_model_output_does_not_lose_the_trace(tmp_path, save_pngs):
    from datasets import load_from_disk

    tracing = Tracing(env=None)
    tracing.start()
    text = json.loads('"cut off \\ud83d"')  # what a truncated JSON answer decodes to
    tracing.record("agent_step", {"output": text, "note": "caf\u00e9 \U0001f600"}, [png_bytes()])
    tracing.save_to_disk(str(tmp_path / "trace"), save_pngs=save_pngs)
    (row,) = load_from_disk(str(tmp_path / "trace"))
    assert json.loads(row["data_json"]) == {"output": text, "note": "caf\u00e9 \U0001f600"}
