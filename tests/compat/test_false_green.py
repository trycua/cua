"""The compat runners and comparers must not end green without having tested
anything, and must stop what they started (stdlib only, no SDK, no Docker).

python3 -m unittest tests/compat/test_false_green.py
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
SPEC = importlib.util.spec_from_file_location("compat_examples_run", HERE / "examples" / "run.py")
examples = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(examples)


def script(*args: object, env: dict | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(
        [str(a) for a in args], capture_output=True, text=True, timeout=60, env=env
    )


class TempDir(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()

    def write(self, name: str, content: object) -> Path:
        p = self.tmp / name
        p.write_text(content if isinstance(content, str) else json.dumps(content))
        return p

    def stub(self, name: str, body: str) -> Path:
        d = self.tmp / "bin"
        d.mkdir(exist_ok=True)
        p = d / name
        p.write_text("#!/usr/bin/env bash\n" + body)
        p.chmod(0o755)
        return p

    def stub_env(self, **extra: object) -> dict:
        env = {
            "PATH": f"{self.tmp / 'bin'}{os.pathsep}{os.environ['PATH']}",
            "HOME": str(self.tmp),
            "TMPDIR": str(self.tmp),
        }
        return {**env, **{k: str(v) for k, v in extra.items()}}


class ExamplesSelection(TempDir):
    MANIFEST = {
        "entries": [
            {"id": "e2b-a", "provider": "e2b", "lang": "py", "kind": "script"},
            {"id": "modal-a", "provider": "modal", "lang": "py", "kind": "script"},
        ]
    }

    def run_cmd(self, entry=lambda e, *_: {"status": "pass"}, **over) -> tuple[int, dict]:
        out = self.tmp / "out"
        opts = {
            "out": str(out),
            "cache": str(self.tmp / "cache"),
            "scratch": str(self.tmp / "scratch"),
            "ids": None,
            "provider": None,
            "lane": None,
            "shard": None,
            "no_warm": True,
            "dry": False,
            "allow_fail": False,
            "sdk": "pinned",
        }
        a = argparse.Namespace(**{**opts, **over})

        def fake(e, *rest):
            return {"id": e["id"], "provider": e["provider"], **entry(e, *rest)}

        with (
            mock.patch.object(examples, "run_entry", fake),
            mock.patch.object(examples.time, "sleep"),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            code = examples.cmd_run(self.MANIFEST, a)
        return code, json.loads((out / "summary.json").read_text())

    def test_an_unknown_id_is_an_error(self) -> None:
        for ids in ("typo", "e2b-a,typo"):
            with self.assertRaisesRegex(SystemExit, "typo"):
                self.run_cmd(ids=ids)

    def test_a_lane_without_entries_is_an_error(self) -> None:
        with self.assertRaisesRegex(SystemExit, "nigthly"):
            self.run_cmd(lane="nigthly")

    def test_ids_of_another_provider_are_not_an_error(self) -> None:
        # The nightly loops over the providers with the same --ids.
        code, summary = self.run_cmd(ids="e2b-a", provider="modal")
        self.assertEqual((code, summary["entries"]), (0, 0))

    def test_a_bad_shard_is_an_error(self) -> None:
        for shard in ("0/2", "3/2", "1", "a/b", "1/0"):
            with self.assertRaisesRegex(SystemExit, "shard"):
                self.run_cmd(shard=shard)
        ran = [self.run_cmd(shard=s)[1]["entries"] for s in ("1/2", "2/2")]
        self.assertEqual(ran, [1, 1])

    def test_an_entry_the_host_could_not_run_is_reported(self) -> None:
        def broken(e, *_):
            raise OSError(23, "Too many open files in system")

        code, summary = self.run_cmd(entry=broken, provider="e2b")
        self.assertEqual(code, 1)
        self.assertEqual(summary["providers"]["e2b"]["infra"], 1)


class ExamplesJudge(unittest.TestCase):
    ENTRY = {"kind": "vitest", "expect": {"min_passed": 1, "allowed_failures": ["known"]}}
    PASSED = '<testsuite><testcase name="ok"/></testsuite>'
    KNOWN = (
        '<testsuite><testcase name="ok"/><testcase name="known"><failure/></testcase></testsuite>'
    )

    def judge(self, code: int, junit: str) -> str:
        parsed = {"exit": code, "install": "ok", "stdout": "", "junit": junit}
        return examples.judge(self.ENTRY, parsed)[0]

    def test_a_failed_runner_with_a_clean_report_fails(self) -> None:
        # vitest exits 1 on an unhandled error although every test case passed.
        self.assertEqual(self.judge(1, self.PASSED), "fail")

    def test_a_runner_that_died_after_an_allowed_failure_fails(self) -> None:
        self.assertEqual(self.judge(124, self.KNOWN), "fail")

    def test_allowed_failures_and_clean_runs_pass(self) -> None:
        self.assertEqual(self.judge(0, self.PASSED), "pass")
        self.assertEqual(self.judge(1, self.KNOWN), "pass")


class ExamplesFetch(TempDir):
    def test_a_failed_first_fetch_is_retried_on_the_next_run(self) -> None:
        commit = "a" * 40
        state = {"fetches": 0, "head": ""}

        def git(args, cwd, check=True):
            if args[0] == "init":
                (cwd / ".git").mkdir(exist_ok=True)
            if args[0] == "fetch":
                state["fetches"] += 1
                if state["fetches"] == 1:
                    raise RuntimeError("could not resolve host")
                state["head"] = commit
            if args[0] == "rev-parse":
                if check and not state["head"]:
                    raise RuntimeError("unknown revision FETCH_HEAD")
                return state["head"] + "\n"
            return ""

        with mock.patch.object(examples, "git", git):
            with self.assertRaisesRegex(RuntimeError, "resolve host"):
                examples.fetch_repo(self.tmp, "https://github.com/o/r", commit)
            examples.fetch_repo(self.tmp, "https://github.com/o/r", commit)
            examples.fetch_repo(self.tmp, "https://github.com/o/r", commit)
        self.assertEqual(state["fetches"], 2)

    def test_git_commands_have_a_timeout(self) -> None:
        with mock.patch.object(examples.subprocess, "run") as run:
            run.return_value = subprocess.CompletedProcess([], 0, "", "")
            examples.git(["fetch"], self.tmp)
        self.assertGreater(run.call_args.kwargs.get("timeout") or 0, 0)


class Compare(TempDir):
    def compare(self, expected: object, actual: object) -> subprocess.CompletedProcess:
        return script(
            sys.executable,
            HERE / "e2b" / "compare.py",
            self.write("expected.json", expected),
            self.write("actual.json", actual),
        )

    def test_a_boolean_is_not_a_number(self) -> None:
        for expected, actual in ((True, 1), (0, False)):
            out = self.compare({"c": {"ok": expected}}, {"c": {"ok": actual}})
            self.assertEqual(out.returncode, 1, (expected, actual, out.stdout))
        self.assertEqual(self.compare({"c": 1}, {"c": 1.0}).returncode, 0)


class CaseSelection(TempDir):
    """run_cases.sh --only/--tag/--skip with a name no case has ran nothing
    and printed `conformant`."""

    def run_cases(self, *args: str) -> tuple[int, str, bool]:
        for tool in ("npm", "node"):
            self.stub(tool, "exit 0\n")
        venvs = self.tmp / "venvs"
        python = venvs / "py-2.42.0" / "bin"
        python.mkdir(parents=True, exist_ok=True)
        ran = self.tmp / "ran"
        for name, body in {
            "pip": "exit 0\n",
            "python": f'case "$1" in -c) echo 2.42.0;; *) touch "{ran}"; exit 1;; esac\n',
        }.items():
            (python / name).write_text("#!/usr/bin/env bash\n" + body)
            (python / name).chmod(0o755)
        env = self.stub_env(CUA_COMPAT_VENVS=venvs, PY_SDKS="2.42.0", TS_SDKS="2.42.0")
        out = script("bash", HERE / "run_cases.sh", *args, env=env)
        return out.returncode, out.stderr, ran.exists()

    def test_a_selection_without_cases_is_an_error(self) -> None:
        for args in (
            ("--only", "typo"),
            ("--only", "cmd_echo,typo"),
            ("--skip", "typo"),
            ("--tag", "typo"),
        ):
            code, err, ran = self.run_cases(*args)
            self.assertEqual(code, 2, (args, err))
            self.assertIn("typo", err)
            self.assertFalse(ran, args)

    def test_a_real_case_reaches_the_runner(self) -> None:
        cases = json.loads((HERE / "e2b" / "cases" / "10-commands.json").read_text())["cases"]
        self.assertTrue(self.run_cases("--only", cases[0]["name"])[2])


class CrossLanguage(TempDir):
    def crosslang(self, py: dict, ts: dict) -> int:
        return script(
            sys.executable,
            HERE / "drift" / "crosslang.py",
            self.write("py.json", {"cases": py}),
            self.write("ts.json", {"cases": ts}),
        ).returncode

    def test_nothing_in_common_is_an_error(self) -> None:
        step = {"steps": {"s0": {"op": "x", "ok": 1}}}
        self.assertEqual(self.crosslang({}, {}), 1)
        self.assertEqual(self.crosslang({"a": step}, {"b": step}), 1)
        self.assertEqual(self.crosslang({"a": step}, {"a": step}), 0)

    def test_a_primitive_is_not_an_object_or_a_boolean_a_number(self) -> None:
        for py, ts in ((None, {"id": 1}), ({"id": 1}, "x"), (True, 1)):
            a = {"a": {"steps": {"s0": {"op": "x", "ok": py}}}}
            b = {"a": {"steps": {"s0": {"op": "x", "ok": ts}}}}
            self.assertEqual(self.crosslang(a, b), 1, (py, ts))


SERVE = 'echo $$ >"{pid}"; echo "Clients export"; exec sleep 20'


class Scripts(TempDir):
    def cua(self, env_cmd: str, sandboxes: str = "echo '[]'") -> Path:
        """A `cua` whose gateway comes up, and ends by itself after 20 s."""
        serve = SERVE.format(pid=self.tmp / "gateway.pid")
        return self.stub(
            "cua",
            f'echo "$*" >>"{self.tmp / "calls"}"\n'
            f'case "$1 $2" in\n"compat serve") {serve};;\n"compat env") {env_cmd};;\n'
            f'"sandbox list") {sandboxes};;\n'
            f'"sandbox checkpoints") [ "$3" = rm ] || echo "[]";;\nesac\n',
        )

    def gateway_runs(self) -> bool:
        pid = (self.tmp / "gateway.pid").read_text().strip()
        for _ in range(20):
            if script("ps", "-p", pid).returncode != 0:
                return False
            time.sleep(0.1)
        return True

    def test_run_perf_stops_its_gateway(self) -> None:
        cua = self.cua("echo '{}'")
        for want in (0, 3):
            python = self.stub("perf-python", f"exit {want}\n")
            env = self.stub_env(CUA=cua, PERF_PYTHON=python, PERF_WORK=self.tmp / "work")
            out = script("bash", HERE / "run_perf.sh", env=env)
            self.assertEqual(out.returncode, want, out.stderr)
            self.assertFalse(self.gateway_runs(), "the gateway outlived run_perf.sh")

    def test_a_failed_compat_env_stops_the_run(self) -> None:
        """Otherwise the SDK runs with the caller's own provider settings,
        against the real provider."""
        cua = self.cua("echo 'no gateway' >&2; exit 1")
        used = self.tmp / "used"
        venvs = self.tmp / "venvs"
        # The first thing every script does with the environment.
        for tool in ("curl", "python3"):
            self.stub(tool, f'echo {tool} >>"{used}"; exit 9\n')
        self.stub("npm", "exit 9\n")
        env = self.stub_env(
            CUA=cua,
            CUA_COMPAT_VENVS=venvs,
            CASES_WORK=self.tmp / "cases",
            E2B_API_URL="https://real.invalid",
            E2B_API_KEY="real",
            DAYTONA_API_URL="https://real.invalid",
            DAYTONA_API_KEY="real",
        )
        for args in (
            ("run_space.sh", "e2b"),
            ("run_space.sh", "daytona"),
            ("run_cases_space.sh",),
            ("daytona/run_space.sh",),
        ):
            out = script("bash", HERE / args[0], *args[1:], env=env)
            self.assertNotEqual(out.returncode, 0, args)
            self.assertFalse(used.exists(), f"{args} went on without the gateway's environment")

    def modal_run_space(self, env_cmd: str, sandboxes: str) -> tuple[int, str, str]:
        venv = self.tmp / "venvs" / "venv-modal" / "bin"
        venv.mkdir(parents=True)
        (venv / "python").write_text("#!/usr/bin/env bash\nexit 9\n")
        (venv / "pip").write_text(f'#!/usr/bin/env bash\ntouch "{self.tmp / "sdk"}"; exit 9\n')
        (venv / "python").chmod(0o755)
        (venv / "pip").chmod(0o755)
        env = self.stub_env(
            CUA=self.cua(env_cmd, sandboxes), CUA_COMPAT_VENVS=self.tmp / "venvs", SDKS="modal"
        )
        out = script("bash", HERE / "modal" / "run_space.sh", env=env)
        return out.returncode, (self.tmp / "calls").read_text(), out.stderr

    def test_modal_run_space_stops_without_the_gateway_environment(self) -> None:
        code, _, _ = self.modal_run_space("exit 1", "echo '[]'")
        self.assertNotEqual(code, 0)
        self.assertFalse((self.tmp / "sdk").exists(), "the SDK ran with the caller's settings")

    def test_modal_run_space_keeps_the_spaces_it_did_not_make(self) -> None:
        old, new = '{"name":"modal-mine"}', '{"name":"modal-run"}'
        listing = f"[ -s \"{self.tmp / 'gateway.pid'}\" ] && echo '[{old},{new}]' || echo '[{old}]'"
        _, calls, _ = self.modal_run_space("exit 1", listing)
        self.assertIn("sandbox delete -f modal-run\n", calls)
        self.assertNotIn("modal-mine", calls)

    def test_modal_run_space_deletes_nothing_when_it_cannot_tell(self) -> None:
        both = '[{"name":"modal-mine"},{"name":"modal-run"}]'
        listing = f"[ -s \"{self.tmp / 'gateway.pid'}\" ] && echo '{both}' || exit 1"
        _, calls, _ = self.modal_run_space("exit 1", listing)
        self.assertNotIn("sandbox delete", calls)

    def test_run_space_daytona_uses_the_suites_own_assertions(self) -> None:
        """Daytona has recordings (for its other suite) but no rules-space.json:
        the comparison could only fail."""
        self.stub("cargo", "exit 9\n")
        venv = self.tmp / "venvs" / "venv-daytona__9_9" / "bin"
        venv.mkdir(parents=True)
        body = 'case "$1" in -c) echo 9.9;; *) echo "PASS lifecycle" >&2; echo "{}";; esac\n'
        for name, text in {"pip": "exit 0\n", "python": body}.items():
            (venv / name).write_text("#!/usr/bin/env bash\n" + text)
            (venv / name).chmod(0o755)
        env = self.stub_env(
            CUA=self.cua("true"), CUA_COMPAT_VENVS=self.tmp / "venvs", SDKS="daytona==9.9"
        )
        out = script("bash", HERE / "run_space.sh", "daytona", env=env)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertIn("PASS lifecycle", out.stdout)

    def test_run_js_go_rejects_an_unknown_sdk(self) -> None:
        self.stub("cargo", f'touch "{self.tmp / "built"}"; exit 0\n')
        out = script("bash", HERE / "modal" / "run_js_go.sh", "jss", env=self.stub_env())
        self.assertEqual(out.returncode, 2, out.stderr)
        self.assertIn("jss", out.stderr)
        self.assertFalse((self.tmp / "built").exists())


class Chaos(TempDir):
    def run_real(self, *serve: str, env_cmd: str = "true", provider: str = "daytona"):
        root = self.tmp / "chaos"
        root.mkdir(exist_ok=True)
        venv = root / "venv" / "bin"
        venv.mkdir(parents=True, exist_ok=True)
        (venv / "python").write_text("#!/usr/bin/env bash\nexit 0\n")
        (venv / "pip").write_text(f'#!/usr/bin/env bash\necho "$*" >>"{self.tmp / "pip"}"\n')
        (venv / "python").chmod(0o755)
        (venv / "pip").chmod(0o755)
        cua = self.stub(
            "cua",
            f'printf "%s|" "$@" >>"{self.tmp / "calls"}"; echo >>"{self.tmp / "calls"}"\n'
            'case "$1 $2" in\n"daemon start"|"compat serve") exec sleep 20;;\n'
            f'"compat env") {env_cmd};;\nesac\n',
        )
        self.stub("timeout", 'shift; exec "$@"\n')
        chaos = self.stub("cua-chaos", f'touch "{self.tmp / "ran"}"\n')
        env = self.stub_env(CUA=cua, CHAOS=chaos, CHAOS_WORK=root)
        out = script(
            "bash",
            HERE / "chaos" / "run-real.sh",
            provider,
            "0..1",
            "--",
            *(serve or ("--on", "local")),
            env=env,
        )
        return out, (self.tmp / "calls").read_text()

    def test_the_sdk_is_the_pinned_one(self) -> None:
        for provider in ("daytona", "e2b", "modal"):
            self.run_real(provider=provider)
            pinned = (HERE / provider / "PINNED").read_text().strip()
            self.assertIn(f"{provider}=={pinned}\n", (self.tmp / "pip").read_text())

    def test_serve_arguments_are_passed_on_unchanged(self) -> None:
        bad = f"vm:/a b;touch {self.tmp / 'injected'}"
        _, calls = self.run_real("--image", bad)
        self.assertFalse((self.tmp / "injected").exists(), "a serve argument ran as shell")
        serve = next(line for line in calls.splitlines() if line.startswith("compat|serve|"))
        self.assertTrue(serve.endswith(f"|--image|{bad}|"), serve)

    def test_a_failed_compat_env_stops_the_run(self) -> None:
        out, _ = self.run_real(env_cmd="exit 1")
        self.assertNotEqual(out.returncode, 0)
        self.assertFalse((self.tmp / "ran").exists())

    def test_a_stale_pid_file_never_kills_another_process(self) -> None:
        root = self.tmp / "chaos"
        root.mkdir()
        other = subprocess.Popen(["sleep", "30"])
        self.addCleanup(other.wait)
        self.addCleanup(other.kill)
        for name in ("daemon", "gateway"):
            (root / f"{name}.pid").write_text(f"{other.pid}\n")
        _, calls = self.run_real()
        self.assertIsNone(other.poll(), "run-real.sh killed a process it did not start")
        # Nor does it count as a running gateway.
        self.assertIn("compat|serve|", calls)

    def test_the_run_stops_its_daemon_and_gateway(self) -> None:
        self.run_real()
        for name in ("daemon", "gateway"):
            pid = (self.tmp / "chaos" / f"{name}.pid").read_text().strip()
            self.assertNotEqual(script("ps", "-p", pid).returncode, 0, name)

    def test_the_daytona_driver_lists_with_the_pinned_sdk(self) -> None:
        """`Daytona.list()` returns an iterator in the pinned SDK, not a page."""
        self.write(
            "daytona.py",
            "import os\n"
            "class CreateSandboxFromSnapshotParams:\n    def __init__(self, **kw): pass\n"
            "class Box:\n    id = 'b'\n"
            "    def delete(self): open(os.environ['CHAOS_DIR'] + '/deleted', 'w')\n"
            "class Daytona:\n"
            "    def create(self, *a, **kw): return Box()\n"
            "    def list(self): return iter([Box()])\n",
        )
        step = {"actor": "a", "name": "delete_during_create"}
        env = self.stub_env(CHAOS_STEP=json.dumps(step), CHAOS_DIR=self.tmp, PYTHONPATH=self.tmp)
        out = script(sys.executable, HERE / "chaos" / "driver_daytona.py", env=env)
        self.assertEqual(out.returncode, 0, out.stdout + out.stderr)
        self.assertTrue((self.tmp / "deleted").exists())


class DaytonaHarness(unittest.TestCase):
    PROBE = """
import asyncio, sys, time, types
sys.path.insert(0, sys.argv[1])
import harness
harness.open_v0_client = lambda mode, **kw: (None, None, types.SimpleNamespace())

@harness.case("t.hang", timeout=0.3)
async def hang(c):
    time.sleep(8)

@harness.case("t.swallow", timeout=0.3)
async def swallow(c):
    return await c.raises(lambda: time.sleep(8))

@harness.case("t.after", timeout=5)
async def after(c):
    return "ok"

t0 = time.time()
ids = ["t.hang", "t.swallow", "t.after"]
r = asyncio.run(harness.run_cases("sync", ids, {"space"}, lambda m: None))
print([r[i]["ok"] for i in ids], time.time() - t0 < 5)
"""

    def test_a_hung_sync_case_fails_at_its_timeout(self) -> None:
        out = script(sys.executable, "-c", self.PROBE, HERE / "daytona" / "py")
        self.assertEqual(out.stdout.strip(), "[False, False, True] True", out.stderr)


if __name__ == "__main__":
    unittest.main()
