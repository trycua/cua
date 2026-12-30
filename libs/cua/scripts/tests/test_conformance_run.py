"""The conformance driver's own judgement (no Space, no daemon)."""

import importlib.util
import subprocess
import unittest
from argparse import Namespace
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "conformance" / "run.py"
spec = importlib.util.spec_from_file_location("conformance_run", SCRIPT)
conformance = importlib.util.module_from_spec(spec)
spec.loader.exec_module(conformance)

ENTRY = next(
    e
    for e in conformance.ENTRIES["entries"]
    if not e["not_runnable"]
    and any(c["case"] == "policy" and c["expect"] == "pass" for h in e["hosts"] for c in h["cases"])
)
HOST = next(h["os"] for h in ENTRY["hosts"] if any(c["case"] == "policy" and c["expect"] == "pass" for c in h["cases"]))


class FakeRun:
    """A runtime that holds every promise, and answers the metadata probe with `code`."""

    code = "000"

    def __init__(self, cua, home, mode, env, log):
        self.cua, self.home, self.env = cua, home, {}

    def start(self):
        return True

    def stop(self):
        pass

    def sh(self, *args, **_):
        if args[:2] == ("network", "log"):
            hit = '{"dst": "%s", "reason": "x", "last_unix": 1, "count": 1}'
            return 0, f"[{hit % '169.254.169.254:80'}, {hit % '1.1.1.1:80'}]", "", 1
        return 0, "", "", 1

    def exec(self, name, script, timeout=120):
        return 0, "200" if "npmjs" in script else self.code if "169.254" in script else "000", "", 1


class Metadata(unittest.TestCase):
    def policy(self, code):
        args = Namespace(
            cases="policy", image="i", private=False, entry_image=None, home_root="/tmp/cua-conf-test",
            tools=None, cua="cua", timeout=1, n=0, no_open_dns=True, keep_home=True,
        )  # fmt: skip
        with (
            mock.patch.object(conformance, "Run", type("R", (FakeRun,), {"code": code})),
            mock.patch.object(conformance, "HOST_OS", HOST),
            mock.patch.object(conformance, "host_addresses", return_value=[]),
            mock.patch.object(conformance, "teardown", return_value=(True, "")),
        ):
            return conformance.run_entry(ENTRY, args, None, lambda _: None)["policy"]

    def test_no_answer_is_blocked(self):
        self.assertEqual(self.policy("000")["status"], "pass")

    def test_any_status_is_reachable(self):
        for code in ("200", "401", "403", "404"):
            with self.subTest(code):
                row = self.policy(code)
                self.assertEqual(row["status"], "fail")
                self.assertIn("metadata", row["detail"])

    def test_a_probe_that_did_not_run_proves_nothing(self):
        self.assertEqual(self.policy("")["status"], "fail")


class Teardown(unittest.TestCase):
    def test_only_this_homes_runtimes_are_stopped(self):
        ps = "\n".join(
            [
                "  PID ARGS",
                "  101 /t/cua-vz /tmp/cua-conf/c1/vm/a",
                "  102 /t/cua-vz /tmp/cua-conf/c10/vm/a",
                "  103 qemu-system-x86_64 -L /tmp/cua-conf/c1",
                "  104 vim /tmp/cua-conf/c1/vm/a",
                "    1 qemu /tmp/cua-conf/c1/vm/a",
            ]
        )
        run = SimpleNamespace(home=Path("/tmp/cua-conf/c1"), sh=lambda *a, **k: (0, "", "", 1))
        clock = iter(range(0, 10_000, 100))
        with (
            mock.patch.object(conformance.subprocess, "run", return_value=SimpleNamespace(stdout=ps)),
            mock.patch.object(conformance.time, "monotonic", side_effect=lambda: next(clock)),
            mock.patch.object(conformance.time, "sleep"),
            mock.patch.object(conformance.os, "kill") as kill,
        ):
            ok, _ = conformance.teardown(run, ENTRY, "conf")
        self.assertFalse(ok)
        self.assertEqual([c.args for c in kill.call_args_list], [(101, 15), (103, 15)])


class Agent(unittest.TestCase):
    def test_a_stuck_agent_fails_its_own_case_only(self):
        rows = {}
        with mock.patch.object(conformance.subprocess, "run", side_effect=subprocess.TimeoutExpired("x", 1500)):
            conformance.row_agent(
                SimpleNamespace(cua="cua", env={}), ENTRY, "conf", Namespace(agent_python="python3"),
                lambda case, status, detail="", ms=None: rows.__setitem__(case, status), "i",
            )  # fmt: skip
        self.assertEqual(rows, {"agent": "fail"})


if __name__ == "__main__":
    unittest.main()
