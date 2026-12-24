# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Linux XFCE launcher contracts that hold on every OS (no desktop, no model): the ten tasks, the pack tasks'
Linux launch descriptors, placeholder substitution and window-title matching."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent
sys.path.insert(0, str(BENCH))
sys.path.insert(0, str(BENCH / "launch"))
import xfce_session as XS  # noqa: E402


class XfceSessionTest(unittest.TestCase):
    @unittest.skipUnless(
        sys.platform.startswith("linux") and shutil.which("bash"), "Linux launcher"
    )
    def test_live_arm_uses_host_pid_and_grant_only(self) -> None:
        # Stub just the model executable. Inspect the MCP config actually
        # supplied to it by the stock launcher, without starting a desktop.
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            driver = root / 'driver "candidate"'
            driver.symlink_to("/bin/true")
            packing = root / "packing driver"
            packing.write_text(
                "#!/bin/sh\necho '  --legacy-mcp  Serve the full legacy tool surface'\n",
                encoding="utf-8",
            )
            packing.chmod(0o755)
            brief = root / "brief.md"
            brief.write_text("Use the GUI.", encoding="utf-8")

            def run(*args, condition="foreground", binary=driver):
                return subprocess.run(
                    ["bash", str(BENCH / "launch/xfce/agent.sh"), *args],
                    cwd=work,
                    env={
                        **os.environ,
                        "CDB_BRIEF_FILE": str(brief),
                        "CDB_DRIVER_BIN": str(binary),
                        "CDB_CONDITION": condition,
                        "CLAUDE": "/bin/echo",
                    },
                    capture_output=True,
                    text=True,
                )

            for arm, expected in [
                (["cua-driver"], ["mcp"]),
                (["cua-driver-live", "123"], ["live", "--pid", "123"]),
                (
                    ["cua-driver-live", "123", "--foreground"],
                    ["live", "--pid", "123", "--foreground"],
                ),
            ]:
                result = run(*arm)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    json.loads((root / "mcp.json").read_text("utf-8")),
                    {"mcpServers": {"cua": {"command": str(driver), "args": expected}}},
                )
            # The standard arm keeps the registry's tools on a packing driver.
            result = run("cua-driver", binary=packing)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(
                json.loads((root / "mcp.json").read_text("utf-8"))["mcpServers"]["cua"]["args"],
                ["mcp", "--legacy-mcp"],
            )
            result = run("cua-driver-live", "mail=123,calc=456", condition="background")
            self.assertEqual(result.returncode, 0, result.stderr)
            config = json.loads((root / "mcp.json").read_text("utf-8"))
            self.assertEqual(
                config["mcpServers"],
                {
                    f"cua_{role}": {"command": str(driver), "args": ["live", "--pid", pid]}
                    for role, pid in [("mail", "123"), ("calc", "456")]
                },
            )
            command = (root / "agent-transcript.jsonl").read_text("utf-8").split()
            self.assertEqual(
                command[command.index("--allowed-tools") + 1], "mcp__cua_mail,mcp__cua_calc"
            )
            for target in ("mail=2,mail=3", "mail=2,chat=2"):
                result = run("cua-driver-live", target)
                self.assertEqual(result.returncode, 2)
                self.assertEqual(result.stderr.strip(), "duplicate app target")
            for args in [
                [],
                [""],
                ["0"],
                ["{lab_pid}"],
                ["{app_pids}"],
                ["mail=1,2"],
                ["a.b=1"],
                ["mail=2147483648"],
                ["mail=1", "--foreground"],
                ["123", "--foreground"],
                ["123", "--unknown"],
            ]:
                result = run("cua-driver-live", *args, condition="background")
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(
                    "invalid live grant" if len(args) >= 2 else "needs CDB_DRIVER_BIN",
                    result.stderr,
                )

    @unittest.skipUnless(sys.platform.startswith("linux"), "POSIX process session")
    def test_pack_targets_exclude_services_and_unrelated_sessions(self) -> None:
        with tempfile.TemporaryDirectory() as work:
            task = XS.LinuxCdbTask(XS.hs.task_spec("CDB-G04"), Path(work))
            launcher = SimpleNamespace(pid=os.getsid(0))
            task.procs = [({"id": "archive"}, launcher), ({"id": "wiki"}, launcher)]
            task.windows = {"wiki": 55}
            with patch.object(XS, "_out", return_value=str(os.getpid())) as x:
                self.assertEqual(task.app_pids(), f"wiki={os.getpid()}")
                x.assert_called_once_with(["xdotool", "getwindowpid", "55"])
                launcher.pid += 1
                with self.assertRaisesRegex(RuntimeError, "^unexpected window owner for wiki$"):
                    task.app_pids()

    @unittest.skipUnless(sys.platform.startswith("linux"), "Linux launcher")
    def test_codex_guest_is_isolated_and_guarded(self) -> None:
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            driver = root / "driver"
            driver.write_text(
                f"#!{sys.executable}\n"
                "import json,sys\n"
                "for line in sys.stdin:\n"
                "    req=json.loads(line)\n"
                "    if 'id' in req:\n"
                "        print(json.dumps(dict(id=req['id'],result=dict(tools=[dict(name='computer')]))),flush=True)\n"
            )
            driver.chmod(0o700)
            codex = root / "codex"
            codex.write_text(
                f"#!{sys.executable}\n"
                """import json,os,sys,tomllib
from pathlib import Path
if '--version' in sys.argv:
    print('fixture')
    sys.exit(0)
assert sys.argv[1] == "exec" and sys.argv[sys.argv.index('-s')+1] == "read-only"
assert sys.argv[sys.argv.index('-m')+1] == "gpt-6.1-terra"
home = Path(os.environ["CODEX_HOME"])
assert (home/'auth.json').is_symlink() and 'CDB_CODEX_AUTH_FILE' not in os.environ
cfg = tomllib.loads((home/'config.toml').read_text())
assert cfg['sandbox_mode'] == 'read-only'
assert cfg['model_reasoning_effort'] == 'low' and cfg['web_search'] == 'disabled'
assert not cfg['agents']['enabled'] and not any(cfg['features'].values())
assert cfg['mcp_servers']['cua']['args'] == ['live', '--pid', '123']
assert cfg['mcp_servers']['cua']['required']
assert sys.stdin.read().endswith("Work in BenchLab.")
tool = dict(type='mcp_tool_call', id='one', server='cua', tool='computer', arguments={})
print(json.dumps(dict(type='item.started', item=tool)))
print(json.dumps(dict(type='item.completed', item=dict(tool, status='completed'))))
print(json.dumps(dict(type='item.completed', item=dict(type='command_execution',id='two',command='invalid'))))
print(json.dumps(dict(type='turn.completed')))
"""
            )
            codex.chmod(0o700)
            auth = root / "fake-auth"
            auth.touch()
            brief = root / "brief.md"
            brief.write_text("Work in BenchLab.")
            result = subprocess.run(
                ["bash", str(BENCH / "launch/xfce/agent.sh"), "cua-driver-live", "123"],
                env={
                    "PATH": f"{work}:{os.environ['PATH']}",
                    "HOME": work,
                    "CDB_XFCE_AGENT": "codex",
                    "CDB_CODEX_AUTH": "chatgpt",
                    "CDB_CODEX_AUTH_FILE": str(auth),
                    "CDB_BRIEF_FILE": str(brief),
                    "CDB_DRIVER_BIN": str(driver),
                    "PYTHONDONTWRITEBYTECODE": "1",
                },
                cwd=work,
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertTrue(auth.exists())
            self.assertFalse(list(root.rglob("auth.json")))
            self.assertTrue(json.loads((root / "health.json").read_text())["ok"])
            metrics = json.loads((root / "codex-metrics.json").read_text())
            self.assertEqual(metrics["tool_calls"]["by_tool"], {"computer": 1})
            self.assertEqual(metrics["shell_commands"], 1)
            transcript = XS.read_stream(root / "agent-transcript.jsonl")
            self.assertEqual(len(transcript), 2)
            self.assertEqual(XS.v2.scan_events(transcript)[0], ["builtin:Bash"])

    def test_ten_tasks(self) -> None:
        self.assertEqual(set(XS.TASKS), set(XS.CDB_TASKS) | set(XS.LAB_TASKS))

    def test_pack_tasks_have_linux_descriptors(self) -> None:
        for task in XS.CDB_TASKS:
            spec = XS.hs.task_spec(task)
            self.assertEqual(spec["kind"], "cdb")
            path = XS.TASKPACK / "tasks" / spec["pack_task"] / "platform" / "launch.linux.json"
            descriptor = json.loads(path.read_text("utf-8"))
            self.assertTrue(descriptor["apps"])
            for step in ("setup", "verify"):
                self.assertTrue(descriptor["semantics"]["reset"][step])
            self.assertTrue(descriptor["semantics"]["evaluate"])

    def test_substitute_leaves_unknown_names(self) -> None:
        self.assertEqual(XS.substitute("${a}/${b}", {"a": "x"}), "x/${b}")

    def test_title_matches(self) -> None:
        self.assertTrue(XS.title_matches({"title": "Calc"}, "Calc"))
        self.assertTrue(XS.title_matches({"title": "Calc"}, "Calc - file.ods"))
        self.assertFalse(XS.title_matches({"title": "Calc"}, "Calculator"))
        self.assertTrue(XS.title_matches({"title_contains": "mail"}, "Copperfield Mail"))
        self.assertFalse(XS.title_matches({}, "anything"))

    def test_linux_cdb_browser_kill_names_and_window_error(self) -> None:
        self.assertIn("chromium", XS.LinuxCdbTask.KILL_NAMES)
        self.assertIn("chromium-browse", XS.LinuxCdbTask.KILL_NAMES)
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            chromium = bin_dir / "chromium"
            chromium.write_text('#!/bin/sh\necho "Chromium 156.0"\n', encoding="utf-8")
            chromium.chmod(0o755)
            task = XS.LinuxCdbTask(XS.hs.task_spec("CDB-G04"), root)
            task.workspace = root / "ws"
            spawned: list[list[str]] = []

            class FakeProc:
                def __init__(self, pid: int, rc: int | None = None) -> None:
                    self.pid = pid
                    self.returncode = rc

                def poll(self) -> int | None:
                    return self.returncode

            real_popen = subprocess.Popen

            def fake_popen(argv, **kwargs):
                if list(argv)[1:] == ["--version"]:
                    return real_popen(argv, **kwargs)
                spawned.append(list(argv))
                return FakeProc(200 + len(spawned), rc=None)

            env = {k: v for k, v in os.environ.items() if k != XS.desktop.LINUX_BROWSER_ENV}
            env["PATH"] = str(bin_dir)
            with (
                patch.dict(os.environ, env, clear=True),
                patch.object(XS.subprocess, "Popen", side_effect=fake_popen),
                patch.object(XS.LinuxCdbTask, "_wait_http"),
                patch.object(XS.time, "sleep"),
            ):
                task.start_apps()
            browser_argv = spawned[-1]
            self.assertEqual(browser_argv[0], str(chromium))
            self.assertIn("--password-store=basic", browser_argv)
            self.assertIn("--disable-gpu", browser_argv)
            self.assertEqual(task.browser["version"], "Chromium 156.0")
            with (
                patch.object(XS.X, "visible", return_value=[11]),
                patch.object(XS.X, "title", return_value="Loading... - Chromium"),
                self.assertRaises(RuntimeError) as caught,
            ):
                task.place_windows(limit=0.0)
            self.assertIn("pid=", str(caught.exception))
            self.assertIn("Loading... - Chromium", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
