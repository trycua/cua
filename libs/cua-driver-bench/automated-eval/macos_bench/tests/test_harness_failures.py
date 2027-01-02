# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""A failure of the harness is never scored as the agent's, never hides a pass, and never leaves a process
behind that could act on the next trial's desktop (no GUI, no model)."""

from __future__ import annotations

import argparse
import contextlib
import io
import json
import os
import selectors
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.request
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent
for folder in (BENCH / "tools" / "controls", BENCH / "tools", BENCH / "launch", BENCH, HERE):
    sys.path.insert(0, str(folder))
import bench_v2 as v2  # noqa: E402
import claude_driver  # noqa: E402
import codex_native  # noqa: E402
import controls_matrix  # noqa: E402
import desktop_runtime  # noqa: E402
import fixture  # noqa: E402
import hyprland_session as HS  # noqa: E402
import pi_arms  # noqa: E402
import recorder  # noqa: E402
import run_bench as rb  # noqa: E402
import run_pilot  # noqa: E402
import summarize_sentinel  # noqa: E402
import windows_session as WS  # noqa: E402
import xfce_session as XS  # noqa: E402
from test_runner_flow import ENTRY, make_ctx  # noqa: E402

RUN = subprocess.run
PASSING = 'import json, sys; open(sys.argv[sys.argv.index("--result") + 1], "w").write(json.dumps({"passed": True}))'
CRASHING = "raise SystemExit(1)"
TORN = 'import sys; open(sys.argv[sys.argv.index("--result") + 1], "w").write("{")'


class TempDirTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def patch(self, owner, name, **kwargs) -> mock.Mock:
        patcher = mock.patch.object(owner, name, **kwargs)
        self.addCleanup(patcher.stop)
        return patcher.start()


def only_python(command, *args, **kwargs):
    """subprocess.run for evaluators only: no pbcopy, open or pkill on the machine that runs the tests."""
    if command[0] == sys.executable:
        return RUN(command, *args, **kwargs)
    return subprocess.CompletedProcess(command, 0, b"", b"")


class RunBenchTest(TempDirTest):
    ARM = "cx-codex-cu"

    def attempt(self, evaluator: str = PASSING, cdb=None, lab=None, run=only_python, **gui) -> dict:
        probe = self.tmp / "probe"
        probe.mkdir()
        (probe / "evaluate.py").write_text(evaluator)
        ctx = make_ctx(
            str(self.tmp), timeout_s=60, max_turns=3, effort="low", idle_min=0, no_sentinel=True,
            build_dir=str(self.tmp), check_occlusion=False, tell_budget=False, bench_v2=bool(gui),
        )  # fmt: skip
        ctx.recorder = None
        ctx.tasks["MB-01"] = argparse.Namespace(id="MB-01", tags=[], timeout_s=60, probe_dir=probe)
        mcp = self.tmp / "mcp.json"
        server = {"command": "node", "env": {"CUA_REPL_ENABLED_SURFACES": "computer"}}
        mcp.write_text(json.dumps({"mcpServers": {"sky": server}}))
        ctx.mcp[self.ARM] = (mcp, "cua_repl")
        ctx.versions["codex_native"] = {}
        auth = self.tmp / "auth.json"
        auth.write_text("{}")
        environment = {
            "CDB_CODEX_AUTH": "chatgpt",
            "CDB_CODEX_AUTH_FILE": str(auth),
            "DISPLAY": os.environ.get("DISPLAY") or ":99",
        }
        env = mock.patch.dict(os.environ, environment)
        env.start()
        self.addCleanup(env.stop)
        paths = {"state": self.tmp / "state.json", "events": self.tmp / "events.jsonl"}
        self.patch(rb.desktop, "capture_screenshot")
        self.patch(
            rb,
            "task_spec",
            return_value={"kind": "cdb", "pack_task": "shared/web-01"} if cdb else {},
        )
        self.patch(rb.cdb_adapter, "CdbTask", return_value=cdb)
        self.kill_apps = self.patch(rb, "kill_bench_apps")
        self.patch(rb, "reset_needs_apps")
        self.patch(rb.subprocess, "run", side_effect=run)
        self.patch(rb.pilot, "hid_idle_seconds", return_value=1000)
        self.sweep = self.patch(rb.pilot, "sweep_processes", return_value=0)
        self.patch(rb.pilot, "prepare_probe", return_value=("BRIEF", paths))
        self.patch(rb.pilot, "launch_lab", return_value=lab)
        self.patch(rb.claude_driver, "kill_group")
        self.patch(rb.ca, "prepare_cwd", return_value=self.tmp)
        self.patch(rb, "apps_running", return_value={})
        self.patch(rb, "FrontWatcher", return_value=mock.Mock(seen=set(), side=set()))
        sentinel = self.patch(rb.pilot, "Sentinel").return_value
        sentinel.enabled = False
        sentinel.summary.return_value = {}
        self.patch(rb.pilot, "IdleSampler")
        if gui:
            guard = self.patch(rb.v2, "GuiOnlyGuard").return_value
            guard.summary.return_value = {
                "violation": True, "stopped_trial": True, "violations": [], "frontmost_seen": [],
            }  # fmt: skip
        self.patch(rb.cxn, "run_codex", side_effect=self.agent_done)
        with contextlib.redirect_stderr(io.StringIO()):
            return rb.run_attempt(ctx, {**ENTRY, "arm": self.ARM}, 1)

    @staticmethod
    def agent_done(*args, **kwargs) -> dict:
        stream = args[7]
        events = [{"type": "system", "subtype": "init"}, {"type": "result", "result": "DONE"}]
        stream.write_text("".join(json.dumps(event) + "\n" for event in events))
        return {"returncode": 0, "result_seen": True, "wall_s": 0}

    def cdb(self, **kwargs) -> mock.Mock:
        workspace = self.tmp / "workspace"
        workspace.mkdir()
        task = mock.Mock(workspace=workspace, browser=None, log=[], **kwargs)
        task.brief.return_value = "BRIEF"
        task.health_check.return_value = []
        task.evaluate.return_value = {"passed": True, "score": 1.0}
        return task

    def test_a_working_evaluator_is_scored(self) -> None:
        row = self.attempt()
        self.assertTrue(row["passed"])
        self.assertFalse(row["excluded"])

    def test_the_row_says_when_the_weekly_window_resets(self) -> None:
        quota = {"seven_day": 0.96, "seven_day_resets_at": 1791257400.0}
        self.patch(rb, "merge_quota", return_value=quota)
        row = self.attempt()
        self.assertEqual(row["quota_seven_day_after"], 0.96)
        self.assertEqual(row["quota_seven_day_resets_at"], 1791257400.0)

    def test_evaluator_that_crashes_is_run_again_not_scored(self) -> None:
        row = self.attempt(CRASHING)
        self.assertTrue(row["excluded"])
        self.assertEqual(row["infra_failure"], "harness_evaluator")

    def test_torn_evaluator_result_is_run_again_not_scored(self) -> None:
        self.assertTrue(self.attempt(TORN)["excluded"])

    def test_task_checker_that_raises_is_run_again_not_scored(self) -> None:
        task = self.cdb()
        task.evaluate.side_effect = OSError("sudo is gone")
        row = self.attempt(cdb=task)
        self.assertTrue(row["excluded"])
        self.assertIn("sudo is gone", row["infra_message"])

    def test_a_trial_stopped_for_a_violation_stays_final(self) -> None:
        row = self.attempt(CRASHING, violation=True)
        self.assertEqual(row["status"], "gui_only_violation")
        self.assertFalse(row["excluded"])

    def test_failed_snapshot_keeps_the_pass(self) -> None:
        def slow_tar(command, *args, **kwargs):
            if command[0] == "tar":
                raise subprocess.TimeoutExpired(command, 120)
            return only_python(command, *args, **kwargs)

        row = self.attempt(cdb=self.cdb(), run=slow_tar)
        self.assertTrue(row["passed"])
        self.assertIn("TimeoutExpired", row["snapshot_error"])

    def test_every_cleanup_step_runs(self) -> None:
        lab = mock.Mock(pid=4242)
        lab.wait.side_effect = subprocess.TimeoutExpired("lab", 5)
        row = self.attempt(lab=lab)
        self.assertTrue(row["passed"])
        self.assertEqual(len(row["cleanup_errors"]), 1)
        self.sweep.assert_called()
        self.assertEqual(self.kill_apps.call_count, 2)  # before and after the trial


class WindowsSessionTest(TempDirTest):
    def test_failed_snapshot_keeps_the_pass(self) -> None:
        task = mock.Mock(workspace=self.tmp, log=[])
        task.brief.return_value = "BRIEF"
        task.health_check.return_value = []
        task.evaluate.return_value = {"passed": True, "score": 1.0}
        task.snapshot_workspace.side_effect = OSError("disk full")
        desktop = mock.Mock()
        desktop.cursor.return_value = v2.PARK_POINT
        desktop.processes.return_value = []
        guard = mock.Mock()
        guard.scan_events.return_value = ([], [])
        guard.FrontWatch.return_value.seen = set()
        modules = {
            "guard": guard,
            "winenv": desktop,
            "cdb": mock.Mock(CdbTask=mock.Mock(return_value=task)),
        }
        lines = [{"ev": "ready", "hwnd": 1}, {"ev": "armed"}, {"ev": "disarmed"}]
        self.patch(WS, "wait_for", return_value=True)
        self.patch(WS, "named_python", return_value=Path(sys.executable))
        self.patch(WS, "sentinel_lines", return_value=lines)
        self.patch(WS.summarize_sentinel, "summarize", return_value={})
        self.patch(WS.time, "sleep")
        ended = mock.Mock(pid=4242, returncode=0)
        ended.poll.return_value = 0
        self.patch(WS.subprocess, "Popen", return_value=ended)
        args = argparse.Namespace(
            task="CDB-G02", run_index=0, condition="background", out=self.tmp, label="",
            timeout=30.0, enforce=True, tool_exe=[],
        )  # fmt: skip
        with mock.patch.dict(sys.modules, modules):
            row = WS.run(args, ["agent"])
        self.assertTrue(row["passed"])
        self.assertIn("disk full", row["snapshot_error"])


class RunPilotTest(TempDirTest):
    def trial(self, evaluator: str, stop=None) -> dict:
        probe = self.tmp / "probe"
        probe.mkdir()
        (probe / "evaluate.py").write_text(evaluator)
        task = run_pilot.Task("P", "probe", 60, [], probe_dir=probe)
        args = argparse.Namespace(
            idle_min=0, max_idle_wait_h=0, model="m", effort="high", no_sentinel=True, no_agent=True
        )
        self.patch(run_pilot, "wait_for_idle", return_value=1000)
        sentinel = self.patch(run_pilot, "Sentinel").return_value
        sentinel.enabled = False
        sentinel.summary.return_value = {}
        sentinel.stop.side_effect = stop
        self.killed = self.patch(run_pilot, "kill_group")
        self.patch(run_pilot, "sweep_processes")
        self.patch(run_pilot.time, "sleep")
        paths = {"state": self.tmp / "state.json", "events": self.tmp / "events.jsonl"}
        self.patch(run_pilot, "prepare_probe", return_value=("BRIEF", paths))
        self.patch(run_pilot, "launch_lab", return_value=mock.Mock(pid=4242))
        with contextlib.redirect_stderr(io.StringIO()):
            return run_pilot.run_trial(args, None, task, "cua-driver-mcp", 1, 0, self.tmp, self.tmp)

    def test_evaluator_that_crashes_is_run_again_not_scored(self) -> None:
        row = self.trial(CRASHING)
        self.assertEqual(row["status"], "infra_error")
        self.assertTrue(row["excluded"])

    def test_sentinel_that_does_not_stop_leaves_no_task_app(self) -> None:
        row = self.trial(PASSING, stop=subprocess.TimeoutExpired("sentinel", 5))
        self.assertTrue(row["passed"])
        self.killed.assert_called_once_with(4242)

    def test_driver_daemon_is_stopped_when_the_preflight_raises(self) -> None:
        import mcp_preflight

        task = run_pilot.Task("P", "bench", 60, [])
        argv = [
            "run_pilot.py", "--out", str(self.tmp), "--arms", "cua-driver-mcp", "--tasks", "P",
            "--cua-app", str(self.tmp), "--cua-skills", str(self.tmp),
            "--cua-socket", str(self.tmp / "s"),
        ]  # fmt: skip
        self.patch(run_pilot, "load_tasks", return_value={"P": task})
        self.patch(run_pilot.arms, "use_cua_release")
        self.patch(run_pilot.arms, "preflight_arm", return_value=[])
        self.patch(run_pilot.desktop, "start_driver", return_value=mock.Mock(pid=4242))
        self.patch(mcp_preflight, "live_check", side_effect=OSError("no server"))
        killed = self.patch(run_pilot, "kill_group")
        with mock.patch.object(sys, "argv", argv), self.assertRaises(OSError):
            run_pilot.main()
        killed.assert_called_once_with(4242)


class PilotResumeTest(TempDirTest):
    """Running the same command again finishes what an interrupted run left."""

    def setUp(self) -> None:
        super().setUp()
        import mcp_preflight

        self.results = self.tmp / "results.jsonl"
        self.attempts: list[int] = []
        self.args = argparse.Namespace(
            out=self.tmp, arms=["cua-driver-mcp"], budget_usd=30.0, no_agent=False, build_dir=None,
            idle_min=0, max_idle_wait_h=0, model="m", effort="high", no_sentinel=True,
        )  # fmt: skip
        self.patch(mcp_preflight, "live_check", return_value=(True, ""))
        self.patch(run_pilot, "environment_manifest", return_value={})
        self.patch(run_pilot, "_load_compare")

    def schedule(self) -> int:
        entry = {"arm": "cua-driver-mcp", "task": "P", "run_index": 1, "order_index": 0}
        tasks = {"P": run_pilot.Task("P", "bench", 60, [])}
        with contextlib.redirect_stderr(io.StringIO()), contextlib.redirect_stdout(io.StringIO()):
            return run_pilot.run_schedule(self.args, tasks, [entry])

    def play(self, *outcomes: str) -> None:
        """Replace the trials with these outcomes: a status, or "interrupt"."""
        script = iter(outcomes)

        def trial(_args, _compare, task, arm, run_index, order_index, *_rest) -> dict:
            self.attempts.append(order_index)
            status = next(script)
            if status == "interrupt":
                raise KeyboardInterrupt("STOP file")
            return self.row(status, order_index)

        self.patch(run_pilot, "run_trial", side_effect=trial)

    def row(self, status: str, order_index: int = 0) -> dict:
        return {
            "trial_id": f"{order_index:03d}", "arm": "cua-driver-mcp", "task": "P", "run_index": 1,
            "status": status, "excluded": status == "infra_error", "passed": False, "wall_s": 1,
            "steps": 1, "est_cost_usd": 0.5,
        }  # fmt: skip

    def statuses(self) -> list[tuple[str, int]]:
        rows = [json.loads(line) for line in self.results.read_text().splitlines()]
        return [(row["status"], row.get("attempt", 1)) for row in rows]

    def test_a_trial_interrupted_before_its_row_runs_again(self) -> None:
        idle = self.patch(run_pilot, "wait_for_idle", return_value=None)  # the STOP file
        self.assertEqual(self.schedule(), 0)
        self.assertEqual(self.schedule(), 0)
        self.assertEqual(idle.call_count, 2)
        self.assertFalse(self.results.exists())

    def test_an_interrupted_retry_is_the_only_attempt_repeated(self) -> None:
        self.play("infra_error", "interrupt", "completed")
        self.schedule()
        self.assertEqual(self.statuses(), [("infra_error", 1)])
        self.schedule()
        self.schedule()
        self.assertEqual(self.attempts, [0, 1000, 1000])
        self.assertEqual(self.statuses(), [("infra_error", 1), ("completed", 2)])

    def test_a_row_cut_short_by_a_crash_is_run_again(self) -> None:
        self.results.write_text(json.dumps(self.row("completed"))[:40])
        self.play("completed")
        self.schedule()
        self.assertEqual(self.statuses(), [("completed", 1)])

    def test_a_second_runner_leaves_the_directory_alone(self) -> None:
        self.play("completed")
        held = run_pilot.core.lock_run(self.tmp)
        self.addCleanup(held.close)
        self.assertEqual(self.schedule(), 2)
        self.assertEqual(self.attempts, [])

    def test_launching_apps_leaves_no_log_file_open(self) -> None:
        compare = mock.Mock()
        compare.expand_placeholders.side_effect = lambda raw, _variables: raw
        compare._resolve_executable.side_effect = lambda command: command
        logs = []

        def popen(*_args, stdout, **_kwargs) -> mock.Mock:
            logs.append(stdout)
            self.assertFalse(stdout.closed)
            return mock.Mock(pid=4242, poll=mock.Mock(return_value=None))

        self.patch(run_pilot.subprocess, "Popen", side_effect=popen)
        self.patch(run_pilot.desktop, "record_or_reap")
        self.patch(run_pilot.time, "sleep")
        run_pilot.launch_apps(
            compare, {"apps": [{"id": "a", "command": ["a"]}]}, {"bundle": "/"}, {}, self.tmp
        )
        self.assertEqual([log.closed for log in logs], [True])


class FixtureServerTest(TempDirTest):
    def _read_port(
        self, server: subprocess.Popen[bytes], stderr_log: Path, limit: float = 10.0
    ) -> int:
        assert server.stdout is not None
        fd = server.stdout.fileno()
        buf = bytearray()
        deadline = time.monotonic() + limit
        with selectors.DefaultSelector() as selector:
            selector.register(fd, selectors.EVENT_READ)
            while b"\n" not in buf:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    stderr = stderr_log.read_text(errors="replace").strip()
                    self.fail(
                        f"fixture_server did not report a port within {limit}s "
                        f"(rc={server.poll()}, stdout={bytes(buf)!r}, stderr={stderr!r})"
                    )
                if selector.select(min(remaining, 0.25)):
                    chunk = os.read(fd, 64)
                    if not chunk:
                        try:
                            rc: int | None = server.wait(timeout=2)
                        except subprocess.TimeoutExpired:
                            rc = server.poll()
                        stderr = stderr_log.read_text(errors="replace").strip()
                        self.fail(
                            f"fixture_server exited before reporting a port "
                            f"(rc={rc}, stdout={bytes(buf)!r}, stderr={stderr!r})"
                        )
                    buf.extend(chunk)
        line = buf.split(b"\n", 1)[0].decode().strip()
        try:
            return int(line)
        except ValueError:
            stderr = stderr_log.read_text(errors="replace").strip()
            self.fail(f"fixture_server reported invalid port {line!r} (stderr={stderr!r})")

    def test_server_bind_skips_reverse_dns(self) -> None:
        import fixture_server

        with (
            mock.patch.object(socket, "getfqdn", side_effect=AssertionError("called getfqdn")),
            mock.patch.object(
                socket, "gethostbyaddr", side_effect=AssertionError("called gethostbyaddr")
            ),
            fixture_server.FixtureServer(("127.0.0.1", 0), fixture_server.H) as server,
        ):
            self.assertGreater(server.server_port, 0)
            self.assertEqual(server.server_name, "127.0.0.1")

    def test_an_idle_browser_connection_does_not_block_the_page(self) -> None:
        state = self.tmp / "state.json"
        stderr_log = self.tmp / "fixture_server.stderr"
        with stderr_log.open("wb") as stderr_file:
            server = subprocess.Popen(
                [
                    sys.executable,
                    str(BENCH / "tools" / "controls" / "fixture_server.py"),
                    "0",
                    str(state),
                ],
                stdout=subprocess.PIPE,
                stderr=stderr_file,
            )
        assert server.stdout is not None
        self.addCleanup(server.stdout.close)
        self.addCleanup(server.wait)
        self.addCleanup(server.kill)

        port = self._read_port(server, stderr_log)
        try:
            idle = socket.create_connection(("127.0.0.1", port), timeout=3)
        except OSError as exc:
            stderr = stderr_log.read_text(errors="replace").strip()
            self.fail(
                f"could not connect to fixture_server on port {port} "
                f"(rc={server.poll()}, stderr={stderr!r}): {exc}"
            )
        self.addCleanup(idle.close)
        url = f"http://127.0.0.1:{port}/set?customer_name=Ada"
        with urllib.request.urlopen(url, timeout=3) as response:
            self.assertEqual(response.read(), b"ok")
        self.assertEqual(json.loads(state.read_text())["fields"]["customer_name"], "Ada")


def alive(pid: int) -> bool:
    """Running, not just waiting to be reaped."""
    state = RUN(["ps", "-o", "stat=", "-p", str(pid)], capture_output=True, text=True).stdout
    return bool(state.strip()) and not state.strip().startswith("Z")


def wait_until(predicate, limit: float = 10.0) -> bool:
    end = time.monotonic() + limit
    while time.monotonic() < end:
        if predicate():
            return True
        time.sleep(0.05)
    return predicate()


class Interrupted:
    """An abort event whose check raises, as the runner's signal handler does in the middle of a wait."""

    def __init__(self, ready: Path) -> None:
        self.ready = ready

    def is_set(self) -> bool:
        if self.ready.exists():
            raise KeyboardInterrupt("SIGTERM")
        return False


class AgentProcessTest(TempDirTest):
    def setUp(self) -> None:
        super().setUp()
        self.pid_file = self.tmp / "agent.pid"
        self.agent = [
            sys.executable,
            "-c",
            "import os, sys, time\n"
            f"open({str(self.pid_file)!r} + '.tmp', 'w').write(str(os.getpid()))\n"
            f"os.rename({str(self.pid_file)!r} + '.tmp', {str(self.pid_file)!r})\n"
            "time.sleep(20)",
        ]
        self.files = [self.tmp / name for name in ("raw", "stream", "stderr", "elicitations")]

    def assert_agent_stopped(self) -> None:
        pid = int(self.pid_file.read_text())
        self.assertTrue(wait_until(lambda: not alive(pid), 2), "the agent is still running")

    def test_interrupted_claude_is_stopped(self) -> None:
        raw, stream, stderr, elicitations = self.files
        self.patch(claude_driver.ca, "open_token_fd", return_value=None)
        with self.assertRaises(KeyboardInterrupt):
            claude_driver.run_claude(
                self.agent, dict(os.environ), self.tmp, "p", set(), 30, stream, stderr, elicitations,
                abort=Interrupted(self.pid_file),
            )  # fmt: skip
        self.assert_agent_stopped()

    def test_interrupted_pi_is_stopped(self) -> None:
        raw, stream, stderr, _ = self.files
        with self.assertRaises(KeyboardInterrupt):
            pi_arms.run_pi(
                self.agent, dict(os.environ), self.tmp, "p", 30, 5, raw, stream, stderr,
                abort=Interrupted(self.pid_file),
            )  # fmt: skip
        self.assert_agent_stopped()

    def test_interrupted_codex_is_stopped(self) -> None:
        raw, stream, stderr, elicitations = self.files
        server = (
            "import json, sys\n"
            "for line in sys.stdin:\n"
            "    message = json.loads(line)\n"
            "    if 'id' in message:\n"
            "        print(json.dumps({'id': message['id'], 'result': {}}), flush=True)\n"
        )
        self.agent[2] = self.agent[2].replace("time.sleep(20)", server)
        with self.assertRaises(KeyboardInterrupt):
            codex_native.run_codex(
                self.agent, dict(os.environ), self.tmp, "p", 30, 5, raw, stream, stderr,
                elicitation_path=elicitations, abort=Interrupted(self.pid_file),
            )  # fmt: skip
        self.assert_agent_stopped()

    def test_interrupted_pilot_agent_is_stopped(self) -> None:
        self.patch(run_pilot.arms, "render_home", return_value=dict(os.environ))
        self.patch(run_pilot.arms, "codex_argv", return_value=self.agent)

        def interrupt(_seconds: float) -> None:
            if wait_until(self.pid_file.exists):
                raise KeyboardInterrupt("SIGTERM")

        clock = mock.Mock(wraps=time, sleep=interrupt)
        with mock.patch.object(run_pilot, "time", clock), self.assertRaises(KeyboardInterrupt):
            run_pilot.run_agent("a", "p", self.tmp, self.tmp, 30, "m", "high")
        self.assert_agent_stopped()


class LeftoverChildTest(TempDirTest):
    """A tool server that ignores SIGTERM and outlives the agent that started it."""

    def start_agent(self) -> tuple[subprocess.Popen, int]:
        pid_file = self.tmp / "child.pid"
        child = (
            "import os, signal, time\n"
            "signal.signal(signal.SIGTERM, signal.SIG_IGN)\n"
            f"open({str(pid_file)!r} + '.tmp', 'w').write(str(os.getpid()))\n"
            f"os.rename({str(pid_file)!r} + '.tmp', {str(pid_file)!r})\n"
            "time.sleep(20)"
        )
        agent = (
            f"import os, subprocess, sys, time\nsubprocess.Popen([sys.executable, '-c', {child!r}])\n"
            f"while not os.path.exists({str(pid_file)!r}): time.sleep(0.02)"
        )
        proc = subprocess.Popen([sys.executable, "-c", agent], start_new_session=True)
        self.assertTrue(wait_until(pid_file.exists))
        pid = int(pid_file.read_text())
        self.addCleanup(self.end, pid)
        return proc, pid

    @staticmethod
    def end(pid: int) -> None:
        if alive(pid):
            os.kill(pid, signal.SIGKILL)

    def test_kill_group_ends_children_of_an_agent_that_exited(self) -> None:
        proc, child = self.start_agent()
        proc.wait(timeout=10)
        HS.kill_group(proc)
        self.assertTrue(wait_until(lambda: not alive(child), 2))

    def test_xfce_agent_leaves_nothing_running_for_the_evaluation(self) -> None:
        proc, child = self.start_agent()
        guard = SimpleNamespace(
            FrontWatch=lambda: SimpleNamespace(sample=lambda _name: None),
            process_rows=lambda: [],
            descendants=lambda *_a: set(),
            new_side_doors=lambda *_a: [],
        )
        with mock.patch.object(XS, "X", SimpleNamespace(active_class=lambda: "")):
            XS.guard_loop(guard, proc, time.monotonic(), 15, True, set())
        self.assertTrue(wait_until(lambda: not alive(child), 2))

    def test_group_stoppers_refuse_invalid_and_self_pgids(self) -> None:
        self_pgid = os.getpgrp()
        with mock.patch.object(os, "killpg") as killpg:
            for pid in (-1, 0, 1, self_pgid):
                with self.subTest(fn="stop_group", pid=pid):
                    killpg.reset_mock()
                    desktop_runtime.stop_group(pid)
                    killpg.assert_not_called()
            for pid in (None, -1, 0, 1, self_pgid):
                with self.subTest(fn="kill_group", pid=pid):
                    killpg.reset_mock()
                    HS.kill_group(mock.Mock(pid=pid))
                    killpg.assert_not_called()


SERVER = r"""
import json, os, sys
if "--help" in sys.argv:
    print(os.environ.get("HELP", ""))
    sys.exit(0)
open(os.environ["ARGS"], "a").write(" ".join(sys.argv[1:]) + "\n")
open(os.environ["PIDS"], "a").write(f"{os.getpid()}\n")
for line in sys.stdin:
    message = json.loads(line)
    if message.get("method") == "initialize":
        for noise in json.loads(os.environ["NOISE"]):
            print(noise, flush=True)
        print(json.dumps({"id": message["id"], "result": {}}), flush=True)
    elif message.get("method") == "tools/call":
        print(json.dumps({"id": message["id"], "error": {"message": "refused"}}), flush=True)
"""


class RecorderClientTest(TempDirTest):
    def setUp(self) -> None:
        super().setUp()
        self.pids = self.tmp / "pids"
        self.recorder = self.recorder_with([])

    def recorder_with(self, noise: list[str], usage: str = "") -> recorder.CuaRecorder:
        binary = self.tmp / "cua-driver"
        (self.tmp / "server.py").write_text(SERVER)
        binary.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{self.tmp / "server.py"}" "$@"\n')
        binary.chmod(0o755)
        env = {
            **os.environ,
            "PIDS": str(self.pids),
            "ARGS": str(self.tmp / "args"),
            "NOISE": json.dumps(noise),
            "HELP": usage,
        }
        return recorder.CuaRecorder(binary, "socket", env)

    def test_interrupted_connect_leaves_no_client_behind(self) -> None:
        def interrupt(*_args, **_kwargs):
            wait_until(lambda: self.pids.exists() and self.pids.read_text().endswith("\n"))
            raise KeyboardInterrupt("SIGTERM")

        self.patch(recorder.McpStdioClient, "request", side_effect=interrupt)
        with self.assertRaises(KeyboardInterrupt):
            self.recorder.start(self.tmp / "out")
        self.assertFalse(alive(int(self.pids.read_text())))

    def test_answers_without_a_usable_id_do_not_stop_the_reader(self) -> None:
        for noise in ("[]", '{"id": null, "error": {}}', '{"id": "x", "result": {}}'):
            with self.subTest(noise):
                client = self.recorder_with([noise])
                self.assertFalse(client.start(self.tmp / "out"))
                client.close()
                self.assertIn("refused", client.last_error)

    def test_desktop_is_requested_only_from_a_driver_that_offers_it(self) -> None:
        for usage, flags in (("--desktop", "--desktop "), ("--socket <PATH>", "")):
            with self.subTest(usage):
                (self.tmp / "args").unlink(missing_ok=True)
                client = self.recorder_with([], usage)
                client.start(self.tmp / "out")
                client.close()
                self.assertEqual(
                    (self.tmp / "args").read_text(), f"mcp {flags}--socket socket\n"
                )

    def test_failed_recordings_leave_no_client_behind(self) -> None:
        for n in range(3):
            self.assertFalse(self.recorder.start(self.tmp / str(n)))
            self.assertIn("refused", self.recorder.last_error)
        self.recorder.close()
        pids = [int(pid) for pid in self.pids.read_text().split()]
        self.assertEqual(len(pids), 3)
        self.assertTrue(wait_until(lambda: not any(map(alive, pids)), 5))


class SentinelDeathTest(TempDirTest):
    def disturbance(self, disarmed: bool) -> dict:
        log = self.tmp / "sentinel.jsonl"
        lines = [{"ev": "armed", "t": 0}, *({"ev": "s", "t": 50 * i} for i in range(1, 30))]
        if disarmed:
            lines.append({"ev": "disarmed", "t": 1500})
        log.write_text("".join(json.dumps(line) + "\n" for line in lines))
        return summarize_sentinel.summarize(str(log))

    def test_sentinel_that_died_mid_trial_is_not_a_clean_trial(self) -> None:
        score = v2.background_score(self.disturbance(disarmed=False), True)
        self.assertFalse(score["measured"])
        self.assertFalse(score["clean"])

    def test_disarmed_sentinel_is_measured(self) -> None:
        self.assertTrue(v2.background_score(self.disturbance(disarmed=True), True)["clean"])


class ToolExitTest(TempDirTest):
    def matrix(self, variant: str, passed: bool, broken: tuple[str, ...] = ()) -> int:
        run = self.tmp / variant
        run.mkdir()
        criteria = {name: name not in broken for name in controls_matrix.CRITERIA}
        row = {"trial_id": "t", "passed": passed, "multiplayer": {"criteria": criteria}}
        (run / "results.jsonl").write_text(json.dumps(row) + "\n")
        argv = ["controls_matrix.py", str(run)]
        with (
            mock.patch.object(sys, "argv", argv),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            return controls_matrix.main()

    def test_controls_matrix_fails_on_a_missed_disturbance(self) -> None:
        self.assertEqual(self.matrix("D-pointer", False), 1)

    def test_controls_matrix_fails_when_the_clean_control_did_nothing(self) -> None:
        self.assertEqual(self.matrix("C-clean", False), 1)

    def test_controls_matrix_accepts_controls_that_hold(self) -> None:
        self.assertEqual(self.matrix("D-dialog", False, ("dialog",)), 0)
        self.assertEqual(self.matrix("C-clean", True), 0)
        self.assertEqual(self.matrix("N-noop", False), 0)

    def validate(self, **checks: bool) -> int:
        with mock.patch.dict(sys.modules):
            sys.modules.pop("validate", None)
            import validate
        result = {"noop_ok": True, "reset_clean": True, "oracle_ok": True, "wrong_ok": True}
        argv = ["validate.py", "--tasks", "MB-01", "--out", str(self.tmp)]
        with (
            mock.patch.object(validate, "ROOT", self.tmp),
            mock.patch.object(validate, "run_task", return_value={**result, **checks}),
            mock.patch.object(sys, "argv", argv),
            contextlib.redirect_stdout(io.StringIO()),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            return validate.main()

    def test_validate_fails_when_a_check_fails(self) -> None:
        self.assertEqual(self.validate(), 0)
        for check in ("noop_ok", "reset_clean", "oracle_ok", "wrong_ok"):
            with self.subTest(check):
                self.assertEqual(self.validate(**{check: False}), 1)

    def test_fixture_never_reports_an_earlier_result(self) -> None:
        probe = self.tmp / "MB-01"
        probe.mkdir()
        (probe / "evaluate.py").write_text(CRASHING)
        (self.tmp / "evaluator-result.json").write_text('{"passed": true}')
        with mock.patch.object(fixture, "PROBES", self.tmp), self.assertRaises(RuntimeError):
            fixture.check("MB-01", 1, self.tmp)


if __name__ == "__main__":
    unittest.main()
