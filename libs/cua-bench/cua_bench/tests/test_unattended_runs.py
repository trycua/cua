"""Runs nobody watches: a detached run, a generated task, results of any shape.

Each of these used to go wrong silently: background processes that started each
other forever, retention that was skipped, a failure reported as a success, or a
graded score that was lost while it was being written down.
"""

from __future__ import annotations

import json
import sys
from types import SimpleNamespace

import cua_bench as cb
import pytest
from cua_bench import retention
from cua_bench.cli.commands import run as run_cmd
from cua_bench.cli.commands import task as task_cmd
from cua_bench.compat.legacy_interface import ComputerServerInterface
from cua_bench.computers.remote import RemoteDesktopSession
from cua_bench.sessions import process
from cua_bench.tracing import Tracing

from .fake_computer_server import FakeComputerServer
from .test_cli_golden import HELLO, cli_env, run_cb  # noqa: F401 - cli_env is a fixture

# -- cb run --detach ----------------------------------------------------------


@pytest.fixture
def spawned(cli_env, monkeypatch):  # noqa: F811
    """The command lines `cb run --detach` would start; nothing is started."""
    commands = []

    def popen(cmd, **kwargs):
        commands.append(cmd)
        return SimpleNamespace(pid=4242)

    monkeypatch.setattr(run_cmd, "subprocess", SimpleNamespace(Popen=popen, STDOUT=-2))
    monkeypatch.setattr(process, "record", lambda *a, **k: None)
    return commands


def _child_argv(command: list[str]) -> list[str]:
    assert command[:3] == [sys.executable, "-m", "cua_bench.cli.main"]
    return command[3:]


@pytest.mark.parametrize("flags", [["--detach"], ["-d"], ["--det"], ["-dw"]], ids=" ".join)
def test_the_background_process_runs_the_batch_itself(spawned, flags, tmp_path):
    out = tmp_path / "out"
    assert run_cb(["run", str(HELLO), *flags, "--output-dir", str(out)]) == 0
    assert len(spawned) == 1 and not (out / "summary.json").exists()
    assert run_cb(_child_argv(spawned[0])) == 0
    assert len(spawned) == 1, "the background process started another one"
    assert json.loads((out / "summary.json").read_text())["completed"] == 1


def test_retention_applies_to_a_detached_run(spawned, monkeypatch):
    applied = []
    monkeypatch.setattr(
        retention, "apply", lambda root, policy, protect: applied.append((root, protect[0])) or []
    )
    assert run_cb(["run", str(HELLO), "--detach", "--keep-runs", "3"]) == 0
    assert run_cb(_child_argv(spawned[0])) == 0
    runs = run_cmd._get_runs_dir()
    (run,) = runs.iterdir()  # parent and child use one directory
    assert (run / "summary.json").exists()
    assert applied == [(runs, run)]


# -- cb task generate ---------------------------------------------------------


@pytest.mark.parametrize("claude", ["missing", "fails", "cannot start", "works"])
def test_generate_reports_whether_the_task_was_generated(monkeypatch, tmp_path, capsys, claude):
    def run(cmd, **kwargs):
        if claude == "cannot start":
            raise OSError("exec format error")
        return SimpleNamespace(returncode=int(claude == "fails"), stdout="", stderr="no login")

    monkeypatch.setattr(
        task_cmd.shutil, "which", lambda name: None if claude == "missing" else name
    )
    monkeypatch.setattr(task_cmd.subprocess, "run", run)
    monkeypatch.setattr(task_cmd, "PROFILE_PATH", tmp_path / "profile")
    args = SimpleNamespace(prompt="2048 game", output=str(tmp_path / "t"), no_interaction=True)
    code = task_cmd.cmd_generate(args)
    printed = capsys.readouterr().out
    assert code == (0 if claude == "works" else 1)
    assert ("generated successfully" in printed) == (claude == "works")


# -- loading main.py ----------------------------------------------------------

TASK = """
from __future__ import annotations

import pickle
from dataclasses import dataclass

import cua_bench as cb


@dataclass
class Variant:
    name: str = "{name}"


@cb.tasks_config(split="train")
def load():
    return [cb.Task(description=pickle.loads(pickle.dumps(Variant())).name)]
"""


def test_a_task_module_can_define_dataclasses(tmp_path):
    envs = []
    for name in ("one", "two"):
        (tmp_path / name).mkdir()
        (tmp_path / name / "main.py").write_text(TASK.format(name=name))
        envs.append(cb.make(str(tmp_path / name)))
    # Both loaded before either is used: they must not share a module.
    assert [env.tasks_config_fn()[0].description for env in envs] == ["one", "two"]


def test_a_task_module_that_fails_to_load_is_not_kept(tmp_path):
    (tmp_path / "main.py").write_text("raise RuntimeError(__name__)")
    with pytest.raises(RuntimeError) as failure:
        cb.make(str(tmp_path))
    assert str(failure.value) not in sys.modules


# -- evaluations of any shape -------------------------------------------------

MATRIX_TASK = """
import cua_bench as cb


@cb.tasks_config(split="train")
def load():
    return [cb.Task(description="d", computer={"provider": "native", "setup_config": {"os_type": "linux"}})]


@cb.solve_task(split="train")
async def solve(task, session):
    pass


@cb.evaluate_task(split="train")
async def evaluate(task, session):
    return {"reward": 1.0, ("row", 1): 0.5}
"""


def test_a_score_with_unusual_keys_is_kept(cli_env, tmp_path):  # noqa: F811
    env, out = tmp_path / "matrix_env", tmp_path / "out"
    env.mkdir()
    (env / "main.py").write_text(MATRIX_TASK)
    assert run_cb(["run", str(env), "--output-dir", str(out)]) == 0
    result = json.loads((out / "matrix_env_v0" / "result.json").read_text())
    assert result["status"] == "completed"
    assert result["verifier_result"]["rewards"] == {"reward": 1.0, "('row', 1)": 0.5}


def test_an_event_json_cannot_hold_is_recorded_as_text():
    loop: dict = {}
    loop["self"] = loop
    tracing = Tracing(None)
    tracing.start()
    tracing.record("evaluate", {"result": {("a", 1): 1.0}, "loop": loop, "step": 3})
    data = json.loads(tracing._rows[0]["data_json"])
    assert data == {"result": "{('a', 1): 1.0}", "loop": repr(loop), "step": 3}


# -- a computer-server that does not answer -----------------------------------


@pytest.mark.parametrize("reply", ["no server", "not an answer"])
async def test_an_unreachable_computer_server_is_not_a_missing_file(monkeypatch, reply):
    async def post(self, payload, timeout):
        if reply == "no server":
            raise ConnectionRefusedError("connection refused")
        return 502, "<html>Bad Gateway</html>"

    monkeypatch.setattr(ComputerServerInterface, "_post", post)
    session = RemoteDesktopSession(api_url="http://127.0.0.1:5000", os_type="linux")
    session._computer = SimpleNamespace(interface=ComputerServerInterface("127.0.0.1", 5000))
    session._initialized = True
    for exists in (session.file_exists, session.directory_exists):
        with pytest.raises(RuntimeError, match="Request failed|malformed response"):
            await exists("/tmp/answer.txt")


async def test_an_error_the_server_reports_still_reads_as_missing():
    server = await FakeComputerServer().start()
    try:
        server.fail_next = ["file_exists"]
        interface = ComputerServerInterface("127.0.0.1", server.port)
        server.files["/tmp/a"] = b""
        assert await interface.file_exists("/tmp/a") is False
        assert await interface.file_exists("/tmp/a") is True
        assert await interface.directory_exists("/nowhere") is False
    finally:
        await server.stop()
