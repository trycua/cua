"""WAA runs keep their files apart, grade infeasible tasks and never score an error as 0.

The metrics need heavy optional packages, so the adapter's package is loaded
here with stand-ins for them (see ``test_winarena_platform_requirements.py``).
"""

import asyncio
import functools
import hashlib
import http.server
import importlib
import json
import sys
import threading
import types
from pathlib import Path

import pytest

ADAPTER = Path(__file__).resolve().parents[2] / "tasks" / "winarena_adapter"
SETTINGS = {"type": "vm_file", "path": "C:\\settings.json", "dest": "settings.json"}
RULE = {"type": "rule", "rules": {"expected": "x"}}


@pytest.fixture
def waa(monkeypatch, tmp_path):
    """Import modules of the adapter without its ``__init__`` and real metrics."""
    for name in [n for n in sys.modules if n.split(".")[0] == "winarena_adapter"]:
        monkeypatch.delitem(sys.modules, name)
    package = types.ModuleType("winarena_adapter")
    package.__path__ = [str(ADAPTER)]
    monkeypatch.setitem(sys.modules, "winarena_adapter", package)
    metrics = types.ModuleType("winarena_adapter.evaluators.metrics")
    monkeypatch.setitem(sys.modules, "winarena_adapter.evaluators.metrics", metrics)
    monkeypatch.setenv("CUA_BENCH_CACHE", str(tmp_path / "cache"))
    monkeypatch.setattr("tempfile.tempdir", str(tmp_path))

    def load(name):
        return importlib.import_module(f"winarena_adapter.{name}")

    yield types.SimpleNamespace(load=load, metrics=metrics, tmp=tmp_path)
    for name in [n for n in sys.modules if n.split(".")[0] == "winarena_adapter"]:
        sys.modules.pop(name)


class Session:
    """A VM with some files."""

    def __init__(self, files=None, **attributes):
        self.files = files or {}
        self.reachable = True
        vars(self).update(attributes)

    async def read_bytes(self, path):
        if not self.reachable:
            raise ConnectionError("the VM is gone")
        if path not in self.files:
            raise RuntimeError(f"Failed to read file: {path}")
        await asyncio.sleep(0)
        return self.files[path]

    async def file_exists(self, path):
        return self.reachable and path in self.files

    async def check_status(self):
        return self.reachable

    async def run_command(self, command, *, check=True):
        return types.SimpleNamespace(stdout="", stderr="it broke", exit_code=1)


def evaluate(waa, session, config):
    return asyncio.run(waa.load("evaluator").WAAEvaluator(session).evaluate(config))


# ------------------------------------------------------------------ isolation


def test_parallel_runs_grade_their_own_files(waa):
    evaluator = waa.load("evaluator")
    runs = 20
    barrier = asyncio.Barrier(runs)
    seen = []

    async def one(index):
        content = json.dumps({"run": index}).encode()
        session = Session({SETTINGS["path"]: content})
        read = session.read_bytes

        # Every run has its file in hand before any of them saves and grades it.
        async def read_together(path):
            data = await read(path)
            await barrier.wait()
            return data

        session.read_bytes = read_together
        wrapper = evaluator.SessionInterfaceWrapper(session)
        path = await waa.load("evaluators.getters_async").get_vm_file(wrapper, SETTINGS)
        await barrier.wait()
        seen.append(path)
        assert Path(path).name == "settings.json"
        return Path(path).read_bytes() == content

    async def all_runs():
        return await asyncio.gather(*(one(i) for i in range(runs)))

    assert all(asyncio.run(all_runs()))
    assert len(set(seen)) == runs


def test_run_files_are_removed_after_the_evaluation(waa):
    paths = []
    waa.metrics.grade = lambda path, rules: paths.append(Path(path)) or Path(path).is_file()
    config = {"func": "grade", "result": SETTINGS, "expected": RULE}
    assert evaluate(waa, Session({SETTINGS["path"]: b"{}"}), config) == 1.0
    assert paths and not paths[0].exists()
    assert list(waa.tmp.glob("waa-run-*")) == []


def test_run_files_are_removed_when_grading_fails(waa):
    waa.metrics.grade = lambda path, rules: 1 / 0
    config = {"func": "grade", "result": SETTINGS, "expected": RULE}
    with pytest.raises(Exception, match="division by zero"):
        evaluate(waa, Session({SETTINGS["path"]: b"{}"}), config)
    assert list(waa.tmp.glob("waa-run-*")) == []


def test_setup_and_evaluation_share_the_run_directory(waa):
    session = Session()
    session.run_command = lambda command, **_: _done(types.SimpleNamespace(stdout="out", exit_code=0))
    controller = waa.load("setup_controller").WAASetupController(session)
    asyncio.run(
        controller.setup([{"type": "execute", "parameters": {"command": "x", "stdout": "o.txt"}}])
    )
    wrapper = waa.load("evaluator").SessionInterfaceWrapper(session)
    get_cache_file = waa.load("evaluators.getters_async").get_cache_file
    path = asyncio.run(get_cache_file(wrapper, {"path": "o.txt"}))
    assert Path(path).read_text() == "out"
    with pytest.raises(RuntimeError, match="other.txt"):
        asyncio.run(get_cache_file(wrapper, {"path": "other.txt"}))


@pytest.mark.parametrize("prefix", ["../", "../../", "..\\", "{tmp}/"])
def test_command_output_stays_in_the_run_directory(waa, prefix):
    prefix = prefix.format(tmp=waa.tmp)
    result = types.SimpleNamespace(stdout="out", stderr="err", exit_code=0)
    session = Session()
    session.run_command = lambda command, **_: _done(result)
    parameters = {"command": "x", "stdout": f"{prefix}o.txt", "stderr": f"{prefix}e.txt"}
    controller = waa.load("setup_controller").WAASetupController(session)
    asyncio.run(controller.setup([{"type": "execute", "parameters": parameters}]))

    run_dir = waa.load("run_files").run_dir(session)
    saved = [*waa.tmp.rglob("[oe].txt"), *waa.tmp.parent.glob("[oe].txt")]
    assert len(saved) == 2 and all(path.is_relative_to(run_dir) for path in saved)
    wrapper = waa.load("evaluator").SessionInterfaceWrapper(session)
    get_cache_file = waa.load("evaluators.getters_async").get_cache_file
    for name, content in (("o.txt", "out"), ("e.txt", "err")):
        path = asyncio.run(get_cache_file(wrapper, {"path": name}))
        assert Path(path).read_text() == content


async def _done(value):
    return value


# ------------------------------------------------------------ reference cache


@pytest.fixture
def server(tmp_path):
    """A local HTTP server; ``/short`` promises more bytes than it sends."""
    root = tmp_path / "www"
    root.mkdir()
    requests = []

    class Handler(http.server.SimpleHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            if self.path == "/short":
                self.send_response(200)
                self.send_header("Content-Length", "1000")
                self.end_headers()
                self.wfile.write(b"only this")
            else:
                super().do_GET()

        def log_message(self, *args):
            pass

    httpd = http.server.ThreadingHTTPServer(
        ("127.0.0.1", 0), functools.partial(Handler, directory=str(root))
    )
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    yield types.SimpleNamespace(
        root=root, requests=requests, url=f"http://127.0.0.1:{httpd.server_port}"
    )
    httpd.shutdown()
    httpd.server_close()
    thread.join()


def test_references_with_one_name_and_two_urls_stay_apart(waa, server):
    getter = waa.load("evaluators.getters_async").get_cloud_file
    wrapper = waa.load("evaluator").SessionInterfaceWrapper(Session())
    contents = []
    for name in ("a", "b"):
        (server.root / name).mkdir()
        (server.root / name / "gold.xlsx").write_text(name)
        config = {"path": f"{server.url}/{name}/gold.xlsx", "dest": "gold.xlsx"}
        path = asyncio.run(getter(wrapper, config))
        assert Path(path).name == "gold.xlsx"
        contents.append(Path(path).read_text())
    assert contents == ["a", "b"]


def test_reference_is_downloaded_once_and_a_damaged_entry_is_not_used(waa, server):
    downloads = waa.load("downloads")
    (server.root / "gold").write_text("gold")
    url = f"{server.url}/gold"
    path = downloads.cached_reference(url)
    assert path.name == hashlib.sha256(b"gold").hexdigest()
    assert downloads.cached_reference(url) == path
    assert server.requests == ["/gold"]

    path.write_text("go")
    assert downloads.cached_reference(url).read_text() == "gold"
    assert server.requests == ["/gold", "/gold"]


def test_a_run_cannot_change_the_shared_reference(waa, server):
    downloads = waa.load("downloads")
    (server.root / "gold").write_text("gold")
    private = downloads.copy_reference(f"{server.url}/gold", waa.tmp / "mine")
    private.write_text("changed")
    assert downloads.cached_reference(f"{server.url}/gold").read_text() == "gold"


def test_truncated_reference_is_an_error_and_leaves_nothing(waa, server):
    downloads = waa.load("downloads")
    with pytest.raises(downloads.DownloadError, match="of 1000 bytes"):
        downloads.cached_reference(f"{server.url}/short")
    assert [p for p in downloads.reference_cache_dir().rglob("*") if p.is_file()] == []


@pytest.mark.parametrize("url", ["file://{gold}", "FILE://{gold}", "{gold}", "ftp://h/gold", ""])
def test_only_http_urls_are_downloaded(waa, url):
    downloads = waa.load("downloads")
    gold = waa.tmp / "gold"
    gold.write_text("gold")
    url = url.format(gold=gold)
    with pytest.raises(ValueError, match="not an http"):
        downloads.cached_reference(url)
    with pytest.raises(ValueError, match="not an http"):
        downloads.download_verified(url, waa.tmp / "new" / "f", downloads.sha256_of(gold))
    assert list(downloads.reference_cache_dir().rglob("*")) == []
    assert not (waa.tmp / "new").exists()


# ----------------------------------------------------------- infeasible tasks

INFEASIBLE = {"func": "infeasible", "result": {}, "expected": {}}


@pytest.mark.parametrize(
    "answer",
    [
        {"infeasible": True},
        {"action_history": ["click(1, 2)", "FAIL"]},
        {"final_answer": "FAIL"},
        {"final_answer": "I looked everywhere.\n```FAIL```"},
        {"final_answer": "INFEASIBLE: VLC has no such setting"},
        {"final_answer": "The task is infeasible because VLC has no such setting."},
    ],
)
def test_reporting_an_infeasible_task_scores_one(waa, answer):
    assert evaluate(waa, Session(**answer), INFEASIBLE) == 1.0


@pytest.mark.parametrize(
    "answer",
    [
        {"infeasible": False},
        {"action_history": ["FAIL", "click(1, 2)"]},
        {"action_history": []},
        {"final_answer": ""},
        {"final_answer": "DONE"},
        {"final_answer": "It is not infeasible after all: done."},
        {"final_answer": "Failed once, then it worked. DONE"},
    ],
)
def test_not_reporting_an_infeasible_task_scores_zero(waa, answer):
    assert evaluate(waa, Session(**answer), INFEASIBLE) == 0.0


def test_infeasible_task_without_any_answer_is_an_error(waa):
    with pytest.raises(waa.load("evaluator").WAAEvaluationError, match="no agent answer"):
        evaluate(waa, Session(), INFEASIBLE)


def test_giving_up_on_a_feasible_task_scores_zero(waa):
    waa.metrics.grade = lambda path, rules: 1.0
    config = {"func": "grade", "result": SETTINGS, "expected": RULE}
    session = Session({SETTINGS["path"]: b"{}"}, final_answer="FAIL")
    assert evaluate(waa, session, config) == 0.0


@pytest.mark.parametrize("difficulty", ["examples", "examples_noctxt"])
def test_every_infeasible_task_is_gradable(waa, difficulty):
    configs = [
        json.loads(path.read_text(encoding="utf-8"))["evaluator"]
        for path in sorted((ADAPTER / "data" / difficulty).rglob("*.json"))
    ]
    infeasible = [config for config in configs if config["func"] == "infeasible"]
    assert len(infeasible) == 13
    assert {evaluate(waa, Session(infeasible=True), c) for c in infeasible} == {1.0}
    assert {evaluate(waa, Session(infeasible=False), c) for c in infeasible} == {0.0}


# -------------------------------------------------------------- grader errors


def _broken_metric(result, rules):
    raise KeyError("boom")


@pytest.mark.parametrize("multiple", [False, True])
@pytest.mark.parametrize(
    "func, result, expected, message",
    [
        ("broken", SETTINGS, RULE, "boom"),
        ("no_such_metric", SETTINGS, RULE, "no_such_metric"),
        ("no_score", SETTINGS, RULE, "no score"),
        ("grade", {"type": "no_such_getter"}, RULE, "no_such_getter"),
        ("grade", SETTINGS, {"type": "no_such_getter"}, "no_such_getter"),
        ("grade", {"type": "is_details_view"}, RULE, "UI automation"),
        ("grade", {"type": "is_file_desktop"}, RULE, "file_name"),
        ("grade", {"type": "is_file_desktop", "file_name": "a"}, RULE, "it broke"),
        (
            "grade",
            SETTINGS,
            {"type": "cloud_file", "path": "http://127.0.0.1:1/gold", "dest": "gold"},
            "URLError",
        ),
    ],
)
def test_grader_errors_are_errors(waa, func, result, expected, message, multiple):
    waa.metrics.broken = _broken_metric
    waa.metrics.no_score = lambda result, rules: None
    waa.metrics.grade = lambda result, rules: 1.0
    config = {"func": func, "result": result, "expected": expected}
    if multiple:
        config = {key: [value] for key, value in config.items()}
    with pytest.raises(waa.load("evaluator").WAAEvaluationError, match=message):
        evaluate(waa, Session({SETTINGS["path"]: b"{}"}), config)


def test_unreachable_vm_is_an_error_and_a_missing_file_scores_zero(waa):
    waa.metrics.grade = lambda path, rules: 1.0
    config = {"func": "grade", "result": SETTINGS, "expected": RULE}
    assert evaluate(waa, Session(), config) == 0.0
    session = Session({SETTINGS["path"]: b"{}"})
    session.reachable = False
    with pytest.raises(waa.load("evaluator").WAAEvaluationError, match="VM is gone"):
        evaluate(waa, session, config)


@pytest.mark.parametrize("conj, score", [("and", 0.5), ("or", 0.75)])
def test_several_metrics_are_combined(waa, conj, score):
    waa.metrics.quarter = lambda result, rules: 0.25
    waa.metrics.most = lambda result, rules: 0.75
    config = {"func": ["quarter", "most"], "result": SETTINGS, "expected": RULE, "conj": conj}
    assert evaluate(waa, Session({SETTINGS["path"]: b"{}"}), config) == score


def test_an_unknown_difficulty_is_an_error_not_the_normal_tasks(waa):
    load = waa.load("task_loader").load_waa_tasks
    assert len(load(difficulty="hard")) == len(load(difficulty="normal")) > 0
    with pytest.raises(ValueError, match="'Hard'.*normal, hard"):
        load(difficulty="Hard")
