# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""A22 secondary columns (tools/a22_secondary.py): additive, agree with the registered rule, flash vs real raise."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE / "tools"))
sys.path.insert(0, str(HERE / "swift"))

import a22_secondary as sec  # noqa: E402
import summarize_sentinel  # noqa: E402

T0 = 1_760_000_000_000.0


def log_with_raise(path: Path, run_lengths: list[int], gap: int = 4) -> None:
    """Armed log whose 20 Hz samples carry a foreign window above the user's in runs of the given lengths."""
    lines = [{"ev": "start", "t": T0, "armed": False}]
    t = T0
    base = {
        "mouse": [1, 1],
        "front": {"bid": "ai.cua.benchsentinel", "pid": 1},
        "active": True,
        "key": True,
        "idle": {"move": 5, "down": 5, "key": 5, "scroll": 5},
        "clip": 7,
        "onspace": True,
        "sheet": False,
    }

    def add(ev, above):
        nonlocal t
        t += 50
        line = {"ev": ev, "t": t, "armed": ev != "disarmed" and True, **base, "above_n": len(above)}
        if above:
            line["above"] = above
        lines.append(line)

    add("armed", [])
    for n in run_lengths:
        for _ in range(gap):
            add("s", [])
        for _ in range(n):
            add("s", ["BenchLab"])
    for _ in range(gap):
        add("s", [])
    add("disarmed", [])
    path.write_text("\n".join(json.dumps(x) for x in lines) + "\n")


ALL_TRUE = dict.fromkeys(
    (
        "key_focus",
        "window_raised",
        "typing",
        "pointer",
        "clipboard",
        "space",
        "dialog",
        "activation",
    ),
    True,
)


class SecondaryTests(unittest.TestCase):
    def runs(self, lengths):
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "sentinel.jsonl"
            log_with_raise(p, lengths)
            return sec.raise_runs(p), summarize_sentinel.summarize(str(p))

    def test_registered_episode_count_matches_the_registered_scorer(self):
        for lengths in ([], [1], [3], [1, 1, 5], [2, 1]):
            ours, reg = self.runs(lengths)
            self.assertEqual(ours["registered_episodes"], reg["windows_raised"], lengths)

    def test_one_sample_flash_is_a_flash_and_a_real_raise_is_not(self):
        ours, reg = self.runs([1])
        self.assertEqual((reg["windows_raised"], ours["longest_run"], ours["runs_ge2"]), (1, 1, 0))
        crit = {**ALL_TRUE, "window_raised": False}
        col = sec.secondary(crit, True, ours)
        self.assertTrue(col["a22s_window_raised_dwell2"])
        self.assertTrue(col["a22s_flash_only"])
        self.assertTrue(col["a22s_background_completion"])
        ours, _ = self.runs([3])
        col = sec.secondary(crit, True, ours)
        self.assertFalse(col["a22s_window_raised_dwell2"])
        self.assertFalse(col["a22s_background_completion"])

    def test_without_a_log_the_dwell_column_is_the_registered_one(self):
        col = sec.secondary({**ALL_TRUE, "window_raised": False}, True, None)
        self.assertFalse(col["a22s_window_raised_dwell2"])
        self.assertFalse(col["a22s_dwell_from_log"])

    def test_merge_is_pure_regrouping_of_the_registered_rule(self):
        import itertools

        keys = list(ALL_TRUE)
        for bits in itertools.product([True, False, None], repeat=len(keys)):
            crit = dict(zip(keys, bits))
            col = sec.secondary(crit, True, None)
            self.assertEqual(
                col["a22s_undisturbed_nodwell"] is True, sec.registered_undisturbed(crit), crit
            )

    def test_unmeasured_stays_none(self):
        col = sec.secondary({**ALL_TRUE, "typing": None}, True, None)
        self.assertIsNone(col["a22s_focus_event"])
        self.assertIsNone(col["a22s_undisturbed"])
        self.assertFalse(col["a22s_background_completion"])

    def test_focus_event_merges_the_three_criteria(self):
        for lost in ("key_focus", "typing", "activation"):
            col = sec.secondary({**ALL_TRUE, lost: False}, True, None)
            self.assertFalse(col["a22s_focus_event"])
        self.assertTrue(sec.secondary(ALL_TRUE, True, None)["a22s_focus_event"])


if __name__ == "__main__":
    unittest.main()
