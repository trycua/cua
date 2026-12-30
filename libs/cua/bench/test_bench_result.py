"""Unit tests of the bench-result v1 converters and the `cua bench` runner,
on the committed baselines and runs (no Spaces):

    python3 -m unittest discover -s libs/cua/bench -p 'test_bench_result.py' -v
"""

from __future__ import annotations

import contextlib
import csv
import glob
import importlib.util
import io
import json
import os
import random
import re
import stat
import subprocess
import sys
import tempfile
import types
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import bench_result as br  # noqa: E402
import cuabench  # noqa: E402

RUNS = os.path.join(HERE, "spaces-startup", "runs", "2026-10-20-m2max-96g")


def load(*p):
    with open(os.path.join(HERE, *p)) as f:
        return json.load(f)


META = dict(
    bench="x",
    slug="x",
    measured_at="2026-10-24T00:00:00Z",
    build={"cua": "0.0.0", "source": "test"},
    host={"name": "test"},
    environment={"kind": "vm"},
    method="m",
    reproduce="cua bench run x",
)


class Percentiles(unittest.TestCase):
    def test_interpolates_like_the_bench_summaries(self):
        self.assertEqual(br.pct([1, 2, 3, 4], 50), 2.5)
        self.assertEqual(br.pct([10], 95), 10.0)
        self.assertIsNone(br.pct([], 50))
        p = br.percentiles([5, 1, 3])
        self.assertEqual((p["min"], p["p50"], p["max"]), (1.0, 3.0, 5.0))


class Density(unittest.TestCase):
    def test_secondary_runtime_reports_peak_not_last_step(self):
        with tempfile.TemporaryDirectory() as d:
            for kind, rows in (("microvm", [(5, 1280), (3, 768)]), ("gvisor", [(8, 2048), (4, 1024)])):
                with open(os.path.join(d, f"density-{kind}.jsonl"), "w") as f:
                    for running, mem in rows:
                        f.write(json.dumps({"running": running, "mem_used_mb": mem}) + "\n")
            c, s = br.convert_density(d)
        self.assertEqual(c["value"], 5)
        self.assertEqual(c["extra"]["gvisor_max_running"], 8)
        self.assertEqual(c["extra"]["mib_per_space"], 256.0)
        self.assertEqual(c["extra"]["gvisor_mib_per_space"], 256.0)
        self.assertEqual(len(s), 4)


class VmDensity(unittest.TestCase):
    def test_committed_runs_match_their_summaries(self):
        base = load("spaces-startup", "baseline", "macos-m2max-96g.json")
        c, s = br.convert_vm_density(os.path.join(RUNS, "vm-density-after-cow-rollout.jsonl"))
        # The committed baseline is this run's summary.
        self.assertEqual(c["value"], base["max_running"])
        self.assertEqual(c["extra"]["per_vm_mb"], base["per_vm_mb"])
        self.assertEqual(c["extra"]["fit_64g"], base["fit_by_memory"]["64g"])
        self.assertEqual((c["metric"], c["unit"], c["stat"]), ("max_running_vms", "vms", "max"))
        self.assertEqual(c["n"], len(s))
        self.assertEqual(s[-1]["vms"], 97)
        self.assertTrue(all(isinstance(v, (int, float)) for v in c["extra"].values()))

    def test_every_committed_run_converts_or_says_why(self):
        got = {}
        for f in sorted(glob.glob(os.path.join(RUNS, "*.jsonl"))):
            try:
                got[os.path.basename(f)] = br.convert_vm_density(f)[0]["value"]
            except br.NoResult:
                got[os.path.basename(f)] = None
        self.assertEqual(
            got,
            {
                # An older format: probes only, no vm-density summary.
                "before-main-hqm.jsonl": None,
                "vm-density-after-cow-rollout-oc32.jsonl": 128,
                "vm-density-after-cow-rollout.jsonl": 97,
                "vm-density-after-published-rollout.jsonl": 66,
            },
        )


class Forks(unittest.TestCase):
    def test_fork_fanout_baseline_waves(self):
        h = load("fork-fanout", "baseline.json")["hosts"]["macos-hvf"]
        run = {
            "checkpoint_ms": h["checkpoint_ms"],
            "memory_mb": 2048,
            "dirty_mb": 300,
            "waves": [dict(w, forks=int(n)) for n, w in h["waves"].items()],
        }
        c, s = br.convert_fork_fanout(run)
        self.assertEqual((c["value"], c["n"]), (4351, 64))
        self.assertEqual(c["percentiles"], {"p50": 4351, "p95": 5180})
        self.assertEqual(c["extra"]["wall_s"], 5.52)
        self.assertEqual(c["extra"]["wall_s_8"], 0.47)
        self.assertEqual(c["extra"]["checkpoint_ms"], 607)
        self.assertEqual([r["forks"] for r in s], [8, 32, 64])

    def test_fork_fanout_without_waves_is_no_result(self):
        with self.assertRaises(br.NoResult):
            br.convert_fork_fanout({"checkpoint_ms": 600, "waves": []})

    def test_fork_batch_baseline_profiles(self):
        for name, prof in load("fork-batch", "baseline.json")["profiles"].items():
            c, s = br.convert_fork_batch(dict(prof, failed=0))
            self.assertEqual(c["value"], prof["fork_ms_p50"], name)
            self.assertEqual(c["n"], prof["ok"], name)
            self.assertEqual(c["extra"]["total_ms"], prof["total_ms"], name)

    def test_fork_batch_items_give_percentiles(self):
        items = [{"index": i, "host": "local", "fork_ms": ms, "elapsed_ms": ms + 5, "attempt": 1, "error": ""} for i, ms in enumerate([400, 500, 600, 700])]
        items.append({"index": 4, "host": "local", "fork_ms": None, "error": "boom", "error_code": "X"})
        c, s = br.convert_fork_batch({"ok": 4, "failed": 1, "items": items, "total_ms": 1200})
        self.assertEqual((c["value"], c["n"], c["extra"]["failed"]), (550.0, 4, 1))
        self.assertEqual(len(s), 5, "a failed fork stays in the samples")


class Channel(unittest.TestCase):
    def test_committed_baselines(self):
        for f in sorted(glob.glob(os.path.join(HERE, "channel", "baselines", "*.json"))):
            with open(f) as fh:
                doc = json.load(fh)
            # Baselines keep percentiles, not n: they ran channel_bench's default ITERS.
            c, s = br.convert_channel(dict(doc, iters=300))
            self.assertEqual(c["value"], doc["metrics"]["exec_run_ms"]["p50"], f)
            self.assertEqual(c["percentiles"].get("p95"), doc["metrics"]["exec_run_ms"].get("p95"), f)
            self.assertEqual(c["extra"]["rpc_health_p50_ms"], doc["metrics"]["rpc_health_ms"]["p50"], f)
            self.assertIn("stream_stdout_MiBps", c["extra"], f)
            self.assertEqual(len(s), len(doc["metrics"]), f)

    def test_summary_line_shape(self):
        line = {"summary": True, "results": [{"metric": "exec_run_ms", "n": 300, "p50": 1.2, "p95": 1.4, "p99": 2.0, "max": 3.0}, {"metric": "upload_1MiB_ms", "n": 20, "p50": 4.0, "MiBps_p50": 250.0}]}
        c, _ = br.convert_channel(line)
        self.assertEqual((c["value"], c["n"]), (1.2, 300))
        self.assertEqual(c["extra"], {"upload_1MiB_p50_ms": 4.0, "upload_1MiB_MiBps": 250.0})


class Rollouts(unittest.TestCase):
    def test_guard_without_samples_is_no_result(self):
        # A guard.json alone has p50s but no samples: never a result.
        with self.assertRaises(br.NoResult):
            br.convert_rollouts(load("rollouts", "baseline", "macos-m2max-96g.json"), [])

    def test_guard_with_raw_lines(self):
        guard = load("rollouts", "baseline", "macos-m2max-96g.json")
        raw = [{"cmd": "create", "label": "headless-serial", "i": i, "create_ms": 200 + i, "ready_ms": 230 + i, "ok": True} for i in range(10)]
        raw.append({"cmd": "create", "label": "headless-serial", "summary": True, "p50": 234.5})
        c, s = br.convert_rollouts(guard, raw)
        self.assertEqual((c["value"], c["n"]), (234.5, 10))
        self.assertEqual(c["extra"]["rollout_steps_per_sec"], guard["rollout_steps_per_sec"])
        self.assertNotIn("_host", c["extra"])


class PoolSessions(unittest.TestCase):
    def test_jobs(self):
        jobs = [{"id": i, "state": "succeeded", "node": "a" if i % 2 else "b", "create_ms": 300 + i, "run_ms": 60000, "delete_ms": 90, "finished_ms": 1000 * i} for i in range(1, 5)]
        jobs.append({"id": 9, "state": "failed", "error": "x"})
        c, s = br.convert_pool_sessions(jobs)
        self.assertEqual((c["value"], c["n"], c["extra"]["failed"], c["extra"]["computers"]), (302.5, 4, 1, 2))
        self.assertEqual(len(s), 5)


class Phases(unittest.TestCase):
    def test_microvm_fork_committed_run(self):
        raw = os.path.join(HERE, "microvm-fork", "runs", "2026-10-24-m2max-96g")
        c, s = br.convert_microvm_fork(raw)
        summary = load("microvm-fork", "runs", "2026-10-24-m2max-96g", "summary.json")
        self.assertEqual(c["value"], summary["restore"]["p50_ms"])
        self.assertEqual(c["n"], summary["restore"]["ok"])
        self.assertEqual(c["extra"]["checkpoint_p50_ms"], summary["checkpoint"]["p50_ms"])
        self.assertEqual(c["extra"]["per_fork_mib"], summary["memory"]["per_fork_mib"])

    def test_failed_samples_are_counted_not_measured(self):
        phases = {"gvisor-start": [{"name": "a", "ms": 300, "rc": 0}, {"name": "b", "ms": 9000, "rc": 1}, {"name": "c", "ms": 320, "rc": 0}]}
        c, s = br.convert_phases(phases, "gvisor-start", "create_to_ready_ms", {})
        self.assertEqual((c["value"], c["n"], c["extra"]["failed"]), (310.0, 2, 1))
        with self.assertRaises(br.NoResult):
            br.convert_phases({"gvisor-start": [{"ms": 1, "rc": 1}]}, "gvisor-start", "m", {})


class Writing(unittest.TestCase):
    def test_finish_write_validate(self):
        c, s = br.convert_vm_density(os.path.join(RUNS, "vm-density-after-cow-rollout.jsonl"))
        res = br.finish(c, **META)
        self.assertEqual(list(res), list(br.FIELDS))
        self.assertEqual(br.validate(res), [])
        with tempfile.TemporaryDirectory() as d:
            br.write(d, res, s)
            with open(os.path.join(d, "result.json")) as f:
                back = json.load(f)
            self.assertEqual(back["schema"], "cua.bench-result/v1")
            with open(os.path.join(d, "samples.csv")) as f:
                rows = list(csv.reader(f))
            self.assertEqual(rows[0][0], "i")
            self.assertEqual(len(rows) - 1, len(s))

    def test_validate_rejects_unmeasured(self):
        res = br.finish(br.core("m", "ms", "p50", 1.0, 1, {}, {}), **META)
        self.assertEqual(br.validate(dict(res, build={"cua": "1"})), ["build.source"])
        self.assertIn("extra.x is not a number", br.validate(dict(res, extra={"x": "a"})))
        with self.assertRaises(br.NoResult):
            br.core("m", "ms", "p50", None, 3, {}, {})


class RepoClone(unittest.TestCase):
    RUN = {
        "schema": "cua.repo-clone/v1",
        "repos": {
            "small": {
                "url": "small",
                "cases": {
                    "off": {"failed": 0, "samples": [{"ok": True, "clone_ms": 1000.0, "total_ms": 1010.0}, {"ok": True, "clone_ms": 1200.0, "total_ms": 1210.0}], "stats": {"clone_ms": {"p50": 1100.0}, "total_ms": {"p50": 1110.0}}},
                    "hit": {"failed": 1, "samples": [{"ok": True, "clone_ms": 300.0, "total_ms": 320.0}, {"ok": False, "error": "head"}], "stats": {"clone_ms": {"p50": 300.0}, "total_ms": {"p50": 320.0}}},
                    "hit_lease": {"failed": 0, "samples": [{"ok": True, "clone_ms": 200.0, "total_ms": 210.0}], "stats": {"clone_ms": {"p50": 200.0}, "total_ms": {"p50": 210.0}}},
                },
                "canary": {"ran": True, "ok": True},
            }
        },
    }

    def test_the_value_is_the_first_hit_cases_clone_and_failures_are_counted_not_measured(self):
        c, rows = br.convert_repo_clone(self.RUN)
        self.assertEqual((c["metric"], c["value"], c["n"]), ("clone_ms", 300.0, 1))
        self.assertEqual(c["extra"]["failed"], 1)
        self.assertEqual(c["extra"]["small_off_clone_p50_ms"], 1100.0)
        self.assertEqual(c["extra"]["small_canary_ok"], 1)
        self.assertEqual(len(rows), 5)
        self.assertEqual([r["ok"] for r in rows if r["case"] == "hit"], [True, False])

    def test_no_measured_clone_is_no_result(self):
        bad = {"repos": {"small": {"cases": {"hit": {"failed": 2, "samples": [{"ok": False}, {"ok": False}], "stats": {}}}}}}
        with self.assertRaises(br.NoResult):
            br.convert_repo_clone(bad)

    def test_the_bench_stats_are_the_same_percentiles(self):
        sys.path.insert(0, os.path.join(HERE, "repo-clone"))
        import importlib

        rc = importlib.import_module("bench")
        self.assertEqual(rc.stats([1.0, 2.0, 3.0, 4.0]), {"p50": 2.5, "p95": 3.9, "min": 1.0, "max": 4.0})
        self.assertEqual(rc.stats([]), {})


class Runner(unittest.TestCase):
    def test_every_bench_has_a_converter_and_its_files(self):
        for b in cuabench.BENCHES:
            self.assertIn(b.name, br.CONVERTERS, b.name)
        for f in cuabench.manifest():
            self.assertTrue(os.path.isfile(os.path.join(HERE, f)), f)

    def test_guards_name_existing_checkers(self):
        for b in cuabench.BENCHES:
            if b.guard:
                self.assertTrue(os.path.isfile(os.path.join(HERE, b.guard.split()[0])), b.name)

    def test_shipped_files_name_only_our_product(self):
        # `cua bench` embeds these files: no other sandbox product's name.
        bad = re.compile(r"\b(e2b|daytona|vercel|modal sandboxes?|runloop|codesandbox)\b", re.I)
        for f in cuabench.manifest():
            with open(os.path.join(HERE, f)) as fh:
                text = fh.read()
            self.assertIsNone(bad.search(text), f"{f}: {bad.search(text)}")

    def test_list_json(self):
        out = subprocess.run([sys.executable, os.path.join(HERE, "cuabench.py"), "list", "--json"], capture_output=True, text=True, check=True).stdout
        rows = json.loads(out)
        self.assertEqual([r["name"] for r in rows], [b.name for b in cuabench.BENCHES])

    def test_run_refuses_without_its_needs(self):
        env = dict(os.environ, CUA=sys.executable)
        env.pop("CHANNEL_BENCH", None)
        p = subprocess.run([sys.executable, os.path.join(HERE, "cuabench.py"), "run", "nope"], capture_output=True, text=True, env=env)
        self.assertEqual(p.returncode, 2)
        self.assertIn("no bench", p.stderr)

    def test_check_refuses_a_bench_without_a_guard(self):
        with tempfile.TemporaryDirectory() as d:
            res = br.finish(br.core("m", "ms", "p50", 1.0, 1, {}, {}), **dict(META, bench="spaces-startup.gvisor"))
            br.write(d, res, [{"i": 1}])
            p = subprocess.run([sys.executable, os.path.join(HERE, "cuabench.py"), "check", os.path.join(d, "result.json"), "--baseline", "rollouts/check.py"], capture_output=True, text=True)
            self.assertEqual(p.returncode, 2)
            self.assertIn("no perf guard", p.stderr)


def script(*path):
    """A bench's own Python file, as a module."""
    spec = importlib.util.spec_from_file_location("bench_" + re.sub(r"\W", "_", path[0]), os.path.join(HERE, *path))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def stub(folder, name, text):
    path = os.path.join(folder, name)
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, 0o755)


def done(rc=0, out=""):
    return subprocess.CompletedProcess([], rc, out, "")


class PoolSessions(unittest.TestCase):
    def wait(self, state, clock):
        """pool_sessions on one run of one job, whose state never changes."""

        def run(argv, **_):
            return done(out="run r1\n") if argv[0] == "bash" else done(out=json.dumps({"jobs": [{"state": state}]}))

        times = iter(clock)
        with (
            tempfile.TemporaryDirectory() as d,
            mock.patch.dict(os.environ, SITE="http://site"),
            mock.patch.object(cuabench.subprocess, "run", side_effect=run),
            mock.patch.object(cuabench.time, "time", side_effect=lambda: next(times)),
            mock.patch.object(cuabench.time, "sleep"),
            contextlib.redirect_stderr(io.StringIO()),
        ):
            return cuabench.pool_sessions(None, 1, {"CUA": "cua"}, d, os.path.join(d, "log"))

    def test_a_canceled_job_has_ended(self):
        # One look at the clock for the deadline, one spare: no second poll.
        self.assertEqual(self.wait("canceled", [0, 1]), 0)

    def test_jobs_that_never_end_fail_the_run(self):
        self.assertEqual(self.wait("running", [0, 10**9]), 1)


class RepoCloneTrials(unittest.TestCase):
    URL = "https://example.com/a repo"

    def setUp(self):
        self.bench = script("repo-clone", "bench.py")
        err = contextlib.redirect_stderr(io.StringIO())
        err.__enter__()
        self.addCleanup(err.__exit__, None, None, None)

    def space(self, answer):
        """A Space that answers each command with answer(command)."""
        s = types.SimpleNamespace(commands=[], deleted=False, create=lambda: None, helper_log=lambda: "")

        def execute(command):
            s.commands.append(command)
            return answer(command)

        def delete():
            s.deleted = True

        s.exec, s.delete = execute, delete
        return s

    def trial(self, answer):
        s = self.space(answer)
        with mock.patch.object(self.bench, "remote_head", return_value="h"):
            return s, self.bench.trial(lambda: s, None, "off", self.URL, None)

    def test_a_trial_deletes_its_own_clone_only(self):
        s, _ = self.trial(lambda c: done())
        clone = next(c for c in s.commands if "git clone" in c)
        self.assertIn(f"'{self.URL}'", clone)
        where = re.search(r"/tmp/bench-clone-\w+", clone).group()
        self.assertEqual(s.commands[-1], f"rm -rf {where}")
        self.assertTrue(s.deleted)

    def test_a_space_that_hangs_is_deleted_and_the_bench_goes_on(self):
        def hang(command):
            raise subprocess.TimeoutExpired(command, 1)

        s, out = self.trial(hang)
        self.assertFalse(out["ok"])
        self.assertTrue(s.deleted)

    def canary(self, answer):
        return self.bench.canary(lambda: self.space(answer), None, self.URL)

    def test_a_canary_that_proves_nothing_does_not_pass(self):
        self.assertFalse(self.canary(lambda c: done(1))["ok"])
        # The object was never written, so no clone can hold it.
        self.assertFalse(self.canary(lambda c: done(1 if "cat-file" in c else 0))["ok"])

    def test_a_canary_passes_and_fails(self):
        def answer(seen):
            return lambda c: done(0 if seen or "cat-file" not in c else 1, "a" * 40 if "hash-object" in c else "")

        self.assertTrue(self.canary(answer(False))["ok"])
        self.assertFalse(self.canary(answer(True))["ok"])

    def test_a_failed_canary_fails_the_bench(self):
        for ok in (True, False):
            with (
                tempfile.TemporaryDirectory() as d,
                mock.patch.object(self.bench, "prepare"),
                mock.patch.object(self.bench, "trial", return_value={"ok": True}),
                mock.patch.object(self.bench, "canary", return_value={"ran": True, "ok": ok}),
            ):
                args = ["--repos", "small", "--cases", "off", "--n", "1", "--canary", "--home", d]
                self.assertEqual(self.bench.main([*args, "--out", os.path.join(d, "o.json")]), 0 if ok else 1)


class PoolChaos(unittest.TestCase):
    def test_no_fault_stops_the_shell_that_injects_it(self):
        chaos = script("pool-chaos", "chaos.py")
        commands = []

        def sh(command, **_):
            commands.append(command)
            return 0, "", ""

        node = types.SimpleNamespace(w="/work", relay_ip="192.0.2.1", nic="eth0", sh=sh)
        for kind in ("kill_spacesd", "stop", "tunnel", "mem"):
            _, heal = chaos.fault(node, kind, random.Random(1))
            heal()
        patterns = [(p, c) for c in commands for p in re.findall(r"p(?:kill|grep) [^;)|]*?-f '?([^';]+)'?", c)]
        self.assertGreaterEqual(len(patterns), 6)
        for pattern, command in patterns:
            self.assertIsNone(re.search(pattern, command), command)
        for pattern, target in (
            (patterns[0][0], "/opt/cua-spacesd --home /work/home"),
            ("[t]unnel.sh", "bash tunnel.sh"),
            ("[s]tress-ng", "stress-ng --vm 2"),
        ):
            self.assertIn(pattern, [p for p, _ in patterns])
            self.assertRegex(target, pattern)


# A `cua` with files for Spaces and a daemon that ends on `daemon stop` (or
# by itself, so a failed test leaves nothing running).
FAKE_CUA = """#!/bin/bash
S="$FAKE_STATE"
case "$1 $2" in
"daemon start") rm -f "$S/stop"; : >"$S/up"; for _ in $(seq 1 600); do [ -e "$S/stop" ] && break; sleep 0.1; done; rm -f "$S/up" ;;
"daemon status") [ -e "$S/up" ] ;;
"daemon stop") : >"$S/stop"; for _ in $(seq 1 50); do [ -e "$S/up" ] || break; sleep 0.1; done ;;
"sb create") case "$5" in $FAKE_FAIL) exit 1 ;; esac; : >"$S/spaces/$5" ;;
"sb rm") rm -f "$S/spaces/$3" ;;
"sb ls") ls "$S/spaces" | python3 -c 'import json, sys; print(json.dumps([{"name": n.strip(), "state": "running"} for n in sys.stdin]))' ;;
"sb checkpoints") echo "[]" ;;
esac
"""


class SpacesStartup(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.out = os.path.join(self.dir, "out")
        self.state = os.path.join(self.dir, "state")
        os.makedirs(os.path.join(self.state, "spaces"))
        stub(self.dir, "cua", FAKE_CUA)
        # MemAvailable and PSS: /proc is not on every machine.
        stub(self.dir, "awk", "#!/bin/sh\necho 8000\n")
        stub(self.dir, "pgrep", "#!/bin/sh\nexit 1\n")
        stub(self.dir, "rollout_bench", '#!/bin/sh\necho \'{"summary": true, "failed": 0, "errors": 0, "p95": 1, "p50": 1}\'\n')
        # The daemon must not outlive a test that fails.
        self.addCleanup(lambda: open(os.path.join(self.state, "stop"), "w").close())

    def bench(self, phase, fail="-"):
        env = dict(
            os.environ, PATH=f"{self.dir}:{os.environ['PATH']}", CUA=os.path.join(self.dir, "cua"), OUT=self.out,
            FAKE_STATE=self.state, FAKE_FAIL=fail, N="1", NCKPT="1", SETTLE="0", DENSITY_STEP="1", DENSITY_MAX="1",
            DENSITY_KINDS="gvisor", ROLLOUT_BENCH=os.path.join(self.dir, "rollout_bench"), VMD_MAX="1",
        )  # fmt: skip
        env.pop("VMD_LABEL", None)
        with open(os.devnull, "w") as null:
            return subprocess.run(
                ["bash", os.path.join(HERE, "spaces-startup", "bench.sh"), phase], env=env, stdout=null, stderr=null, timeout=40
            ).returncode

    def assert_nothing_left(self):
        self.assertFalse(os.path.exists(os.path.join(self.state, "up")), "the daemon still runs")
        self.assertEqual(os.listdir(os.path.join(self.state, "spaces")), [])

    def summary(self):
        with open(os.path.join(self.out, "summary.json")) as f:
            return json.load(f)

    def test_density_ends(self):
        self.assertEqual(self.bench("density"), 0)
        self.assertEqual(self.summary()["density-gvisor"]["running"], 1)
        self.assert_nothing_left()

    def test_a_second_run_replaces_its_own_samples_only(self):
        os.mkdir(self.out)
        with open(os.path.join(self.out, "microvm-cold.jsonl"), "w") as f:
            f.write('{"ms": 5, "rc": 0}\n')
        for _ in range(2):
            self.assertEqual(self.bench("gvisor"), 0)
        s = self.summary()
        self.assertEqual((s["gvisor-start"]["n"], s["prepare"]["n"], s["microvm-cold"]["n"]), (1, 2, 1))
        self.assert_nothing_left()

    def test_a_failed_run_leaves_nothing(self):
        self.assertEqual(self.bench("gvisor", fail="bench-gsrc"), 1)
        self.assert_nothing_left()

    def test_vm_density_names_its_run_after_the_host(self):
        self.bench("vm-density")
        names = [n for n in os.listdir(self.out) if n.startswith("vm-density-")]
        self.assertEqual(len(names), 1)
        self.assertRegex(names[0], r"^vm-density-\d+g-\d+c\.jsonl$")


# A docker that runs `exec` commands as `sh -c` here, with /tmp as a folder.
FAKE_DOCKER = """#!/bin/bash
echo "$*" >>"$FAKE_STATE/calls"
case "$1" in
run) echo "$CUA_ENV_TOKEN" >"$FAKE_STATE/token"; echo cid1 ;;
container) exit 1 ;;
inspect) echo healthy ;;
exec) for a in "$@"; do last="$a"; done
  case "$last" in *"cat >"*) cat >/dev/null ;; *"wc -l"*) echo "${FAKE_LINES:-0}" ;; *grep*) exit "${FAKE_READY:-0}" ;; esac ;;
esac
"""


class StreamingSpace(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.tmp = os.path.join(self.dir, "tmp")
        os.mkdir(self.tmp)
        stub(self.dir, "docker", FAKE_DOCKER)
        stub(self.dir, "nc", "#!/bin/sh\n")
        stub(self.dir, "sleep", "#!/bin/sh\n")

    def run_script(self, *args, **env):
        env = dict(os.environ, PATH=f"{self.dir}:{os.environ['PATH']}", TMPDIR=self.tmp, FAKE_STATE=self.dir, **env)
        for k in ("CUA_BENCH_CONTAINER", "CUA_BENCH_DRIVER_BIN"):
            env.pop(k, None)
        path = os.path.join(HERE, "streaming", "scripts", "space.sh")
        return subprocess.run(["bash", path, *args], env=env, capture_output=True, text=True, umask=0o022)

    def read(self, name):
        with open(os.path.join(self.dir, name)) as f:
            return f.read()

    def test_the_token_is_strong_and_private(self):
        self.assertEqual(self.run_script("start").returncode, 0)
        token = self.read("token").strip()
        self.assertRegex(token, r"^bench-[0-9a-f]{48}$")
        self.assertNotIn(token, self.read("calls"))
        self.assertIn(f"CUA_ENV_TOKEN={token}", self.run_script("env").stdout)
        for folder, _, files in os.walk(self.tmp):
            for name in files:
                self.assertEqual(stat.S_IMODE(os.stat(folder).st_mode), 0o700, folder)
                self.assertEqual(stat.S_IMODE(os.stat(os.path.join(folder, name)).st_mode), 0o600, name)

    def test_a_planted_state_folder_is_refused(self):
        planted = os.path.join(self.dir, "planted")
        os.mkdir(planted)
        os.symlink(planted, os.path.join(self.tmp, f"cua-bench-space-{os.getuid()}"))
        self.assertNotEqual(self.run_script("start").returncode, 0)
        self.assertEqual(os.listdir(planted), [])

    def test_a_fixture_that_never_starts_is_an_error(self):
        self.assertEqual(self.run_script("start").returncode, 0)
        self.assertEqual(self.run_script("fixture", "video").returncode, 0)
        self.assertFalse(re.search(r"^cp ", self.read("calls"), re.M), "docker cp does not reach a gVisor guest")
        self.assertNotEqual(self.run_script("fixture", "video", FAKE_READY="1").returncode, 0)


if __name__ == "__main__":
    unittest.main()
