"""Hermetic tests for the example's pure logic (no SDK, no sandbox).

    uv run --no-project --with pytest pytest examples/agents-in-sandboxes/tests -q
"""

from __future__ import annotations

import ast
import asyncio
import json
import re
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest

HERE = Path(__file__).resolve().parent
EXAMPLE = HERE.parent
REPO = EXAMPLE.parents[1]
sys.path.insert(0, str(EXAMPLE))

import agents_in_sandboxes as ais  # noqa: E402


def test_the_shipped_task_file_parses():
    tasks = ais.parse_tasks((EXAMPLE / "tasks.jsonl").read_text())
    assert [t.id for t in tasks] == ["hello", "primes"]
    assert all(t.check and t.mock for t in tasks)


def test_jsonl_and_json_array_forms():
    jsonl = '# comment\n\n{"id": "a", "prompt": "do a"}\n{"prompt": "do b", "timeout_s": 5}\n'
    arr = json.dumps([{"id": "a", "prompt": "do a"}, {"prompt": "do b", "timeout_s": 5}])
    for text in (jsonl, arr):
        a, b = ais.parse_tasks(text)
        assert (a.id, a.prompt, a.check, a.timeout_s) == ("a", "do a", None, 900)
        assert (b.id, b.timeout_s) == ("task-2", 5)


@pytest.mark.parametrize(
    "text, msg",
    [
        ("", "no tasks"),
        ('{"id": "a"}', "prompt is required"),
        ('{"id": "../x", "prompt": "p"}', "must match"),
        ('{"id": "a", "prompt": "p"}\n{"id": "a", "prompt": "q"}', "duplicate id"),
        ('{"id": "a", "prompt": "p", "extra": 1}', "unknown fields"),
        ('{"id": "a", "prompt": "p", "timeout_s": 0}', "positive"),
        ('{"id": "a", "prompt": "p"}\nnot json', "line 2"),
        ("[1]", "expected an object"),
    ],
)
def test_bad_task_files_are_rejected(text, msg):
    with pytest.raises(ValueError, match=msg):
        ais.parse_tasks(text)


def test_scripted_prompts_append_the_mock_directive_only_when_asked():
    t = ais.Task("a", "Create x", mock="shell touch x")
    assert t.prompt_for(False) == "Create x"
    assert t.prompt_for(True) == "Create x mock: shell touch x"
    assert ais.Task("b", "Create y").prompt_for(True) == "Create y"


def test_mcp_flags():
    assert ais.parse_mcp("docs=https://example.com/mcp") == {
        "name": "docs",
        "url": "https://example.com/mcp",
    }
    assert ais.parse_mcp("fs=cmd:npx -y @modelcontextprotocol/server-filesystem '/tmp/a b'") == {
        "name": "fs",
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp/a b"],
    }
    for bad in ("noequals", "=http://x", "x=", "x=ftp://h", "x=cmd:"):
        with pytest.raises(ValueError):
            ais.parse_mcp(bad)


def test_the_verifier_runs_in_the_task_directory_quoted():
    t = ais.Task("hello", "p", check="grep -qx hello hello.txt")
    cwd = ais.task_dir("/tmp/work dir/", t)
    assert cwd == "/tmp/work dir/hello"
    line = ais.check_command(cwd, t.check)
    assert line == "cd '/tmp/work dir/hello' || exit 1\ngrep -qx hello hello.txt"


def test_the_verifier_line_really_runs(tmp_path):
    (tmp_path / "hello").mkdir()
    (tmp_path / "hello" / "hello.txt").write_text("hello\n")
    tasks = {t.id: t for t in ais.parse_tasks((EXAMPLE / "tasks.jsonl").read_text())}
    line = ais.check_command(ais.task_dir(str(tmp_path), tasks["hello"]), tasks["hello"].check)
    assert subprocess.run(["sh", "-c", line], timeout=30).returncode == 0
    (tmp_path / "hello" / "hello.txt").write_text("nope\n")
    assert subprocess.run(["sh", "-c", line], timeout=30).returncode != 0


def test_no_part_of_a_check_runs_outside_the_task_directory(tmp_path):
    for check in ("false || true", "false; true", "false\ntrue"):
        line = ais.check_command(str(tmp_path / "never-created"), check)
        done = subprocess.run(["sh", "-c", line], capture_output=True, timeout=30)
        assert done.returncode != 0, check


class FakeRun:
    def __init__(self, run_id, status="idle", broken=False):
        self.id, self.state, self.broken = run_id, status, broken

    def run_id(self):
        return self.id

    async def status(self):
        if self.broken:
            raise ConnectionError("stream reset")
        return SimpleNamespace(status=self.state, phase="")

    async def result(self):
        return SimpleNamespace(
            turn=1, stop_reason="end_turn", text="", tool_calls=0, usage_json=None, error=None
        )

    async def artifacts(self):
        return []


class FakeSandbox:
    """The SDK calls launch and collect make, over runs by task id."""

    def __init__(self, runs):
        self.runs, self.started, self.deleted = runs, [], False

    def name(self):
        return "fake"

    async def agents(self):
        return self

    async def spacesd(self, _):
        return self

    async def delete(self):
        self.deleted = True

    async def run(self, _harness, _prompt, options):
        run = self.runs[options.label.split(":")[1]]
        if isinstance(run, Exception):
            raise run
        self.started.append(run)
        return run

    async def get(self, run_id):
        return next(r for r in self.started if r.id == run_id)

    async def list(self):
        return []

    async def connect(self, _):
        return self

    def sandboxes(self):
        return self


def drive(monkeypatch, tmp_path, runs):
    """Runs main() against `runs`; returns the sandbox and a caller for more commands."""
    sandbox = FakeSandbox(runs)
    fake = SimpleNamespace(embedded=lambda: sandbox, AgentRunOptions=lambda **kw: SimpleNamespace(**kw))
    monkeypatch.setattr(ais, "_cua", lambda: fake)
    monkeypatch.chdir(tmp_path)
    Path("tasks.jsonl").write_text("".join(json.dumps({"id": t, "prompt": "p"}) + "\n" for t in runs))

    def main(*args):
        return asyncio.run(ais.main(list(args)))

    return sandbox, main


LAUNCH = ("launch", "--connect", "local:fake", "--no-ensure", "--tasks", "tasks.jsonl")


def test_a_launch_that_fails_part_way_still_records_the_runs_it_started(monkeypatch, tmp_path):
    runs = {"a": FakeRun("run-a"), "b": RuntimeError("sandbox is full")}
    _, main = drive(monkeypatch, tmp_path, runs)
    with pytest.raises(RuntimeError, match="full"):
        main(*LAUNCH)
    assert json.loads(Path("runs.json").read_text())["runs"] == {"a": "run-a"}
    assert main("collect") == 1
    rows = json.loads(Path("report.json").read_text())["tasks"]
    assert [r["status"] for r in rows] == ["idle", "not_started"]


def test_one_unreadable_task_does_not_lose_the_report_or_the_sandbox(monkeypatch, tmp_path):
    runs = {"a": FakeRun("run-a", broken=True), "b": FakeRun("run-b")}
    sandbox, main = drive(monkeypatch, tmp_path, runs)
    assert main(*LAUNCH) == 0
    assert main("collect", "--delete") == 1
    a, b = json.loads(Path("report.json").read_text())["tasks"]
    assert (a["status"], a["error"]) == ("unreadable", "stream reset")
    assert b["status"] == "idle"
    assert not sandbox.deleted, "its work was never read"
    runs["a"].broken = False
    assert main("collect", "--delete") == 0
    assert sandbox.deleted


@pytest.mark.parametrize("status, code", [("idle", 0), ("failed", 1), ("crashed", 1), ("running", 1)])
def test_the_exit_code_reports_runs_that_did_not_end_well(monkeypatch, tmp_path, status, code):
    _, main = drive(monkeypatch, tmp_path, {"a": FakeRun("run-a", status)})
    assert main(*LAUNCH) == 0
    assert main("collect") == code


def test_usage_is_normalized():
    u = '{"inputTokens": 43019, "outputTokens": 83, "cachedReadTokens": 0, "totalTokens": 43102}'
    assert ais.parse_usage(u) == {
        "input_tokens": 43019,
        "output_tokens": 83,
        "cached_read_tokens": 0,
        "total_tokens": 43102,
    }
    assert ais.parse_usage(None) == {}
    assert ais.parse_usage("not json") == {}
    assert ais.parse_usage("[1]") == {}
    assert ais.parse_usage('{"flag": true, "n": 2}') == {"n": 2}


def test_report_summary():
    outcomes = [
        ais.TaskOutcome("a", "run-1", "idle", usage={"input_tokens": 10, "output_tokens": 2}, verified=True),
        ais.TaskOutcome("b", "run-2", "failed", verified=False, error="boom"),
        ais.TaskOutcome("c", "run-3", "running"),
        ais.TaskOutcome("d", None, "not_started"),
        ais.TaskOutcome("e", "run-5", "idle", usage={"input_tokens": 5, "output_tokens": 1}),
    ]
    r = ais.build_report({"image": "img", "harness": "claude-code"}, outcomes)
    assert r["image"] == "img" and r["harness"] == "claude-code"
    assert r["summary"] == {
        "tasks": 5,
        "finished": 3,
        "pending": 2,
        "passed": 1,
        "failed": 1,
        "unverified": 3,
        "input_tokens": 15,
        "output_tokens": 3,
    }
    assert [t["id"] for t in r["tasks"]] == list("abcde")
    json.dumps(r)  # JSON-ready


def test_labels_round_trip():
    t = ais.Task("hello", "p")
    assert ais.task_of_label("ais", ais.run_label("ais", t)) == "hello"
    assert ais.task_of_label("ais", "other:hello") is None
    assert ais.task_of_label("ais", None) is None


# The SDK calls in this example and in tour.py (the docs page's source) must
# exist in the generated Python binding. A static check: no native library
# is needed, so it runs everywhere.
NATIVE = REPO / "libs" / "cua" / "python" / "src" / "cua" / "_native.py"
AGENT_METHODS = {
    "agents", "run", "get", "list", "ensure", "events", "send", "interrupt", "stop",
    "result", "wait", "artifacts", "status", "run_id", "guest", "sh", "delete", "create",
    "connect", "sandboxes",
}


@pytest.mark.parametrize("script", ["agents_in_sandboxes.py", "tour.py"])
def test_sdk_calls_exist_in_the_binding(script):
    if not NATIVE.exists():
        pytest.skip("libs/cua/python is not in this checkout")
    native = NATIVE.read_text()
    tree = ast.parse((EXAMPLE / script).read_text())
    called = {
        n.func.attr
        for n in ast.walk(tree)
        if isinstance(n, ast.Call) and isinstance(n.func, ast.Attribute) and n.func.attr in AGENT_METHODS
    }
    assert called, script
    for name in called:
        assert re.search(rf"\n    (async )?def {name}\(self", native), f"{script}: {name}() not in the binding"
    # Record fields passed by keyword.
    for cls, kw in _record_kwargs(tree):
        m = re.search(rf"\nclass {cls}:.*?def __init__\(self, \*,(.*?)\):", native, re.S)
        assert m, f"{script}: cua.{cls} not in the binding"
        assert re.search(rf"\b{kw}:", m.group(1)), f"{script}: cua.{cls} has no field {kw}"


def _record_kwargs(tree):
    for n in ast.walk(tree):
        if (
            isinstance(n, ast.Call)
            and isinstance(n.func, ast.Attribute)
            and isinstance(n.func.value, ast.Name)
            and n.func.value.id == "cua"
            and n.func.attr[:1].isupper()
        ):
            for k in n.keywords:
                if k.arg:
                    yield n.func.attr, k.arg
