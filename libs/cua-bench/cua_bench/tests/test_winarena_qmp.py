"""QEMU's control socket (QMP) in the Windows Arena images is never on the network."""

from __future__ import annotations

import json
import re
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
from pathlib import Path

import pytest

pytestmark = pytest.mark.skipif(sys.platform == "win32", reason="needs bash and UNIX sockets")

INFRA = Path(__file__).resolve().parents[2] / "tasks" / "winarena_adapter" / "infra"
DOCS = ("README.md", "docs/WAA_IMPLEMENTATION.md")
LAUNCHERS = ("entry-cua.sh", "start_vm.sh")
QMP_DIR = "/run/cua-qmp"
QMP_SOCKET = f"{QMP_DIR}/qmp.sock"
SETUP = "\n".join(
    (
        f"if [ -L {QMP_DIR} ] || {{ [ -e {QMP_DIR} ] && [ ! -d {QMP_DIR} ]; }}; then",
        f'    echo "ERROR: {QMP_DIR} must be a real directory" >&2',
        "    exit 1",
        "fi",
        f"install -d -m 0700 {QMP_DIR} || exit 1",
        f"chmod 0700 {QMP_DIR} || exit 1",
    )
)
NETWORK_CHANNEL = re.compile(
    r"-(?:qmp|qmp-pretty|monitor|serial|gdb)[ =]+(?:tcp|telnet|websocket|udp):"
    r"|-chardev[ =]+(?:socket|udp),\S*\b(?:host|port)="
    r"|0\.0\.0\.0:7[12]00\b"
    r"|^\s*EXPOSE\b.*\b7[12]00\b",
    re.MULTILINE,
)


@pytest.mark.parametrize("name", ("Dockerfile-CUA-Windows", "Dockerfile-WinArena"))
def test_qmp_listens_on_the_unix_socket(name):
    dockerfile = (INFRA / name).read_text(encoding="utf-8")
    assert re.findall(r"^ENV ARGUMENTS=(.*)$", dockerfile, re.MULTILINE) == [
        f'"-qmp unix:{QMP_SOCKET},server=on,wait=off"'
    ]


def test_nothing_puts_a_qemu_control_channel_on_the_network():
    assert NETWORK_CHANNEL.search('ENV ARGUMENTS="-qmp tcp:0.0.0.0:7200,server,nowait"')
    files = [path for path in INFRA.rglob("*") if path.is_file()]
    assert files
    exposed = [
        str(path.relative_to(INFRA))
        for path in files
        if NETWORK_CHANNEL.search(path.read_text(encoding="utf-8", errors="replace"))
    ]
    assert exposed == []


def test_every_vm_launcher_is_covered():
    launchers = {
        str(path.relative_to(INFRA))
        for path in INFRA.rglob("*.sh")
        if "/run/entry.sh" in path.read_text(encoding="utf-8")
    }
    assert launchers == set(LAUNCHERS)


def _run_setup(path: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", "-c", SETUP.replace(QMP_DIR, str(path))],
        capture_output=True,
        text=True,
    )


@pytest.mark.parametrize("name", LAUNCHERS)
def test_launcher_makes_the_directory_private_before_qemu_starts(name, tmp_path):
    text = (INFRA / name).read_text(encoding="utf-8")
    assert text.endswith("\n")
    launch = text.index("\n/usr/bin/tini")
    assert text.index(f"\n{SETUP}\n") < launch

    fresh = tmp_path / "fresh"
    result = _run_setup(fresh)
    assert result.returncode == 0, result.stderr
    assert fresh.is_dir() and not fresh.is_symlink()
    assert stat.S_IMODE(fresh.stat().st_mode) == 0o700

    existing = tmp_path / "existing"
    existing.mkdir()
    existing.chmod(0o755)  # as a restarted container could find it
    result = _run_setup(existing)
    assert result.returncode == 0, result.stderr
    assert stat.S_IMODE(existing.stat().st_mode) == 0o700


def test_setup_refuses_symlink_to_directory(tmp_path):
    target = tmp_path / "target"
    target.mkdir()
    target.chmod(0o755)
    link = tmp_path / "qmp"
    link.symlink_to(target)

    result = _run_setup(link)
    assert result.returncode != 0
    assert "must be a real directory" in result.stderr
    assert link.is_symlink()
    assert stat.S_IMODE(target.stat().st_mode) == 0o755


def test_setup_refuses_dangling_symlink(tmp_path):
    target = tmp_path / "missing"
    link = tmp_path / "qmp"
    link.symlink_to(target)

    result = _run_setup(link)
    assert result.returncode != 0
    assert "must be a real directory" in result.stderr
    assert link.is_symlink()
    assert not target.exists()


def test_setup_refuses_regular_file(tmp_path):
    regular = tmp_path / "qmp"
    regular.write_text("not a dir\n", encoding="utf-8")
    regular.chmod(0o644)

    result = _run_setup(regular)
    assert result.returncode != 0
    assert "must be a real directory" in result.stderr
    assert regular.is_file() and not regular.is_symlink()
    assert stat.S_IMODE(regular.stat().st_mode) == 0o644


@pytest.mark.parametrize("name", LAUNCHERS)
def test_launchers_pass_static_checks(name):
    subprocess.run(["bash", "-n", str(INFRA / name)], check=True)
    if shutil.which("shellcheck"):
        subprocess.run(["shellcheck", "--severity=warning", str(INFRA / name)], check=True)


def _serve_qmp(server: socket.socket, received: list[str]) -> None:
    """Answer one client the way QEMU does, with an event before each reply."""
    connection, _ = server.accept()
    with connection, connection.makefile("rw") as stream:

        def send(message: dict) -> None:
            print(json.dumps(message), file=stream, flush=True)

        send({"QMP": {"version": {}, "capabilities": []}})
        for line in stream:
            command = json.loads(line)["execute"]
            received.append(command)
            send({"event": "RESUME"})
            status = {"status": "running", "running": True}
            send({"return": status if command == "query-status" else {}})


@pytest.mark.parametrize("name", DOCS)
def test_documented_client_talks_to_the_unix_socket(name):
    text = (INFRA / name).read_text(encoding="utf-8")
    [client] = re.findall(r"python3 - <<'EOF'\n(.*?)^EOF$", text, re.DOTALL | re.MULTILINE)
    assert QMP_SOCKET in client

    received: list[str] = []
    # Not tmp_path: UNIX socket paths are limited to about 100 bytes.
    with (
        tempfile.TemporaryDirectory(dir="/tmp") as directory,
        socket.socket(socket.AF_UNIX) as server,
    ):
        path = f"{directory}/qmp.sock"
        server.bind(path)
        server.listen(1)
        server.settimeout(30)
        thread = threading.Thread(target=_serve_qmp, args=(server, received), daemon=True)
        thread.start()
        result = subprocess.run(
            [sys.executable, "-"],
            input=client.replace(QMP_SOCKET, path),
            capture_output=True,
            text=True,
            timeout=30,
        )
        thread.join(timeout=30)

    assert result.returncode == 0, result.stderr
    assert received == ["qmp_capabilities", "query-status"]
    assert "'status': 'running'" in result.stdout
