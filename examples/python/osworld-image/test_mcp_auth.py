"""Tests for the OSWorld example's MCP authentication (standard library only).

python3 -m unittest discover -s examples/python/osworld-image -p 'test_*.py'
"""

import asyncio
import importlib.util
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

IMAGE = Path(__file__).resolve().parent
START = IMAGE / "start-cua-mcp.sh"
EXAMPLE = IMAGE.parent / "3_osworld_local.py"
TOKEN = "0123456789abcdef" * 4


@unittest.skipIf(os.name == "nt", "the start script runs in a Linux guest")
class StartScript(unittest.TestCase):
    """Runs the real script with a stub in place of supergateway."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.stub("sleep", "exit 0")  # do not wait for an X server
        self.stub("seq", "echo 1")
        self.gateway = self.stub("supergateway", 'printf "%s\\n" "$@" > "$ARGS_FILE"; umask')
        source = START.read_text()
        self.assertEqual(source.count("/usr/local/bin/supergateway"), 1)
        self.script = self.tmp / "start.sh"
        self.script.write_text(source.replace("/usr/local/bin/supergateway", str(self.gateway)))

    def stub(self, name, body):
        path = self.bin / name
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(0o755)
        return path

    def boot(self, name, **env):
        run = self.tmp / name
        run.mkdir(mode=0o700, exist_ok=True)
        args = self.tmp / f"{name}.args"
        base = {"PATH": f"{self.bin}:{os.environ['PATH']}", "HOME": str(self.tmp)}
        base |= {"RUNTIME_DIRECTORY": str(run), "ARGS_FILE": str(args)}
        done = subprocess.run(
            ["bash", "-c", 'umask 022; exec bash "$0"', str(self.script)],
            env=base | env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        return done, run / "token", args

    def test_requires_a_private_random_token_and_never_shows_it(self):
        done, token_file, args_file = self.boot("vm1")
        self.assertEqual(done.returncode, 0, done.stderr)
        token = token_file.read_text()
        self.assertRegex(token, r"\A[0-9a-f]{64}\Z")
        self.assertEqual(stat.S_IMODE(token_file.stat().st_mode), 0o600)
        args = args_file.read_text().splitlines()
        self.assertEqual(args[args.index("--apiKeyFile") + 1], str(token_file))
        self.assertNotIn(token, "\n".join(args) + done.stdout + done.stderr)
        # The apps the driver launches keep the session's normal umask.
        self.assertEqual(int(done.stdout, 8), 0o022)

    def test_no_cors(self):
        _, _, args_file = self.boot("vm1")
        self.assertFalse([a for a in args_file.read_text().splitlines() if "cors" in a.lower()])

    def test_token_survives_a_restart_but_differs_per_vm(self):
        first = self.boot("vm1")[1].read_text()
        self.assertEqual(self.boot("vm1")[1].read_text(), first)
        self.assertNotEqual(self.boot("vm2")[1].read_text(), first)

    def test_does_not_start_without_a_token(self):
        self.stub("head", "exit 1")
        done, token_file, args_file = self.boot("vm1")
        self.assertNotEqual(done.returncode, 0)
        self.assertFalse(token_file.exists())
        self.assertFalse(args_file.exists())

    def test_does_not_start_outside_its_service(self):
        done, _, args_file = self.boot("vm1", RUNTIME_DIRECTORY="")
        self.assertNotEqual(done.returncode, 0)
        self.assertFalse(args_file.exists())


class ImageFiles(unittest.TestCase):
    def test_scripts_parse(self):
        for script in sorted(IMAGE.glob("*.sh")):
            subprocess.run(["bash", "-n", script.name], cwd=IMAGE, check=True)

    def test_service_keeps_the_token_in_a_private_runtime_directory(self):
        unit = (IMAGE / "cua-driver-mcp.service").read_text().splitlines()
        for line in (
            "User=user",
            "RuntimeDirectory=cua-driver-mcp",
            "RuntimeDirectoryMode=0700",
            "RuntimeDirectoryPreserve=yes",
        ):
            self.assertIn(line, unit)

    def test_build_pins_a_gateway_that_can_authenticate(self):
        build = (IMAGE / "build-osworld-cua.sh").read_text()
        version = re.search(r"SUPERGATEWAY_VERSION:=(\d+)\.(\d+)\.\d+", build)
        self.assertGreaterEqual((int(version[1]), int(version[2])), (4, 2))
        self.assertIn("supergateway --help | grep -e --apiKeyFile", build)


class FakeHttpx(types.ModuleType):
    """Records what the example sends."""

    def __init__(self):
        super().__init__("httpx")
        self.sent, self.options = [], []
        outer = self

        class AsyncClient:
            def __init__(self, **options):
                outer.options.append(options)

            async def __aenter__(self):
                return self

            async def __aexit__(self, *exc):
                return None

            async def post(self, url, headers, json):
                outer.sent.append((url, headers))
                return types.SimpleNamespace(
                    headers={}, text='{"result": {}}', raise_for_status=lambda: None
                )

        self.AsyncClient, self.Response = AsyncClient, object


class Example(unittest.TestCase):
    def setUp(self):
        self.httpx = FakeHttpx()
        sandbox = types.ModuleType("cua_sandbox")
        sandbox.Image, sandbox.Sandbox = mock.MagicMock(), object
        spec = importlib.util.spec_from_file_location("osworld_local", EXAMPLE)
        self.example = importlib.util.module_from_spec(spec)
        stdout = types.SimpleNamespace(reconfigure=lambda **_: None)
        with (
            mock.patch.dict(sys.modules, {"httpx": self.httpx, "cua_sandbox": sandbox}),
            mock.patch.object(sys, "stdout", stdout),
        ):
            spec.loader.exec_module(self.example)

    def sandbox(self, stdout):
        async def run(command, timeout):
            self.command = command
            return types.SimpleNamespace(stdout=stdout, returncode=0)

        return types.SimpleNamespace(
            shell=types.SimpleNamespace(run=run), exposed_ports={3000: 41234}
        )

    def test_reads_the_token_the_service_wrote(self):
        token = asyncio.run(self.example.read_mcp_token(self.sandbox(TOKEN + "\n")))
        self.assertEqual(token, TOKEN)
        self.assertIn("cat /run/cua-driver-mcp/token", self.command)

    def test_refuses_a_missing_or_malformed_token_without_echoing_it(self):
        for bad in ("", "short", TOKEN + "\n" + TOKEN, TOKEN[:-1] + "Z"):
            with self.subTest(bad=bad), self.assertRaises(RuntimeError) as caught:
                asyncio.run(self.example.read_mcp_token(self.sandbox(bad)))
            if bad:
                self.assertNotIn(bad, str(caught.exception))

    def test_every_request_is_authenticated_loopback_and_unproxied(self):
        mcp = self.example.Mcp(self.sandbox(""), TOKEN)
        asyncio.run(mcp.call("initialize"))
        asyncio.run(mcp.notify("notifications/initialized"))
        self.assertEqual(len(self.httpx.sent), 2)
        for url, headers in self.httpx.sent:
            self.assertEqual(url, "http://127.0.0.1:41234/mcp")
            self.assertEqual(headers["authorization"], f"Bearer {TOKEN}")
        self.assertTrue(all(o["trust_env"] is False for o in self.httpx.options))

    def test_a_failed_tool_is_an_error_not_text(self):
        mcp = self.example.Mcp(self.sandbox(""), TOKEN)
        reply = {"content": [{"type": "text", "text": "no such app"}], "isError": True}

        async def call(method, params):
            return reply

        mcp.call = call
        with self.assertRaisesRegex(RuntimeError, "launch_app failed: no such app"):
            asyncio.run(mcp.tool("launch_app", name="x"))
        reply["isError"] = False
        self.assertEqual(asyncio.run(mcp.tool("launch_app", name="x")), "no such app")


if __name__ == "__main__":
    unittest.main()
