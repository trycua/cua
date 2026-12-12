# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""tools/capability_gate.py on synthetic result sets, including a mutation check (inject one loss, expect the gate to fail)."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE / "tools"))

import capability_gate as gate  # noqa: E402

REFUSAL = json.dumps(
    {
        "code": "background_unavailable",
        "reason": "popup_menu_would_raise_window",
        "effect": "refused",
    }
)


def call_events(calls: list[tuple[str, dict, str, bool]]) -> str:
    """claude-stream.tsv text: one tool_use and one tool_result per (name, input, result, is_error)."""
    lines = []
    for i, (name, inp, result, is_error) in enumerate(calls):
        lines.append(
            "0\t"
            + json.dumps(
                {
                    "type": "assistant",
                    "message": {
                        "content": [{"type": "tool_use", "id": f"t{i}", "name": name, "input": inp}]
                    },
                }
            )
        )
        lines.append(
            "0\t"
            + json.dumps(
                {
                    "type": "user",
                    "message": {
                        "content": [
                            {
                                "type": "tool_result",
                                "tool_use_id": f"t{i}",
                                "content": result,
                                "is_error": is_error,
                            }
                        ]
                    },
                }
            )
        )
    return "\n".join(lines) + "\n"


def write_run(root: Path, trials: list[dict]) -> Path:
    """trials: {arm, task, passed, calls?}. Writes results.jsonl and a stream per trial that has calls."""
    root.mkdir(parents=True, exist_ok=True)
    rows = []
    for i, t in enumerate(trials):
        tid = f"{t['arm']}-{t['task']}-{i}"
        rows.append(
            {
                "trial_id": tid,
                "arm": t["arm"],
                "task": t["task"],
                "passed": t["passed"],
                "status": "completed",
            }
        )
        if "calls" in t:
            d = root / "trials" / tid / "a1"
            d.mkdir(parents=True)
            (d / "claude-stream.tsv").write_text(call_events(t["calls"]))
    (root / "results.jsonl").write_text("\n".join(json.dumps(r) for r in rows) + "\n")
    return root


STATE = (
    "mcp__cua__get_window_state",
    {"pid": 1},
    '[3] AXButton "Next"\n[9] AXMenuButton "Actions"',
    False,
)
OK = ("mcp__cua__click", {"element_token": "s:3"}, '{"effect":"verified"}', False)
MENU_OK = ("mcp__cua__click", {"element_token": "s:9"}, "pressed", False)
MENU_REFUSED = ("mcp__cua__click", {"element_token": "s:9"}, REFUSAL, True)
TYPE_FG_OK = ("mcp__cua__type_text", {"delivery_mode": "foreground", "text": "a"}, "ok", False)


def baseline(n: int = 4) -> list[dict]:
    t = []
    for task in ("IR-01", "MB-09"):
        for _ in range(n):
            t.append(
                {
                    "arm": "a",
                    "task": task,
                    "passed": True,
                    "calls": [STATE, OK, MENU_OK, TYPE_FG_OK],
                }
            )
    return t


def run_gate(prev: Path, cand: Path, *extra: str) -> tuple[int, str]:
    out = io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
        rc = gate.main([str(prev), str(cand), *extra])
    return rc, out.getvalue()


class GateTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.prev = write_run(self.tmp / "prev", baseline())

    def cand(self, trials: list[dict]) -> Path:
        self.n = getattr(self, "n", 0) + 1
        return write_run(self.tmp / f"cand{self.n}", trials)

    def test_identical_and_improved_pass(self) -> None:
        rc, out = run_gate(self.prev, self.cand(baseline()))
        self.assertEqual(rc, 0, out)
        better = baseline() + [{"arm": "a", "task": "NEW", "passed": True, "calls": [OK]}]
        rc, out = run_gate(self.prev, write_run(self.tmp / "c2", better))
        self.assertEqual(rc, 0, out)

    def test_task_loss(self) -> None:
        trials = baseline()
        for t in trials:
            if t["task"] == "MB-09":
                t["passed"] = False
        rc, out = run_gate(self.prev, self.cand(trials))
        self.assertEqual(rc, 1)
        self.assertIn("LOST 4/4 -> 0/4", out)

    def test_significant_drop_but_not_a_flake(self) -> None:
        prev = write_run(
            self.tmp / "p20", [{"arm": "a", "task": "T", "passed": True} for _ in range(20)]
        )
        flake = [{"arm": "a", "task": "T", "passed": i < 17} for i in range(20)]
        rc, _ = run_gate(prev, write_run(self.tmp / "c17", flake))
        self.assertEqual(rc, 0)  # 20/20 -> 17/20: intervals overlap
        half = [{"arm": "a", "task": "T", "passed": i < 8} for i in range(20)]
        rc, out = run_gate(prev, write_run(self.tmp / "c8", half))
        self.assertEqual(rc, 1)
        self.assertIn("DROP 20/20 -> 8/20", out)

    def test_missing_task_and_allow_missing(self) -> None:
        rc, out = run_gate(self.prev, self.cand([t for t in baseline() if t["task"] == "IR-01"]))
        self.assertEqual(rc, 1)
        self.assertIn("not run now", out)
        rc, _ = run_gate(
            self.prev, self.cand([t for t in baseline() if t["task"] == "IR-01"]), "--allow-missing"
        )
        self.assertEqual(rc, 0)

    def test_route_that_now_refuses_and_new_code(self) -> None:
        trials = baseline()
        for t in trials:  # tasks still pass (the agent found another way) but the route is closed
            t["calls"] = [STATE, OK, MENU_REFUSED, TYPE_FG_OK]
        rc, out = run_gate(self.prev, self.cand(trials))
        self.assertEqual(rc, 1)
        self.assertIn("route", out)
        self.assertIn("click/AXMenuButton [default]", out)
        self.assertIn("background_unavailable", out)
        self.assertIn("popup_menu_would_raise_window", out)
        self.assertIn("new refusal code", out)

    def test_new_code_only_when_route_still_works(self) -> None:
        trials = baseline()
        trials[0]["calls"] = [
            STATE,
            OK,
            MENU_OK,
            MENU_REFUSED,
        ]  # one trial refuses, the route still succeeds elsewhere
        rc, out = run_gate(self.prev, self.cand(trials))
        self.assertEqual(rc, 1)
        self.assertNotIn("\nroute ", out)
        self.assertIn("new refusal code", out)

    def test_unstructured_refusal_text_is_recognised(self) -> None:
        c = gate.classify_call(
            {
                "name": "mcp__cua__click",
                "input": {},
                "result": "Not changed: ... popup_menu_would_raise_window ...",
                "error": True,
            }
        )
        self.assertFalse(c["ok"])
        self.assertEqual(c["codes"], ["popup_menu_would_raise_window"])
        plain = gate.classify_call(
            {"name": "mcp__cua__click", "input": {}, "result": "no such element", "error": True}
        )
        self.assertEqual((plain["effect"], plain["codes"]), ("error", []))

    def test_allowlist_needs_reasons_and_waives(self) -> None:
        trials = baseline()
        for t in trials:
            t["calls"] = [STATE, OK, MENU_REFUSED, TYPE_FG_OK]
        cand = self.cand(trials)
        bad = self.tmp / "bad.json"
        bad.write_text(
            json.dumps({"allow": [{"kind": "route", "tool": "click", "role": "AXMenuButton"}]})
        )
        rc, _ = run_gate(self.prev, cand, "--allowlist", str(bad))
        self.assertEqual(rc, 2)
        ok = self.tmp / "ok.json"
        ok.write_text(
            json.dumps(
                {
                    "allow": [
                        {
                            "kind": "route",
                            "tool": "click",
                            "role": "AXMenuButton",
                            "reason": "menu press moved to invoke_menu",
                        },
                        {"kind": "code", "code": "background_unavailable", "reason": "same change"},
                        {
                            "kind": "code",
                            "code": "popup_menu_would_raise_window",
                            "reason": "same change",
                        },
                        {"kind": "task", "task": "nothing", "reason": "stale on purpose"},
                    ]
                }
            )
        )
        rc, out = run_gate(self.prev, cand, "--allowlist", str(ok))
        self.assertEqual(rc, 0, out)
        self.assertIn("menu press moved to invoke_menu", out)

    def test_sidecar_round_trip_and_unmeasured(self) -> None:
        trials = baseline()
        cand = self.cand(trials)
        self.assertEqual(gate.write_sidecars(cand), 8)
        for stream in cand.rglob("claude-stream.tsv"):
            stream.unlink()  # the sidecar alone must be enough
        rc, _ = run_gate(self.prev, cand)
        self.assertEqual(rc, 0)
        side = json.loads(next(cand.rglob(gate.SIDECAR)).read_text())
        self.assertIn("routes", side)
        # rows with no call data are unmeasured, never a route regression
        bare = write_run(
            self.tmp / "bare", [{"arm": "a", "task": t, "passed": True} for t in ("IR-01", "MB-09")]
        )
        rc, out = run_gate(self.prev, bare)
        self.assertEqual(rc, 0, out)

    def test_bad_input_is_exit_2(self) -> None:
        empty = self.tmp / "empty"
        empty.mkdir()
        rc, _ = run_gate(self.prev, empty)
        self.assertEqual(rc, 2)

    def test_mutation_every_injected_loss_is_caught(self) -> None:
        """Start from an identical candidate (gate passes) and inject each loss alone: every one must fail the gate."""

        def lose_task(ts: list[dict]) -> None:
            for t in ts:
                t["passed"] = t["passed"] and t["task"] != "IR-01"

        def close_route(ts: list[dict]) -> None:
            for t in ts:
                t["calls"] = [STATE, OK, MENU_REFUSED, TYPE_FG_OK]

        def new_code(ts: list[dict]) -> None:
            ts[0]["calls"] = [STATE, OK, MENU_OK, TYPE_FG_OK, MENU_REFUSED]

        def drop_task(ts: list[dict]) -> None:
            ts[:] = [t for t in ts if t["task"] != "MB-09"]

        for name, mutate in {
            "task": lose_task,
            "route": close_route,
            "code": new_code,
            "missing": drop_task,
        }.items():
            trials = baseline()
            self.assertEqual(
                run_gate(self.prev, write_run(self.tmp / f"clean-{name}", trials))[0], 0
            )
            mutate(trials)
            rc, out = run_gate(self.prev, write_run(self.tmp / f"mut-{name}", trials))
            self.assertEqual(rc, 1, f"{name}: {out}")


if __name__ == "__main__":
    unittest.main()
