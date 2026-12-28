"""``fetch_url``: credentials stay on their origin; failed downloads leave nothing."""

import hashlib
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest
from cua_bench.adapters import datasets

SECRETS = {
    "Authorization": "Bearer hf_secret",
    "Cookie": "session=secret",
    "Proxy-Authorization": "Basic secret",
}


@pytest.fixture
def serve(monkeypatch):
    """Start a server: ``serve(routes)`` maps a path to bytes or a redirect URL."""
    monkeypatch.setenv("no_proxy", "*")
    servers = []

    def start(routes):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.server.seen.append(
                    (self.path, {k.lower(): v for k, v in self.headers.items()})
                )
                reply = routes[self.path]
                if isinstance(reply, str):
                    self.send_response(302)
                    self.send_header("Location", reply)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(reply)))
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        server.seen = []
        threading.Thread(target=server.serve_forever, daemon=True).start()
        servers.append(server)
        return server

    yield start
    for server in servers:
        server.shutdown()
        server.server_close()


def _sent(server):
    return [{name for name in SECRETS if name.lower() in headers} for _, headers in server.seen]


def test_redirect_to_another_port_drops_credentials(serve, tmp_path):
    cdn = serve({"/blob": b"data"})
    hub = serve({"/file": f"http://127.0.0.1:{cdn.server_port}/blob"})
    dest = datasets.fetch_url(
        f"http://127.0.0.1:{hub.server_port}/file", tmp_path / "f", headers=SECRETS
    )
    assert dest.read_bytes() == b"data"
    assert _sent(hub) == [set(SECRETS)]
    assert _sent(cdn) == [set()]
    assert cdn.seen[0][1]["user-agent"] == "cua-bench"


def test_redirect_to_another_host_drops_credentials_for_good(serve, tmp_path):
    routes = {"/blob": b"data"}
    hub = serve(routes)
    # 127.0.0.1 -> localhost -> 127.0.0.1: the way back gets nothing either.
    routes["/file"] = f"http://localhost:{hub.server_port}/hop"
    routes["/hop"] = f"http://127.0.0.1:{hub.server_port}/blob"
    datasets.fetch_url(f"http://127.0.0.1:{hub.server_port}/file", tmp_path / "f", headers=SECRETS)
    assert _sent(hub) == [set(SECRETS), set(), set()]


def test_redirect_on_the_same_origin_keeps_credentials(serve, tmp_path):
    hub = serve({"/file": "/blob", "/blob": b"data"})
    datasets.fetch_url(f"http://127.0.0.1:{hub.server_port}/file", tmp_path / "f", headers=SECRETS)
    assert _sent(hub) == [set(SECRETS), set(SECRETS)]


@pytest.mark.parametrize(
    ("target", "kept"),
    [
        ("https://hub.test:443/x", True),
        ("https://HUB.test/x", True),
        ("http://hub.test/x", False),
        ("https://hub.test:8443/x", False),
        ("https://hub.test.evil.test/x", False),
    ],
)
def test_origin_is_scheme_host_and_port(target, kept):
    request = datasets.urllib.request.Request("https://hub.test/f", headers=SECRETS)
    new = datasets._SameOriginCredentials().redirect_request(
        request, None, 302, "Found", {}, target
    )
    assert new.has_header("Authorization") is kept


def test_failed_downloads_leave_no_files(serve, tmp_path):
    hub = serve({"/file": b"tampered"})
    url = f"http://127.0.0.1:{hub.server_port}/file"
    with pytest.raises(RuntimeError, match="sha256 does not match"):
        datasets.fetch_url(url, tmp_path / "f", hashlib.sha256(b"data").hexdigest())
    hub.shutdown()
    hub.server_close()
    with pytest.raises(OSError):
        datasets.fetch_url(url, tmp_path / "f", timeout=5)
    assert list(tmp_path.iterdir()) == []
