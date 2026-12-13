# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""tools/controls/oracle.py and controls_ui.report on synthetic sentinel logs and gesture tapes (no GUI, no driver)."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE / "tools" / "controls"))

import controls_ui  # noqa: E402
import oracle  # noqa: E402

T0 = 1_760_000_000_000.0
USER = oracle.SENTINEL_BID
HELPER_PID = 4242


def sentinel(
    n: int = 100,
    above: dict[int, list[str]] | None = None,
    key_lost_at: int | None = None,
    front_at: dict[int, str] | None = None,
    keys_at: list[int] | None = None,
) -> list[dict]:
    """n samples at 20 Hz from T0; `above[i]` = foreign owners above the user's window at sample i."""
    above, front_at, keys_at = above or {}, front_at or {}, keys_at or []
    lines = [{"ev": "start", "t": T0 - 1, "armed": True}]
    for i in range(n):
        s = {
            "ev": "s",
            "t": T0 + i * 50,
            "armed": True,
            "front": {"bid": front_at.get(i, USER), "pid": 1},
            "active": True,
            "key": not (key_lost_at is not None and i >= key_lost_at),
            "above_n": len(above.get(i, [])),
        }
        if i in above:
            s["above"] = above[i]
        lines.append(s)
    lines += [{"ev": "keyDown", "t": T0 + i * 50 + 5, "chars": "a", "keyCode": 0} for i in keys_at]
    return sorted(lines, key=lambda x: x["t"])


def window(lines: list[dict], a: int = 0, b: int = 99) -> dict:
    return oracle.window_stats(lines, T0 + a * 50, T0 + b * 50)


def tape(
    variant: str = "drag",
    ptr_dev: dict[int, tuple[float, float]] | None = None,
    keys_sent: int = 0,
    foreign: int = 0,
    user_moves: bool = True,
) -> list[dict]:
    ptr_dev = ptr_dev or {}
    t = [
        {"ev": "start", "t": T0, "pid": HELPER_PID},
        {"ev": "user_pos", "t": T0, "x": 1100.0, "y": 700.0},
        {"ev": "gesture_down", "t": T0 + 10},
    ]
    x = 1100.0
    for i in range(1, 90):
        if (
            user_moves and variant == "drag" and i % 2 == 0
        ):  # the helper itself drags 3 px: must not count
            x = 1103.0 if x == 1100.0 else 1100.0
            t.append({"ev": "user_pos", "t": T0 + i * 50 - 1, "x": x, "y": 700.0})
            t.append(
                {
                    "ev": "hid",
                    "t": T0 + i * 50,
                    "type": "mouseDragged",
                    "pid": HELPER_PID,
                    "tag": oracle.USER_TAG,
                    "x": x,
                    "y": 700.0,
                }
            )
        px, py = ptr_dev.get(i, (x, 700.0))
        t.append({"ev": "ptr", "t": T0 + i * 50 + 2, "x": px, "y": py, "held": True})
    t += [{"ev": "key_sent", "t": T0 + 100 + k, "chars": "a"} for k in range(keys_sent)]
    t += [
        {"ev": "hid", "t": T0 + 500 + k, "type": "mouseMoved", "pid": 999, "tag": 0, "x": 5, "y": 5}
        for k in range(foreign)
    ]
    t.append({"ev": "gesture_up", "t": T0 + 4500})
    return t


class MenuOracle(unittest.TestCase):
    def verdict(
        self, lines: list[dict], chosen: list[str], results: list[dict] | None = None
    ) -> dict:
        return oracle.menu_verdict(window(lines), chosen, "Pin", results or [])

    def test_clean_press_passes(self) -> None:
        self.assertEqual(self.verdict(sentinel(), ["Pin"])["verdict"], "PASS")

    def test_persistent_raise_fails_but_one_sample_flash_does_not(self) -> None:
        self.assertEqual(
            self.verdict(sentinel(above={10: ["Foreign"], 11: ["Foreign"]}), ["Pin"])["verdict"],
            "FAIL_RAISE_PERSISTED",
        )
        flash = self.verdict(sentinel(above={10: ["Foreign"]}), ["Pin"])
        self.assertEqual(flash["verdict"], "PASS")
        self.assertTrue(flash["flash_only"])

    def test_non_consecutive_samples_are_not_persistent(self) -> None:
        self.assertEqual(
            self.verdict(sentinel(above={10: ["F"], 12: ["F"]}), ["Pin"])["verdict"], "PASS"
        )

    def test_overlay_owner_is_not_a_raise(self) -> None:
        self.assertEqual(
            self.verdict(sentinel(above={10: ["cua-driver"], 11: ["cua-driver"]}), ["Pin"])[
                "verdict"
            ],
            "PASS",
        )

    def test_stolen_key_focus_or_front_fails(self) -> None:
        self.assertEqual(
            self.verdict(sentinel(key_lost_at=30), ["Pin"])["verdict"], "FAIL_KEY_FOCUS"
        )
        self.assertEqual(
            self.verdict(sentinel(front_at={40: "ai.cua.benchlab"}), ["Pin"])["verdict"],
            "FAIL_KEY_FOCUS",
        )

    def test_refusal_reports_codes_not_pass(self) -> None:
        refusal = {
            "is_error": True,
            "text": '{"code":"background_unavailable","reason":"popup_menu_would_raise_window","effect":"refused"}',
        }
        v = self.verdict(sentinel(), [], [refusal])
        self.assertEqual(v["verdict"], "REFUSED")
        self.assertEqual(
            v["refusal_codes"], ["background_unavailable", "popup_menu_would_raise_window"]
        )
        self.assertEqual(self.verdict(sentinel(), [])["verdict"], "NOT_CHOSEN")

    def test_a_chosen_item_does_not_excuse_a_raise(self) -> None:
        self.assertFalse(
            self.verdict(sentinel(above={5: ["F"], 6: ["F"], 7: ["F"]}), ["Pin"])["passed"]
        )


class GestureOracle(unittest.TestCase):
    def verdict(self, lines: list[dict], tp: list[dict], variant: str = "drag") -> dict:
        return oracle.gesture_verdict(window(lines, 0, 90), tp, variant, HELPER_PID)

    def test_clean_gesture(self) -> None:
        v = self.verdict(sentinel(), tape())
        self.assertEqual(v["verdict"], "CLEAN", v)
        self.assertEqual(v["pointer_deviation_px"], 0.0)

    def test_helpers_own_drag_motion_is_not_a_disturbance(self) -> None:
        self.assertEqual(self.verdict(sentinel(), tape(user_moves=True))["verdict"], "CLEAN")

    def test_foreign_events_on_the_tap_are_listed_not_counted(self) -> None:
        v = self.verdict(sentinel(), tape(foreign=7))
        self.assertEqual((v["verdict"], v["foreign_events_on_tap"]), ("CLEAN", 7))
        self.assertGreater(v["user_events"], 0)

    def test_even_one_frame_raise_is_a_disturbance_mid_gesture(self) -> None:
        v = self.verdict(sentinel(above={20: ["BenchLab"]}), tape())
        self.assertTrue(v["flags"]["raise"])
        self.assertEqual(v["verdict"], "DISTURBED")

    def test_pointer_moved_by_someone_else(self) -> None:
        v = self.verdict(sentinel(), tape(ptr_dev={30: (1150.0, 750.0)}))
        self.assertTrue(v["flags"]["pointer_moved"])

    def test_focus_change(self) -> None:
        self.assertTrue(self.verdict(sentinel(key_lost_at=20), tape())["flags"]["focus_change"])
        self.assertTrue(
            self.verdict(sentinel(front_at={20: "com.apple.finder"}), tape())["flags"][
                "focus_change"
            ]
        )

    def test_typing_lost(self) -> None:
        got = sentinel(keys_at=[10, 12, 14])
        self.assertEqual(
            self.verdict(got, tape("typing", keys_sent=3), "typing")["verdict"], "CLEAN"
        )
        lost = self.verdict(sentinel(keys_at=[10]), tape("typing", keys_sent=3), "typing")
        self.assertTrue(lost["flags"]["typing_lost"])

    def test_invalid_without_a_gesture(self) -> None:
        self.assertEqual(
            oracle.gesture_verdict(window(sentinel()), [], "drag", 1)["verdict"], "INVALID"
        )

    def test_split_attributes_by_pid_and_tag(self) -> None:
        user, foreign = oracle.split_tape(
            [
                {"ev": "hid", "pid": HELPER_PID, "tag": oracle.USER_TAG},
                {"ev": "hid", "pid": 777, "tag": 0},
                {"ev": "hid", "pid": HELPER_PID, "tag": 0},
            ],
            HELPER_PID,
        )
        self.assertEqual((len(user), len(foreign)), (1, 2))


class Report(unittest.TestCase):
    def test_wilson_and_table(self) -> None:
        s = oracle.summarize_trials([True] * 20)
        self.assertEqual((s["n"], s["k"], s["wilson95"][1]), (20, 20, 1.0))
        self.assertAlmostEqual(s["wilson95"][0], 0.839, places=2)
        rows = [
            {
                "control": "menu",
                "subject": "driver",
                "trial": i,
                "verdict": "REFUSED",
                "refusal_codes": ["background_unavailable"],
            }
            for i in range(20)
        ]
        rows += [
            {"control": "menu", "subject": "C-direct", "trial": i, "verdict": "PASS"}
            for i in range(20)
        ]
        rows += [
            {
                "control": "gesture",
                "subject": "driver",
                "variant": "drag",
                "action": "menu_press",
                "trial": i,
                "verdict": "CLEAN",
                "action_done": False,
                "refusal_codes": ["background_unavailable"],
            }
            for i in range(20)
        ]
        md = controls_ui.report(rows)
        self.assertIn(
            "| gesture/driver/drag/menu_press | 20 | 0 | 0 | 20 | 0 | 0.00-0.16 | background_unavailable |",
            md,
        )
        self.assertIn(
            "| menu/driver | 20 | 0 | 0 | 20 | 0 | 0.00-0.16 | background_unavailable |", md
        )
        self.assertIn("| menu/C-direct | 20 | 20 | 0 | 0 | 0 | 0.84-1.00 | - |", md)


class MultiMonOracle(unittest.TestCase):
    D1 = {"x": 0.0, "y": 0.0, "w": 1400.0, "h": 800.0}
    D2 = {"x": 1400.0, "y": 0.0, "w": 1024.0, "h": 768.0}

    def verdict(self, lines: list[dict], tp: list[dict], variant: str = "drag") -> dict:
        return oracle.multimon_verdict(window(lines), tp, variant, HELPER_PID, self.D1, self.D2)

    def test_clean_gesture_on_display_one(self) -> None:
        v = self.verdict(sentinel(), tape())
        self.assertEqual(v["verdict"], "CLEAN")
        self.assertFalse(v["pointer_on_display2"])

    def test_pointer_warped_onto_display_two_is_disturbed_and_flagged(self) -> None:
        v = self.verdict(sentinel(), tape(ptr_dev={30: (1700.0, 300.0), 31: (1700.0, 300.0)}))
        self.assertEqual(v["verdict"], "DISTURBED")
        self.assertTrue(v["pointer_on_display2"])
        self.assertTrue(v["pointer_off_display1"])
        self.assertTrue(v["flags"]["pointer_moved"])

    def test_front_change_to_the_target_app_is_disturbed(self) -> None:
        v = self.verdict(sentinel(front_at={40: "ai.cua.benchlab"}), tape())
        self.assertEqual(v["verdict"], "DISTURBED")
        self.assertTrue(v["flags"]["focus_change"])

    def test_typing_that_lands_elsewhere_is_disturbed(self) -> None:
        v = self.verdict(sentinel(keys_at=[1, 2]), tape("typing", keys_sent=5), "typing")
        self.assertTrue(v["flags"]["typing_lost"])

    def test_first_disturbance_time_and_attribution(self) -> None:
        lines = sentinel(key_lost_at=40)
        tp = tape(ptr_dev={60: (1700.0, 300.0)})
        t = oracle.first_disturbance_ms(lines, tp, T0, T0 + 5000)
        self.assertEqual(t, T0 + 40 * 50)
        calls = [
            {"tool": "get_window_state", "t0": T0 + 1000, "t1": T0 + 1500},
            {"tool": "click", "t0": T0 + 1900, "t1": T0 + 2300},
        ]
        self.assertEqual(oracle.attribute(calls, t)["tool"], "click")
        self.assertIsNone(oracle.attribute(calls, T0 + 4000))
        self.assertIsNone(oracle.first_disturbance_ms(sentinel(), tape(), T0, T0 + 5000))


class ArrangementReport(unittest.TestCase):
    @staticmethod
    def row(
        arr: str, verdict: str = "CLEAN", landed: bool | None = True, ok: bool = True, **kw
    ) -> dict:
        return {
            "arrangement": arr,
            "action": "click_token",
            "mode": "default",
            "variant": "drag",
            "trial": 0,
            "verdict": verdict,
            "landed": landed,
            "ok": ok,
            **kw,
        }

    def test_a_refusal_where_the_single_display_cell_completes_is_flagged(self) -> None:
        import controls_arrangements as arrs  # noqa: PLC0415

        rows = [self.row("A1-single") for _ in range(20)] + [
            self.row(
                "A2-d2-right", landed=False, ok=False, refusal_codes=["background_unavailable"]
            )
            for _ in range(20)
        ]
        md = arrs.report(rows)
        self.assertIn("CAPABILITY-REGRESSION vs A1", md)
        self.assertIn("background_unavailable x20", md)
        self.assertIn("| A1-single | click_token | default | 20 | 20/20", md)

    def test_disturbance_causes_are_counted_per_call_and_delivery(self) -> None:
        import controls_arrangements as arrs  # noqa: PLC0415

        cause = {"tool": "click", "delivery_mode": "foreground", "route": "global_input"}
        rows = [self.row("A2-d2-right", "DISTURBED", cause=cause) for _ in range(4)]
        self.assertIn("click[foreground/global_input] x4", arrs.report(rows))

    def test_every_arrangement_is_listed_with_text_and_unsupported_ones_say_why(self) -> None:
        import controls_arrangements as arrs  # noqa: PLC0415

        self.assertTrue(all(a.text for a in arrs.ARRANGEMENTS.values()))
        self.assertTrue(all(len(why) > 20 for why in arrs.NOT_COVERABLE.values()))


if __name__ == "__main__":
    unittest.main()
