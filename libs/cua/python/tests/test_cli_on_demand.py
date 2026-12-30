"""The SDK gets the thin wheel's CLI when a call needs the daemon, never at
import, and starts the daemon with the wheel's own helpers."""

from __future__ import annotations

import asyncio
import json
import os
import shutil
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

import pytest

import cua
from cua import _cli

CLI_PACKAGE = Path(__file__).resolve().parents[1] / "cli" / "src" / "cua_cli"
PLATFORMS = [f"{s}-{a}" for s in ("darwin", "linux", "windows") for a in ("x64", "arm64")]


def test_importing_the_sdk_downloads_nothing(tmp_path):
    requests = []

    class Mirror(BaseHTTPRequestHandler):
        def do_GET(self):
            requests.append(self.path)
            self.send_error(404)

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Mirror)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    shutil.copytree(CLI_PACKAGE, tmp_path / "cua_cli", ignore=shutil.ignore_patterns("bin", "__pycache__"))
    asset = {"name": "cli.tar.gz", "size": 1, "sha256": "0" * 64}
    (tmp_path / "cua_cli" / "_release.json").write_text(
        json.dumps(
            {
                "version": "9.9.9",
                "base_url": f"http://127.0.0.1:{server.server_port}/",
                "assets": dict.fromkeys(PLATFORMS, asset),
            }
        )
    )
    env = {k: v for k, v in os.environ.items() if k not in ("CUA_BIN", "CUA_CLI_BINARY", "CUA_CLI_DOWNLOAD_BASE")}
    env["CUA_CLI_CACHE_DIR"] = str(tmp_path / "cache")
    env["PYTHONPATH"] = os.pathsep.join([str(tmp_path), *filter(None, sys.path)])
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    try:
        out = subprocess.run(
            [sys.executable, "-c", "import cua, cua_cli; print(cua_cli.__file__)"],
            env=env,
            cwd=tmp_path,
            capture_output=True,
            text=True,
            timeout=60,
        )
    finally:
        server.shutdown()
        server.server_close()
    assert out.returncode == 0, out.stderr
    assert Path(out.stdout.strip()).parent.resolve() == (tmp_path / "cua_cli").resolve()
    assert requests == []
    assert "downloading" not in out.stderr


@pytest.fixture()
def no_cli(monkeypatch, tmp_path):
    """No CLI chosen, no daemon running; the environment is restored after."""
    for name in ("CUA_BIN", "CUA_SPACESD_STATIC", "CUA_NETGW", "CUA_DAEMON_AUTOSTART"):
        monkeypatch.setenv(name, "")
    monkeypatch.setenv("CUA_HOME", str(tmp_path / "home"))
    monkeypatch.setenv("PATH", str(tmp_path))  # never a real `cua`
    return tmp_path


@pytest.mark.skipif(os.name == "nt", reason="the stand-in CLI is a shell script")
def test_a_share_fetches_the_cli_and_starts_the_daemon_with_the_wheel_helpers(no_cli, monkeypatch):
    seen = no_cli / "seen"
    exe = no_cli / "cua"
    exe.write_text(f'#!/bin/sh\necho "$* spacesd=$CUA_SPACESD_STATIC" > "{seen}"\nexit 1\n')
    exe.chmod(0o755)
    helper = no_cli / "cua-spacesd-linux-x86_64"
    helper.write_bytes(b"")
    fetched = []
    monkeypatch.setattr(_cli, "binary", lambda: fetched.append(1) or exe)
    monkeypatch.setattr(_cli, "spacesd", lambda: helper)

    async def go():
        sdk = cua.embedded(state_dir=str(no_cli / "sbx"), spaces_home=str(no_cli / "home"))
        for _ in range(2):
            with pytest.raises(cua.CuaError, match="daemon start"):
                await sdk.shares()

    asyncio.run(go())
    assert seen.read_text().strip() == f"daemon start spacesd={helper}"
    assert fetched == [1]


def test_a_failed_fetch_leaves_the_error_to_the_sdk(no_cli, monkeypatch, caplog):
    class FetchError(RuntimeError):
        pass

    def fail():
        raise FetchError("offline")

    monkeypatch.setattr(_cli, "binary", fail)
    monkeypatch.setattr(_cli, "_fetch_error", lambda: FetchError)

    async def go():
        sdk = cua.embedded(state_dir=str(no_cli / "sbx"), spaces_home=str(no_cli / "home"))
        with pytest.raises(cua.CuaError.Unsupported, match="CLI was not found"):
            await sdk.shares()

    asyncio.run(go())
    assert "offline" in caplog.text


def test_no_download_when_the_sdk_may_not_start_a_daemon(no_cli, monkeypatch):
    monkeypatch.setenv("CUA_DAEMON_AUTOSTART", "0")
    monkeypatch.setattr(_cli, "binary", lambda: pytest.fail("downloaded"))

    async def go():
        sdk = cua.embedded(state_dir=str(no_cli / "sbx"), spaces_home=str(no_cli / "home"))
        with pytest.raises(cua.CuaError.Unsupported):
            await sdk.shares()

    asyncio.run(go())
