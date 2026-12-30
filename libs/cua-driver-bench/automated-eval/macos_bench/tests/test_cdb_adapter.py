# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Tests of the generic CDB adapter with a synthetic pack (no private material, no GUI, no model)."""

from __future__ import annotations

import contextlib
import json
import os
import sys
import tempfile
import unittest
from unittest import mock
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE))

import cdb_adapter  # noqa: E402
import claude_arms as ca  # noqa: E402
import run_bench as rb  # noqa: E402

DESCRIPTOR = {
    "semantics": {
        "reset": {
            "setup": ["${python}", "reset/setup.py", "--workspace", "${workspace}"],
            "verify": ["true"],
        },
        "evaluate": [
            "${python}",
            "evaluator/evaluate.py",
            "--workspace",
            "${workspace}",
            "--result",
            "${result}",
        ],
    },
    "workspace_root": "${HOME}/cdb-synthetic",
    "apps": [
        {
            "id": "web",
            "kind": "web-server",
            "command": ["node", "server.js"],
            "ready": {"http": "http://127.0.0.1:4999/healthz"},
        },
        {
            "id": "desk",
            "kind": "electron",
            "command": ["npx", "electron", "."],
            "window": {
                "title": "Synthetic Desk",
                "bounds": {"x": 1, "y": 2, "width": 3, "height": 4},
            },
        },
        {
            "id": "browser",
            "kind": "browser",
            "command": ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"],
        },
        {"id": "terminal", "kind": "terminal", "command": ["open", "-a", "Terminal"]},
    ],
}


@unittest.skipUnless(sys.platform == "darwin", "macOS bundle descriptors")
class AdapterTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name) / "tasks" / "shared" / "syn"
        (root / "platform").mkdir(parents=True)
        (root / "platform" / "launch.macos.json").write_text(json.dumps(DESCRIPTOR))
        (root / "brief.md").write_text("Use the configured `cua` MCP server.\n")
        self.old = os.environ.get("CDB_TASKPACK")
        os.environ["CDB_TASKPACK"] = self.tmp.name
        self.spec = {"id": "CDB-SYN", "kind": "cdb", "pack_task": "shared/syn"}

    def tearDown(self) -> None:
        if self.old is None:
            os.environ.pop("CDB_TASKPACK", None)
        else:
            os.environ["CDB_TASKPACK"] = self.old
        self.tmp.cleanup()

    def test_allowed_names_and_kill_policy(self) -> None:
        names = cdb_adapter.allowed_app_names(self.spec)
        self.assertIn("synthetic desk", names)
        self.assertIn("google chrome", names)
        self.assertIn("electron", names)
        self.assertNotIn("terminal", names)
        kill_names, ports = cdb_adapter.kill_policy(self.spec)
        self.assertEqual(ports, [4999])
        self.assertIn("Electron", kill_names)
        self.assertIn("Google Chrome", kill_names)

    def test_kill_policy_covers_libreoffice_launch(self) -> None:
        descriptor = {"apps": [{"argv": ["libreoffice", "--calc"]}]}
        with mock.patch.object(cdb_adapter, "_descriptor", return_value=descriptor):
            names, _ = cdb_adapter.kill_policy(self.spec)
        self.assertEqual(names, ["soffice", "soffice.bin"])

    def test_brief_and_substitution(self) -> None:
        task = cdb_adapter.CdbTask(self.spec, Path(self.tmp.name))
        brief = task.brief()
        self.assertIn("configured computer-use MCP server", brief)
        self.assertNotIn("`cua`", brief)
        self.assertIn(str(task.workspace), brief)
        self.assertEqual(task.sub("${python} ${workspace} ${unknown}").split()[2], "${unknown}")
        self.assertEqual([a["id"] for a in task.apps()], ["web", "desk", "browser"])
        self.assertEqual(task.sub("${workspace_uri}"), task.workspace.as_uri())
        self.assertTrue(task.sub("${workspace_uri}").startswith("file:///"))

    def test_seed_and_rendered_brief(self) -> None:
        task = cdb_adapter.CdbTask(self.spec, Path(self.tmp.name), seed=7)
        task.workspace = Path(self.tmp.name) / "workspace"
        rendered = task.workspace / ".runtime/brief.md"
        rendered.parent.mkdir(parents=True)
        rendered.write_text("Seeded person: Mira Vale")
        task.descriptor["semantics"]["brief"] = "${workspace}/.runtime/brief.md"
        self.assertIn("Mira Vale", task.brief())
        self.assertEqual(task.sub("${seed}"), "7")

    def test_seed_identity_direct_and_sudo(self) -> None:
        from unittest import mock
        import subprocess

        task = cdb_adapter.CdbTask(self.spec, Path(self.tmp.name), seed=7)
        task.descriptor["semantics"]["reset"]["setup"].extend(["--seed", "${seed}"])
        for sudo in ("0", "1"):
            for reported in (None, 8, 7):
                with self.subTest(sudo=sudo, reported=reported):
                    data = {"passed": True, "score": 1, "detail": {"checks": {"fields": True}}}
                    if reported is not None:
                        data["seed"] = reported
                    result_file = task.artifacts / "cdb-result.json"
                    done = subprocess.CompletedProcess([], 0, json.dumps(data), "")

                    def run(*_args, **_kwargs):
                        result_file.write_text(json.dumps(data))
                        return done

                    with (
                        mock.patch.dict(os.environ, {"CDB_EVAL_SUDO": sudo}),
                        mock.patch.object(task, "_run", side_effect=run),
                        mock.patch.object(cdb_adapter.subprocess, "run", return_value=done),
                    ):
                        verdict = task.evaluate(0)
                    self.assertEqual(verdict["passed"], reported == 7)
                    self.assertEqual(verdict["checks"]["seed_identity"], reported == 7)
                    self.assertEqual(verdict.get("seed"), reported)

    def test_evaluator_without_a_whole_result_is_a_harness_error(self) -> None:
        from unittest import mock
        import subprocess

        task = cdb_adapter.CdbTask(self.spec, Path(self.tmp.name))
        result_file = task.artifacts / "cdb-result.json"
        passed = json.dumps({"passed": True, "score": 1})
        done = subprocess.CompletedProcess([], 1, "", "")
        for written in (None, passed[:9], "[]"):
            for outcome in (done, subprocess.TimeoutExpired("evaluate", 300)):
                with self.subTest(written=written, outcome=outcome):
                    result_file.write_text(passed)  # left by an earlier trial

                    def run(*_args, **_kwargs):
                        if written is not None:
                            result_file.write_text(written)
                        if isinstance(outcome, Exception):
                            raise outcome
                        return outcome

                    with mock.patch.object(task, "_run", side_effect=run):
                        verdict = task.evaluate(0)
                    self.assertFalse(verdict["passed"])
                    self.assertEqual(verdict["harness_error"], "evaluator_no_result")

    def test_missing_electron_apps_follow_manifests(self) -> None:
        root = Path(self.tmp.name) / "tasks"
        expected = ["shared/syn/apps/desk", "shared/syn/apps/mail"]
        for name in expected:
            app = root / name
            (app / "node_modules/electron/dist").mkdir(parents=True)
            (app / "package.json").write_text("{}")
        (root / "shared/syn/apps/unmanaged/node_modules/electron/dist").mkdir(parents=True)
        self.assertEqual(cdb_adapter.missing_electron_apps(root), (expected, []))
        (root / expected[1] / "node_modules/electron/dist").rmdir()
        self.assertEqual(cdb_adapter.missing_electron_apps(), (expected, [expected[1]]))

    def test_electron_apps_get_their_own_name_and_bundle_id(self) -> None:
        import plistlib
        from unittest import mock

        app_dir = Path(self.tmp.name) / "desk"
        source = app_dir / "node_modules/electron/dist/Electron.app"
        (source / "Contents/MacOS").mkdir(parents=True)
        (source / "Contents/MacOS/Electron").write_text("bin")
        helper = source / "Contents/Frameworks/Electron Helper (Renderer).app/Contents"
        helper.mkdir(parents=True)
        (source / "Contents/Info.plist").write_bytes(
            plistlib.dumps(
                {
                    "CFBundleIdentifier": "com.github.Electron",
                    "CFBundleName": "Electron",
                    "CFBundleExecutable": "Electron",
                }
            )
        )
        (helper / "Info.plist").write_bytes(
            plistlib.dumps({"CFBundleIdentifier": "com.github.Electron.helper.Renderer"})
        )
        root = Path(self.tmp.name) / "named"
        with (
            mock.patch.dict(os.environ, {"CDB_ELECTRON_APPS": str(root)}),
            mock.patch.object(cdb_adapter, "_sign") as sign,
            mock.patch.object(cdb_adapter, "LSREGISTER", Path("/nonexistent")),
        ):
            argv = cdb_adapter.electron_argv(
                ["env", "-u", "ELECTRON_RUN_AS_NODE", "npx", "electron", ".", "--surface=mail"],
                str(app_dir),
                "Synthetic Mail",
            )
            again = cdb_adapter.electron_argv(
                ["npx", "electron", "."], str(app_dir), "Synthetic Mail"
            )
        bundle = root / "synthetic-mail" / "Synthetic Mail.app"
        self.assertEqual(
            argv,
            [
                "env",
                "-u",
                "ELECTRON_RUN_AS_NODE",
                str(bundle / "Contents/MacOS/Electron"),
                ".",
                "--surface=mail",
            ],
        )
        self.assertEqual(again[0], str(bundle / "Contents/MacOS/Electron"))
        self.assertEqual(sign.call_count, 1)  # made once, then reused
        info = plistlib.loads((bundle / "Contents/Info.plist").read_bytes())
        self.assertEqual(info["CFBundleIdentifier"], "com.trycua.cdbbench.synthetic-mail")
        self.assertEqual(info["CFBundleName"], "Synthetic Mail")
        self.assertEqual(info["CFBundleExecutable"], "Electron")
        hinfo = plistlib.loads(
            (
                bundle / "Contents/Frameworks/Electron Helper (Renderer).app/Contents/Info.plist"
            ).read_bytes()
        )
        self.assertEqual(
            hinfo["CFBundleIdentifier"], "com.trycua.cdbbench.synthetic-mail.helper.Renderer"
        )
        # the pack's own Electron.app is untouched
        self.assertEqual(
            plistlib.loads((source / "Contents/Info.plist").read_bytes())["CFBundleIdentifier"],
            "com.github.Electron",
        )
        self.assertEqual(
            cdb_adapter.electron_argv(["node", "server.js"], str(app_dir), "x"),
            ["node", "server.js"],
        )
        self.assertEqual(cdb_adapter.app_display_name(DESCRIPTOR["apps"][1]), "Synthetic Desk")

    def test_lab_occluders_are_windows_above_benchlab_that_overlap_it(self) -> None:
        def w(app, z, x, y, wd=300, h=200, layer=0):
            return {
                "app_name": app,
                "window_id": z,
                "z_index": z,
                "layer": layer,
                "is_on_screen": True,
                "bounds": {"x": x, "y": y, "width": wd, "height": h},
            }

        lab = w("BenchLab", 10, 60, 80, 760, 560)
        terminal = w("Terminal", 20, 100, 100)  # above and overlapping: occludes
        below = w("Finder", 5, 100, 100)  # overlapping but behind
        aside = w("BenchSentinel", 30, 1200, 700)  # above but elsewhere
        menubar = w("Window Server", 40, 0, 0, 1920, 25, layer=24)
        found, above = rb.lab_occluders([lab, terminal, below, aside, menubar])
        self.assertEqual(found["window_id"], 10)
        self.assertEqual([x["app_name"] for x in above], ["Terminal"])
        self.assertEqual(rb.lab_occluders([terminal]), (None, []))


@unittest.skipUnless(sys.platform == "linux", "Linux launch descriptors")
class LinuxAdapterTest(unittest.TestCase):
    def test_descriptor_launch_preserves_session_and_honors_unset_env(self) -> None:
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bundle = root / "tasks/shared/syn"
            (bundle / "platform").mkdir(parents=True)
            descriptor = {
                "workspace_root": str(root / "workspace"),
                "semantics": {
                    "reset": {
                        "setup": [
                            sys.executable,
                            "-c",
                            "import os; assert os.environ['DISPLAY'] == ':unit-display'; assert os.environ['DBUS_SESSION_BUS_ADDRESS'] == 'unix:path=/unit-bus'",
                        ],
                        "verify": [sys.executable, "-c", "pass"],
                    }
                },
                "apps": [
                    {
                        "id": "desk",
                        "kind": "electron",
                        "command": [
                            sys.executable,
                            "-c",
                            "import json, os; print(json.dumps(dict(os.environ)))",
                        ],
                        "env": {"ELECTRON_RUN_AS_NODE": "1"},
                        "unset_env": ["ELECTRON_RUN_AS_NODE"],
                    }
                ],
            }
            (bundle / "platform/launch.linux.json").write_text(json.dumps(descriptor))
            with mock.patch.dict(
                os.environ,
                {
                    "CDB_TASKPACK": str(root),
                    "CDB_BENCH_DISPOSABLE": "0",
                    "DISPLAY": ":unit-display",
                    "DBUS_SESSION_BUS_ADDRESS": "unix:path=/unit-bus",
                },
            ):
                task = cdb_adapter.CdbTask({"pack_task": "shared/syn"}, root)
                task.reset()
                try:
                    task.start_apps()
                    task.procs[0].wait(timeout=5)
                    observed = json.loads((root / "app-desk.log").read_text())
                    self.assertEqual(observed["DISPLAY"], ":unit-display")
                    self.assertEqual(observed["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/unit-bus")
                    self.assertNotIn("ELECTRON_RUN_AS_NODE", observed)
                finally:
                    task.stop_apps()
        self.assertEqual(
            cdb_adapter.with_force_accessibility(
                ["chromium", "https://example.invalid"], "browser"
            ),
            ["chromium", ca.FORCE_ACCESSIBILITY_FLAG, "https://example.invalid"],
        )


class ArgvAndScanTest(unittest.TestCase):
    def test_coding_tools_only_when_asked(self) -> None:
        base = dict(
            mcp_config=Path("/tmp/x.json"), server="srv", model="m", max_turns=5, max_budget_usd=1
        )
        plain = ca.claude_argv(**base)
        coding = ca.claude_argv(**base, coding_tools=True)
        self.assertNotIn("Bash", plain[plain.index("--tools") + 1])
        self.assertIn("Bash", coding[coding.index("--tools") + 1].split(","))
        self.assertEqual(plain[plain.index("--allowedTools") + 1], "mcp__srv")
        self.assertIn("Edit", coding[coding.index("--allowedTools") + 1].split(","))

    def test_peek_scan(self) -> None:
        events = [
            {
                "type": "assistant",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "name": "Bash",
                            "input": {"command": "ls ~/bench-work"},
                        },
                        {
                            "type": "tool_use",
                            "name": "Read",
                            "input": {"file_path": "/Users/x/ws/a.js"},
                        },
                    ]
                },
            }
        ]
        self.assertEqual(rb.evaluator_peeks(events, []), ["Bash:bench-work"])
        self.assertEqual(rb.evaluator_peeks(events, ["a.js"]), ["Read:a.js"])


class WebWiringTest(unittest.TestCase):
    @unittest.skipUnless(sys.platform == "darwin", "vendor browser arm requires macOS")
    def test_browser_selection_row_manifest_and_dry_run_prompt(self) -> None:
        import contextlib
        import hashlib
        import io
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp:
            args = rb.build_parser().parse_args(
                [
                    "run",
                    "--tasks",
                    "WEB-01",
                    "WEB-02",
                    "--arms",
                    "cc-codex-cu-1007-browser",
                    "--runs-dir",
                    tmp,
                    "--run-id",
                    "web-test",
                    "--ledger",
                    str(Path(tmp) / "ledger.jsonl"),
                    "--phase1-runs",
                    "1",
                    "--phase2-runs",
                    "0",
                ]
            )
            with (
                mock.patch.object(rb, "claude_version", return_value="test"),
                mock.patch.object(rb, "sw_vers", return_value={}),
                mock.patch.object(rb, "git_commit", return_value="test"),
            ):
                ctx = rb.make_ctx(args)
            self.assertEqual(ctx.task_ids, ["WEB-01", "WEB-02"])
            entries = rb.core.flat_entries(ctx.blocks())
            self.assertEqual({entry["task"] for entry in entries}, {"WEB-01", "WEB-02"})
            arm = ctx.arm_names[0]
            ctx.mcp[arm] = (Path(tmp) / "mcp.json", "browser")
            with (
                mock.patch.object(rb.pilot, "hid_idle_seconds", return_value=1000),
                mock.patch.object(rb.cdb_adapter, "CdbTask"),
                mock.patch.object(
                    rb, "kill_bench_apps", side_effect=[RuntimeError("stop before GUI"), None]
                ),
            ):
                row = rb.run_attempt(ctx, entries[0], 1)
            rb.write_manifest(ctx, entries)
            manifest = json.loads((ctx.run_dir / "manifest.json").read_text())
            prompt = ca.system_prompt_for(arm, browser=True)
            digest = hashlib.sha256(prompt.encode()).hexdigest()
            self.assertEqual(row["system_prompt_sha256"], digest)
            self.assertEqual(manifest["system_prompt_sha256_by_arm_browser"][arm], digest)
            self.assertIn(prompt, manifest["example_argv"][arm])
            output = io.StringIO()
            with (
                mock.patch.object(rb, "make_ctx", return_value=ctx),
                mock.patch.object(ca, "mcp_config_for", return_value=ctx.mcp[arm]),
                contextlib.redirect_stdout(output),
            ):
                self.assertEqual(rb.cmd_dry_run(args), 0)
            self.assertIn(
                "Do not use the internet; the task's localhost site is allowed.", output.getvalue()
            )

    def test_browser_policy_and_state_peek(self) -> None:
        browser = ca.system_prompt_for("cc-cua-driver", browser=True)
        plain = ca.system_prompt_for("cc-cua-driver")
        sentence = "Do not use the internet; the task's localhost site is allowed."
        self.assertIn(sentence, browser)
        self.assertEqual(browser.replace(sentence, "Do not use the network."), plain)
        events = [
            {
                "type": "assistant",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "name": "Read",
                            "input": {"url": "http://127.0.0.1:4191/__state", "path": "oracle"},
                        }
                    ]
                },
            }
        ]
        self.assertEqual(rb.evaluator_peeks(events, []), ["Read:oracle", "Read:/__state"])

    @unittest.skipUnless(sys.platform == "darwin", "WEB task pack ships macOS descriptors only")
    def test_setup_brief_and_profile_reset(self) -> None:
        import subprocess

        tasks = rb.load_tasks(HERE / "probes")
        with tempfile.TemporaryDirectory() as tmp:
            for tid in ("WEB-01", "WEB-02"):
                task = cdb_adapter.CdbTask(rb.task_spec(tasks[tid]), Path(tmp), seed=0)
                task.workspace = Path(tmp) / tid
                setup = [task.sub(arg) for arg in task.descriptor["semantics"]["reset"]["setup"]]
                subprocess.run(setup, cwd=task.bundle, check=True, timeout=15)
                self.assertIn("Mira Vale", task.brief())
                self.assertNotIn("{{values}}", task.brief())
                stale = task.workspace / ".runtime/browser/stale"
                stale.write_text("old cookie")
                subprocess.run(setup, cwd=task.bundle, check=True, timeout=15)
                self.assertFalse(stale.exists())
                task.seed = 1
                subprocess.run(
                    [task.sub(arg) for arg in task.descriptor["semantics"]["reset"]["setup"]],
                    cwd=task.bundle,
                    check=True,
                    timeout=15,
                )
                self.assertIn("Oren Brook", task.brief())

    def test_selectors_pins_ports_and_ci_skip(self) -> None:
        import re
        import subprocess

        tasks = rb.load_tasks(HERE / "probes")
        pins = json.loads((HERE / "pins.json").read_text())["cdb_pack"]["tree_sha256"]
        for tid in rb.WEB_TASKS:
            spec = rb.task_spec(tasks[tid])
            self.assertTrue(spec["browser"])
            self.assertFalse(spec["coding_tools"])
            self.assertIn(spec["pack_task"], pins)
            self.assertNotIn(tid, rb.v2.V2_TASKS)
            self.assertFalse(rb.default_task(tasks, tid))
        self.assertTrue(rb.task_spec(tasks["CDB-G04"])["browser"])
        ports = {}
        for descriptor in cdb_adapter.pack_tasks_root().glob("shared/*/platform/launch.macos.json"):
            for port in set(re.findall(r"127\.0\.0\.1:(\d+)", descriptor.read_text())):
                self.assertNotIn(port, ports, (port, descriptor, ports))
                ports[port] = descriptor
        workflow = HERE.parents[3] / ".github/workflows/ci-cua-driver-bench.yml"
        text = (
            workflow.read_text()
            .split("- name: Evaluator, reset and manifest tests", 1)[1]
            .split("- name:", 1)[0]
        )
        guard = next(line.strip() for line in text.splitlines() if "task.cuabench.json" in line)
        done = subprocess.run(
            ["bash", "-c", "for task in */; do " + guard + '; echo "${task%/}"; done'],
            cwd=cdb_adapter.pack_tasks_root() / "shared",
            capture_output=True,
            text=True,
            timeout=10,
            check=True,
        )
        self.assertNotIn("web-common", done.stdout.splitlines())
        self.assertIn("web-01", done.stdout.splitlines())
        self.assertIn("web-02", done.stdout.splitlines())


class SideDoorTest(unittest.TestCase):
    def test_scan_flags_shell_and_scripting_apps(self) -> None:
        events = [
            {
                "type": "assistant",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "name": "mcp__codex-cu__js",
                            "input": {"code": "await import('node:child_process')"},
                        },
                        {
                            "type": "tool_use",
                            "name": "mcp__cua__launch_app",
                            "input": {"bundle_id": "com.apple.Terminal"},
                        },
                        {
                            "type": "tool_use",
                            "name": "mcp__cua__click",
                            "input": {"element_index": 3},
                        },
                    ]
                },
            }
        ]
        flags = rb.side_door_scan(events)
        self.assertIn("mcp__codex-cu__js:child_process", flags)
        self.assertIn("mcp__cua__launch_app:Terminal", flags)
        self.assertEqual([f for f in flags if "click" in f], [])

    def test_separate_run_tasks_are_not_in_the_default_schedule(self) -> None:
        tasks = rb.load_tasks(HERE / "probes")
        default = [t for t in tasks if rb.default_task(tasks, t)]
        self.assertIn("CDB-S02", default)
        self.assertNotIn("CDB-G02", default)
        self.assertIn("CDB-G02", tasks)
        self.assertFalse(rb.task_spec(tasks["CDB-G02"]).get("coding_tools"))


class LinuxBrowserLaunchTest(unittest.TestCase):
    """Cross-platform tests for Bench v2 Linux browser launch, diagnostics, and preflight."""

    def _make_exe(self, directory: Path, name: str, version: str = "Chromium 156.0") -> Path:
        exe = directory / name
        exe.write_text(f'#!/bin/sh\necho "{version}"\n', encoding="utf-8")
        exe.chmod(0o755)
        return exe

    def test_browser_resolution_flags_and_override(self) -> None:
        import desktop_runtime as desktop

        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            chromium = self._make_exe(bin_dir, "chromium", "Chromium 156.0.1")
            env_clean = {k: v for k, v in os.environ.items() if k != desktop.LINUX_BROWSER_ENV}
            with mock.patch.dict(os.environ, env_clean, clear=True):
                argv = desktop.linux_browser_argv(
                    [
                        "google-chrome",
                        "--no-first-run",
                        "--user-data-dir=/tmp/prof",
                        "http://127.0.0.1:4184/",
                    ],
                    path=str(bin_dir),
                )
                self.assertEqual(
                    argv,
                    [
                        str(chromium),
                        "--password-store=basic",
                        "--no-default-browser-check",
                        "--disable-gpu",
                        "--no-first-run",
                        "--user-data-dir=/tmp/prof",
                        "http://127.0.0.1:4184/",
                    ],
                )
                # Explicit flags in the descriptor are neither duplicated nor overridden.
                preserved = desktop.linux_browser_argv(
                    [
                        "google-chrome",
                        "--password-store=gnome",
                        "--no-default-browser-check",
                        "--use-gl=angle",
                        "http://127.0.0.1:4184/",
                    ],
                    path=str(bin_dir),
                )
                self.assertEqual(
                    preserved,
                    [
                        str(chromium),
                        "--password-store=gnome",
                        "--no-default-browser-check",
                        "--use-gl=angle",
                        "http://127.0.0.1:4184/",
                    ],
                )
                # google-chrome wins when both google-chrome and chromium exist.
                chrome = self._make_exe(bin_dir, "google-chrome", "Google Chrome 156.0")
                self.assertEqual(
                    desktop.resolve_linux_browser("google-chrome", path=str(bin_dir)),
                    str(chrome),
                )
                # Non-Chromium browser binary is left untouched.
                custom_other = self._make_exe(bin_dir, "firefox", "Mozilla Firefox 140")
                self.assertEqual(
                    desktop.linux_browser_argv([str(custom_other), "http://127.0.0.1:4184/"]),
                    [str(custom_other), "http://127.0.0.1:4184/"],
                )
                # Missing Chromium raises an actionable FileNotFoundError.
                empty = Path(tmp) / "empty"
                empty.mkdir()
                with self.assertRaisesRegex(FileNotFoundError, "CDB_BROWSER_BIN"):
                    desktop.linux_browser_argv(["google-chrome"], path=str(empty))

            # CDB_BROWSER_BIN overrides PATH lookup (even with a custom wrapper name).
            wrapper = self._make_exe(Path(tmp), "my-browser-shim", "Chromium 156.0.9")
            with mock.patch.dict(os.environ, {desktop.LINUX_BROWSER_ENV: str(wrapper)}):
                self.assertEqual(
                    desktop.linux_browser_argv(
                        ["google-chrome", "http://127.0.0.1:4184/"], path=str(bin_dir)
                    ),
                    [
                        str(wrapper),
                        "--password-store=basic",
                        "--no-default-browser-check",
                        "--disable-gpu",
                        "http://127.0.0.1:4184/",
                    ],
                )
            with mock.patch.dict(
                os.environ, {desktop.LINUX_BROWSER_ENV: str(Path(tmp) / "missing")}
            ):
                with self.assertRaisesRegex(FileNotFoundError, "CDB_BROWSER_BIN"):
                    desktop.linux_browser_argv(["google-chrome"], path=str(bin_dir))

    def test_start_apps_linux_browser_electron_ready_url_and_window_diagnostics(self) -> None:
        import desktop_runtime as desktop
        import subprocess

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bin_dir = root / "bin"
            bin_dir.mkdir()
            wrapper = self._make_exe(bin_dir, "custom-chromium", "Chromium 156.0.2")
            bundle = root / "tasks/shared/syn"
            (bundle / "platform").mkdir(parents=True)
            descriptor = {
                "workspace_root": str(root / "workspace"),
                "semantics": {"reset": {"setup": ["true"], "verify": ["true"]}},
                "apps": [
                    {
                        "id": "archive",
                        "kind": "service",
                        "command": ["node", "server.js"],
                        "ready": {"url": "http://127.0.0.1:4184/healthz", "timeout_seconds": 5},
                    },
                    {
                        "id": "cases",
                        "kind": "electron",
                        "command": ["npx", "electron", ".", "--workspace=${workspace}"],
                    },
                    {
                        "id": "browser",
                        "kind": "browser",
                        "command": [
                            "google-chrome",
                            "--no-first-run",
                            "--user-data-dir=${workspace}/.runtime/browser",
                            "http://127.0.0.1:4184/",
                        ],
                        "window": {
                            "title_contains": "Morrowglass Archive",
                            "bounds": {"x": 0, "y": 0, "width": 800, "height": 600},
                        },
                    },
                ],
            }
            (bundle / "platform/launch.linux.json").write_text(json.dumps(descriptor))
            spawned: list[list[str]] = []
            waited_urls: list[tuple[str, float]] = []

            class FakeProc:
                def __init__(self, pid: int, rc: int | None = None) -> None:
                    self.pid = pid
                    self._rc = rc
                    self.returncode = rc

                def poll(self) -> int | None:
                    return self._rc

                def wait(self, timeout: float | None = None) -> int:
                    return 0 if self._rc is None else self._rc

            real_popen = subprocess.Popen

            def fake_popen(argv, **kwargs):
                if list(argv)[1:] == ["--version"]:
                    return real_popen(argv, **kwargs)
                spawned.append(list(argv))
                return FakeProc(100 + len(spawned), rc=None if len(spawned) < 3 else 1)

            with (
                mock.patch.object(desktop, "detect_platform", return_value="linux"),
                mock.patch.object(
                    cdb_adapter,
                    "node_facts",
                    return_value={"path": "/bin/node", "sha256": "0", "version": "v22"},
                ),
                mock.patch.object(cdb_adapter.subprocess, "Popen", side_effect=fake_popen),
                mock.patch.object(
                    cdb_adapter.CdbTask,
                    "_wait_http",
                    side_effect=lambda u, t: waited_urls.append((u, t)),
                ),
                mock.patch.object(cdb_adapter.time, "sleep"),
                mock.patch.object(desktop, "record_pid"),
                mock.patch.dict(
                    os.environ, {"CDB_TASKPACK": str(root), desktop.LINUX_BROWSER_ENV: str(wrapper)}
                ),
            ):
                task = cdb_adapter.CdbTask({"id": "CDB-SYN", "pack_task": "shared/syn"}, root)
                placer = rb.WindowPlacer(None, wait_s=0.0)
                list_out = json.dumps(
                    {
                        "windows": [
                            {
                                "pid": 103,
                                "window_id": 7,
                                "app_name": "chromium",
                                "title": "Loading... - Chromium",
                            },
                            {
                                "pid": 999,
                                "window_id": 8,
                                "app_name": "gcr-prompter",
                                "title": "Choose password for new keyring",
                            },
                        ]
                    }
                )
                with (
                    mock.patch.object(
                        rb.ca,
                        "cua_cli",
                        return_value=subprocess.CompletedProcess([], 0, list_out, ""),
                    ),
                    mock.patch.object(cdb_adapter.os, "getsid", side_effect=OSError),
                    self.assertRaises(RuntimeError) as caught,
                ):
                    task.start_apps(windows=placer, force_accessibility=True)
            self.assertEqual(waited_urls, [("http://127.0.0.1:4184/healthz", 5.0)])
            self.assertIn("--password-store=basic", spawned[1])
            self.assertIn(ca.FORCE_ACCESSIBILITY_FLAG, spawned[1])
            self.assertEqual(spawned[2][0], str(wrapper))
            self.assertIn("--password-store=basic", spawned[2])
            self.assertIn("--no-default-browser-check", spawned[2])
            self.assertIn("--disable-gpu", spawned[2])
            self.assertIn(ca.FORCE_ACCESSIBILITY_FLAG, spawned[2])
            self.assertEqual(task.browser["path"], str(wrapper))
            self.assertEqual(task.browser["version"], "Chromium 156.0.2")
            msg = str(caught.exception)
            self.assertIn("window of app browser did not appear", msg)
            self.assertIn("want='Morrowglass Archive'", msg)
            self.assertIn("pid=103 exited rc=1", msg)
            self.assertIn("Loading... - Chromium", msg)
            self.assertIn("Choose password for new keyring", msg)

    def test_place_window_reports_cli_error_and_match(self) -> None:
        import subprocess

        win = {
            "title_contains": "Morrowglass Archive",
            "bounds": {"x": 10, "y": 20, "width": 500, "height": 400},
        }
        obs: dict = {}
        with (
            mock.patch.object(
                rb.ca,
                "cua_cli",
                return_value=subprocess.CompletedProcess([], 1, "", "socket missing"),
            ),
            mock.patch.object(rb.time, "sleep"),
        ):
            self.assertFalse(rb.place_window(None, win, wait_s=0.0, observed=obs))
        self.assertIn("socket missing", obs["error"])
        msg = cdb_adapter.format_window_missing(
            {"id": "browser", "kind": "browser", "window": win}, None, obs
        )
        self.assertIn("socket missing", msg)

        ok_out = json.dumps(
            {
                "windows": [
                    {
                        "pid": 42,
                        "window_id": 9,
                        "app_name": "chromium",
                        "title": "Morrowglass Archive - Chromium",
                    }
                ]
            }
        )
        calls: list[tuple] = []

        def fake_cli(*args, **kwargs):
            calls.append(args)
            return subprocess.CompletedProcess([], 0, ok_out, "")

        with mock.patch.object(rb.ca, "cua_cli", side_effect=fake_cli):
            self.assertTrue(rb.place_window(None, win, wait_s=0.0, observed=obs))
        self.assertEqual(obs["matched"]["title"], "Morrowglass Archive - Chromium")
        self.assertEqual(calls[1][1], "set_window_frame")

    def test_cdb_browser_launch_check_and_linux_preflight(self) -> None:
        import desktop_runtime as desktop
        import subprocess
        from test_runner_flow import make_ctx

        with tempfile.TemporaryDirectory() as tmp:
            ctx = make_ctx(tmp, offline=True, allow_non_terminal=True)
            tasks = rb.load_tasks(HERE / "probes")
            spec = rb.task_spec(tasks["CDB-G04"])
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            chromium = self._make_exe(bin_dir, "chromium", "Chromium 156.0.3")
            stopped: list[bool] = []
            seen_kinds: list[set[str] | None] = []
            seen_workspaces: list[Path] = []

            class FakeCdb:
                def __init__(self, s, art, seed=None) -> None:
                    self.spec = s
                    self.artifacts = art
                    self.workspace = Path("/should-be-overridden")
                    self.browser = {"path": str(chromium), "version": "Chromium 156.0.3"}

                def reset(self) -> None:
                    seen_workspaces.append(self.workspace)

                def start_apps(
                    self, windows=None, force_accessibility=False, *, only_kinds=None
                ) -> None:
                    seen_kinds.append(only_kinds)
                    windows.last = {"matched": {"title": "Morrowglass Archive - Chromium"}}

                def stop_apps(self) -> None:
                    stopped.append(True)

            with mock.patch.object(rb.cdb_adapter, "CdbTask", FakeCdb):
                name, status, detail = rb.cdb_browser_launch_check(ctx, "CDB-G04", spec, wait_s=0.1)
            self.assertEqual(name, "CDB CDB-G04 browser window")
            self.assertEqual(status, "pass", detail)
            self.assertIn("Morrowglass Archive - Chromium", detail)
            self.assertIn("Chromium 156.0.3", detail)
            self.assertEqual(seen_kinds, [{"service", "web-server", "browser"}])
            self.assertEqual(
                seen_workspaces, [ctx.run_dir / "preflight-browser-CDB-G04" / "workspace"]
            )
            self.assertEqual(stopped, [True])
            self.assertFalse((ctx.run_dir / "preflight-browser-CDB-G04").exists())

            # Failure still cleans up and stops apps.
            class FailingCdb(FakeCdb):
                def start_apps(
                    self, windows=None, force_accessibility=False, *, only_kinds=None
                ) -> None:
                    raise RuntimeError(
                        "window of app browser did not appear (want='Morrowglass Archive'; pid=7 alive)"
                    )

            stopped.clear()
            with mock.patch.object(rb.cdb_adapter, "CdbTask", FailingCdb):
                _, status, detail = rb.cdb_browser_launch_check(ctx, "CDB-G04", spec, wait_s=0.1)
            self.assertEqual(status, "fail")
            self.assertIn("window of app browser did not appear", detail)
            self.assertEqual(stopped, [True])
            self.assertFalse((ctx.run_dir / "preflight-browser-CDB-G04").exists())

            # Preflight resolves `chromium` for CDB-G04's browser prerequisite and runs the window check.
            ctx.tasks = {"CDB-G04": tasks["CDB-G04"]}
            ctx.task_ids = ["CDB-G04"]
            ctx.arm_names = ["cc-cua-driver"]
            ctx.mcp["cc-cua-driver"] = (Path(tmp) / "mcp.json", "cua")
            prereq_cmds: list[list[str]] = []

            def fake_run(cmd, **kwargs):
                prereq_cmds.append(list(cmd))
                if cmd and cmd[0] == str(chromium):
                    return subprocess.CompletedProcess(cmd, 0, "Chromium 156.0.3\n", "")
                if cmd and cmd[0] == "git":
                    return subprocess.CompletedProcess(cmd, 128, "", "")
                return subprocess.CompletedProcess(cmd, 0, "ok\n", "")

            env_patch = {k: v for k, v in os.environ.items() if k != desktop.LINUX_BROWSER_ENV}
            env_patch["PATH"] = str(bin_dir)
            with (
                mock.patch.dict(os.environ, env_patch, clear=True),
                mock.patch.object(desktop, "detect_platform", return_value="linux"),
                mock.patch.object(
                    cdb_adapter,
                    "node_facts",
                    return_value={"path": "/bin/node", "sha256": "0", "version": "v22"},
                ),
                mock.patch.object(rb.rec, "free_gb", return_value=1000),
                mock.patch.object(rb, "check_pins", return_value=[]),
                mock.patch.object(rb, "ensure_agent_daemon"),
                mock.patch.object(rb, "check_daemon", return_value=[]),
                mock.patch.object(desktop, "doctor", return_value=[]),
                mock.patch.object(rb.ca, "cua_health", return_value={"build": {"version": "1.0"}}),
                mock.patch.object(cdb_adapter, "missing_electron_apps", return_value=([], [])),
                mock.patch.object(rb, "registered_bench_copies", return_value=[]),
                mock.patch.object(rb, "capture_subject", contextlib.nullcontext),
                mock.patch.object(
                    rb,
                    "real_capture_check",
                    return_value=("cc-cua-driver real capture", "pass", "ok"),
                ),
                mock.patch.object(rb.subprocess, "run", side_effect=fake_run),
                mock.patch.object(
                    rb,
                    "cdb_browser_launch_check",
                    return_value=(
                        "CDB CDB-G04 browser window",
                        "pass",
                        "title='Morrowglass Archive'",
                    ),
                ) as launch_check,
            ):
                rows = rb.preflight(ctx, with_models=False)
            by_name = {n: (s, d) for n, s, d in rows}
            self.assertEqual(by_name["CDB CDB-G04 prerequisite browser"][0], "pass")
            self.assertIn(str(chromium), by_name["CDB CDB-G04 prerequisite browser"][1])
            self.assertEqual(by_name["CDB CDB-G04 browser window"][0], "pass")
            self.assertIn([str(chromium), "--version"], prereq_cmds)
            launch_check.assert_called_once()

            # When no Linux browser is installed, preflight fails the browser prerequisite and skips the launch check.
            empty_bin = Path(tmp) / "empty-bin"
            empty_bin.mkdir()
            env_empty = dict(env_patch, PATH=str(empty_bin))
            with (
                mock.patch.dict(os.environ, env_empty, clear=True),
                mock.patch.object(desktop, "detect_platform", return_value="linux"),
                mock.patch.object(
                    cdb_adapter,
                    "node_facts",
                    return_value={"path": "/bin/node", "sha256": "0", "version": "v22"},
                ),
                mock.patch.object(rb.rec, "free_gb", return_value=1000),
                mock.patch.object(rb, "check_pins", return_value=[]),
                mock.patch.object(rb, "ensure_agent_daemon"),
                mock.patch.object(rb, "check_daemon", return_value=[]),
                mock.patch.object(desktop, "doctor", return_value=[]),
                mock.patch.object(rb.ca, "cua_health", return_value={"build": {"version": "1.0"}}),
                mock.patch.object(cdb_adapter, "missing_electron_apps", return_value=([], [])),
                mock.patch.object(rb, "registered_bench_copies", return_value=[]),
                mock.patch.object(rb, "capture_subject", contextlib.nullcontext),
                mock.patch.object(
                    rb,
                    "real_capture_check",
                    return_value=("cc-cua-driver real capture", "pass", "ok"),
                ),
                mock.patch.object(rb.subprocess, "run", side_effect=fake_run),
                mock.patch.object(rb, "cdb_browser_launch_check") as skipped_launch,
            ):
                rows_missing = rb.preflight(ctx, with_models=False)
            by_name_missing = {n: (s, d) for n, s, d in rows_missing}
            self.assertEqual(by_name_missing["CDB CDB-G04 prerequisite browser"][0], "fail")
            self.assertIn("CDB_BROWSER_BIN", by_name_missing["CDB CDB-G04 prerequisite browser"][1])
            self.assertEqual(by_name_missing["CDB CDB-G04 browser window"][0], "fail")
            self.assertIn("skipped", by_name_missing["CDB CDB-G04 browser window"][1])
            skipped_launch.assert_not_called()

    def test_run_attempt_records_browser_on_start_apps_failure(self) -> None:
        import desktop_runtime as desktop

        with tempfile.TemporaryDirectory() as tmp:
            args = rb.build_parser().parse_args(
                [
                    "run",
                    "--bench-v2",
                    "--tasks",
                    "CDB-G04",
                    "--arms",
                    "cc-cua-driver",
                    "--runs-dir",
                    tmp,
                    "--run-id",
                    "browser-fail-test",
                    "--ledger",
                    str(Path(tmp) / "ledger.jsonl"),
                    "--phase1-runs",
                    "1",
                    "--phase2-runs",
                    "0",
                    "--no-sentinel",
                    "--no-park-pointer",
                ]
            )
            with (
                mock.patch.object(rb, "claude_version", return_value="test"),
                mock.patch.object(rb, "sw_vers", return_value="test"),
                mock.patch.object(rb, "git_commit", return_value="test"),
            ):
                ctx = rb.make_ctx(args)
            ctx.mcp["cc-cua-driver"] = (Path(tmp) / "mcp.json", "cua")
            entry = rb.core.flat_entries(ctx.blocks())[0]
            expected_browser = {
                "name": "chromium",
                "path": "/usr/bin/chromium",
                "resolved_path": "/usr/bin/chromium",
                "version": "Chromium 156.0",
            }

            class FailingStartCdb:
                def __init__(self, *a, **k) -> None:
                    self.browser = None
                    self.workspace = Path(tmp) / "ws"

                def reset(self) -> None:
                    pass

                def brief(self) -> str:
                    return "brief"

                def start_apps(self, **k) -> None:
                    self.browser = expected_browser
                    raise RuntimeError("window of app browser did not appear (pid=9 alive)")

                def stop_apps(self) -> None:
                    pass

            with (
                mock.patch.object(desktop, "detect_platform", return_value="linux"),
                mock.patch.object(rb.pilot, "hid_idle_seconds", return_value=1000),
                mock.patch.object(rb.pilot, "sweep_processes", return_value=0),
                mock.patch.object(rb, "kill_bench_apps"),
                mock.patch.object(rb, "reset_needs_apps"),
                mock.patch.object(rb, "ensure_agent_daemon"),
                mock.patch.object(rb, "_collect_linux_evidence"),
                mock.patch.object(rb.cdb_adapter, "CdbTask", FailingStartCdb),
            ):
                row = rb.run_attempt(ctx, entry, 1)
            self.assertEqual(row["browser"], expected_browser)
            self.assertEqual(row["infra_failure"], "harness_exception")
            self.assertIn("pid=9 alive", row["infra_message"])


if __name__ == "__main__":
    unittest.main()
