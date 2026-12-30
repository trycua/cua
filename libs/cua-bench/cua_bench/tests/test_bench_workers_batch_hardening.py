"""Sessions, agents, adapters and the Azure Batch script: wrong input, leaks and lost failures."""

import asyncio
import base64
import json
import logging
import re
import shutil
import signal
import subprocess
import sys
import types
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

import pytest
from cua_bench.actions import action_to_dict, dict_to_action, repr_to_action
from cua_bench.adapters.base import BenchAdapter
from cua_bench.adapters.bridge import PathBridge
from cua_bench.agents import get_agent
from cua_bench.agents.base import FailureMode
from cua_bench.compat.legacy_interface import SandboxInterface
from cua_bench.computers.remote import RemoteDesktopSession
from cua_bench.types import ScrollAction

from .test_harness_agent import (  # noqa: F401
    FakeAgents,
    FakeRun,
    FakeSession,
    HarnessAgent,
    Result,
    fake_cua,
)
from .test_winarena_supply_chain import CONFIG, INFRA, azure_batch  # noqa: F401

# ------------------------------------------------------------------ scrolling


def _sandbox():
    sandbox = mock.MagicMock()
    sandbox.mouse.scroll = mock.AsyncMock()
    sandbox.screen.size = mock.AsyncMock(return_value=(1920, 1080))
    return sandbox


@pytest.mark.parametrize(("direction", "sign"), [("up", 1), ("down", -1)])
async def test_scroll_goes_the_way_the_action_says(direction, sign):
    """cua-sandbox scrolls up for a positive scroll_y."""
    sandbox = _sandbox()
    session = RemoteDesktopSession.attach(sandbox)
    await session.execute_action(ScrollAction(direction=direction, amount=300))
    assert sandbox.mouse.scroll.await_args.kwargs["scroll_y"] == 3 * sign

    interface = SandboxInterface(sandbox, os_type="linux")
    await getattr(interface, f"scroll_{direction}")(2)
    assert sandbox.mouse.scroll.await_args.kwargs["scroll_y"] == 2 * sign


async def test_scroll_happens_at_its_position_and_sideways():
    sandbox = _sandbox()
    session = RemoteDesktopSession.attach(sandbox)
    await session.execute_action(ScrollAction("left", 200, x=10, y=20))
    sandbox.mouse.scroll.assert_awaited_once_with(10, 20, scroll_x=-2, scroll_y=0)


def test_recorded_scrolls_keep_their_position():
    for action in (ScrollAction("down", 5, x=1, y=2), ScrollAction("up", 5)):
        assert dict_to_action(action_to_dict(action)) == action
        assert repr_to_action(repr(action)) == action


# ------------------------------------------------------------------- sessions


async def test_a_failed_start_releases_the_sandbox(monkeypatch):
    released = []

    class Lifecycle:
        async def aclose(self):
            released.append(True)

    async def open_sandbox(self):
        self._lifecycle = Lifecycle()
        sandbox = _sandbox()
        sandbox.get_display_url = mock.AsyncMock(side_effect=asyncio.CancelledError)
        return sandbox

    monkeypatch.setattr(RemoteDesktopSession, "_open_owned_sandbox", open_sandbox)
    with pytest.raises(asyncio.CancelledError):
        async with RemoteDesktopSession(os_type="linux"):
            pass
    assert released == [True]


async def test_a_sandbox_that_cannot_be_released_is_reported(caplog):
    session = RemoteDesktopSession.attach(_sandbox())
    session._attached = False
    session._lifecycle = SimpleNamespace(aclose=mock.AsyncMock(side_effect=OSError("no route")))
    with caplog.at_level(logging.WARNING):
        await session.close()
    assert "may still be running" in caplog.text and "no route" in caplog.text


# --------------------------------------------------------------------- agents


def _png(width, height):
    from PIL import Image

    out = BytesIO()
    Image.new("RGB", (width, height)).save(out, "PNG")
    return out.getvalue()


class Desktop:
    os_type = "windows"

    def __init__(self):
        self.actions = []

    async def screenshot(self):
        return _png(1920, 1080)

    async def execute_action(self, action):
        self.actions.append(action)


def _message(text):
    return {
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
    }


def _call(**action):
    return {"type": "computer_call", "action": action}


@pytest.fixture
def cua_agent(monkeypatch):
    """A stand-in for the cua-agent package that plays ``steps``."""
    fake = SimpleNamespace(steps=[], loop="anthropic", started=0, computer=None, asked=0)

    class ComputerAgent:
        def __init__(self, **kwargs):
            fake.computer = kwargs["tools"][0]

        async def run(self, instruction):
            fake.started += 1
            for step in fake.steps:
                if isinstance(step, Exception):
                    raise step
                fake.asked += 1
                yield {"output": step, "usage": {"prompt_tokens": 10, "completion_tokens": 1}}

    def find_agent_config(model):
        loop = type("Loop", (), {"__module__": f"cua_agent.loops.{fake.loop}"})
        return SimpleNamespace(agent_class=loop)

    package = types.ModuleType("cua_agent")
    package.ComputerAgent = ComputerAgent
    decorators = types.ModuleType("cua_agent.decorators")
    decorators.find_agent_config = find_agent_config
    monkeypatch.setitem(sys.modules, "cua_agent", package)
    monkeypatch.setitem(sys.modules, "cua_agent.decorators", decorators)
    return fake


AGENTS = ["cua-agent", "opencua", "qwen35", "qwen3vl"]


async def _run(name, desktop=None, **kwargs):
    return await get_agent(name)(**kwargs).perform_task("do it", desktop or Desktop())


@pytest.mark.parametrize("name", AGENTS)
async def test_agents_report_the_real_screen(cua_agent, name):
    """The model's clicks are scaled by these dimensions."""
    await _run(name)
    assert await cua_agent.computer["dimensions"]() == (1920, 1080)
    assert await cua_agent.computer["environment"]() == "windows"


@pytest.mark.parametrize("name", AGENTS)
async def test_finishing_on_the_last_step_is_a_finish(cua_agent, name):
    cua_agent.steps = [[_call(type="click", x=1, y=2)], [_message("DONE")]]
    result = await _run(name, max_steps=2)
    assert result.failure_mode is FailureMode.NONE


@pytest.mark.parametrize("name", AGENTS)
async def test_running_out_of_steps_is_reported(cua_agent, name):
    cua_agent.steps = [[_call(type="wait")]] * 5
    result = await _run(name, max_steps=3)
    assert result.failure_mode is FailureMode.MAX_STEPS_EXCEEDED
    assert cua_agent.asked == 3


@pytest.mark.parametrize("name", AGENTS)
async def test_the_agent_stops_when_it_says_done(cua_agent, name):
    cua_agent.steps = [[_message("DONE"), _call(type="wait")]] + [[_call(type="wait")]] * 5
    result = await _run(name)
    assert (cua_agent.asked, result.failure_mode) == (1, FailureMode.NONE)


@pytest.mark.parametrize("name", AGENTS)
async def test_tokens_spent_before_an_error_are_counted(cua_agent, name):
    cua_agent.steps = [[_call(type="wait")], RuntimeError("boom")]
    result = await _run(name)
    assert (result.total_input_tokens, result.total_output_tokens) == (10, 1)
    assert result.failure_mode is FailureMode.UNKNOWN


@pytest.mark.parametrize("name", AGENTS)
async def test_task_retries_are_used(cua_agent, name, monkeypatch):
    monkeypatch.setattr("asyncio.sleep", mock.AsyncMock())
    cua_agent.steps = [TimeoutError()]
    result = await _run(name, task_retries=1)
    assert (cua_agent.started, result.failure_mode) == (2, FailureMode.API_ERROR)


@pytest.mark.parametrize("name", AGENTS)
async def test_the_answer_reaches_the_graders(cua_agent, name):
    desktop = Desktop()
    cua_agent.steps = [
        [{"type": "message", "role": "user", "content": []}, _call(type="click", x=1, y=2)],
        [_message("The price is 12 EUR. DONE")],
    ]
    await _run(name, desktop)
    assert desktop.final_answer == "The price is 12 EUR. DONE"
    assert [json.loads(a) for a in desktop.action_history] == [{"type": "click", "x": 1, "y": 2}]


@pytest.mark.parametrize(
    ("loop", "scroll_y", "expected"),
    [
        ("anthropic", 3, ("up", 300)),
        ("anthropic", -3, ("down", 300)),
        ("uitars", -5, ("down", 500)),
        ("qwen35", 400, ("up", 400)),
        ("generic_vlm", -400, ("down", 400)),
        ("openai", 400, ("down", 400)),
        ("gemini", -800, ("up", 800)),
        ("glm45v", 5, ("down", 500)),
        ("composed_grounded", 300, ("down", 300)),
    ],
)
async def test_scrolls_are_read_as_the_model_loop_means_them(cua_agent, loop, scroll_y, expected):
    cua_agent.loop = loop
    desktop = Desktop()
    await _run("cua-agent", desktop)
    await cua_agent.computer["scroll"](7, 8, 0, scroll_y)
    assert desktop.actions == [ScrollAction(*expected, x=7, y=8)]


@pytest.mark.parametrize(
    ("loop", "down"), [("anthropic", -3), ("qwen35", -400), ("openai", 400), ("glm45v", 5)]
)
async def test_a_model_that_scrolls_down_scrolls_down(cua_agent, loop, down):
    """From the model's action to the SDK, where down is a negative scroll_y."""
    cua_agent.loop = loop
    sandbox = _sandbox()
    session = RemoteDesktopSession.attach(sandbox)
    session.screenshot = mock.AsyncMock(return_value=_png(1920, 1080))
    await _run("cua-agent", session)
    await cua_agent.computer["scroll"](7, 8, 0, down)
    assert sandbox.mouse.scroll.await_args.kwargs["scroll_y"] < 0


async def test_sideways_scrolls_are_not_vertical(cua_agent):
    cua_agent.loop = "openai"
    desktop = Desktop()
    await _run("cua-agent", desktop)
    await cua_agent.computer["scroll"](7, 8, -200, 0)
    assert desktop.actions == [ScrollAction("left", 200, x=7, y=8)]


async def test_a_harness_run_that_was_cut_off_is_not_a_finish():
    class Lost(FakeRun):
        async def wait(self, timeout_ms):
            raise ConnectionError("the guest went away")

    run = Lost(Result(status="working", stop_reason=None))
    result = await HarnessAgent().perform_task("do it", FakeSession(FakeAgents(run)))
    assert result.failure_mode is FailureMode.UNKNOWN


# ------------------------------------------------------------------- adapters


async def test_a_bridge_closes_while_a_websocket_is_open():
    async def upstream(reader, writer):
        await reader.readuntil(b"\r\n\r\n")
        writer.write(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
        await writer.drain()
        await reader.read()
        writer.close()

    server = await asyncio.start_server(upstream, "127.0.0.1", 0)
    bridge = PathBridge(f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/prefix")
    host, port = await bridge.start()
    reader, writer = await asyncio.open_connection(host, port)
    writer.write(b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n\r\n")
    await reader.readuntil(b"\r\n\r\n")
    try:
        await asyncio.wait_for(bridge.aclose(), 5)
    finally:
        writer.close()
        server.close()


async def test_a_bridge_answers_head_requests():
    async def upstream(reader, writer):
        await reader.readuntil(b"\r\n\r\n")
        writer.write(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 9\r\n\r\n"
        )
        await writer.drain()
        writer.close()

    server = await asyncio.start_server(upstream, "127.0.0.1", 0)
    bridge = PathBridge(f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/prefix")
    host, port = await bridge.start()
    reader, writer = await asyncio.open_connection(host, port)
    writer.write(b"HEAD / HTTP/1.1\r\nHost: x\r\n\r\n")
    head = await asyncio.wait_for(reader.read(), 5)
    writer.close()
    await bridge.aclose()
    server.close()
    assert head.startswith(b"HTTP/1.1 200 OK")


async def test_a_failed_setup_closes_the_endpoints():
    class Adapter(BenchAdapter):
        id, version = "failing", "1"

        def load_tasks(self, split):
            return []

        async def setup(self, task_cfg, session, ep):
            self.scratch = ep.scratch_dir()
            raise RuntimeError("setup failed")

        async def evaluate(self, task_cfg, session, ep):
            return [0.0]

    namespace = {}
    Adapter().register(namespace)
    session = SimpleNamespace()
    with pytest.raises(RuntimeError, match="setup failed"):
        await namespace["start"](None, session)
    assert not Path(namespace["ADAPTER"].scratch).exists()


# ---------------------------------------------------------------- Azure Batch

SECRETS = {
    "OPENAI_API_KEY": "sk-it's $(secret)",
    "AZURE_STORAGE_SAS": "se=2030&sig=top-secret",
}
AZURE = {
    **CONFIG,
    **SECRETS,
    "AZURE_BATCH_ACCOUNT_NAME": "batch",
    "AZURE_BATCH_ACCOUNT_URL": "batch.example",
    "AZURE_BATCH_ACCOUNT_KEY": "key",
    "AZURE_STORAGE_CONTAINER_OUTPUT": "output",
}
EXPERIMENT = {
    "agent": "navi",
    "docker_img_name": "example/winarena",
    "exp_name": "exp0",
    "num_workers": 2,
    "json_name": "tasks.json",
    "model_name": "gpt-4o",
    "som_origin": "oss",
    "a11y_backend": "uia",
}


@pytest.fixture
def azure(azure_batch, monkeypatch):  # noqa: F811
    """The script, a Batch account where everything works, and its storage."""
    models = azure_batch.batchmodels
    for name, values in {
        "AllocationState": ["steady", "resizing"],
        "ComputeNodeState": ["idle", "running", "start_task_failed", "starting"],
        "TaskState": ["completed", "running", "active"],
        "OnAllTasksComplete": ["terminate_job", "no_action"],
        "OnTaskFailure": ["no_action"],
        "ContainerWorkingDirectory": ["task_working_directory"],
        "OutputFileUploadCondition": ["task_completion"],
    }.items():
        monkeypatch.setattr(models, name, SimpleNamespace(**{v: v for v in values}), raising=False)
    monkeypatch.setattr(azure_batch, "ContainerSasPermissions", lambda **kw: kw)
    monkeypatch.setattr(azure_batch, "generate_container_sas", lambda **kw: "sas")
    monkeypatch.setattr(azure_batch, "load_config", lambda: dict(AZURE))
    monkeypatch.setattr(azure_batch.time, "sleep", lambda seconds: None)

    client = mock.MagicMock()
    client.pool.get.return_value = _pool_state()
    client.compute_node.list.return_value = [_node("idle"), _node("idle")]
    client.task.list.return_value = [_task(0), _task(0)]
    client.file.get_from_task.side_effect = lambda *a: iter([b"hello ", b"log"])
    storage = mock.MagicMock()
    monkeypatch.setattr(azure_batch, "create_batch_client", lambda config: client)
    monkeypatch.setattr(azure_batch, "create_blob_client", lambda config: storage)
    return SimpleNamespace(script=azure_batch, client=client, blob=storage.get_blob_client())


def _pool_state(**changes):
    state = {
        "allocation_state": "steady",
        "current_dedicated_nodes": 2,
        "target_dedicated_nodes": 2,
        "resize_errors": None,
    }
    return SimpleNamespace(**{**state, **changes})


def _node(state):
    return SimpleNamespace(id="node", state=state, start_task_info=None)


def _task(exit_code, state="completed"):
    return SimpleNamespace(
        id="worker", state=state, execution_info=SimpleNamespace(exit_code=exit_code)
    )


def _dump(value):
    """Everything in a model, with the encoded scripts decoded."""
    text = json.dumps(value, default=lambda o: vars(o) if type(o) is SimpleNamespace else str(o))
    scripts = [base64.b64decode(b).decode() for b in re.findall(r"echo (\S+) \| base64 -d", text)]
    return "\n".join([text, *scripts])


def test_secrets_are_not_in_the_batch_tasks(azure):
    assert azure.script.launch_experiment(dict(EXPERIMENT)) is True
    tasks = [call.args[1] for call in azure.client.task.add.call_args_list]
    assert len(tasks) == 2
    everything = _dump([tasks, *(c.args for c in azure.client.job.add.call_args_list)])
    for secret in SECRETS.values():
        assert secret not in everything and json.dumps(secret)[1:-1] not in everything
    assert "OPENAI_API_KEY" not in _dump(tasks[0].environment_settings)

    # They are uploaded before a node can look for them, and removed at the end.
    [uploaded] = azure.blob.upload_blob.call_args.args
    assert "/mnt/input/.cua-secrets/winarena-job-exp0-" in everything
    azure.blob.delete_blob.assert_called_once()

    bash = shutil.which("bash")
    if bash:
        script = uploaded.decode() + 'printf "%s\\n" "$OPENAI_API_KEY" "$AZURE_STORAGE_SAS"'
        out = subprocess.run([bash, "-c", script], capture_output=True, text=True, check=True)
        assert out.stdout.splitlines() == list(SECRETS.values())


def test_the_output_url_in_the_task_can_only_write(azure, monkeypatch):
    asked = []
    monkeypatch.setattr(
        azure.script, "generate_container_sas", lambda **kw: asked.append(kw["permission"]) or "s"
    )
    azure.script.create_output_files(AZURE, "exp0", 0)
    assert asked == [{"read": False, "list": False, "write": True, "delete": False}]


@pytest.mark.parametrize("failing", ["job", "blob", "tasks"])
def test_the_pool_is_deleted_whatever_else_fails(azure, failing):
    if failing == "job":
        azure.client.job.delete.side_effect = ConnectionError("network down")
    elif failing == "blob":
        azure.blob.delete_blob.side_effect = ConnectionError("network down")
    else:
        azure.client.task.add.side_effect = ConnectionError("network down")
    if failing == "tasks":
        assert azure.script.launch_experiment(dict(EXPERIMENT)) is False
    else:
        with pytest.raises(RuntimeError, match="could not delete"):
            azure.script.launch_experiment(dict(EXPERIMENT))
    azure.client.pool.delete.assert_called_once()


def test_a_pool_deletion_is_retried_and_its_failure_is_an_error(azure):
    azure.client.pool.delete.side_effect = [ConnectionError("network down"), None]
    assert azure.script.launch_experiment(dict(EXPERIMENT)) is True

    azure.client.pool.delete.side_effect = ConnectionError("network down")
    with pytest.raises(RuntimeError, match="could not delete pool winarena-pool-exp0-"):
        azure.script.launch_experiment(dict(EXPERIMENT))


def test_tasks_that_are_not_listed_are_not_done(azure):
    azure.client.task.list.side_effect = [[], [_task(0)], [_task(0), _task(1)]]
    assert azure.script.wait_for_tasks_complete(azure.client, "job", 2) is False
    assert azure.client.task.list.call_count == 3


def test_a_dropped_connection_does_not_end_the_run(azure):
    done = [_task(0), _task(0)]
    azure.client.task.list.side_effect = [ConnectionError("reset"), ConnectionError("reset"), done]
    assert azure.script.wait_for_tasks_complete(azure.client, "job", 2) is True

    azure.client.task.list.side_effect = ConnectionError("really gone")
    with pytest.raises(ConnectionError):
        azure.script.wait_for_tasks_complete(azure.client, "job", 2)


@pytest.mark.parametrize("broken", ["start task", "quota"])
def test_a_pool_that_cannot_become_ready_is_given_up(azure, broken, monkeypatch):
    clock = iter(range(0, 10**6, 60))
    monkeypatch.setattr(azure.script.time, "monotonic", lambda: next(clock))
    azure.client.compute_node.list.return_value = []
    if broken == "start task":
        azure.client.compute_node.list.return_value = [_node("idle"), _node("start_task_failed")]
    else:
        error = SimpleNamespace(code="AccountCoreQuotaReached", message="no cores left")
        azure.client.pool.get.return_value = _pool_state(resize_errors=[error])
    azure.client.pool.get.side_effect = [azure.client.pool.get.return_value, _Stop()]
    with pytest.raises(RuntimeError, match="start task failed|no cores left"):
        azure.script.wait_for_pool_ready(azure.client, "pool", 2)


class _Stop(BaseException):
    """Ends a loop that should have ended by itself."""


def test_the_job_cannot_end_before_it_has_tasks(azure):
    azure.script.launch_experiment(dict(EXPERIMENT))
    [job] = azure.client.job.add.call_args.args
    assert job.on_all_tasks_complete == "no_action"
    calls = [name for name, *_ in azure.client.mock_calls if name in ("task.add", "job.patch")]
    assert calls == ["task.add", "task.add", "job.patch"]
    assert azure.client.job.patch.call_args.args[1].on_all_tasks_complete == "terminate_job"


def test_a_failed_experiment_runs_again(azure, tmp_path, monkeypatch):
    path = tmp_path / "experiments.json"
    experiments = {"a": dict(EXPERIMENT), "b": dict(EXPERIMENT)}
    results = iter([False, True, True])
    monkeypatch.setattr(azure.script, "launch_experiment", lambda config: next(results))
    assert azure.script.launch_batch(experiments, str(path)) is False
    saved = json.loads(path.read_text())
    assert (saved["a"]["_done"], saved["b"]["_done"]) == (False, True)
    assert azure.script.launch_batch(saved, str(path)) is True
    assert next(results, "used up") == "used up"
    assert json.loads(path.read_text())["a"]["_done"] is True


@pytest.mark.parametrize(("success", "status"), [(True, 0), (False, 1)])
def test_the_exit_status_says_whether_the_run_worked(azure, monkeypatch, success, status):
    monkeypatch.setattr(sys, "argv", ["run_azure_batch.py"])
    monkeypatch.setattr(azure.script, "setup_logging", lambda: "log")
    handle = mock.Mock()
    monkeypatch.setattr("signal.signal", handle)
    monkeypatch.setattr(azure.script, "launch_experiment", lambda config: success)
    assert azure.script.main() == status
    # SIGTERM has to unwind through the cleanup, or the pool stays.
    assert handle.call_args.args[0] == signal.SIGTERM
    with pytest.raises(SystemExit):
        handle.call_args.args[1](signal.SIGTERM, None)


def test_update_json_only_changes_what_was_given(azure, monkeypatch, tmp_path):
    path = tmp_path / "experiments.json"
    path.write_text(json.dumps({"a": {**EXPERIMENT, "exp_name": "a"}}))
    argv = ["run_azure_batch.py", "--experiments_json", str(path), "--update_json"]
    monkeypatch.setattr(sys, "argv", [*argv, "--model_name", "gpt-4o-mini"])
    monkeypatch.setattr(azure.script, "setup_logging", lambda: "log")
    monkeypatch.setattr("signal.signal", mock.Mock())
    assert azure.script.main() == 0
    updated = {**EXPERIMENT, "exp_name": "a", "model_name": "gpt-4o-mini"}
    assert json.loads(path.read_text()) == {"a": updated}


@pytest.mark.parametrize("argv", [["--auto_cleanup", "yes"], ["--num_worker_nodes", "2"]])
def test_mistyped_arguments_are_errors(azure, argv, monkeypatch):
    monkeypatch.setattr(sys, "argv", ["run_azure_batch.py", *argv])
    monkeypatch.setattr(azure.script, "setup_logging", lambda: "log")
    launch = mock.Mock(return_value=True)
    monkeypatch.setattr(azure.script, "launch_experiment", launch)
    with pytest.raises(SystemExit) as stopped:
        azure.script.main()
    assert stopped.value.code == 2
    launch.assert_not_called()


def test_task_logs_are_read(azure):
    assert azure.script.get_task_output(azure.client, "job", "task") == "hello log"


def test_experiment_values_stay_arguments(azure, tmp_path):
    config = {**EXPERIMENT, "num_workers": 1, "model_name": "x; touch pwned 'q' \"$(id)\""}
    azure.client.task.list.return_value = [_task(0)]
    azure.script.launch_experiment(config)
    script = _dump(azure.client.task.add.call_args.args[1]).split("\n", 1)[1]
    [line] = [line for line in script.splitlines() if line.startswith("python run.py")]
    bash = shutil.which("bash")
    if not bash:
        pytest.skip("needs bash")
    show = 'python() { printf "%s\\n" "$@"; }\n' + line
    out = subprocess.run([bash, "-c", show], cwd=tmp_path, capture_output=True, text=True)
    assert config["model_name"] in out.stdout.splitlines()
    assert list(tmp_path.iterdir()) == []
    with pytest.raises(ValueError, match="exp_name"):
        azure.script.launch_experiment({**EXPERIMENT, "exp_name": "a/../b"})


@pytest.mark.parametrize("script", ["entry.sh", "start_client.sh"])
def test_container_scripts_refuse_unknown_options(script):
    """They used to loop forever on one."""
    bash = shutil.which("bash")
    if not bash:
        pytest.skip("needs bash")
    out = subprocess.run(
        [bash, str(INFRA / script), "--tpyo"], capture_output=True, text=True, timeout=10
    )
    assert out.returncode == 1 and "Unknown option: --tpyo" in out.stderr
