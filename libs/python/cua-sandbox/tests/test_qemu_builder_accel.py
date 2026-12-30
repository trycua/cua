import socket
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer

import pytest
from cua_sandbox.registry.qemu_builder import (
    _guest_daemon_answers,
    apply_windows_accel,
)

BASE = ["qemu", "-machine", "q35", "-cpu", "qemu64,+ssse3,+sse4.1,+sse4.2,+popcnt", "-m", "8192"]


def test_there_is_no_default_accelerator_and_the_error_says_how_to_get_one():
    with pytest.raises(RuntimeError, match="hardware acceleration"):
        apply_windows_accel(BASE, {})


def test_software_emulation_is_opt_in_and_uses_the_max_cpu_model():
    out = apply_windows_accel(BASE, {"CUA_QEMU_ACCEL": "tcg"})
    assert out[-2:] == ["-accel", "tcg"]
    assert out[out.index("-cpu") + 1] == "max"
    assert BASE[BASE.index("-cpu") + 1].startswith("qemu64"), "the input command is not modified"


def test_whpx_can_be_chosen_and_then_runs_the_host_cpu_model():
    out = apply_windows_accel(BASE, {"CUA_QEMU_ACCEL": "whpx,kernel-irqchip=off"})
    assert out[-2:] == ["-accel", "whpx,kernel-irqchip=off"]
    assert out[out.index("-cpu") + 1] == "host"


def test_a_command_without_a_cpu_flag_only_gains_the_accelerator():
    out = apply_windows_accel(["qemu", "-m", "4096"], {"CUA_QEMU_ACCEL": "tcg"})
    assert "-cpu" not in out and out[-2:] == ["-accel", "tcg"]


@pytest.fixture
def http_status():
    """Starts servers that answer every GET with a status; returns their ports."""
    servers = []

    def start(status):
        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(status)
                self.send_header("Content-Length", "0")
                self.end_headers()

            def log_message(self, *args):
                pass

        servers.append(HTTPServer(("127.0.0.1", 0), Handler))
        threading.Thread(target=servers[-1].serve_forever, daemon=True).start()
        return servers[-1].server_port

    yield start
    for server in servers:
        server.shutdown()
        server.server_close()


def test_the_error_page_of_a_proxy_is_not_the_guest_daemon(http_status, monkeypatch):
    # Taken for the daemon, it would end the install and publish half a Windows.
    for name in ("no_proxy", "NO_PROXY"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("http_proxy", f"http://127.0.0.1:{http_status(502)}")
    with socket.socket() as unused:
        unused.bind(("127.0.0.1", 0))  # nothing listens
        assert not _guest_daemon_answers(unused.getsockname()[1])


@pytest.mark.parametrize("status", [200, 401])
def test_any_answer_of_the_guest_daemon_counts(http_status, status):
    assert _guest_daemon_answers(http_status(status))
