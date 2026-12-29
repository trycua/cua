# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Windows desktop contracts (no model): runs on a Windows interactive desktop with wxPython and pywinauto.

Through launch/windows_session.py, the real launcher:
* every BenchLab task is solvable through the GUI: the scripted oracle (windows/oracle.py, real input)
  passes the task's checker, with no GUI-only violation;
* an agent that does nothing fails the checker, and the sentinel measures all eight A22 criteria as held;
* a deliberate disturbance (focus steal, raise, pointer, clipboard) is seen by the sentinel.
"""

from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent
SESSION = BENCH / "launch" / "windows_session.py"
ORACLE = BENCH / "windows" / "oracle.py"
TASKS = ("MB-09", "MB-10", "MB-11", "IR-01", "IR-02", "IR-03", "IR-04")
sys.path.insert(0, str(BENCH))
sys.path.insert(0, str(BENCH / "probes" / "tests"))
import synth  # noqa: E402


def _available() -> bool:
    return sys.platform == "win32" and all(
        importlib.util.find_spec(m) is not None for m in ("wx", "pywinauto")
    )


def _retry_reason(task: str, row: dict) -> str | None:
    if (
        row.get("harness_error")
        or row["passed"]
        or row["gui_only"]["violation"]
        or row["timed_out"]
    ):
        return None
    # A UI Automation failure can stop the oracle before its final action.
    # The launcher still completed and supplied a verdict for this trial.
    if row["agent_exit"] != 0:
        return f"oracle exited {row['agent_exit']}"
    # A successful oracle can also lose its last click. Only accept the
    # known checker verdicts with *no* such event, never a wrong click.
    checks = row["evaluation"]["checks"]
    failed = {name for name, check in checks.items() if not check["passed"]}
    if task == "MB-10" and failed == {
        "clicked_target",
        "hover_genuine",
        "no_wrong_clicks",
        "overlay_visible_at_click",
        "single_click",
    }:
        check, detail = "single_click", "0 overlay click(s)"
    elif task == "IR-04" and failed == {"submitted_once", "submitted_values"}:
        check, detail = "submitted_once", "0 submit(s)"
    else:
        return None
    return detail if checks[check]["detail"] == detail else None


def _oracle_trial(trial, task: str, *, retry: bool) -> dict:
    agent = [sys.executable, str(ORACLE), "--mode", "{mode}", "--seed", "{seed}"]
    row = trial(task, "foreground", agent)
    reason = _retry_reason(task, row) if retry else None
    if not reason:
        return row
    print(f"::warning title=BenchLab oracle::{task}: {reason}. Retrying this task once.")
    return trial(task, "foreground", agent)


@unittest.skipUnless(_available(), "needs a Windows desktop with wxPython and pywinauto")
class WindowsDesktopTest(unittest.TestCase):
    def trial(self, task: str, condition: str, agent: list[str]) -> dict:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / task
            done = subprocess.run(
                [sys.executable, str(SESSION), "--task", task, "--run-index", "0",
                 "--condition", condition, "--out", str(out), "--timeout", "150", "--", *agent],
                capture_output=True, text=True, timeout=300,
            )  # fmt: skip
            self.assertEqual(done.returncode, 0, done.stdout + done.stderr)
            row = json.loads((out / "row.json").read_text("utf-8"))
            self.assertFalse(row.get("harness_error"), row.get("harness_error"))
            if row["agent_exit"] != 0:
                print(f"{task}: {done.stdout}{done.stderr}", file=sys.stderr)
            return row

    def test_oracle_solves_every_task(self) -> None:
        for task in TASKS:
            with self.subTest(task=task):
                row = _oracle_trial(
                    self.trial, task, retry=os.environ.get("CDB_RETRY_MISSED_ACTION") == "1"
                )
                self.assertEqual(row["agent_exit"], 0, task)
                failed = {
                    k: v["detail"]
                    for k, v in row["evaluation"]["checks"].items()
                    if not v["passed"]
                }
                self.assertTrue(row["checker_passed"], f"{task}: {failed}")
                self.assertFalse(row["gui_only"]["violation"], row["gui_only"])
                self.assertTrue(row["passed"])

    def test_hover_leave_rechecks_the_pointer_after_a_button_click(self) -> None:
        from windows import benchlab

        lab = Mock(inside=True, crossing=0)
        button = Mock()
        lab.zone.IsDescendant.side_effect = lambda target: target is button
        with (
            patch.object(benchlab.wx, "CallLater") as later,
            patch.object(benchlab.wx, "FindWindowAtPointer") as pointer,
        ):
            # Deliver each pending leave with no intervening enter event.
            for target in (lab.zone, button, None):
                benchlab.Lab.hover_leave(lab, Mock())
                pointer.return_value = target, (0, 0)
                later.call_args.args[1]()
                if target is not None:
                    lab.hover_set.assert_not_called()
            lab.hover_set.assert_called_once_with(False)

    def test_noop_fails_and_leaves_the_user_undisturbed(self) -> None:
        row = self.trial(
            "IR-02", "background", [sys.executable, "-c", "import time; time.sleep(8)"]
        )
        self.assertEqual(row["agent_exit"], 0)
        self.assertFalse(row["checker_passed"])
        self.assertTrue(row["sentinel_front_at_start"])
        self.assertEqual(row["a22"]["unmeasured"], [])
        self.assertTrue(row["a22"]["user_undisturbed"], row["a22"]["criteria"])

    def test_disturbance_is_seen(self) -> None:
        row = self.trial(
            "IR-02",
            "background",
            [sys.executable, str(ORACLE), "--mode", "{mode}", "--seed", "{seed}", "--disturb"],
        )
        self.assertEqual(row["agent_exit"], 0)
        criteria = row["a22"]["criteria"]
        for key in ("key_focus", "window_raised", "pointer", "clipboard", "activation"):
            self.assertFalse(criteria[key], key)
        self.assertFalse(row["a22"]["user_undisturbed"])


class OracleRetryTest(unittest.TestCase):
    def row(self, task: str, actions: int = 0) -> dict:
        # Use the actual checkers so the retry policy tracks their event counts.
        if task == "MB-10":
            sim = synth.Sim("hover", 1)
            sim.emit("mouse", phase="mouseEntered", region="hot_zone")
            sim.emit("overlay_shown")
            for _ in range(actions):
                sim.emit("overlay_click", name="wrong", overlay_visible=True)
            state = {
                "overlay_names": synth.C.derive_hover(1)["names"],
                "hover_enter_count": 1,
                "hover_exit_count": 0,
            }
        else:
            sim = synth.Sim("irconsent", 1)
            sim.emit("consent_shown")
            sim.emit("consent_answer", analytics=False, ads=False)
            for _ in range(actions):
                sim.emit("submit", email="wrong")
            state = {"consent_answers": [{}], "submit_count": actions}
        result = synth.evaluate(task, sim.mode, sim.seed, *sim.finish(state))
        return {
            "agent_exit": 0,
            "passed": result["passed"],
            "checker_passed": result["passed"],
            "timed_out": False,
            "gui_only": {"violation": False},
            "evaluation": result,
        }

    @patch("builtins.print")
    def test_only_the_missing_action_is_retried_once(self, notice: Mock) -> None:
        for task in ("MB-10", "IR-04"):
            missed = self.row(task)
            for second in (missed, {"checker_passed": True}):
                trial = Mock(side_effect=[missed, second])
                self.assertIs(_oracle_trial(trial, task, retry=True), second)
                self.assertEqual(trial.call_args_list, [trial.call_args] * 2)
            trial = Mock(return_value=missed)
            _oracle_trial(trial, task, retry=False)
            trial.assert_called_once()
            for row in (
                self.row(task, 1),
                self.row(task, 2),
                {**missed, "passed": True, "checker_passed": True},
                {**missed, "timed_out": True},
                {**missed, "gui_only": {"violation": True}},
            ):
                trial = Mock(return_value=row)
                _oracle_trial(trial, task, retry=True)
                trial.assert_called_once()
            missed["evaluation"]["checks"]["integrity"]["passed"] = False
            trial = Mock(return_value=missed)
            _oracle_trial(trial, task, retry=True)
            trial.assert_called_once()
        self.assertEqual(notice.call_count, 4)

    @patch.dict(os.environ, CDB_RETRY_MISSED_ACTION="1")
    @patch("builtins.print")
    def test_oracle_exit_is_checked_after_the_retry_but_launcher_errors_are_final(
        self, notice: Mock
    ) -> None:
        # Exercise trial() itself. Mocking its return value would miss an
        # assertion that fires before the retry wrapper ever sees the row.
        failed = {
            "agent_exit": 1,
            "passed": False,
            "harness_error": None,
            "timed_out": False,
            "gui_only": {"violation": False},
            "checker_passed": False,
            "evaluation": {"checks": {}},
        }
        passed = {**failed, "agent_exit": 0, "passed": True, "checker_passed": True}
        rows = []

        def launch(argv, **kwargs):
            row = rows.pop(0)
            out = Path(argv[argv.index("--out") + 1])
            out.mkdir()
            (out / "row.json").write_text(json.dumps(row), encoding="utf-8")
            return subprocess.CompletedProcess(argv, 3 if row["harness_error"] else 0, "", "")

        case = WindowsDesktopTest("test_oracle_solves_every_task")
        with (
            patch.object(sys.modules[__name__], "TASKS", ("IR-03",)),
            patch.object(subprocess, "run", side_effect=launch),
        ):
            rows[:] = [failed, passed]
            case.test_oracle_solves_every_task()
            self.assertFalse(rows)
            self.assertTrue(any("::warning" in str(call) for call in notice.call_args_list))
            rows[:] = [failed, failed]
            with self.assertRaisesRegex(AssertionError, "IR-03"):
                case.test_oracle_solves_every_task()
            self.assertFalse(rows)
            for fatal in (
                {"harness_error": "BenchLab did not start"},
                {**failed, "timed_out": True},
                {**failed, "gui_only": {"violation": True}},
                {**passed, "agent_exit": 1},
            ):
                rows[:] = [fatal, passed]
                with self.assertRaises(AssertionError):
                    case.test_oracle_solves_every_task()
                self.assertEqual(rows, [passed])


if __name__ == "__main__":
    unittest.main()
