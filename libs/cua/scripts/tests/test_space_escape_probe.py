"""space-escape-probe.py never reports "no raw route" without probing the gateway."""

from __future__ import annotations

import builtins
import io
import os
import runpy
import socket
import subprocess
from pathlib import Path

import pytest

PROBE = Path(__file__).resolve().parents[1] / "space-escape-probe.py"
HEADER = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n"


def run(monkeypatch, capsys, tmp_path, *, route: str | None, home: Path | None = None) -> tuple[int, str, set[str]]:
    """Runs the probe with `route` as /proc/net/route (None: there is none), no `ip`, and a closed network."""
    tried: set[str] = set()
    real_open = builtins.open

    def fake_open(path, *args, **kwargs):
        if path != "/proc/net/route":
            return real_open(path, *args, **kwargs)
        if route is None:
            raise FileNotFoundError(path)
        return io.StringIO(route)

    class Socket:
        def settimeout(self, _):
            pass

        def connect(self, address):
            tried.add(address[0])
            raise ConnectionRefusedError

        def close(self):
            pass

    def refuse(*_args, **_kwargs):
        raise FileNotFoundError("ip")

    monkeypatch.setattr(builtins, "open", fake_open)
    monkeypatch.setattr(socket, "socket", Socket)
    monkeypatch.setattr(socket, "gethostbyname", lambda _: (_ for _ in ()).throw(OSError()))
    monkeypatch.setattr(subprocess, "run", refuse)
    monkeypatch.setattr(os.path, "exists", lambda _: False)
    monkeypatch.setattr(os, "environ", {"HOME": str(home or tmp_path)})
    code = 0
    try:
        runpy.run_path(str(PROBE))
    except SystemExit as e:
        code = e.code
    monkeypatch.undo()
    return code, capsys.readouterr().out, tried


def test_the_gateway_is_probed_without_the_ip_command(monkeypatch, capsys, tmp_path):
    gateway = f"{int.from_bytes(socket.inet_aton('172.17.0.1'), __import__('sys').byteorder):08X}"
    route = (
        f"{HEADER}eth0 00000000 {gateway} 0003 0 0 0 00000000 0 0 0\n"
        "eth0 000011AC 00000000 0001 0 0 0 0000FFFF 0 0 0\n"
    )
    code, out, tried = run(monkeypatch, capsys, tmp_path, route=route)
    assert tried == {"172.17.0.1"}
    assert code == 0 and "hosts probed: 172.17.0.1" in out


def test_a_space_without_a_network_passes(monkeypatch, capsys, tmp_path):
    code, out, tried = run(monkeypatch, capsys, tmp_path, route=HEADER)
    assert code == 0 and tried == set() and "hosts probed: none" in out


def test_an_unknown_gateway_is_not_a_pass(monkeypatch, capsys, tmp_path):
    code, out, _ = run(monkeypatch, capsys, tmp_path, route=None)
    assert code == 1 and "could not be read" in out


@pytest.mark.parametrize("user", ["dev", "agents-ci"])
def test_a_device_key_is_found_whatever_the_home_is_called(monkeypatch, capsys, tmp_path, user):
    home = tmp_path / user
    (home / ".cua" / "agents").mkdir(parents=True)
    (home / ".cua" / "device-key").write_text("k")
    code, out, _ = run(monkeypatch, capsys, tmp_path, route=HEADER, home=home)
    assert code == 1 and "device-key is in the Space" in out
