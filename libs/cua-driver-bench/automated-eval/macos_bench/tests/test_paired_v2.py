# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Paired base/candidate report (tools/paired_v2.py) through the analyze_v2 CLI on tiny synthetic run sets."""

from __future__ import annotations

import contextlib
import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE / "tools"))
sys.path.insert(0, str(HERE))

import analyze_v2  # noqa: E402
import paired_v2  # noqa: E402

BASE_SHA, CAND_SHA = "a" * 40, "b" * 40


def row(task, seed, passed, cost, wall, rev, category="multi_app", **extra):
    out = {
        "bench_version": 2,
        "final": True,
        "excluded": False,
        "trial_id": f"{task}-{seed}-{rev[:1]}",
        "attempt": 1,
        "task": task,
        "seed": seed,
        "platform": "linux",
        "arm": "cc-cua-driver-script",
        "condition": "foreground",
        "model": "m",
        "effort": "medium",
        "max_turns": 45,
        "timeout_s": 360,
        "category": category,
        "cua_driver_git_sha": rev,
        "passed": passed,
        "passed_raw": passed,
        "turns": 3,
        "cost_usd": cost,
        "agent_wall_s": wall,
        "background": {"measured": False},
        "gui_only": {"violation": False},
    }
    out.update(extra)
    return out


def write(dirpath: Path, rows) -> Path:
    dirpath.mkdir(parents=True)
    (dirpath / "results.jsonl").write_text("".join(json.dumps(r) + "\n" for r in rows))
    return dirpath


def cli(*argv: str) -> tuple[int, str, str]:
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        try:
            code = analyze_v2.main(list(argv))
        except SystemExit as exc:
            code = exc.code
    return code, out.getvalue(), err.getvalue()


class PairedReportTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        # Candidate: two correct trials (10 s/$1, 20 s/$2) and one failed (30 s/$3) => 2/3, $3 per correct,
        # 2 / (60 s / 3600) = 120 correct per serial agent-wall-hour.
        self.base_rows = [
            row("MB-01", 1, True, 2.0, 40.0, BASE_SHA),
            row("MB-01", 2, False, 2.0, 40.0, BASE_SHA),
            row("MB-02", 1, False, 2.0, 40.0, BASE_SHA, category="precision"),
            row("MB-03", 7, True, 1.0, 10.0, BASE_SHA),  # only in base
            # a retried infrastructure attempt, then an excluded final row
            row("MB-04", 1, False, None, None, BASE_SHA, final=False, attempt=1),
            row(
                "MB-04", 1, False, None, None, BASE_SHA, attempt=2, excluded=True,
                excluded_reason="infra_failure:overloaded",
            ),
        ]  # fmt: skip
        self.cand_rows = [
            row("MB-01", 1, True, 1.0, 10.0, CAND_SHA),
            row("MB-01", 2, True, 2.0, 20.0, CAND_SHA),
            row("MB-02", 1, False, 3.0, 30.0, CAND_SHA, category="precision"),
            row("MB-04", 1, True, 1.0, 10.0, CAND_SHA),
        ]
        self.base = write(self.tmp / "base", self.base_rows)
        self.cand = write(self.tmp / "cand", self.cand_rows)

    def report(self, base=None, cand=None):
        return paired_v2.paired_report(
            base if base is not None else self.base_rows,
            cand if cand is not None else self.cand_rows,
        )

    def test_cli_efficiency_counts_coverage_and_unmatched(self) -> None:
        out_json = self.tmp / "paired.json"
        code, out, _ = cli(
            "--paired-base", str(self.base), "--paired-candidate", str(self.cand),
            "--paired-json", str(out_json),
        )  # fmt: skip
        self.assertEqual(code, 0)
        rep = json.loads(out_json.read_text())
        cand = rep["efficiency"]["candidate"]
        self.assertEqual((cand["correct"], cand["measured"]), (2, 3))
        self.assertEqual(cand["cost_per_correct_usd"], 3.0)
        self.assertEqual(cand["correct_per_serial_agent_wall_hour"], 120.0)
        self.assertIn("| candidate | 2/3 | $3.00 | 120.00 |", out)
        self.assertIn("Cost per correct", out)
        self.assertIn("Correct per serial agent-wall-hour", out)
        self.assertEqual(
            rep["counts"]["base"],
            {
                "attempted": 6,
                "final": 5,
                "excluded": 1,
                "excluded_reasons": {"infra_failure:overloaded": 1},
            },
        )
        self.assertEqual(rep["coverage"], {
            "keys": 5, "measured_pairs": 3, "unmatched": 1, "unmeasured": 1, "rate": 0.6,
        })  # fmt: skip
        self.assertEqual(rep["unmatched"][0]["only_in"], "base")
        self.assertIn("only in base: MB-03-7-a", out)
        self.assertIn("base excluded: infra_failure:overloaded", out)
        self.assertEqual(rep["revisions"], {"base": BASE_SHA, "candidate": CAND_SHA})

    def test_deltas_cluster_by_family_and_seed(self) -> None:
        rep = self.report()
        d = rep["deltas"]["correct"]
        self.assertEqual(d["pairs"], 3)
        self.assertAlmostEqual(d["by_family"]["mean"], 1 / 3, places=3)
        self.assertEqual(d["by_family"]["clusters"], 2)
        self.assertIsNotNone(d["by_family"]["ci95"])
        self.assertEqual(d["by_seed"]["clusters"], 2)
        # precision has one task: no generalization claim
        self.assertEqual(rep["by_family"]["precision"]["claim"], paired_v2.NO_CLAIM)
        self.assertIsNone(rep["generalization"])

    def test_single_family_has_no_interval_or_claim(self) -> None:
        base = [r for r in self.base_rows if r["task"] == "MB-01"]
        cand = [r for r in self.cand_rows if r["task"] == "MB-01"]
        rep = self.report(base, cand)
        self.assertIsNone(rep["deltas"]["correct"]["by_family"]["ci95"])
        self.assertEqual(rep["generalization"], paired_v2.NO_CLAIM)
        self.assertIn(paired_v2.NO_CLAIM, paired_v2.markdown_section(rep))

    def test_zero_full_passes_leaves_cost_per_correct_undefined(self) -> None:
        cand = [dict(r, passed=False) for r in self.cand_rows]
        eff = self.report(cand=cand)["efficiency"]["candidate"]
        self.assertEqual(eff["correct"], 0)
        self.assertIsNone(eff["cost_per_correct_usd"])
        self.assertEqual(eff["cost_per_correct_note"], "undefined: no full pass")
        self.assertEqual(eff["correct_per_serial_agent_wall_hour"], 0.0)

    def test_missing_cost_prevents_a_complete_cost_ratio(self) -> None:
        cand = [dict(r) for r in self.cand_rows]
        cand[2]["cost_usd"] = None
        rep = self.report(cand=cand)
        eff = rep["efficiency"]["candidate"]
        self.assertIsNone(eff["cost_per_correct_usd"])
        self.assertIsNone(eff["cost_usd_total"])
        self.assertIn("incomplete", eff["cost_per_correct_note"])
        self.assertIsNone(rep["candidate_over_base"]["cost_per_correct_usd"])
        self.assertEqual(rep["deltas"]["cost_usd"]["unmeasured_pairs"], 1)

    def test_background_uses_the_a22_full_pass(self) -> None:
        # passed, but a background trial that was not measured is not a full pass (fail closed)
        r = row("MB-01", 1, True, 1.0, 10.0, CAND_SHA, condition="background",
                multiplayer={"background_completion": False})  # fmt: skip
        self.assertFalse(paired_v2.full_pass(r))
        r["multiplayer"] = {"background_completion": True}
        self.assertTrue(paired_v2.full_pass(r))

    def assert_refused(self, base, cand, needle: str) -> None:
        with self.assertRaises(paired_v2.PairingError) as ctx:
            self.report(base, cand)
        self.assertTrue(any(needle in p for p in ctx.exception.problems), ctx.exception.problems)

    def test_refuses_duplicate_unknown_and_incompatible_keys(self) -> None:
        self.assert_refused(self.base_rows + [dict(self.base_rows[0], trial_id="dup")], None,
                            "duplicate pairing key")  # fmt: skip
        self.assert_refused([dict(self.base_rows[0], seed=None)], None, "unknown pairing key")
        self.assert_refused([dict(self.base_rows[0], category="nope")], None, "category=nope")
        self.assert_refused([dict(self.base_rows[0], condition="sideways")], None, "condition=")
        self.assert_refused(None, [dict(r, cua_driver_git_sha=BASE_SHA) for r in self.cand_rows],
                            "share revision")  # fmt: skip
        self.assert_refused(None, self.cand_rows + [row("MB-09", 1, True, 1, 1, "c" * 40)],
                            "mixes revisions")  # fmt: skip
        self.assert_refused([dict(self.base_rows[0], cua_driver_git_sha=None)], None,
                            "no cua_driver_git_sha")  # fmt: skip

    def test_cli_refusal_exits_2(self) -> None:
        same = write(
            self.tmp / "same", [dict(r, cua_driver_git_sha=BASE_SHA) for r in self.cand_rows]
        )
        code, out, err = cli("--paired-base", str(self.base), "--paired-candidate", str(same))
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("share revision", err)
        code, _, _ = cli("--paired-base", str(self.base))
        self.assertEqual(code, 2)
        code, _, _ = cli()
        self.assertEqual(code, 2)

    def test_legacy_report_unchanged(self) -> None:
        legacy_json = self.tmp / "legacy.json"
        _, legacy, _ = cli(str(self.base), str(self.cand), "--json", str(legacy_json))
        with_json = self.tmp / "with.json"
        code, combined, _ = cli(
            str(self.base), str(self.cand), "--json", str(with_json),
            "--paired-base", str(self.base), "--paired-candidate", str(self.cand),
        )  # fmt: skip
        self.assertEqual(code, 0)
        self.assertTrue(combined.startswith(legacy))
        self.assertIn("## Paired base/candidate comparison", combined[len(legacy) :])
        self.assertEqual(legacy_json.read_text(), with_json.read_text())

    def test_script_entry_point(self) -> None:
        proc = subprocess.run(
            [sys.executable, str(HERE / "tools" / "analyze_v2.py"),
             "--paired-base", str(self.base), "--paired-candidate", str(self.cand)],
            capture_output=True, text=True, check=False,
        )  # fmt: skip
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("| candidate | 2/3 | $3.00 | 120.00 |", proc.stdout)


if __name__ == "__main__":
    unittest.main()
