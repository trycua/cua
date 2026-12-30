# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""The harness reads every event, never scores an old result, and survives torn files (no GUI, no model)."""

from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from argparse import Namespace
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent
for folder in (BENCH / "tools", BENCH / "launch", BENCH):
    sys.path.insert(0, str(folder))
import claude_events  # noqa: E402
import codex_events  # noqa: E402
import fixture  # noqa: E402
import hyprland_session as HS  # noqa: E402
import install_cua_driver as installer  # noqa: E402
import mcp_preflight  # noqa: E402
import posthoc_calls  # noqa: E402
import run_bench  # noqa: E402
import watch_bench  # noqa: E402

SEPARATORS = "a\u2028b\u2029c\u0085d"


class TempDirTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)


class UnicodeSeparatorTest(TempDirTest):
    """JSON strings may hold U+2028, U+2029 and U+0085: an event with one is still one line."""

    def setUp(self) -> None:
        super().setUp()
        self.event = {"type": "result", "result": SEPARATORS}
        self.stream = self.tmp / "stream.tsv"
        self.stream.write_text("1.0\t" + json.dumps(self.event, ensure_ascii=False) + "\n", "utf-8")

    def test_stream_readers_keep_the_event(self) -> None:
        self.assertEqual(claude_events.read_events(self.stream), [{**self.event, "_ms": 1.0}])
        self.assertEqual(codex_events.read_events(self.stream), [(1.0, self.event)])
        self.assertEqual(posthoc_calls.events(self.stream), [self.event])

    def test_stripping_bulk_keeps_one_line_per_event(self) -> None:
        run_bench.strip_stream_file(self.stream)
        self.assertEqual(self.stream.read_bytes().count(b"\n"), 1)
        self.assertEqual(claude_events.read_events(self.stream), [{**self.event, "_ms": 1.0}])

    def test_codex_usage_is_found(self) -> None:
        info = {"total_token_usage": {"input_tokens": 7}, "note": SEPARATORS}
        rollout = self.tmp / "sessions" / "rollout-1.jsonl"
        rollout.parent.mkdir()
        rollout.write_text(
            json.dumps({"payload": {"type": "token_count", "info": info}}, ensure_ascii=False),
            "utf-8",
        )
        self.assertEqual((codex_events.rollout_usage(self.tmp) or {}).get("input"), 7)


class LauncherResultTest(TempDirTest):
    def run_trial(self) -> dict:
        """One Hyprland trial with a fake desktop, whose BenchLab leaves no state to evaluate."""
        monitor = {"width": 1920, "height": 1080}
        window = {"address": "0x1", "class": "sentinel"}
        hypr = SimpleNamespace(
            query=lambda _what: [monitor],
            by_pid=lambda _pid: [window],
            place=lambda *_a: None,
            focus=lambda *_a: None,
            active_window=lambda: window,
            clients=lambda: [window],
        )
        self.scanned: list = []
        guard = SimpleNamespace(
            process_rows=lambda: [],
            descendants=lambda *_a: set(),
            new_side_doors=lambda *_a: [],
            FrontWatch=lambda: SimpleNamespace(sample=lambda _name: None, seen=set()),
            scan_events=lambda events: (self.scanned.extend(events), ([], []))[1],
        )
        popen = subprocess.Popen

        def start(argv, **kwargs):
            """Only the agent is real."""
            idle = [sys.executable, "-c", "pass"]
            return popen(argv if argv[0] == "true" else idle, **kwargs)

        lines = [{"ev": "ready", "address": "0x1"}, {"ev": "armed"}, {"ev": "disarmed"}]
        args = Namespace(
            task="MB-09", run_index=0, condition="background", out=self.tmp, label="",
            timeout=30.0, enforce=True, tool_exe=[],
        )  # fmt: skip
        with (
            mock.patch.object(
                HS, "hyprland_module", side_effect=lambda n: {"guard": guard, "hypr": hypr}[n]
            ),
            mock.patch.object(HS, "apply_rules"),
            mock.patch.object(HS, "park_pointer", return_value={"ok": True}),
            mock.patch.object(HS, "wait_for", return_value=True),
            mock.patch.object(HS, "sentinel_lines", return_value=lines),
            mock.patch.object(HS.summarize_sentinel, "summarize", return_value={}),
            mock.patch.object(HS.time, "sleep"),
            mock.patch.object(HS.subprocess, "Popen", side_effect=start),
        ):
            return HS.run(args, ["true"])

    def test_result_of_an_earlier_trial_is_never_scored(self) -> None:
        (self.tmp / "result.json").write_text(json.dumps({"passed": True, "score": 1.0}))
        with mock.patch.object(HS, "BENCH", self.tmp):  # its evaluator does not start
            row = self.run_trial_with_task()
        self.assertFalse(row["passed"])
        self.assertEqual(row["harness_error"], "evaluate: evaluator_no_result")

    def run_trial_with_task(self) -> dict:
        task = self.tmp / "probes" / "MB-09"
        shutil.copytree(BENCH / "probes" / "MB-09", task)
        (task / "evaluate.py").write_text("raise SystemExit(1)")
        return self.run_trial()

    def test_transcript_with_a_unicode_separator_is_scanned(self) -> None:
        event = {"type": "assistant", "text": SEPARATORS}
        (self.tmp / "agent-transcript.jsonl").write_text(
            json.dumps(event, ensure_ascii=False) + "\n", "utf-8"
        )
        self.run_trial()
        self.assertEqual(self.scanned, [event])


class WatchTest(TempDirTest):
    def test_rows_without_a_cost_and_a_torn_last_row(self) -> None:
        row = {"trial_id": "t1", "attempt": 1, "status": "ok", "passed": True, "wall_s": 3}
        (self.tmp / "results.jsonl").write_text(
            json.dumps({**row, "cost_usd": None})
            + "\n"
            + json.dumps({**row, "trial_id": "t2", "cost_usd": 0.5})
            + '\n{"trial_id": "t3'
        )
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            watch_bench.show(self.tmp)
        self.assertIn("t1 a1 ok passed=True wall=3s turns=None - ", out.getvalue())
        self.assertIn("$0.500", out.getvalue())
        self.assertIn("2 rows, 2 passed", out.getvalue())


class InstallTest(TempDirTest):
    def response(self, body: bytes, length: int, error: Exception | None = None):
        reads = [body, error or b""]

        def read(_size=-1):
            item = reads.pop(0) if reads else b""
            if isinstance(item, Exception):
                raise item
            return item

        response = mock.MagicMock(read=read, headers={"Content-Length": str(length)})
        response.__enter__.return_value = response
        return response

    def test_interrupted_download_is_done_again(self) -> None:
        dest = self.tmp / "driver.tar.gz"
        answers = [
            self.response(b"par", 5, ConnectionResetError("reset")),
            self.response(b"par", 5),
            self.response(b"whole", 5),
        ]
        with (
            mock.patch.object(installer.urllib.request, "urlopen", side_effect=answers),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            for _ in range(2):
                with self.assertRaises((OSError, SystemExit)):
                    installer.fetch("driver.tar.gz", dest)
                self.assertFalse(dest.exists())
            installer.fetch("driver.tar.gz", dest)
        self.assertEqual(dest.read_bytes(), b"whole")

    def test_archive_cannot_write_outside_the_directory(self) -> None:
        dest = self.tmp / "ex"
        dest.mkdir()
        link = tarfile.TarInfo("link")
        link.type, link.linkname = tarfile.SYMTYPE, "/etc"
        for member in (tarfile.TarInfo("../ex-sibling/file"), link):
            with self.subTest(member.name):
                archive = self.tmp / "a.tar"
                with tarfile.open(archive, "w") as tar:
                    tar.addfile(member)
                with self.assertRaises(SystemExit):
                    installer.safe_extract(archive, dest)
        self.assertFalse((self.tmp / "ex-sibling").exists())
        self.assertEqual(list(dest.iterdir()), [])


class PreflightTest(TempDirTest):
    """The Codex computer-use check, against small scripts that answer as node_repl."""

    def check(self, *answers: object, timeout: float = 5.0) -> tuple[bool, str]:
        node_repl = self.tmp / "cua_node/bin/node_repl"
        node_repl.parent.mkdir(parents=True)
        node_repl.write_text(
            f"#!{sys.executable}\nimport sys\n"
            "sys.stdin.readline()\n"
            f"sys.stdout.write({''.join(json.dumps(a) + chr(10) for a in answers)!r})\n"
            "sys.stdout.flush()\n" + ("sys.stdin.read()\n" if len(answers) > 1 else "")
        )
        node_repl.chmod(0o755)
        with mock.patch.object(mcp_preflight.arms, "CODEX_APP_RESOURCES", self.tmp):
            return mcp_preflight.codex_cu_live_check(timeout)

    def test_answers_that_arrive_together_are_all_read(self) -> None:
        result = {"content": [{"type": "text", "text": "12"}]}
        hello = {"jsonrpc": "2.0", "id": 1, "result": {}}
        log = {"jsonrpc": "2.0", "method": "notifications/message"}
        self.assertEqual(
            self.check(hello, log, {"jsonrpc": "2.0", "id": 2, "result": result}), (True, "12")
        )

    def test_server_that_exits_is_a_failed_check(self) -> None:
        ok, detail = self.check({"jsonrpc": "2.0", "id": 1, "result": {}})
        self.assertFalse(ok)
        self.assertIn("node_repl", detail)


@unittest.skipUnless(shutil.which("bash"), "needs bash")
class RunvTest(TempDirTest):
    SCRIPT = BENCH / "tools/controls/vm_setup/runv.sh"

    def test_optional_arguments_are_not_passed_twice(self) -> None:
        work = self.tmp / "bench-work"
        (work / "src/macos_bench").mkdir(parents=True)
        (work / "runs/r1").mkdir(parents=True)
        # The script puts Homebrew first on PATH, so stub its commands as shell functions.
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.tmp),
            "BASH_ENV": str(self.tmp / "stubs.sh"),
        }
        (self.tmp / "stubs.sh").write_text(
            f"python3.12() {{ printf '%s\\n' \"$@\" > {self.tmp}/argv; }}\nzsh() {{ :; }}\n"
        )
        for given, extra in (
            (["V", "r1", "v47"], []),
            (["V", "r1", "v47", "IR-02", "2", "1"], []),
            (["V", "r1", "v47", "IR-02", "2", "1", "--seed", "3"], ["--seed", "3"]),
        ):
            with self.subTest(given):
                subprocess.run(["bash", str(self.SCRIPT), *given], env=env, check=True, timeout=30)
                argv = (self.tmp / "argv").read_text().split("\n")[:-1]
                self.assertEqual(argv[argv.index("--claude-bin") + 2 :], extra)


@unittest.skipUnless(shutil.which("bash"), "needs bash")
class ProvisionTest(TempDirTest):
    """The provisioning scripts run nothing from an archive that is not the published one."""

    def run_script(self, name: str) -> tuple[int, str]:
        payload = self.tmp / "payload"
        for member in (
            "cua-driver-rs-0.38.0-linux-x86_64/cua-driver",
            "LibreOffice_26.2.7_deb/DEBS/a.deb",
        ):
            (payload / member).parent.mkdir(parents=True)
            (payload / member).write_text("#!/bin/sh\n")
            (payload / member).chmod(0o755)
        archive = self.tmp / "other.tgz"
        with tarfile.open(archive, "w:gz") as tar:
            for folder in payload.iterdir():
                tar.add(folder, folder.name)
        stubs, calls = self.tmp / "bin", self.tmp / "calls"
        stubs.mkdir()
        check = (
            "import hashlib, sys\n"
            "want, name = sys.stdin.read().split()\n"
            "sys.exit(hashlib.sha256(open(name, 'rb').read()).hexdigest() != want)\n"
        )
        for command, body in {
            "curl": f'while [ "$1" != -o ]; do shift; done; cp "{archive}" "$2"',
            # Installing the archive's packages ends the script: nothing after it may run here.
            "apt-get": f'echo "$*" >> "{calls}"; case "$*" in */DEBS/*) exit 9 ;; esac',
            "npm": f'echo "npm $*" >> "{calls}"; exit 9',
            "ln": "exit 9",
            "sha256sum": f"exec '{sys.executable}' -c \"{check}\"",
        }.items():
            (stubs / command).write_text(f"#!/bin/sh\n{body}\n")
            (stubs / command).chmod(0o755)
        env = {
            "PATH": f"{stubs}:{os.environ['PATH']}",
            "HOME": str(self.tmp),
            "CDB_HOME": str(self.tmp / "cdb"),
        }
        done = subprocess.run(
            ["bash", str(BENCH / "launch/xfce" / name), str(self.tmp)],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        return done.returncode, calls.read_text() if calls.exists() else ""

    def test_driver_archive(self) -> None:
        code, calls = self.run_script("provision-user.sh")
        self.assertNotEqual(code, 0)
        self.assertEqual(calls, "")
        self.assertFalse((self.tmp / "cdb/cua-driver-rs-0.38.0-linux-x86_64").exists())

    @unittest.skipIf(Path("/opt/libreoffice26.2").exists(), "LibreOffice is installed here")
    def test_packages_installed_as_root(self) -> None:
        code, calls = self.run_script("provision-root.sh")
        self.assertNotEqual(code, 0)
        self.assertNotIn("DEBS", calls)
        self.assertNotIn("purge", calls)


@unittest.skipIf(os.name == "nt", "POSIX processes")
class FixtureResetTest(TempDirTest):
    def reset(self, *extra: str) -> bool:
        """Reset with a process under the recorded pid; True when it survived."""
        proc = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)", *extra, "--events", "e"]
        )
        self.addCleanup(proc.wait)
        self.addCleanup(proc.kill)
        fixture.paths(self.tmp)["pid"].write_text(str(proc.pid))
        with (
            mock.patch.object(fixture, "sweep"),
            mock.patch.object(fixture.desktop, "detect_platform", return_value="macos"),
        ):
            fixture.reset("MB-09", self.tmp)
        with contextlib.suppress(subprocess.TimeoutExpired):
            proc.wait(timeout=1)
        return proc.returncode is None

    def test_a_reused_pid_is_not_killed(self) -> None:
        self.assertTrue(self.reset())

    def test_the_lab_is_killed(self) -> None:
        self.assertFalse(self.reset("--state", str(fixture.paths(self.tmp)["state"])))


if __name__ == "__main__":
    unittest.main()
