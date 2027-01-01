"""Runs that lose data, hang, or report a result that nothing earned."""

import asyncio
import hashlib
import importlib.util
import io
import json
import os
import subprocess
import tarfile
import textwrap
import threading
import types
from pathlib import Path
from unittest.mock import MagicMock

import pytest
from cua_bench import retention, run_single_task, sandboxes
from cua_bench.adapters import judges
from cua_bench.agents.gemini import GeminiAgent
from cua_bench.cli.commands import prune
from cua_bench.retention import Retention
from cua_bench.runner import AgentOptions, BatchRunner, Job
from cua_bench.sessions import process
from cua_bench.sessions.status import session_status
from cua_bench.targets import Target, resolve_env_spec

from .fakes import FakeSDK
from .test_cli_golden import HELLO, cli_env, run_cb  # noqa: F401 - cli_env is a fixture
from .test_winarena_isolation_and_grading import (  # noqa: F401 - a fixture
    Session,
    evaluate,
    waa,
)

PKG = Path(__file__).resolve().parents[2]


def load(path):
    spec = importlib.util.spec_from_file_location(f"loaded_{path.parent.name}", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# ------------------------------------------------------------------ retention


@pytest.mark.parametrize(
    "limits",
    [{"keep_runs": -1}, {"max_age_days": -1.0}, {"max_age_days": float("nan")}, {"max_bytes": -1}],
)
def test_a_limit_that_every_run_exceeds_is_refused(tmp_path, limits):
    (tmp_path / "run").mkdir()
    with pytest.raises(ValueError, match="zero or more"):
        retention.apply(tmp_path, Retention(**limits))
    assert (tmp_path / "run").exists()


def test_prune_refuses_a_negative_limit(tmp_path, monkeypatch, capsys):
    (tmp_path / "run").mkdir()
    monkeypatch.setattr(prune, "get_runs_dir", lambda: tmp_path)
    monkeypatch.setattr("cua_bench.sessions.list_sessions", lambda: [])
    assert prune.cmd_prune(types.SimpleNamespace(runs=True, keep=-1)) == 1
    assert "keep_runs must be zero or more" in capsys.readouterr().out
    assert (tmp_path / "run").exists()


# --------------------------------------------------------------------- status


def _session(run_dir, status, **fields):
    out = run_dir / "task_v0"
    out.mkdir(parents=True, exist_ok=True)
    return {"session_id": "s", "status": status, "output_dir": str(out), **fields}


def test_a_new_run_does_not_inherit_the_result_in_its_output_dir(tmp_path, monkeypatch):
    out = tmp_path / "run" / "task_v0"
    out.mkdir(parents=True)
    (out / "result.json").write_text(json.dumps({"status": "completed", "reward": 1.0}))
    seen = []

    def killed_here(_path):
        # What `cb run info` would say if the process died now.
        session = _session(tmp_path / "run", "running", pid=2**22 + 7)
        seen.append(session_status(session))
        raise RuntimeError("stop")

    sdk = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", lambda: (sdk.Image, sdk.Sandbox))
    job = Job(tmp_path / "t", 0, resolve_env_spec({"provider": "native"}, Target()), "s", out)
    runner = BatchRunner(Target(), AgentOptions(), env_factory=killed_here)
    asyncio.run(runner.run([job]))
    assert seen == [{"session_id": "s", "status": "failed", "reward": 0.0}]


def test_a_new_run_does_not_inherit_the_summary_in_its_output_dir(
    cli_env, tmp_path, monkeypatch  # noqa: F811
):
    summary = tmp_path / "out" / "summary.json"
    summary.parent.mkdir()
    summary.write_text("{}")
    left = []

    async def killed_here(*_args, **_kwargs):
        left.append(summary.exists())
        raise RuntimeError("stop")

    monkeypatch.setattr("cua_bench.cli.commands.run._run_batch", killed_here)
    with pytest.raises(RuntimeError, match="stop"):
        run_cb(["run", str(HELLO), "--output-dir", str(summary.parent)])
    assert left == [False]


def test_a_reused_pid_is_not_the_run(tmp_path):
    session = _session(tmp_path, "running", pid=os.getpid())
    process.record(tmp_path)
    assert session_status(session)["status"] == "running"
    path = tmp_path / process.PROCESS_FILE
    path.write_text(json.dumps({**json.loads(path.read_text()), "started": "another time"}))
    assert session_status(session)["status"] == "failed"


def test_a_later_run_in_the_same_directory_is_not_the_run(tmp_path):
    process.record(tmp_path)
    session = _session(tmp_path, "running", pid=os.getppid())  # alive, but not the run
    assert session_status(session)["status"] == "failed"


def test_a_variant_left_queued_by_a_dead_run_is_failed(tmp_path):
    session = _session(tmp_path, "queued")
    process.record(tmp_path)
    assert session_status(session)["status"] == "queued"
    process.clear(tmp_path)
    # Of an earlier run: this variant never started.
    (tmp_path / "task_v0" / "result.json").write_text('{"status": "completed", "reward": 1.0}')
    assert session_status(session) == {"session_id": "s", "status": "failed", "reward": 0.0}


def test_reading_a_status_signals_nothing(tmp_path, monkeypatch):
    # On Windows os.kill(pid, 0) is not a probe: it sends CTRL_C_EVENT.
    sent = []
    monkeypatch.setattr(os, "kill", lambda *args: sent.append(args))
    process.record(tmp_path)
    session_status(_session(tmp_path, "running", pid=os.getpid()))
    assert sent == []


# --------------------------------------------------------------------- scores


@pytest.mark.parametrize(
    ("scores", "reward", "success"),
    [([1.0, 0.0, 0.0], 1 / 3, False), ([0.0, 1.0, 1.0], 2 / 3, True)],
)
def test_every_score_counts(tmp_path, monkeypatch, scores, reward, success):
    sdk = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", sdk.pair)
    source = f"""
        import cua_bench as cb

        @cb.tasks_config(split="train")
        def load():
            return [cb.Task(description="d", computer={{"provider": "native"}})]

        @cb.setup_task(split="train")
        async def start(task_cfg, session):
            pass

        @cb.solve_task(split="train")
        async def solve(task_cfg, session):
            pass

        @cb.evaluate_task(split="train")
        async def evaluate(task_cfg, session):
            return {scores}
    """
    (tmp_path / "main.py").write_text(textwrap.dedent(source))
    result = asyncio.run(run_single_task(tmp_path, oracle=True))
    assert (result.error, result.success) == (None, success)
    assert result.reward == pytest.approx(reward)


def _judge(name, verdict):
    async def chat(_messages):
        return verdict

    if name == "webvoyager":
        return asyncio.run(judges.webvoyager("t", "a", [], chat))
    if name == "webjudge":
        return asyncio.run(judges.webjudge("t", [], [], chat))
    return asyncio.run(judges.webgym("t", [{"facts": ["f"]}], "", [], [], chat))


@pytest.mark.parametrize(
    ("name", "verdict", "score"),
    [
        ("webvoyager", "The task was UNSUCCESSFUL.", 0.0),
        ("webvoyager", "Verdict: NOT **SUCCESS**", 0.0),
        ("webvoyager", "Verdict: NOT A SUCCESS", 0.0),
        ("webvoyager", "**SUCCESS**", 1.0),
        ("webgym", "2. Verdict: UNSUCCESSFUL", 0.0),
        ("webgym", "2. Verdict: NOT  SUCCESS", 0.0),
        ("webgym", "2. **Verdict**: [SUCCESS]", 1.0),
        ("webjudge", "Thoughts: no\nStatus: unsuccessful", 0.0),
        ("webjudge", "Thoughts: no\nStatus: not a success", 0.0),
        ("webjudge", "I cannot tell whether this was a success.", None),
        ("webjudge", 'Thoughts: status: ok\n**Status**: "success"', 1.0),
        ("webjudge", "Status: success", 1.0),
    ],
)
def test_a_judge_passes_only_a_clear_success(name, verdict, score):
    assert _judge(name, verdict) == score


@pytest.fixture
def unity(tmp_path):
    """Grades a Unity task in a real shell whose home is ``tmp_path``."""
    module = load(PKG / "datasets/cua-bench-workflows/unity-tasks/main.py")
    tasks = {task.metadata["task_type"]: task for task in module.load()}

    class Desktop:
        async def run_command(self, command, *, check=True):
            done = subprocess.run(
                ["sh", "-c", command],
                capture_output=True,
                text=True,
                env={**os.environ, "HOME": str(tmp_path)},
            )
            return {"stdout": done.stdout, "stderr": done.stderr, "exit_code": done.returncode}

    def grade(task_type, files=()):
        task = tasks[task_type]
        project = tmp_path / "Desktop/UnityProjects" / task.metadata["project_name"]
        for name, text in dict(files).items():
            (project / name).parent.mkdir(parents=True, exist_ok=True)
            (project / name).write_text(text)
        return asyncio.run(module.evaluate(task, Desktop()))

    return grade


EDITOR = "ProjectSettings/EditorSettings.asset"


@pytest.mark.parametrize(
    ("task_type", "partial", "partial_score", "solved"),
    [
        ("create_project", None, 0.0, {"Assets/a.meta": ""}),
        (
            "create_project_2d",
            {"Assets/a.meta": "", EDITOR: "m_DefaultBehaviorMode: 0"},
            0.5,
            {EDITOR: "m_DefaultBehaviorMode: 1"},
        ),
        ("create_cube", {"Assets/S/a.unity": "x"}, 0.75, {"Assets/S/a.unity": "m_Name: Player"}),
        ("create_script", {"Assets/Other.cs": ""}, 0.75, {"Assets/PlayerController.cs": ""}),
        ("create_scene", {"Assets/a.unity": ""}, 0.5, {"Assets/Scenes/MainMenu.unity": ""}),
        ("create_ui", {"Assets/a.unity": "Canvas"}, 0.85, {"Assets/b.unity": "Canvas Hello World"}),
        (
            "create_scene_objects",
            {"Assets/a.unity": "Cube Plane"},
            5 / 6,
            {"Assets/b.unity": "Sphere"},
        ),
        (
            "create_with_settings",
            {"Assets/a.meta": "", "ProjectSettings/ProjectSettings.asset": "Default"},
            0.5,
            {"ProjectSettings/ProjectSettings.asset": "companyName: CUA Games"},
        ),
    ],
)
def test_unity_tasks_are_graded_on_their_linux_desktop(
    unity, task_type, partial, partial_score, solved
):
    assert unity(task_type) == [0.0]
    assert unity(task_type, partial or {}) == [pytest.approx(partial_score)]
    assert unity(task_type, solved) == [1.0]


def test_unity_does_not_score_a_project_from_not_found():
    module = load(PKG / "datasets/cua-bench-workflows/unity-tasks/main.py")

    class Desktop:
        async def run_command(self, command, *, check=True):
            return {"stdout": "NOT_FOUND\n", "stderr": "", "exit_code": 0}

    with pytest.raises(RuntimeError, match="cannot check the project"):
        asyncio.run(module.evaluate(module.load()[0], Desktop()))


# ------------------------------------------------------------------- winarena


def _setup(waa, session, kind, **parameters):  # noqa: F811
    controller = waa.load("setup_controller").WAASetupController(session)
    asyncio.run(controller.setup([{"type": kind, "parameters": parameters}]))


class Recorder(Session):
    def __init__(self, **result):
        super().__init__()
        self.commands = []
        self.result = types.SimpleNamespace(
            **{"stdout": "", "stderr": "", "exit_code": 0, **result}
        )

    async def run_command(self, command, *, check=True):
        self.commands.append(command)
        return self.result

    async def write_bytes(self, path, data):
        self.files[path] = data

    launch_application = run_command


def test_winarena_command_lists_keep_their_arguments(waa):  # noqa: F811
    session = Recorder()
    _setup(waa, session, "execute", command=["python", "-c", "import pyautogui; print('x')"])
    _setup(waa, session, "launch", command=["vlc", "C:\\Baby Justin Bieber.mp4"])
    _setup(waa, session, "execute", command="taskkill /IM chrome.exe /F")
    assert session.commands == [
        "python -c \"import pyautogui; print('x')\"",
        'vlc "C:\\Baby Justin Bieber.mp4"',
        "taskkill /IM chrome.exe /F",
    ]


class Gone(Session):
    async def _fail(self, *_args, **_kwargs):
        raise ConnectionError("the VM is gone")

    run_command = launch_application = write_bytes = write_file = _fail


@pytest.mark.parametrize(
    ("kind", "parameters"),
    [
        ("launch", {"command": ["code"]}),
        ("open", {"path": "C:\\a.docx"}),
        ("execute", {"command": "x"}),
        ("command", {"command": ["x"]}),
        ("activate_window", {"window_name": "Documents"}),
        ("create_folder", {"path": "C:\\a"}),
        ("create_file", {"path": "C:\\a"}),
        ("recycle_file", {"path": "C:\\a"}),
        ("chrome_open_tabs", {"urls_to_open": ["https://example.com"]}),
        ("update_browse_history", {"history": []}),
    ],
)
def test_winarena_setup_that_did_not_happen_is_an_error(waa, kind, parameters):  # noqa: F811
    with pytest.raises(ConnectionError, match="the VM is gone"):
        _setup(waa, Gone(), kind, **parameters)


@pytest.mark.parametrize(
    ("kind", "parameters", "error"),
    [
        ("chrome_close_tabs", {"urls_to_close": ["https://example.com"]}, NotImplementedError),
        ("update_browse_history_edge", {"history": []}, NotImplementedError),
        ("upload_file", {"files": [{"local_path": "/nope", "path": "C:\\a"}]}, FileNotFoundError),
        ("no_such_step", {}, ValueError),
    ],
)
def test_winarena_setup_that_cannot_happen_is_an_error(waa, kind, parameters, error):  # noqa: F811
    with pytest.raises(error):
        _setup(waa, Recorder(), kind, **parameters)


def test_winarena_failing_command_is_not_a_failed_setup(waa):  # noqa: F811
    _setup(waa, Recorder(exit_code=128), "execute", command="taskkill /IM chrome.exe /F")


def test_winarena_until_gives_up(waa, monkeypatch):  # noqa: F811
    module = waa.load("setup_controller")
    monkeypatch.setattr(module, "UNTIL_TIMEOUT_S", 0.0, raising=False)
    controller = module.WAASetupController(Recorder(stdout="starting"))

    async def bounded():
        await asyncio.wait_for(controller._execute_setup("x", until={"stdout": "ready"}), 2)

    with pytest.raises(TimeoutError, match="did not reach"):
        asyncio.run(bounded())


def test_winarena_unread_state_is_not_a_pass(waa):  # noqa: F811
    waa.metrics.exact_match = lambda result, rules: float(result == rules["expected"])
    waa.metrics.not_contain = lambda result, rules: float(rules["expected"] not in result)
    background = {
        "func": "exact_match",
        "result": {"type": "desktop_background"},
        "expected": {"type": "rule", "rules": {"expected": "True"}},
    }
    folder = {
        "func": "not_contain",
        "result": {"type": "vm_command_line", "command": ["cmd", "/c", "dir C:\\Downloads"]},
        "expected": {"type": "rule", "rules": {"expected": "ToDoLists"}},
    }
    for config in (background, folder):
        with pytest.raises(Exception, match="it broke"):
            evaluate(waa, Recorder(exit_code=1, stderr="it broke"), config)
    assert evaluate(waa, Recorder(stdout="\r\n"), background) == 1.0
    assert evaluate(waa, Recorder(stdout="C:\\img0.jpg"), background) == 0.0
    session = Recorder(stdout="Photos")
    assert evaluate(waa, session, folder) == 1.0
    assert session.commands == ['cmd /c "dir C:\\Downloads"']
    # findstr found nothing: an answer, not a failure.
    assert evaluate(waa, Recorder(exit_code=1), folder) == 1.0


# ----------------------------------------------------------- hangs and races


def test_gemini_requests_leave_the_event_loop_free_and_are_bounded(tmp_path, monkeypatch):
    part = types.SimpleNamespace(text="DONE", function_call=None)
    content = types.SimpleNamespace(parts=[part], role="model")
    response = types.SimpleNamespace(
        candidates=[types.SimpleNamespace(content=content, finish_reason=None)],
        usage_metadata=None,
        function_calls=None,
        text="DONE",
    )
    options = {}
    calls = []

    async def run():
        neighbour = asyncio.Event()

        async def asynchronous(**_kwargs):
            await asyncio.wait_for(neighbour.wait(), 5)
            calls.append("async")
            return response

        def synchronous(**_kwargs):
            calls.append("sync")
            return response

        def client(**kwargs):
            options.update(kwargs["http_options"])
            return types.SimpleNamespace(
                models=types.SimpleNamespace(generate_content=synchronous),
                aio=types.SimpleNamespace(
                    models=types.SimpleNamespace(generate_content=asynchronous)
                ),
            )

        async def other_variant():
            neighbour.set()

        genai = types.SimpleNamespace(Client=client)
        monkeypatch.setattr(GeminiAgent, "_lazy_import_genai", lambda self: (genai, MagicMock()))

        class Desktop:
            async def screenshot(self):
                return b"png"

        agent = GeminiAgent(api_key="k", max_steps=1)
        await asyncio.gather(agent.perform_task("t", Desktop(), tmp_path), other_variant())

    asyncio.run(run())
    assert calls == ["async"]
    assert 0 < options["timeout"] <= 3_600_000  # milliseconds


def test_osworld_tree_is_downloaded_once(tmp_path, monkeypatch):
    upstream = load(PKG / "tasks/osworld/upstream.py")
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as tar:
        info = tarfile.TarInfo("OSWorld-x/desktop_env/__init__.py")
        tar.addfile(info, io.BytesIO())
    tarball = buffer.getvalue()
    both = threading.Barrier(2)
    downloads = []

    def urlopen(_request, timeout):
        downloads.append(timeout)
        try:
            both.wait(1)  # unlocked, both runs get here before either is done
        except threading.BrokenBarrierError:
            pass
        return io.BytesIO(tarball)

    monkeypatch.setattr(upstream.urllib.request, "urlopen", urlopen)
    monkeypatch.setattr(upstream, "TARBALL_SHA256", hashlib.sha256(tarball).hexdigest())
    monkeypatch.setenv("CUA_BENCH_CACHE", str(tmp_path))
    monkeypatch.delenv(upstream.ROOT_ENV, raising=False)
    trees = []
    runs = [threading.Thread(target=lambda: trees.append(upstream.ensure_tree())) for _ in range(2)]
    for run in runs:
        run.start()
    for run in runs:
        run.join()
    assert len(downloads) == 1
    assert len(trees) == 2 and trees[0] == trees[1]
    assert (trees[0] / "desktop_env" / "__init__.py").is_file()
