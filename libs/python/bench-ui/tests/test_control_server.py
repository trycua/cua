"""The control server only obeys callers that have the window's token."""

import json
import os
import re
import socket
import stat
import subprocess
import sys
import threading
import time
import types
from http.client import HTTPConnection

import psutil
import pytest
from bench_ui import _session, api

TOKEN = "t0ken"


@pytest.fixture
def child(monkeypatch):
    # bench_ui.child imports pywebview at module level; a stub is enough here.
    stub = types.ModuleType("webview")
    stub.Window = object
    monkeypatch.setitem(sys.modules, "webview", stub)
    monkeypatch.delitem(sys.modules, "bench_ui.child", raising=False)
    from bench_ui import child as mod

    return mod


@pytest.fixture(autouse=True)
def cua_home(monkeypatch, tmp_path):
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    return tmp_path / "home"


def _use_session(monkeypatch, session):
    """Let every pid be the window with ``session``."""
    monkeypatch.setattr(_session, "load", lambda pid: session)


@pytest.fixture
def control(child):
    """The port of a control server, and the JavaScript it ran."""
    ran = []
    window = types.SimpleNamespace(evaluate_js=lambda js: ran.append(js) or 42)
    ready = threading.Event()
    ready.set()
    sock = child._listen()
    child._serve(child._control_app(window, ready, TOKEN), sock)
    return sock.getsockname()[1], ran


def _request(port, path="/eval", method="POST", token=TOKEN, host=None, **headers):
    connection = HTTPConnection("127.0.0.1", port, timeout=5)
    body = json.dumps({"javascript": "1", "selector": "#x"})
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    try:
        connection.request(method, path, body, {"Host": host or f"127.0.0.1:{port}", **headers})
        response = connection.getresponse()
        return response.status, response.read().decode()
    finally:
        connection.close()


@pytest.mark.parametrize("path", ["/eval", "/rect"])
def test_token_is_accepted(control, path):
    port, ran = control
    assert _request(port, path)[0] == 200
    assert len(ran) == 1


@pytest.mark.parametrize("path", ["/eval", "/rect", "/other"])
@pytest.mark.parametrize(
    "headers",
    [
        {},
        {"Authorization": ""},
        {"Authorization": "Bearer "},
        {"Authorization": "Bearer wrong"},
        {"Authorization": TOKEN},
        {"Authorization": f"Basic {TOKEN}"},
        {"Authorization": f"Bearer {TOKEN}x"},
        {"Authorization": "Bearer \u00e9"},
    ],
)
def test_requests_without_the_token_are_refused(control, path, headers):
    port, ran = control
    assert _request(port, path, token=None, **headers)[0] == 401
    assert not ran


@pytest.mark.parametrize("host", ["127.0.0.1", "localhost", "LOCALHOST", "[::1]"])
@pytest.mark.parametrize("suffix", ["", ":80"])
def test_loopback_hosts_are_accepted(control, host, suffix):
    assert _request(control[0], host=host + suffix)[0] == 200


@pytest.mark.parametrize(
    "host",
    ["evil.example", "127.0.0.1.evil.example", "localhost:80:80", "localhost:", "10.0.2.2", "::1"],
)
def test_other_hosts_are_refused(control, host):
    port, ran = control
    assert _request(port, host=host)[0] == 403
    assert not ran


def test_a_request_without_a_host_is_refused(control):
    port, ran = control
    with socket.create_connection(("127.0.0.1", port), timeout=5) as sock:
        sock.sendall(
            f"POST /eval HTTP/1.0\r\nAuthorization: Bearer {TOKEN}\r\n\r\n".encode("ascii")
        )
        assert b" 403 " in sock.recv(4096).split(b"\r\n")[0]
    assert not ran


def test_origins(control):
    port, ran = control
    for origin in ("null", "https://evil.example", f"http://127.0.0.1:{port + 1}", ""):
        assert _request(port, Origin=origin)[0] == 403
    assert not ran
    assert _request(port, Origin=f"http://127.0.0.1:{port}")[0] == 200


def test_a_control_server_needs_a_token(child):
    with pytest.raises(ValueError):
        child._control_app(None, threading.Event(), "")


def test_content_is_served_without_control_endpoints(child, tmp_path):
    (tmp_path / "index.html").write_text("folder", encoding="utf-8")
    for app, path, text in (
        (child._content_app(html_content="inline"), "/", "inline"),
        (child._content_app(folder_path=str(tmp_path)), "/index.html", "folder"),
    ):
        sock = child._listen()
        child._serve(app, sock)
        port = sock.getsockname()[1]
        assert _request(port, path, "GET", token=None) == (200, text)
        assert _request(port, path, "GET", token=None, host="evil.example")[0] == 403
        for endpoint in ("/eval", "/rect"):
            assert _request(port, endpoint)[0] in (404, 405)


def test_client_from_another_process_finds_the_token(control, monkeypatch):
    port, ran = control
    # A proxy from the environment must not see the token.
    monkeypatch.setenv("http_proxy", "http://127.0.0.1:1")
    _session.save(os.getpid(), _session.Session(port, TOKEN))
    code = f"import bench_ui; print(bench_ui.execute_javascript({os.getpid()}, 'js'))"
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    assert result.stdout.strip() == "42", result.stderr
    assert ran == ["js"]


def test_launch_window_gives_each_child_its_own_token(monkeypatch, cua_home):
    configs = []

    def popen(argv, **kwargs):
        if os.name == "posix":
            assert stat.S_IMODE(os.stat(argv[-1]).st_mode) == 0o600
        with open(argv[-1], encoding="utf-8") as file:
            configs.append(json.load(file))
        assert configs[-1]["token"] not in " ".join(argv)
        line = json.dumps({"pid": os.getpid(), "port": 1234})
        return types.SimpleNamespace(stdout=types.SimpleNamespace(readline=lambda: line))

    monkeypatch.setattr(api.subprocess, "Popen", popen)
    for _ in range(2):
        pid = api.launch_window(html="x")
        assert _session.load(pid) == (1234, configs[-1]["token"])
    first, second = (config["token"] for config in configs)
    assert first != second
    assert len(first) >= 43


@pytest.mark.skipif(os.name != "posix", reason="POSIX modes")
def test_records_are_private(cua_home):
    _session.save(os.getpid(), _session.Session(1, TOKEN))
    directory = cua_home / "bench-ui"
    assert stat.S_IMODE(directory.stat().st_mode) == 0o700
    (record,) = directory.iterdir()
    assert stat.S_IMODE(record.stat().st_mode) == 0o600

    directory.chmod(0o755)
    with pytest.raises(RuntimeError, match="not a private directory"):
        _session.load(os.getpid())


@pytest.mark.skipif(os.name != "posix", reason="symlinks")
def test_a_symlinked_record_directory_is_refused(cua_home, tmp_path):
    (tmp_path / "elsewhere").mkdir(mode=0o700)
    cua_home.mkdir()
    (cua_home / "bench-ui").symlink_to(tmp_path / "elsewhere")
    with pytest.raises(RuntimeError, match="not a private directory"):
        _session.save(os.getpid(), _session.Session(1, TOKEN))


def test_a_record_of_an_earlier_process_is_not_used(monkeypatch):
    _session.save(os.getpid(), _session.Session(1, TOKEN))
    started = _session._start_time(os.getpid())
    monkeypatch.setattr(_session, "_start_time", lambda pid: started + 60)
    with pytest.raises(RuntimeError, match="No bench-ui window"):
        _session.load(os.getpid())


def test_start_time_on_linux_is_the_starttime_field(monkeypatch):
    # proc(5): starttime is field 22; the name (field 2) can hold spaces and ")".
    line = "7 (a) b) " + " ".join(["S", *map(str, range(4, 53))])
    monkeypatch.setattr(_session.sys, "platform", "linux")
    monkeypatch.setattr(_session.Path, "read_text", lambda *args, **kwargs: line)
    assert _session._start_time(7) == 22.0


def test_records_of_closed_windows_are_dropped(cua_home):
    closed = subprocess.Popen([sys.executable, "-c", ""])
    closed.wait()
    _session.save(closed.pid, _session.Session(1, TOKEN))
    _session.save(os.getpid(), _session.Session(2, TOKEN))
    assert [path.name for path in (cua_home / "bench-ui").iterdir()] == [f"{os.getpid()}.json"]


def _launch(monkeypatch, code):
    """``launch_window`` with ``code`` as its child process; returns it and the child."""
    children = []
    real_popen = subprocess.Popen

    def popen(argv, **kwargs):
        children.append(real_popen([sys.executable, "-u", "-c", code], **kwargs))
        return children[-1]

    monkeypatch.setattr(api.subprocess, "Popen", popen)
    try:
        return api.launch_window(html="x"), children[0]
    except Exception as error:
        return error, children[0]


def test_launch_window_skips_warnings_before_the_startup_line(monkeypatch):
    code = (
        "import json, os, sys, time\n"
        "print('Gtk-WARNING: no theme', file=sys.stderr)\n"
        "print(json.dumps({'pid': os.getpid(), 'port': 1234}))\n"
        "time.sleep(60)"
    )
    pid, child = _launch(monkeypatch, code)
    try:
        assert pid == child.pid
        assert _session.load(pid).port == 1234
    finally:
        child.kill()
        child.wait()


def test_a_window_that_prints_a_lot_after_its_start_does_not_stop(monkeypatch, tmp_path):
    done = tmp_path / "done"
    code = (
        "import json, os, pathlib, sys\n"
        "print(json.dumps({'pid': os.getpid(), 'port': 1234}))\n"
        "sys.stdout.buffer.write(b'\\xff\\n')\n"  # not text
        "for _ in range(4000): print('Gtk-WARNING: ' + 'x' * 100)\n"  # more than a pipe holds
        f"pathlib.Path({str(done)!r}).touch()"
    )
    _, child = _launch(monkeypatch, code)
    try:
        child.wait(20)
    except subprocess.TimeoutExpired:
        pytest.fail("the window is blocked on its own output")
    finally:
        child.kill()
        child.wait()
    assert done.exists()


@pytest.mark.parametrize(
    "code, message",
    [
        ("raise SystemExit('no display')", "it ended.*no display"),
        ("import time; print('[1]'); time.sleep(20)", "not ready after 2 s"),
        ("import time; print('{\"port\": null}'); time.sleep(20)", ""),
    ],
    ids=["ended", "stuck", "bad-port"],
)
def test_a_failed_launch_leaves_no_window_behind(monkeypatch, code, message):
    monkeypatch.setattr(api, "_LAUNCH_TIMEOUT", 2.0, raising=False)
    error, child = _launch(monkeypatch, code)
    running = child.poll() is None
    if running:
        child.kill()
        child.wait()
    assert not running
    if message:
        assert isinstance(error, RuntimeError)
        assert re.search(message, str(error), re.DOTALL)


def test_a_config_that_cannot_be_written_leaves_no_file_behind(monkeypatch, tmp_path):
    # The file holds the token and the page.
    directory = tmp_path / "configs"
    directory.mkdir()
    monkeypatch.setattr(api.tempfile, "tempdir", str(directory))
    with pytest.raises(TypeError):
        api.launch_window(html="x", title=object())
    assert list(directory.iterdir()) == []

    def full_disk(config, file):
        file.write("{")
        raise OSError(28, "No space left on device")

    monkeypatch.setattr(api.json, "dump", full_disk)
    with pytest.raises(OSError):
        api.launch_window(html="x")
    assert list(directory.iterdir()) == []


def test_a_closed_window_does_not_stay_as_a_zombie(monkeypatch):
    code = "import json, os; print(json.dumps({'pid': os.getpid(), 'port': 1234}))"
    pid, child = _launch(monkeypatch, code)
    # Not child.poll() or child.wait(): they would collect the process themselves.
    deadline = time.monotonic() + 20
    while psutil.pid_exists(pid) and time.monotonic() < deadline:
        time.sleep(0.05)
    gone = not psutil.pid_exists(pid)
    child.wait()
    assert gone
    with pytest.raises(RuntimeError, match="No bench-ui window"):
        _session.load(pid)


def test_failing_javascript_runs_once(child, monkeypatch):
    ran = []

    def evaluate_js(js):
        ran.append(js)
        raise RuntimeError("ReferenceError: nope")

    ready = threading.Event()
    ready.set()
    sock = child._listen()
    window = types.SimpleNamespace(evaluate_js=evaluate_js)
    child._serve(child._control_app(window, ready, TOKEN), sock)
    _use_session(monkeypatch, _session.Session(sock.getsockname()[1], TOKEN))
    monkeypatch.setattr(api.time, "sleep", lambda seconds: None)

    with pytest.raises(RuntimeError, match="ReferenceError: nope"):
        api.execute_javascript(1, "submitOrder(); nope()")
    assert ran == ["submitOrder(); nope()"]


@pytest.fixture
def silent_window(monkeypatch):
    """A window that takes requests and never answers; its server, and the requests."""
    requests = []
    sock = socket.create_server(("127.0.0.1", 0))
    opened = api._opener.open
    monkeypatch.setattr(api._opener, "open", lambda req, timeout: opened(req, timeout=0.3))
    _use_session(monkeypatch, _session.Session(sock.getsockname()[1], TOKEN))

    def start(hang_up):
        held = []

        def serve():
            while True:
                try:
                    connection, _ = sock.accept()
                except OSError:
                    return
                requests.append(connection.recv(65536))
                if hang_up:
                    connection.close()
                else:
                    held.append(connection)

        threading.Thread(target=serve, daemon=True).start()
        return requests

    yield start
    sock.close()


@pytest.mark.parametrize("hang_up", [True, False], ids=["hangs-up", "hangs"])
@pytest.mark.parametrize(
    "call, message",
    [
        (lambda: api.execute_javascript(1, "js"), "Failed to execute JavaScript"),
        (lambda: api.get_element_rect(1, "#x"), "Failed to get element rect"),
    ],
    ids=["eval", "rect"],
)
def test_a_window_that_does_not_answer_is_a_runtime_error(silent_window, hang_up, call, message):
    requests = silent_window(hang_up)
    with pytest.raises(RuntimeError, match=message):
        call()
    assert len(requests) == 1


def _rect_of(child, monkeypatch, evaluate_js):
    ready = threading.Event()
    ready.set()
    sock = child._listen()
    window = types.SimpleNamespace(evaluate_js=evaluate_js)
    child._serve(child._control_app(window, ready, TOKEN), sock)
    _use_session(monkeypatch, _session.Session(sock.getsockname()[1], TOKEN))
    monkeypatch.setattr(api.time, "sleep", lambda seconds: None)
    return api.get_element_rect(1, "#x")


def test_an_element_that_does_not_exist_has_no_rect(child, monkeypatch):
    assert _rect_of(child, monkeypatch, lambda js: None) is None


def test_an_element_that_appears_late_is_found(child, monkeypatch):
    rect = {"x": 1, "y": 2, "width": 3, "height": 4}
    answers = [None, None, rect]
    assert _rect_of(child, monkeypatch, lambda js: answers.pop(0)) == rect


def test_a_bad_selector_is_an_error(child, monkeypatch):
    def evaluate_js(js):
        raise RuntimeError("SyntaxError: not a valid selector")

    with pytest.raises(RuntimeError, match="not a valid selector"):
        _rect_of(child, monkeypatch, evaluate_js)


def test_javascript_is_sent_again_until_the_window_is_ready(monkeypatch):
    answers = [{"error": "window_not_ready"}, {"error": "window_not_ready"}, {"result": None}]
    _use_session(monkeypatch, _session.Session(1, TOKEN))
    monkeypatch.setattr(api, "_post_json", lambda *args: answers.pop(0))
    assert api.execute_javascript(1, "js") is None
    assert not answers


def test_a_page_that_never_answers_does_not_block_other_calls(child):
    release = threading.Event()
    started = threading.Event()

    def evaluate_js(js):
        if js == "1":  # from /eval
            started.set()
            release.wait(10)
        return 42

    ready = threading.Event()
    ready.set()
    sock = child._listen()
    window = types.SimpleNamespace(evaluate_js=evaluate_js)
    child._serve(child._control_app(window, ready, TOKEN), sock)
    port = sock.getsockname()[1]
    stuck = threading.Thread(target=_request, args=(port, "/eval"), daemon=True)
    stuck.start()
    try:
        assert started.wait(5)
        begin = time.monotonic()
        assert _request(port, "/rect")[0] == 200
        assert time.monotonic() - begin < 3
    finally:
        release.set()
        stuck.join(5)


def test_a_script_larger_than_a_megabyte_runs(control, monkeypatch):
    port, ran = control
    _use_session(monkeypatch, _session.Session(port, TOKEN))
    script = "/*" + "x" * (3 * 1024 * 1024) + "*/ 42"
    assert api.execute_javascript(1, script) == 42
    assert ran == [script]


@pytest.mark.parametrize("path", ["/eval", "/rect"])
@pytest.mark.parametrize("body", ["[]", "null", '"text"', "7", "{"])
def test_a_body_that_is_not_an_object_is_a_bad_request(control, path, body):
    port, ran = control
    connection = HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        connection.request("POST", path, body, {"Authorization": f"Bearer {TOKEN}"})
        response = connection.getresponse()
        assert response.status == 400
        assert json.loads(response.read()) == {"error": "invalid_json"}
    finally:
        connection.close()
    assert not ran


@pytest.mark.parametrize(
    "call",
    [
        lambda pid: api.execute_javascript(pid, "secret()"),
        lambda pid: api.get_element_rect(pid, "#x"),
    ],
    ids=["eval", "rect"],
)
def test_calls_for_a_closed_window_go_nowhere(monkeypatch, tmp_path, call):
    # Any local user can get the port of a closed window. They must not see the
    # code, nor answer in place of the window.
    close = tmp_path / "close"
    with socket.create_server(("127.0.0.1", 0)) as successor:
        code = (
            "import json, os, pathlib, time\n"
            f"print(json.dumps({{'pid': os.getpid(), 'port': {successor.getsockname()[1]}}}))\n"
            f"while not pathlib.Path({str(close)!r}).exists(): time.sleep(0.01)"
        )
        pid, child = _launch(monkeypatch, code)
        close.touch()
        child.wait(20)
        monkeypatch.setattr(api, "_post_json", lambda *args: pytest.fail("sent to the port"))
        with pytest.raises(RuntimeError, match="No bench-ui window"):
            call(pid)


# A pywebview whose window opens, or that finds no GUI toolkit.
FAKE_WEBVIEW = """
import os, sys, time

class Window: pass

class Event(list):
    __iadd__ = lambda self, item: self.append(item) or self

def create_window(*args, **kwargs):
    global window
    window = Window()
    window.events = Window()
    window.events.loaded, window.events.shown = Event(), Event()
    return window

def start(**kwargs):
    if os.environ.get("NO_GUI"):
        time.sleep(0.5)
        raise RuntimeError("You must have either QT or GTK")
    for handler in window.events.shown:
        handler()
    time.sleep(60)
"""


@pytest.fixture
def real_child(monkeypatch, tmp_path):
    """Run the real child with a fake pywebview, and stop it at the end."""
    modules = tmp_path / "modules"
    modules.mkdir()
    (modules / "webview.py").write_text(FAKE_WEBVIEW, encoding="utf-8")
    package = os.path.dirname(os.path.dirname(api.__file__))
    monkeypatch.setenv("PYTHONPATH", os.pathsep.join([str(modules), package]))
    children = []
    real_popen = subprocess.Popen

    def popen(*args, **kwargs):
        children.append(real_popen(*args, **kwargs))
        return children[-1]

    monkeypatch.setattr(api.subprocess, "Popen", popen)
    yield children
    for process in children:
        process.kill()
        process.wait()


def test_a_window_that_cannot_open_is_a_failed_launch(real_child, monkeypatch):
    monkeypatch.setenv("NO_GUI", "1")
    with pytest.raises(RuntimeError, match="(?s)did not start.*You must have either QT or GTK"):
        api.launch_window(html="x")


@pytest.mark.parametrize("module", ["json.py", "webview.py", "bench_ui/child.py"])
def test_a_launch_runs_no_module_of_the_working_directory(
    real_child, monkeypatch, tmp_path, module
):
    # For example a folder of downloaded task files.
    planted = tmp_path / "work" / module
    planted.parent.mkdir(parents=True)
    (planted.parent / "__init__.py").touch()
    ran = tmp_path / "ran"
    planted.write_text(f"open({str(ran)!r}, 'w').close()", encoding="utf-8")
    monkeypatch.chdir(tmp_path / "work")
    try:
        api.launch_window(html="x")
    finally:
        assert not ran.exists()


def test_a_script_that_is_not_ascii_reaches_webkitgtk_whole(control, monkeypatch):
    # pywebview gives WebKitGTK the length in characters; WebKit takes that many bytes.
    port, ran = control
    _use_session(monkeypatch, _session.Session(port, TOKEN))
    script = "document.title = '\u4f60\u597d\u4e16\u754c \U0001f600'; \"\\n\""
    assert api.execute_javascript(1, script) == 42
    (js,) = ran
    assert js.encode("utf-8")[: len(js)] == js.encode("utf-8")
    assert js.startswith("eval(") and js.endswith(")")
    assert json.loads(js[len("eval(") : -1]) == script


@pytest.mark.parametrize("space", ["Screen", "desktop", None])
def test_an_unknown_space_is_refused(control, monkeypatch, space):
    # It was taken for "window", so a click at the result missed the element.
    port, ran = control
    _use_session(monkeypatch, _session.Session(port, TOKEN))
    with pytest.raises(ValueError, match="space must be"):
        api.get_element_rect(1, "#x", space=space)
    connection = HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        body = json.dumps({"selector": "#x", "space": space})
        connection.request("POST", "/rect", body, {"Authorization": f"Bearer {TOKEN}"})
        response = connection.getresponse()
        assert (response.status, json.loads(response.read())) == (400, {"error": "unknown_space"})
    finally:
        connection.close()
    assert not ran
