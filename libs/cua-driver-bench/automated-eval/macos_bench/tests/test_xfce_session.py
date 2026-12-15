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
            brief = root / "brief.md"
            brief.write_text("Use the GUI.", encoding="utf-8")

            def run(*args, condition="foreground"):
                return subprocess.run(
                    ["bash", str(BENCH / "launch/xfce/agent.sh"), *args],
                    cwd=work,
                    env={
                        **os.environ,
                        "CDB_BRIEF_FILE": str(brief),
                        "CDB_DRIVER_BIN": str(driver),
                        "CDB_CONDITION": condition,
                        "CLAUDE": "/bin/true",
                    },
                    capture_output=True,
                    text=True,
                )

            for arm, expected in [
                (["cua-driver"], ["mcp"]),
                (["cua-driver-live", "123"], ["live", "--pid", "123"]),
                (
                    ["cua-driver-live", "123", "--private-xvfb"],
                    ["live", "--pid", "123", "--private-xvfb"],
                ),
                (
                    ["cua-driver-live", "123", "--desktop-hover"],
                    ["live", "--pid", "123", "--desktop-hover"],
                ),
                (
                    ["cua-driver-live", "123", "--foreground", "--desktop-hover"],
                    ["live", "--pid", "123", "--foreground", "--desktop-hover"],
                ),
            ]:
                result = run(*arm)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    json.loads((root / "mcp.json").read_text("utf-8")),
                    {"mcpServers": {"cua": {"command": str(driver), "args": expected}}},
                )
            for args in [
                [],
                [""],
                ["0"],
                ["{lab_pid}"],
                ["123", "--foreground"],
                ["123", "--private-xvfb", "other"],
            ]:
                result = run("cua-driver-live", *args, condition="background")
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn(
                    "invalid live grant" if len(args) >= 2 else "needs CDB_DRIVER_BIN",
                    result.stderr,
                )

    def test_ten_tasks(self) -> None:
        self.assertEqual(len(XS.TASKS), 10)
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


if __name__ == "__main__":
    unittest.main()
