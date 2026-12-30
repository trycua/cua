"""`cb trace` serves recordings on loopback to holders of the session token only."""

import http.client
import io
import re
import threading
import urllib.parse
import zipfile
from types import SimpleNamespace

import pytest

from cua_bench.cli.commands import trace

VIEWER = "https://cua.ai"


@pytest.fixture
def server():
    httpd = trace._TraceServer(viewer_origin=VIEWER)
    httpd.files["a b.zip"] = ("application/zip", b"recording")
    httpd.files[""] = (trace.HTML, b"index")
    thread = threading.Thread(target=httpd.serve_forever, daemon=True)
    thread.start()
    yield httpd
    httpd.shutdown()
    httpd.server_close()


def _request(httpd, target, method="GET", host=None, headers=()):
    """One raw request; ``host`` "" sends no Host header. Returns (status, headers, body)."""
    conn = http.client.HTTPConnection("127.0.0.1", httpd.port, timeout=10)
    conn.putrequest(method, target, skip_host=True)
    if host != "":
        conn.putheader("Host", host or f"127.0.0.1:{httpd.port}")
    for name, value in headers:
        conn.putheader(name, value)
    conn.endheaders()
    reply = conn.getresponse()
    body = reply.read()
    conn.close()
    return reply.status, reply.headers, body


def _target(httpd, name="a b.zip"):
    return httpd.url(name).split(f":{httpd.port}", 1)[1]


def test_binds_to_loopback_only(server):
    assert server.server_address[0] == "127.0.0.1"


def test_viewer_reads_with_the_token(server):
    status, headers, body = _request(server, _target(server), headers=[("Origin", VIEWER)])
    assert (status, body) == (200, b"recording")
    assert headers["Access-Control-Allow-Origin"] == VIEWER
    assert headers["Vary"] == "Origin"
    assert headers["Referrer-Policy"] == "no-referrer"


def test_bearer_token_works(server):
    headers = [("Authorization", f"Bearer {server.token}")]
    assert _request(server, "/a%20b.zip", headers=headers)[0] == 200


@pytest.mark.parametrize("name", ["127.0.0.1", "localhost", "LOCALHOST"])
def test_loopback_hosts_are_accepted(server, name):
    assert _request(server, _target(server), host=f"{name}:{server.port}")[0] == 200


@pytest.mark.parametrize(
    "host",
    ["", "evil.test", "evil.test:{port}", "localhost", "127.0.0.1:1", "localhost.evil.test:{port}"],
)
@pytest.mark.parametrize("method", ["GET", "OPTIONS"])
def test_other_hosts_are_rejected(server, host, method):
    """DNS rebinding: right port and even the right token, but the attacker's name."""
    host = host.format(port=server.port)
    status, _, body = _request(server, _target(server), method=method, host=host)
    assert status == 403 and b"recording" not in body


def test_two_host_headers_are_rejected(server):
    assert _request(server, _target(server), headers=[("Host", "evil.test")])[0] == 403


@pytest.mark.parametrize("query", ["", "?token=", "?token=wrong", "?token=%C3%A9"])
@pytest.mark.parametrize("path", ["/", "/a%20b.zip", "/missing"])
def test_token_is_required(server, path, query):
    status, _, body = _request(server, path + query, headers=[("Origin", VIEWER)])
    assert status == 401 and b"recording" not in body


def test_wrong_or_repeated_tokens_are_rejected(server):
    bearer = [("Authorization", "Bearer wrong")]
    assert _request(server, _target(server), headers=bearer)[0] == 401
    assert _request(server, f"{_target(server)}&token=wrong")[0] == 401


@pytest.mark.parametrize(
    "origin", ["https://evil.test", "http://cua.ai", "https://cua.ai.evil.test", "null"]
)
@pytest.mark.parametrize("method", ["GET", "OPTIONS"])
def test_other_origins_are_rejected(server, origin, method):
    status, headers, body = _request(
        server, _target(server), method=method, headers=[("Origin", origin)]
    )
    assert status == 403 and b"recording" not in body
    assert headers["Access-Control-Allow-Origin"] is None


@pytest.mark.parametrize(
    "origins",
    [(VIEWER, "https://evil.test"), ("https://evil.test", VIEWER), (VIEWER, VIEWER)],
)
@pytest.mark.parametrize("method", ["GET", "OPTIONS"])
def test_two_origin_headers_are_rejected(server, origins, method):
    status, headers, body = _request(
        server, _target(server), method=method, headers=[("Origin", o) for o in origins]
    )
    assert status == 403 and b"recording" not in body
    assert headers["Access-Control-Allow-Origin"] is None


@pytest.mark.parametrize("method", ["GET", "OPTIONS"])
def test_forbidden_response_suppresses_cors_headers(server, method):
    status, headers, body = _request(
        server,
        _target(server),
        method=method,
        host=f"evil.test:{server.port}",
        headers=[("Origin", VIEWER)],
    )
    assert status == 403 and b"recording" not in body
    assert headers["Access-Control-Allow-Origin"] is None
    assert headers["Access-Control-Allow-Methods"] is None
    assert headers["Access-Control-Allow-Headers"] is None


def test_preflight_from_the_viewer(server):
    status, headers, _ = _request(
        server, "/a%20b.zip", method="OPTIONS", headers=[("Origin", VIEWER)]
    )
    assert status == 200
    assert headers["Access-Control-Allow-Origin"] == VIEWER


def test_unknown_file_is_404_and_no_origin_gets_no_cors(server):
    status, headers, _ = _request(server, _target(server, "../etc/passwd"))
    assert status == 404 and headers["Access-Control-Allow-Origin"] is None


def test_tokens_are_per_session_and_compared_in_constant_time(server, monkeypatch):
    other = trace._TraceServer()
    other.server_close()
    assert other.token != server.token and len(server.token) >= 43
    seen = []
    monkeypatch.setattr(trace.hmac, "compare_digest", lambda a, b: seen.append((a, b)) or False)
    assert _request(server, _target(server))[0] == 401
    assert seen == [(server.token.encode(), server.token.encode())]


def _run_traj(monkeypatch, tmp_path, capsys, sessions, port=0):
    """Run `cb trace traj` and, while it serves, open what it opened in the browser."""
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    logs = tmp_path / "cua-bench/runs/run1/my <task>_v0/task_0_agent_logs/trajectories"
    for name in sessions:
        (logs / name).mkdir(parents=True)
        (logs / name / "log.txt").write_text(name)
    opened = []
    monkeypatch.setattr(trace.webbrowser, "open", opened.append)
    seen = {}

    def fetch(url, **headers):
        parts = urllib.parse.urlsplit(url)
        conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)
        conn.request("GET", f"{parts.path}?{parts.query}", headers=headers)
        reply = conn.getresponse()
        return reply.status, reply.read()

    def zip_url(viewer_url):
        assert viewer_url.startswith("https://cua.ai/trajectory-viewer?zip=")
        return urllib.parse.parse_qs(urllib.parse.urlsplit(viewer_url).query)["zip"][0]

    def while_serving(*args):
        url = opened[0]
        if len(sessions) > 1:
            status, page = fetch(url)
            assert status == 200 and b"my <task>" not in page and b"my &lt;task&gt;" in page
            links = re.findall(r'<a [^>]*href="([^"]+)"', page.decode())
            assert len(links) == len(sessions)
            url = links[0]
        zipped = zip_url(url)
        seen["status"], seen["body"] = fetch(zipped, Origin=VIEWER)
        seen["no_token"], _ = fetch(zipped.split("?")[0], Origin=VIEWER)
        return ""

    monkeypatch.setattr("builtins.input", while_serving)
    assert trace.cmd_traj(SimpleNamespace(identifier="run1", port=port)) == 0
    assert (seen["status"], seen["no_token"]) == (200, 401)
    with zipfile.ZipFile(io.BytesIO(seen["body"])) as zf:
        assert zf.read("log.txt").decode() == sessions[0]
    assert opened[0] in capsys.readouterr().out


def test_traj_opens_a_url_that_works(monkeypatch, tmp_path, capsys):
    _run_traj(monkeypatch, tmp_path, capsys, ["s1"])


def test_traj_index_links_work_when_the_port_is_taken(monkeypatch, tmp_path, capsys):
    taken = trace._TraceServer()
    monkeypatch.setattr(trace._TraceServer, "allow_reuse_address", False)
    try:
        _run_traj(monkeypatch, tmp_path, capsys, ["s1", "s2"], port=taken.port)
    finally:
        taken.server_close()


def test_traj_skips_symlinks_when_zipping(monkeypatch, tmp_path):
    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path))
    outside = tmp_path / "outside"
    outside.mkdir()
    secret = outside / "secret.txt"
    secret.write_text("top-secret")
    session = tmp_path / "cua-bench/runs/run1/task_v0/task_0_agent_logs/trajectories/s1"
    session.mkdir(parents=True)
    (session / "log.txt").write_text("ok")
    (session / "leak.txt").symlink_to(secret)
    (session / "dir_link").symlink_to(outside, target_is_directory=True)
    opened = []
    monkeypatch.setattr(trace.webbrowser, "open", opened.append)
    seen = {}

    def while_serving(*args):
        zipped = urllib.parse.parse_qs(urllib.parse.urlsplit(opened[0]).query)["zip"][0]
        parts = urllib.parse.urlsplit(zipped)
        conn = http.client.HTTPConnection(parts.hostname, parts.port, timeout=10)
        conn.request("GET", f"{parts.path}?{parts.query}", headers={"Origin": VIEWER})
        reply = conn.getresponse()
        seen["status"], seen["body"] = reply.status, reply.read()
        conn.close()
        return ""

    monkeypatch.setattr("builtins.input", while_serving)
    assert trace.cmd_traj(SimpleNamespace(identifier="run1", port=0)) == 0
    assert seen["status"] == 200
    with zipfile.ZipFile(io.BytesIO(seen["body"])) as zf:
        assert zf.namelist() == ["log.txt"]
