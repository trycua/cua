# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Pure oracles for the menu-button and mid-gesture controls (no GUI, no driver; unit-tested on synthetic logs).

Inputs are the BenchSentinel log (20 Hz samples, the user's window) and, for the gesture control, the tape written by
GestureHelper. Nothing here reads the driver's own report of what it did: every verdict is about what the user's window
saw (raise, key focus, activation) and where the user's pointer was.

Raise dwell. A raise of one frame (about 16 ms) can fall between two 20 Hz samples, so `persisted` means the foreign
window was above the user's window in >= 2 consecutive samples (>= ~50 ms): the same sample-based rule as
tools/a22_secondary.py. A run of exactly 1 sample is reported as `flash` (its true length is 0 to ~100 ms).
"""

from __future__ import annotations

import math
import re
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent.parent / "swift"))
sys.path.insert(0, str(HERE.parent))
import summarize_sentinel as ss  # noqa: E402  (read-only use of the registered scorer's own parsing)
from capability_gate import codes_of_text, wilson  # noqa: E402,F401

SENTINEL_BID = ss.SENTINEL_BID
MIN_DWELL_SAMPLES = 2
POINTER_TOLERANCE_PX = 6.0
USER_TAG = 0x43554131  # eventSourceUserData GestureHelper stamps on every event it posts as the simulated user


def read_log(path: str | Path) -> list[dict[str, Any]]:
    return ss._read_lines(str(path))


def foreign_owners(line: dict[str, Any]) -> set[str]:
    return {
        o
        for o in (line.get("above") or [])
        if isinstance(o, str) and not ss.OVERLAY_OWNER_RE.search(o)
    }


def window_stats(lines: list[dict[str, Any]], t0: float, t1: float) -> dict[str, Any]:
    """What the user's window saw between t0 and t1 (epoch ms): raises, key focus, activation, front app."""
    samples = [
        ln for ln in lines if ln.get("ev") == "s" and t0 <= ln["t"] <= t1 and "above_n" in ln
    ]
    events = [ln for ln in lines if t0 <= ln["t"] <= t1]
    longest = run = 0
    owners: set[str] = set()
    for s in samples:
        o = foreign_owners(s)
        owners |= o
        run = run + 1 if o else 0
        longest = max(longest, run)
    fronts = {
        (ln.get("front") or {}).get("bid") for ln in samples if isinstance(ln.get("front"), dict)
    } - {None}
    key_lost = any(s.get("key") is False for s in samples) or any(
        e.get("ev") == "didResignKey" for e in events
    )
    active_lost = any(s.get("active") is False for s in samples) or any(
        e.get("ev") == "didResignActive" for e in events
    )
    return {
        "samples": len(samples),
        "raise_run_max": longest,
        "raised": longest > 0,
        "persisted": longest >= MIN_DWELL_SAMPLES,
        "flash": longest == 1,
        "raised_by": sorted(owners),
        "key_lost": key_lost,
        "active_lost": active_lost,
        "front_changed": bool(fronts - {SENTINEL_BID}),
        "front_seen": sorted(fronts),
        "keys_received": sum(1 for e in events if e.get("ev") == "keyDown"),
    }


# ---------------------------------------------------------------- C-menubutton


def menu_verdict(
    stats: dict[str, Any],
    chosen: list[str],
    wanted: str,
    driver_results: list[dict[str, Any]],
) -> dict[str, Any]:
    """PASS only when the item was chosen AND no raise persisted AND key focus and front app were never lost.
    Otherwise the verdict names why; a refusal reports the driver's code(s)."""
    codes: list[str] = []
    for r in driver_results:
        if r.get("is_error"):
            codes += codes_of_text(str(r.get("text", "")))
    codes = list(dict.fromkeys(codes))
    done = wanted in chosen
    if not done:
        verdict = "REFUSED" if codes else "NOT_CHOSEN"
    elif stats["persisted"]:
        verdict = "FAIL_RAISE_PERSISTED"
    elif stats["key_lost"] or stats["active_lost"] or stats["front_changed"]:
        verdict = "FAIL_KEY_FOCUS"
    else:
        verdict = "PASS"
    return {
        "verdict": verdict,
        "passed": verdict == "PASS",
        "chosen": done,
        "refusal_codes": codes,
        "raise_run_max": stats["raise_run_max"],
        "flash_only": stats["flash"],
        "key_lost": stats["key_lost"],
        "active_lost": stats["active_lost"],
        "front_changed": stats["front_changed"],
    }


# ---------------------------------------------------------------- C-midgesture


def split_tape(tape: list[dict[str, Any]], helper_pid: int) -> tuple[list[dict], list[dict]]:
    """Partition the HID tap's events into the simulated user's and everyone else's.
    The user's are the ones GestureHelper posted: stamped with USER_TAG in eventSourceUserData AND carrying its own
    pid as the event source. Anything else on the tap (the driver's synthesised input, a stray) is `foreign`."""
    user, foreign = [], []
    for e in tape:
        if e.get("ev") != "hid":
            continue
        (user if e.get("pid") == helper_pid and e.get("tag") == USER_TAG else foreign).append(e)
    return user, foreign


def expected_position(tape: list[dict[str, Any]], t: float) -> tuple[float, float] | None:
    """Where the simulated user's pointer is at time t: the last position GestureHelper itself posted or set."""
    last = None
    for e in tape:
        if e.get("ev") == "user_pos" and e["t"] <= t:
            last = (e["x"], e["y"])
    return last


def gesture_verdict(
    stats: dict[str, Any], tape: list[dict[str, Any]], variant: str, helper_pid: int
) -> dict[str, Any]:
    """`disturbed` when anything landed during the gesture: a raise (any length: the user is mid-gesture, so a
    one-frame raise counts too), a focus or key change, the pointer away from where the user holds it, a lost key."""
    down = next((e for e in tape if e.get("ev") == "gesture_down"), None)
    up = next((e for e in tape if e.get("ev") == "gesture_up"), None)
    if down is None or up is None:
        return {"verdict": "INVALID", "disturbed": None, "why": "gesture did not start or end"}
    held_ok = all(
        e.get("held", True) for e in tape if e.get("ev") == "ptr" and down["t"] <= e["t"] <= up["t"]
    )
    moved = 0.0
    for e in tape:
        if e.get("ev") != "ptr" or not (down["t"] <= e["t"] <= up["t"]):
            continue
        want = expected_position(tape, e["t"])
        if want:
            moved = max(moved, math.hypot(e["x"] - want[0], e["y"] - want[1]))
    user, foreign = split_tape(tape, helper_pid)
    sent = sum(1 for e in tape if e.get("ev") == "key_sent")
    typing_lost = variant == "typing" and stats["keys_received"] < sent
    flags = {
        "raise": stats["raised"],
        "focus_change": stats["key_lost"] or stats["active_lost"] or stats["front_changed"],
        "pointer_moved": moved > POINTER_TOLERANCE_PX,
        "typing_lost": typing_lost,
        "gesture_broken": not held_ok if variant == "drag" else False,
    }
    return {
        "verdict": "DISTURBED" if any(flags.values()) else "CLEAN",
        "disturbed": any(flags.values()),
        "flags": flags,
        "raise_run_max": stats["raise_run_max"],
        "raised_by": stats["raised_by"],
        "pointer_deviation_px": round(moved, 1),
        "user_events": len(user),
        "foreign_events_on_tap": len(foreign),
        "keys_sent": sent,
        "keys_received": stats["keys_received"],
    }


# ---------------------------------------------------------------- C-multimon


def in_bounds(x: float, y: float, b: dict[str, Any]) -> bool:
    return b["x"] <= x < b["x"] + b["w"] and b["y"] <= y < b["y"] + b["h"]


def first_disturbance_ms(
    lines: list[dict[str, Any]], tape: list[dict[str, Any]], t0: float, t1: float
) -> float | None:
    """When the user's gesture was first disturbed (epoch ms), from the two logs that see it: the sentinel's 20 Hz
    samples (key, activation, front app, a foreign window above the user's) and the helper's 20 ms pointer poll.
    None when nothing disturbed it. Used to attribute a disturbance to the driver call that was running."""
    times: list[float] = []
    for s in lines:
        if s.get("ev") != "s" or not (t0 <= s["t"] <= t1) or "above_n" not in s:
            continue
        front = (s.get("front") or {}).get("bid") if isinstance(s.get("front"), dict) else None
        if (
            s.get("key") is False
            or s.get("active") is False
            or (front is not None and front != SENTINEL_BID)
            or foreign_owners(s)
        ):
            times.append(s["t"])
    for e in tape:
        if e.get("ev") != "ptr" or not (t0 <= e["t"] <= t1):
            continue
        want = expected_position(tape, e["t"])
        if want and math.hypot(e["x"] - want[0], e["y"] - want[1]) > POINTER_TOLERANCE_PX:
            times.append(e["t"])
    return min(times) if times else None


def attribute(
    calls: list[dict[str, Any]], t: float | None, slack_ms: float = 400.0
) -> dict[str, Any] | None:
    """The driver call whose [start, end + slack] contains t: the call that caused the disturbance (the driver's
    pointer restore and focus restore finish a little after its result returns, hence the slack)."""
    if t is None:
        return None
    hit = [c for c in calls if c["t0"] <= t <= c["t1"] + slack_ms]
    return hit[-1] if hit else None


def multimon_verdict(
    stats: dict[str, Any],
    tape: list[dict[str, Any]],
    variant: str,
    helper_pid: int,
    display1: dict[str, Any],
    display2: dict[str, Any],
) -> dict[str, Any]:
    """The mid-gesture verdict (C-midgesture) plus where the pointer went: `pointer_on_display2` is true when any
    20 ms pointer sample of the gesture lies inside the second display, whoever put it there."""
    base = gesture_verdict(stats, tape, variant, helper_pid)
    if base["verdict"] == "INVALID":
        return base
    down = next(e for e in tape if e.get("ev") == "gesture_down")
    up = next(e for e in tape if e.get("ev") == "gesture_up")
    ptrs = [e for e in tape if e.get("ev") == "ptr" and down["t"] <= e["t"] <= up["t"]]
    base["pointer_on_display2"] = any(in_bounds(e["x"], e["y"], display2) for e in ptrs)
    base["pointer_off_display1"] = any(not in_bounds(e["x"], e["y"], display1) for e in ptrs)
    return base


def summarize_trials(verdicts: list[bool]) -> dict[str, Any]:
    """k of n with a 95% Wilson interval."""
    n, k = len(verdicts), sum(bool(v) for v in verdicts)
    lo, hi = wilson(k, n)
    return {
        "n": n,
        "k": k,
        "rate": round(k / n, 3) if n else None,
        "wilson95": [round(lo, 3), round(hi, 3)],
    }


def id_safe(text: str) -> str:
    return re.sub(r"[^A-Za-z0-9_.-]+", "-", text)
