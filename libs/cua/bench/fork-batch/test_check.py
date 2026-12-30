"""The perf guard's own logic (no VM): regressions fail, noise does not."""

import argparse
import asyncio
import contextlib
import importlib.util
import io
import os
import sys
import types
import unittest
from unittest import mock

import check

BASE = {
    "ok": 8,
    "parallel": 4,
    "groups_split": [],
    "fork_ms_p50": 1000,
    "fork_ms_p95": 2000,
    "first_ready_ms": 1500,
    "total_ms": 5000,
}


def result(**over):
    r = dict(BASE, failed=0, failures=[], peak_parallel={"local": 4})
    r.update(over)
    return r


class GuardTest(unittest.TestCase):
    def test_within_the_factor_passes(self):
        self.assertEqual(check.check(result(fork_ms_p50=1490, total_ms=7400), BASE, 1.5), [])

    def test_a_slow_fork_p50_fails(self):
        p = check.check(result(fork_ms_p50=1600), BASE, 1.5)
        self.assertEqual(len(p), 1)
        self.assertIn("fork_ms_p50 1600 ms", p[0])

    def test_failures_split_groups_and_parallelism_fail(self):
        p = check.check(
            result(failed=1, failures=["host_failed"], ok=7, groups_split=["w#0"], peak_parallel={"local": 5}),
            BASE,
            1.5,
        )
        text = "\n".join(p)
        for want in ("1 fork(s) failed", "7 ready forks", "groups split", "started 5 forks at once"):
            self.assertIn(want, text)

    def test_the_committed_baseline_has_its_profiles(self):
        import json
        from pathlib import Path

        b = json.loads(Path(check.__file__).with_name("baseline.json").read_text())
        self.assertIn("linux-kvm-gh", b["profiles"])
        for prof in b["profiles"].values():
            for key in check.TIMED:
                self.assertIsInstance(prof[key], int, key)


class FakeSandboxes:
    """A batch that reports one ready fork of two, then ends (or breaks)."""

    def __init__(self, error=None):
        self.error = error
        self.deleted, self.checkpoints = [], []
        item = types.SimpleNamespace(
            index=0, group=0, source="s", name="f0", host="local", space="space-0", error="", error_code="",
            attempt=1, elapsed_ms=5, fork_ms=5,
        )  # fmt: skip
        self.events = [
            types.SimpleNamespace(is_placement=lambda: False, is_sync=lambda: False, is_item=lambda: True, item=item)
        ]

    async def create(self, _):
        pass

    async def checkpoint(self, _name, ck, _pin):
        self.checkpoints.append(ck)

    async def pin_checkpoint(self, *_):
        pass

    async def delete_checkpoint(self, ck):
        self.checkpoints.remove(ck)

    async def delete(self, name):
        self.deleted.append(name)

    async def fork_many(self, *_):
        return self

    async def next(self):
        if self.events:
            return self.events.pop()
        if self.error:
            raise self.error
        return None


class BenchTest(unittest.TestCase):
    def bench(self, sbx):
        fake = mock.MagicMock(CuaError=RuntimeError)
        fake.connect.return_value = types.SimpleNamespace(sandboxes=lambda: sbx, spaces=lambda: sbx)
        path = os.path.join(os.path.dirname(os.path.abspath(__file__)), "bench.py")
        spec = importlib.util.spec_from_file_location("fork_batch_bench", path)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.dict(sys.modules, cua=fake):
            spec.loader.exec_module(module)
        args = argparse.Namespace(
            embedded=False, bake="vm:x", cpus=1, memory_mb=1, kind=None, runtime=None, fallback_dir=None,
            fallback_bucket=None, on="local", group_size=0, parallel=1, fork_cpus=1, worlds=None, source=None,
            count=2, keep=False,
        )  # fmt: skip
        with contextlib.redirect_stderr(io.StringIO()):
            return asyncio.run(module.run(args))

    def test_a_fork_that_was_never_reported_failed(self):
        out = self.bench(FakeSandboxes())
        self.assertEqual((out["ok"], out["failed"], out["failures"]), (1, 1, ["not_reported"]))

    def test_a_broken_batch_leaves_nothing(self):
        sbx = FakeSandboxes(error=ConnectionError("the daemon went away"))
        with self.assertRaises(ConnectionError):
            self.bench(sbx)
        self.assertIn("space-0", sbx.deleted)
        self.assertEqual(sbx.checkpoints, [])


if __name__ == "__main__":
    unittest.main()
