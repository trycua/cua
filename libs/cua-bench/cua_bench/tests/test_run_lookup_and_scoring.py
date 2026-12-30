"""Runs are found, configured and scored as they were made; input reaches the sandbox."""

import asyncio
import base64
import json
from types import SimpleNamespace
from unittest import mock

import numpy as np
import pytest
from cua_bench import environment, registry, runners
from cua_bench.adapters import judges
from cua_bench.cli.commands import trace
from cua_bench.compat.legacy_interface import SandboxInterface
from cua_bench.sessions import manager
from cua_bench.targets import CloudEnded, Target, TargetError, resolve_env_spec
from cua_bench.tracing import Tracing

from .fakes import FakeSandbox
from .test_cli_golden import HELLO, cli_env, run_cb  # noqa: F401 - fixture
from .test_winarena_isolation_and_grading import waa  # noqa: F401 - fixture

# --------------------------------------------------------------- trace lookup


@pytest.mark.parametrize("where", ["runs", "elsewhere"])
def test_every_attempt_has_its_trace(cli_env, tmp_path, capsys, where):  # noqa: F811
    argv = ["run", str(HELLO), "--variant-id", "1", "--attempts", "2", "--run-id", "my-run"]
    root = tmp_path / "data" / "cua-bench" / "runs" / "my-run"
    if where == "elsewhere":
        root = tmp_path / "out"
        argv += ["--output-dir", str(root)]
    assert run_cb(argv) == 0

    ids = ["task-my-run-hello_file_env-v1", "task-my-run-hello_file_env-v1-a1"]
    traces = [root / f"hello_file_env_v1{end}" / "task_1_trace" for end in ("", "_a1")]
    assert [trace._resolve_trace_path(i) for i in ids] == traces
    assert trace._resolve_trace_path("my-run") == root
    capsys.readouterr()
    assert run_cb(["trace", "view", "my-run"]) == 1  # it asks which one, by id
    out = capsys.readouterr().out
    assert all(f"cb trace view {i}\n" in out for i in ids) and "grid" not in out

    # Runs outlive their entries in runs.json.
    manager.RUNS_FILE.unlink()
    found = [trace._resolve_trace_path(i) for i in ids]
    assert found == (traces if where == "runs" else [None, None])


def test_session_ids_keep_the_task_name():
    assert trace._session_id("r", "foo_viewer_v0") == "task-r-foo_viewer-v0"
    assert trace._session_id("r", "foo_v2_v11_a3") == "task-r-foo_v2-v11-a3"
    assert trace._session_id("r", "logs") is None


# -------------------------------------------------------------- configuration


@pytest.fixture
def configured(cli_env, tmp_path, monkeypatch):  # noqa: F811
    """Run ``cb run`` in a project with a config; returns the AgentOptions and output dir."""
    from cua_bench.cli.commands import run

    project = tmp_path / "project"
    (project / ".cua").mkdir(parents=True)
    (project / "task").mkdir()
    (project / "task" / "main.py").write_text((HELLO / "main.py").read_text())

    def start(config, *argv):
        (project / ".cua" / "config.yaml").write_text(config)
        seen = {}

        async def batch(target, opts, jobs, *_args, **_kwargs):
            seen.update(opts=opts, output=jobs[0].output_dir.parent)
            return []

        monkeypatch.setattr(run, "_run_batch", batch)
        run_cb(["run", str(project / "task"), *argv])
        return SimpleNamespace(**seen)

    return start


def test_max_steps_come_from_the_flag_then_the_config_then_the_default(configured):
    config = "defaults:\n  max_steps: 7\nagent:\n  name: cua-agent\n"
    assert configured(config).opts.max_steps == 7
    assert configured(config + "  max_steps: 12\n").opts.max_steps == 12
    assert configured(config, "--max-steps", "30").opts.max_steps == 30
    assert configured("defaults:\n  model: m\n").opts.max_steps == 100
    assert configured("defaults:\nagent:\n").opts.max_steps == 100


def test_a_config_does_not_make_runs_share_a_directory(configured):
    first, second = (configured("defaults:\n  max_steps: 7\n").output for _ in range(2))
    assert first != second
    assert configured("defaults:\n  output_dir: mine\n").output.name == "mine"


def test_noop_ignores_the_configured_agent(configured):
    config = "agent:\n  name: cua-agent\n  import_path: a.b:C\n"
    opts = configured(config, "--noop").opts
    assert (opts.oracle, opts.agent, opts.agent_import_path) == (False, None, None)


# -------------------------------------------------------------------- targets


def test_simulated_tasks_resolve_images_like_the_others():
    def resolve(image=None, **setup):
        task = {"provider": "simulated", "setup_config": setup}
        return resolve_env_spec(task, Target(image=image), environ={})

    assert resolve("linux").image == resolve().image
    assert resolve("ubuntu:24.04").image is None and resolve("ubuntu:24.04").os_version == "24.04"
    assert resolve("reg/desk:1").image == "reg/desk:1"
    assert resolve(requires=["egress"]).requires == ("egress",)
    with pytest.raises(CloudEnded):
        resolve("pool:mine")
    with pytest.raises(TargetError, match="needs a Linux desktop"):
        resolve("windows")


# -------------------------------------------------------------------- scoring


@pytest.mark.parametrize(
    ("result", "success"),
    [
        ([1.0], True),
        ([0.0], False),
        ({"reward": 1.0}, True),
        ({"success": True}, True),
        (True, True),
        (0.4, False),
        (None, False),
        ("done", False),
    ],
)
def test_success_is_reported_for_every_kind_of_result(monkeypatch, result, success):
    tracked = mock.Mock()
    monkeypatch.setattr(environment, "_telemetry_available", True)
    monkeypatch.setattr(environment, "track_task_evaluation_completed", tracked, raising=False)
    env = environment.Environment()
    env.current_task = object()
    env.evaluate_task_fn = lambda *_: result
    assert asyncio.run(env.evaluate()) == result
    assert tracked.call_args.kwargs["success"] is success


def test_numpy_rewards_are_rewards(monkeypatch, tmp_path):
    async def nothing(*_args, **_kwargs):
        return None, None

    async def score():
        return [np.bool_(True), np.int64(1)]

    env = SimpleNamespace(
        reset=nothing, solve=nothing, close=nothing, evaluate=score, step_count=0,
        solve_task_fn=nothing, evaluate_task_fn=score,
    )  # fmt: skip
    monkeypatch.setattr(runners, "make", lambda *_a, **_k: env)
    result = asyncio.run(runners.run_single_task(tmp_path, oracle=True))
    assert (result.success, result.reward, result.error) == (True, 1.0, None)


def test_any_evaluation_result_can_be_traced():
    tracing = Tracing(None)
    tracing.start()
    tracing.record("evaluate", {"result": [np.bool_(True), np.float32(0.5)], "x": {1, 1}})
    data = json.loads(tracing.dataset[0]["data_json"])
    assert data == {"result": [True, 0.5], "x": "{1}"}


def test_a_lost_connection_does_not_lose_the_verdict(monkeypatch):
    import httpx

    replies = [httpx.ConnectError("reset"), httpx.ReadTimeout("slow"), 504, 200]

    async def post(_client, url, **_kwargs):
        reply = replies.pop(0)
        if isinstance(reply, Exception):
            raise reply
        body = {"choices": [{"message": {"content": "SUCCESS"}}]}
        return httpx.Response(reply, json=body, request=httpx.Request("POST", url))

    monkeypatch.setattr(httpx.AsyncClient, "post", post)
    monkeypatch.setattr(judges.asyncio, "sleep", mock.AsyncMock())
    chat = judges.OpenAIChat("m", api_key="k")
    assert asyncio.run(chat([])) == "SUCCESS"
    replies[:] = [httpx.ConnectError("down")] * 5
    with pytest.raises(httpx.ConnectError):
        asyncio.run(chat([]))
    assert len(replies) == 1


# ------------------------------------------------------------------- registry


def test_a_release_is_newer_than_its_release_candidate():
    ordered = ["0.9", "1.0.0-alpha", "1.0.0-rc.1", "1.0.0-rc.2", "1.0.0", "1.0.1", "1.0.10"]
    assert sorted(reversed(ordered), key=registry._version_key) == ordered
    entries = [registry.DatasetEntry("d", v) for v in ("1.0.0", "1.0.0-rc1")]
    assert registry.find_entry("d", entries).version == "1.0.0"


# ----------------------------------------------------------- legacy interface


async def test_legacy_input_reaches_the_sandbox():
    sandbox = FakeSandbox()
    sandbox.clipboard = SimpleNamespace(
        set=mock.AsyncMock(), get=mock.AsyncMock(return_value="copied")
    )
    interface = SandboxInterface(sandbox)
    await interface.left_click(5, 6)
    await interface.drag_to(7, 8, button="right")
    await interface.mouse_down()
    await interface.mouse_up(9, 9, button="middle")
    await interface.drag([(1, 1), (2, 2), (3, 3)])
    await interface.key_down("shift")
    await interface.key_up("shift")
    await interface.scroll(0, -3)
    left = {"button": "left"}
    assert sandbox.actions == [
        ("click", (5, 6), {}),
        ("drag", (5, 6, 7, 8), {"button": "right"}),
        ("mouse_down", (7, 8), left),
        ("mouse_up", (9, 9), {"button": "middle"}),
        ("mouse_down", (1, 1), left),
        ("move", (2, 2), {}),
        ("move", (3, 3), {}),
        ("mouse_up", (3, 3), left),
        ("key_down", ("shift",), {}),
        ("key_up", ("shift",), {}),
        ("scroll", (512, 384), {"scroll_x": 0, "scroll_y": -3}),
    ]
    await interface.set_clipboard("text")
    sandbox.clipboard.set.assert_awaited_once_with("text")
    assert await interface.copy_to_clipboard() == "copied"


@pytest.mark.parametrize(
    ("os_type", "launched", "opened"),
    [
        ("windows", '"C:\\My App\\a.exe" "x y"', 'start "" "C:\\My Docs\\a.txt"'),
        ("linux", "'C:\\My App\\a.exe' 'x y'", "xdg-open 'C:\\My Docs\\a.txt'"),
    ],
)
async def test_paths_are_quoted_for_the_guest(os_type, launched, opened):
    sandbox = mock.MagicMock()
    sandbox.shell.run = mock.AsyncMock(return_value=SimpleNamespace(stdout="12"))
    interface = SandboxInterface(sandbox, os_type=os_type)
    assert await interface.launch("C:\\My App\\a.exe", ["x y"]) == 12
    await interface.open("C:\\My Docs\\a.txt")
    assert [call.args[0] for call in sandbox.shell.run.await_args_list] == [launched, opened]


# ------------------------------------------------------------------- winarena


@pytest.mark.parametrize("exit_code", [0, 1])
def test_winarena_activates_the_window_by_its_exact_name(waa, caplog, exit_code):  # noqa: F811
    commands = []

    class Session:
        async def run_command(self, command, **_kwargs):
            commands.append(command)
            return SimpleNamespace(stdout="", stderr="no such window", exit_code=exit_code)

    name = "it's [1] " + "\u2014 LibreOffice Calc" * 5
    controller = waa.load("setup_controller").WAASetupController(Session())
    step = {"type": "activate_window", "parameters": {"window_name": name, "strict": True}}
    with caplog.at_level("WARNING"):
        asyncio.run(controller.setup([step]))
    [command] = commands
    assert len(command) < 8191  # the longest line cmd.exe runs
    script = base64.b64decode(command.split()[-1]).decode("utf-16-le")
    assert "[Windows]::Find('" + name.replace("'", "''") + "')" in script
    assert ("no such window" in caplog.text) == (exit_code != 0)
