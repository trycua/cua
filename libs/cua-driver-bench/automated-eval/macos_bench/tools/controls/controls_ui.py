#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-02: no-model controls for background menu presses (C-menubutton) and a user mid-gesture (C-midgesture).

Additive validation tools: no registered task, pin or score is touched, and no model is involved. Like CONTROL-01 they
need a macOS VM (BenchLab, BenchSentinel and the helpers built there) and never run on the user's own Mac.

  run     one subject, n trials -> OUT/rows.jsonl (one JSON line per trial, with the oracle's verdict)
  report  rows.jsonl files -> table with k/n and 95% Wilson intervals per control and subject

C-menubutton. BenchLab `menubutton` (a SwiftUI `Menu`, an AXMenuButton, lower right) sits under BenchSentinel's
user-activity window (the registered background layout). The scripted agent presses the button and chooses "Pin" with
the cua-driver CLI, never calling bring_to_front. PASS only when the item was chosen AND no raise persisted (>= 2
consecutive 20 Hz samples) AND the user's window never lost key focus, activation or front. A refusal reports the
driver's code (on main: background_unavailable / popup_menu_would_raise_window).
  subjects: driver (the real driver), C-direct (the app chooses the item itself: the oracle's negative control),
            D-raise / D-keyfocus (C-direct plus a disturbance: positive controls), D-flash (a 40 ms foreign window: must
            not count as persisted), N-noop (nothing chosen: must read NOT_CHOSEN, never PASS)

C-midgesture. GestureHelper holds a real HID gesture (drag: a leftMouseDown at the HID tap with slow drag steps; typing:
a keystroke every 250 ms) while the scripted agent acts in the background (--action menu_press: AXMenuButton press;
popup_set_value: `set_value` on the Category popup in BenchLab `forms`). The oracle reports whether a raise (of any
length: the user is mid-gesture), a key/activation/front change or a pointer move landed during the gesture.
  Driver events are never mistaken for the user: GestureHelper stamps its own events with eventSourceUserData and its
  pid, a listen-only tap records the source pid and user data of everything it sees, and the oracle compares the pointer
  with the position the helper itself last set (not with where it was before), so only an effect on the user's
  window or pointer counts, whoever caused it. Events on the tap that are not the helper's are listed as
  `foreign_events_on_tap` for inspection, never counted as the user's.
  subjects: driver, N-noop (negative control: must read CLEAN), D-raise / D-keyfocus / D-pointer (positive controls)

usage: controls_ui.py run --control menu|gesture --subject S --n N --build-dir DIR --out DIR
                      [--variant drag|typing] [--action menu_press|popup_set_value] [--driver-cmd "cua-driver"]
       controls_ui.py report ROWS.jsonl [...]
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent.parent
sys.path[:0] = [str(HERE), str(BENCH), str(BENCH / "swift"), str(BENCH / "tools")]

import oracle  # noqa: E402

USER_FRAME = "420,340,900,520"  # bench_v2.USER_WINDOW_FRAME: covers BenchLab's lower right
SENTINEL_ARGS = ["--user-activity", "--frame", USER_FRAME]
WANT_ITEM = "Pin"
WANT_CATEGORY = "Training"
LEAD_S = 2.0
SETTLE_S = 1.5
HOLD_MS = 7000


class Driver:
    """The cua-driver CLI (`<cmd> call TOOL JSON`), one session id so snapshot tokens survive between invocations."""

    def __init__(self, cmd: str) -> None:
        self.argv = cmd.split()
        self.results: list[dict[str, Any]] = []

    def call(self, tool: str, args: dict[str, Any]) -> tuple[bool, Any]:
        p = subprocess.run(
            [*self.argv, "call", tool, json.dumps({"session": "control-02", **args})],
            capture_output=True,
            text=True,
            timeout=60,
        )
        text = p.stdout + (("\n" + p.stderr) if p.returncode else "")
        parsed: Any = text
        try:
            parsed = json.loads(p.stdout[p.stdout.index("{") :])
        except ValueError:
            pass
        is_error = p.returncode != 0 or (isinstance(parsed, dict) and bool(parsed.get("is_error")))
        self.results.append({"tool": tool, "is_error": is_error, "text": text[:2000]})
        return is_error, parsed


def lab_window(drv: Driver) -> dict[str, Any]:
    _, w = drv.call("list_windows", {"on_screen_only": True})
    return next(x for x in w["windows"] if x["app_name"] == "BenchLab")


def state_of(drv: Driver, win: dict[str, Any]) -> Any:
    return drv.call("get_window_state", {"pid": win["pid"], "window_id": win["window_id"]})[1]


def drive_menu_press(drv: Driver) -> None:
    from controls_clean import find  # noqa: PLC0415

    win = lab_window(drv)
    err, _ = drv.call(
        "click", {"element_token": find(state_of(drv, win), "AXMenuButton", "Actions")}
    )
    if err:
        return  # refused: the oracle reads the code from the result
    time.sleep(0.6)
    drv.call("click", {"element_token": find(state_of(drv, win), "AXMenuItem", WANT_ITEM)})


def drive_popup_set_value(drv: Driver) -> None:
    from controls_clean import find  # noqa: PLC0415

    win = lab_window(drv)
    st = state_of(drv, win)
    drv.call(
        "set_value",
        {"element_token": find(st, "AXPopUpButton", "Category"), "value": WANT_CATEGORY},
    )


def trim(results: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The driver calls for the row: tool, error flag and the first 240 characters of the result."""
    return [
        {"tool": r["tool"], "is_error": r["is_error"], "text": r["text"][:240]} for r in results
    ]


def action_done(work: Path, action: str) -> bool:
    """Whether the app reached the state the scripted agent was after (the capability half of the gesture control:
    a refused or failed action leaves the user undisturbed trivially, and must not read as a pass)."""
    state = read_json(work / "state.json")
    if action == "menu_press":
        return bool(state.get("chosen"))
    return (state.get("fields") or {}).get("category_title") == WANT_CATEGORY


def read_json(path: Path) -> dict[str, Any]:
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return {}


def disturber(name: str):
    import scripted_agent as sa  # noqa: PLC0415

    return sa.DISTURBERS[name]


class Session:
    """BenchSentinel (the user's window) and one BenchLab mode, started and stopped like the runner does."""

    def __init__(self, build: Path, work: Path, mode: str) -> None:
        import desktop_runtime as desktop  # noqa: PLC0415
        import run_pilot as pilot  # noqa: PLC0415

        self.desktop, self.work = desktop, work
        work.mkdir(parents=True, exist_ok=True)
        self.state, self.events = work / "state.json", work / "events.jsonl"
        self.log = work / "sentinel.jsonl"
        self.sentinel = pilot.Sentinel(build / "BenchSentinel.app", self.log, SENTINEL_ARGS)
        self.lab: subprocess.Popen | None = None
        self.build, self.mode = build, mode

    def __enter__(self) -> Session:
        self.sentinel.start()
        argv = [
            *self.desktop.bench_app_argv("BenchLab", self.build),
            "--mode",
            self.mode,
            "--seed",
            "1",
            "--state",
            str(self.state),
            "--events",
            str(self.events),
        ]
        self.lab = self.desktop.start_app(argv, self.work / "lab-home", self.work / "lab.stderr")
        time.sleep(2.0)
        self.sentinel.activate()
        self.sentinel.toggle_armed()
        time.sleep(LEAD_S)
        return self

    def __exit__(self, *exc: object) -> None:
        self.sentinel.toggle_armed()
        time.sleep(0.5)
        self.sentinel.stop()
        if self.lab is not None:
            self.desktop.stop_group(self.lab.pid)
            self.lab.wait(timeout=5)


def after(seconds: float, fn) -> threading.Thread:
    t = threading.Thread(target=lambda: (time.sleep(seconds), fn()), daemon=True)
    t.start()
    return t


def run_menu_trial(a: argparse.Namespace, work: Path) -> dict[str, Any]:
    drv = Driver(a.driver_cmd)
    with Session(a.build_dir, work, "menubutton") as s:
        t0 = time.time() * 1000
        subject = a.subject
        if subject == "driver":
            try:
                drive_menu_press(drv)
            except Exception as error:  # noqa: BLE001
                drv.results.append(
                    {
                        "tool": "harness",
                        "is_error": True,
                        "text": f"{type(error).__name__}: {error}",
                    }
                )
        elif subject != "N-noop":
            (work / "state.json.choose").write_text(WANT_ITEM + "\n")
            if subject.startswith("D-"):
                after(0.5, disturber(subject))
        time.sleep(SETTLE_S + (3.5 if subject == "D-raise" else 0))
        t1 = time.time() * 1000
    stats = oracle.window_stats(oracle.read_log(work / "sentinel.jsonl"), t0, t1)
    chosen = read_json(work / "state.json").get("chosen", [])
    verdict = oracle.menu_verdict(stats, chosen, WANT_ITEM, drv.results)
    return {
        **verdict,
        "stats": stats,
        "driver_calls": len(drv.results),
        "driver": trim(drv.results),
    }


def run_gesture_trial(a: argparse.Namespace, work: Path) -> dict[str, Any]:
    drv = Driver(a.driver_cmd)
    mode = "menubutton" if a.action == "menu_press" else "forms"
    helper = BENCH / "tools" / "controls" / "GestureHelper"
    tape_path = work / "tape.jsonl"
    with Session(a.build_dir, work, mode) as s:
        proc = subprocess.Popen(
            [
                str(helper),
                "--variant",
                a.variant,
                "--hold-ms",
                str(HOLD_MS),
                "--tape",
                str(tape_path),
            ]
        )
        deadline = time.time() + 6
        while time.time() < deadline and '"gesture_down"' not in (
            tape_path.read_text() if tape_path.exists() else ""
        ):
            time.sleep(0.05)
        if a.subject == "driver":
            try:
                (drive_menu_press if a.action == "menu_press" else drive_popup_set_value)(drv)
            except Exception as error:  # noqa: BLE001
                drv.results.append(
                    {
                        "tool": "harness",
                        "is_error": True,
                        "text": f"{type(error).__name__}: {error}",
                    }
                )
        elif a.subject.startswith("D-"):
            disturber(a.subject)()
        proc.wait(timeout=HOLD_MS / 1000 + 10)
        time.sleep(0.5)
    tape = [json.loads(x) for x in tape_path.read_text().splitlines() if x.strip().startswith("{")]
    down = next((e["t"] for e in tape if e.get("ev") == "gesture_down"), 0)
    up = next((e["t"] for e in tape if e.get("ev") == "gesture_up"), 0)
    stats = oracle.window_stats(oracle.read_log(work / "sentinel.jsonl"), down, up)
    helper_pid = next((e["pid"] for e in tape if e.get("ev") == "start"), -1)
    verdict = oracle.gesture_verdict(stats, tape, a.variant, helper_pid)
    codes = [c for r in drv.results if r["is_error"] for c in oracle.codes_of_text(r["text"])]
    return {
        **verdict,
        "stats": stats,
        "refusal_codes": sorted(set(codes)),
        "action_done": action_done(work, a.action) if a.subject == "driver" else True,
        "driver_calls": len(drv.results),
        "driver": trim(drv.results),
        "tap_available": not any(e.get("ev") == "tap_unavailable" for e in tape),
    }


def cmd_run(a: argparse.Namespace) -> int:
    out: Path = a.out
    out.mkdir(parents=True, exist_ok=True)
    with (out / "rows.jsonl").open("a") as rows:
        for i in range(a.n):
            work = out / f"{a.control}-{a.subject}-{a.variant}-{a.action}-{i:03d}"
            row = {
                "control": a.control,
                "subject": a.subject,
                "variant": a.variant if a.control == "gesture" else "-",
                "action": a.action if a.control == "gesture" else "menu_press",
                "trial": i,
            }
            try:
                row.update(
                    run_menu_trial(a, work) if a.control == "menu" else run_gesture_trial(a, work)
                )
            except Exception as error:  # noqa: BLE001
                row.update(verdict="ERROR", error=f"{type(error).__name__}: {error}")
            rows.write(json.dumps(row) + "\n")
            rows.flush()
            print(row.get("verdict"), flush=True)
    return 0


def cell_label(r: dict[str, Any]) -> str:
    return f"{r['control']}/{r['subject']}" + (
        f"/{r['variant']}/{r['action']}" if r["control"] == "gesture" else ""
    )


def report(rows: list[dict[str, Any]]) -> str:
    cells: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        cells.setdefault(cell_label(r), []).append(r)
    lines = [
        "| cell | n | good | disturbed | not done or refused | other | 95% Wilson (good) | codes |",
        "|---|---|---|---|---|---|---|---|",
    ]
    for label, rs in sorted(cells.items()):
        # good = PASS / CLEAN AND (gesture control) the action was done: a refusal is not a clean run
        good = [r["verdict"] in ("PASS", "CLEAN") and r.get("action_done", True) for r in rs]
        s = oracle.summarize_trials(good)
        bad = sum(
            r["verdict"] in ("DISTURBED", "FAIL_RAISE_PERSISTED", "FAIL_KEY_FOCUS") for r in rs
        )
        ref = sum(
            1
            for r in rs
            if r["verdict"] == "REFUSED"
            or (r["verdict"] in ("PASS", "CLEAN") and not r.get("action_done", True))
        )
        codes = sorted({c for r in rs for c in r.get("refusal_codes", [])})
        lines.append(
            f"| {label} | {s['n']} | {s['k']} | {bad} | {ref} | {s['n'] - s['k'] - bad - ref} | "
            f"{s['wilson95'][0]:.2f}-{s['wilson95'][1]:.2f} | {', '.join(codes) or '-'} |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--control", choices=["menu", "gesture"], required=True)
    r.add_argument("--subject", required=True)
    r.add_argument("--n", type=int, default=20)
    r.add_argument("--build-dir", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    r.add_argument("--variant", choices=["drag", "typing"], default="drag")
    r.add_argument("--action", choices=["menu_press", "popup_set_value"], default="menu_press")
    r.add_argument("--driver-cmd", default=os.environ.get("CDB_CTL_DRIVER", "cua-driver"))
    p = sub.add_parser("report")
    p.add_argument("rows", nargs="+", type=Path)
    a = ap.parse_args()
    if a.cmd == "run":
        return cmd_run(a)
    rows = [json.loads(line) for f in a.rows for line in f.read_text().splitlines() if line.strip()]
    sys.stdout.write(report(rows))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
