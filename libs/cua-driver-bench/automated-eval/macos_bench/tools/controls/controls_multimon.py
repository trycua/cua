#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-03: no-model control for a user working on display 1 while the agent works on display 2 (C-multimon).

Additive validation tool: no registered task, pin or score is touched and no model is involved. Like CONTROL-02 it
needs a macOS VM (BenchLab, BenchSentinel and the helpers built there) and never runs on the user's own Mac.

Scenario (the user report: "I am working on monitor 1 and the driver starts clicking on the right monitor's app and we
keep fighting over control"). DisplayHelper adds a real second display (CGVirtualDisplay) to the single-display VM,
to the right of the main display (origin x = main width) or to its left (negative origin). BenchSentinel plays the
user's window on display 1 and GestureHelper holds a real HID gesture there (a drag, or typing). BenchLab (`forms`) is
moved to display 2, where the scripted agent does an ordinary task through the cua-driver CLI:
type the customer name, tick "Notify me", choose the category "Training".

  agent policies (--agent):
    token       element_token actions with the default delivery (what a careful agent does first)
    pixel       a window-pixel click on "Notify me" (default delivery), element tokens for the rest
    foreground  every call with delivery_mode "foreground" (an integration that always asks to front the app)
    obedient    the default delivery, and a call that is refused is retried with delivery_mode "foreground", which is
                what the refusals suggest (the loop a model follows)
    desktop     scope "desktop" click at the screen point of "Notify me" on display 2 (a vision-driven agent)

  oracle: the gesture oracle (pointer path, key/activation/front of the user's window, keystrokes received) AND the
  task done in BenchLab. A refused task is not a pass: capability is part of the verdict. Each disturbance is
  attributed to the driver call that was running when it first landed (call times are recorded to the millisecond) and
  to that call's delivery path.

  subjects: driver, N-noop (negative control: must read CLEAN), D-warp2 (the pointer jumps onto display 2) and
            D-focus2 (BenchLab is activated) as positive controls.

usage: controls_multimon.py run --subject S --n N --build-dir DIR --out DIR [--agent A] [--variant drag|typing]
                                [--side right|left] [--driver-cmd "cua-driver"]
       controls_multimon.py report ROWS.jsonl [...]
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent.parent
sys.path[:0] = [str(HERE), str(BENCH), str(BENCH / "swift"), str(BENCH / "tools")]

import controls_ui as ui  # noqa: E402
import oracle  # noqa: E402
from controls_clean import find  # noqa: E402

USER_FRAME = "40,60,600,420"  # the user's window, wholly on display 1 (a 960x720 main display)
USER_X, USER_Y = 320.0, 300.0  # the gesture's pointer position, inside the user's window
HOLD_MS = int(os.environ.get("CDB_MM_HOLD_MS", "14000"))
NAME_TEXT = "Acme Ltd"
CATEGORY = "Training"
FORMS_TITLEBAR = 28.0  # BenchLab's content starts below the title bar
NOTIFY_LOCAL = (
    202.0,
    202.0 + 11.0,
)  # "Notify me" centre in BenchLab content points (cx + 12, y + 11)
AGENTS = ("token", "pixel", "foreground", "obedient", "desktop")
REFUSAL_HINTS = ("background_unavailable", "delivery_mode", "foreground")


BUSY_RETRY_S = 45.0  # how long an agent that obeys the retryable `user_busy` keeps trying
BUSY_PAUSE_S = 0.4


def is_user_busy(err: bool, parsed: Any) -> bool:
    return err and "user_busy" in json.dumps(parsed)


class TimedDriver(ui.Driver):
    """ui.Driver that also records when each call started and ended (epoch ms) and which delivery path it reported.

    An agent that is told the user is busy (`user_busy`: retryable, nothing was sent) waits and calls again, which is
    the contract of that result. Every attempt is one entry in `results` (the busy ones are flagged), so the
    disturbance attribution still sees each call. A cell reports how many attempts were busy and how long the whole
    action took.
    """

    def call(self, tool: str, args: dict[str, Any]) -> tuple[bool, Any]:
        give_up = time.time() + BUSY_RETRY_S
        while True:
            err, parsed = self.call_once(tool, args)
            if not is_user_busy(err, parsed) or time.time() > give_up:
                return err, parsed
            self.results[-1]["busy"] = True
            time.sleep(BUSY_PAUSE_S)

    def call_once(self, tool: str, args: dict[str, Any]) -> tuple[bool, Any]:
        t0 = time.time() * 1000
        err, parsed = super().call(tool, args)
        t1 = time.time() * 1000
        rec = self.results[-1]
        rec.update(t0=t0, t1=t1, args={k: v for k, v in args.items() if k != "element_token"})
        if isinstance(parsed, dict):
            for key in ("path", "route", "code", "foreground_step"):
                if key in parsed:
                    rec[key] = parsed[key]
            mode = (
                (parsed.get("delivery") or {}).get("mode")
                if isinstance(parsed.get("delivery"), dict)
                else None
            )
            rec["delivery_mode"] = mode or parsed.get("delivery_mode")
        return err, parsed


def read_json(p: Path) -> dict[str, Any]:
    return ui.read_json(p)


class Display:
    """DisplayHelper: a second display for as long as the process lives."""

    def __init__(self, work: Path, side: str, extra: list[str] | None = None) -> None:
        self.ready = work / "display.json"
        self.ready.unlink(missing_ok=True)
        self.proc = subprocess.Popen(
            [
                str(HERE / "DisplayHelper"),
                *(extra if extra is not None else ["--side", side]),
                "--ready",
                str(self.ready),
            ],
            stdout=subprocess.DEVNULL,
            stderr=(work / "display.stderr").open("ab"),
        )
        deadline = time.time() + 20
        while time.time() < deadline and not self.ready.exists():
            time.sleep(0.2)
        info = read_json(self.ready)
        if not info or "error" in info:
            self.stop()
            raise RuntimeError(f"second display did not start: {info or 'no output'}")
        self.d2 = {k: info[k] for k in ("id", "x", "y", "w", "h", "scale") if k in info}
        self.d1 = info["main"]
        self.d1 = {k: self.d1[k] for k in ("id", "x", "y", "w", "h")}

    def stop(self) -> None:
        self.proc.terminate()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
        time.sleep(1.0)


class MultiSession(ui.Session):
    """Session whose BenchLab sits on display 2 before the user's window is activated and the sentinel armed."""

    def __init__(self, build: Path, work: Path, drv: ui.Driver, display: Display) -> None:
        super().__init__(build, work, "forms")
        self.drv, self.display = drv, display
        self.sentinel.args = ["--user-activity", "--frame", USER_FRAME]

    def __enter__(self) -> MultiSession:
        self.sentinel.start()
        argv = [
            *self.desktop.bench_app_argv("BenchLab", self.build),
            "--mode",
            "forms",
            "--seed",
            "1",
            "--state",
            str(self.state),
            "--events",
            str(self.events),
        ]
        self.lab = self.desktop.start_app(argv, self.work / "lab-home", self.work / "lab.stderr")
        time.sleep(2.5)
        place_lab(self.drv, self.display.d2)
        time.sleep(1.0)
        self.sentinel.activate()
        self.sentinel.toggle_armed()
        time.sleep(ui.LEAD_S)
        return self


def place_lab(drv: ui.Driver, d2: dict[str, Any]) -> None:
    """Move BenchLab onto display 2 (a setup step before the gesture starts; verified against list_windows)."""
    win = ui.lab_window(drv)
    drv.call(
        "set_window_frame",
        {
            "pid": win["pid"],
            "window_id": win["window_id"],
            "x": d2["x"] + 60.0,
            "y": d2["y"] + 40.0,
            "width": win["bounds"]["width"],  # BenchLab is not resizable: keep its size
            "height": win["bounds"]["height"],
        },
    )
    b = ui.lab_window(drv)["bounds"]
    cx, cy = b["x"] + b["width"] / 2, b["y"] + b["height"] / 2
    if not oracle.in_bounds(cx, cy, d2):
        raise RuntimeError(f"BenchLab is not on display 2: bounds {b}, display {d2}")


def refused(result: Any, err: bool) -> bool:
    return err and any(h in json.dumps(result) for h in REFUSAL_HINTS)


def act(
    drv: ui.Driver, agent: str, tool: str, args: dict[str, Any], *, can_fg: bool = True
) -> None:
    """One agent step under the policy. `obedient` follows a refusal's suggestion to retry in the foreground."""
    a = dict(args)
    if agent == "foreground" and can_fg:
        a["delivery_mode"] = "foreground"
    err, res = drv.call(tool, a)
    if agent == "obedient" and can_fg and refused(res, err):
        drv.call(tool, {**args, "delivery_mode": "foreground"})
        time.sleep(0.3)


def drive_task(drv: ui.Driver, agent: str) -> None:
    win = ui.lab_window(drv)
    st = ui.state_of(drv, win)
    name = find(st, "AXTextField", "Customer name")
    notify = find(st, "AXCheckBox", "Notify")
    cat = find(st, "AXPopUpButton", "Category")
    act(drv, agent, "type_text", {"pid": win["pid"], "element_token": name, "text": NAME_TEXT})
    if agent in ("pixel", "desktop"):
        b = win["bounds"]
        lx, ly = NOTIFY_LOCAL
        if agent == "pixel":
            act(
                drv,
                agent,
                "click",
                {
                    "pid": win["pid"],
                    "window_id": win["window_id"],
                    "x": lx,
                    "y": ly + FORMS_TITLEBAR,
                },
            )
        else:
            act(
                drv,
                agent,
                "click",
                {"x": b["x"] + lx, "y": b["y"] + FORMS_TITLEBAR + ly, "scope": "desktop"},
            )
    else:
        act(drv, agent, "click", {"element_token": notify})
    # set_value has no delivery_mode (it never fronts the window), so every policy chooses the category with it first; a
    # refusal sends the obedient and the always-foreground agent to the foreground clicks.
    err, res = drv.call("set_value", {"element_token": cat, "value": CATEGORY})
    if agent in ("obedient", "foreground") and refused(res, err):
        # The refusal's escalation: open the popup with a foreground click, then choose the item.
        pick_category_by_clicks(drv, win, cat)


def pick_category_by_clicks(drv: ui.Driver, win: dict[str, Any], cat: str) -> None:
    """Open the popup with a foreground click, then choose the item by type-select and Return (foreground keys)."""
    drv.call("click", {"element_token": cat, "delivery_mode": "foreground"})
    time.sleep(0.6)
    drv.call("type_text", {"pid": win["pid"], "text": CATEGORY, "delivery_mode": "foreground"})
    time.sleep(0.3)
    drv.call("press_key", {"pid": win["pid"], "key": "return", "delivery_mode": "foreground"})


def task_done(work: Path) -> dict[str, bool]:
    f = read_json(work / "state.json").get("fields") or {}
    return {
        "name": f.get("customer_name") == NAME_TEXT,
        "notify": f.get("notify") is True,
        "category": f.get("category_title") == CATEGORY,
    }


def disturb_warp2(d2: dict[str, Any]) -> None:
    import ctypes  # noqa: PLC0415

    class Pt(ctypes.Structure):
        _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]

    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
    cg.CGWarpMouseCursorPosition.argtypes = [Pt]
    cg.CGWarpMouseCursorPosition(Pt(d2["x"] + d2["w"] / 2, d2["y"] + d2["h"] / 2))


def run_trial(a: argparse.Namespace, work: Path) -> dict[str, Any]:
    work.mkdir(parents=True, exist_ok=True)
    drv = TimedDriver(a.driver_cmd)
    display = Display(work, a.side)
    helper = HERE / "GestureHelper"
    tape_path = work / "tape.jsonl"
    try:
        with MultiSession(a.build_dir, work, drv, display):
            drv.results.clear()  # setup calls are not part of the trial
            proc = subprocess.Popen(
                [
                    str(helper),
                    "--variant",
                    a.variant,
                    "--hold-ms",
                    str(HOLD_MS),
                    "--tape",
                    str(tape_path),
                    "--x",
                    str(USER_X),
                    "--y",
                    str(USER_Y),
                ]
            )
            deadline = time.time() + 6
            while time.time() < deadline and '"gesture_down"' not in (
                tape_path.read_text() if tape_path.exists() else ""
            ):
                time.sleep(0.05)
            time.sleep(1.0)
            if a.subject == "driver":
                try:
                    drive_task(drv, a.agent)
                except Exception as error:  # noqa: BLE001
                    drv.results.append(
                        {
                            "tool": "harness",
                            "is_error": True,
                            "text": f"{type(error).__name__}: {error}",
                            "t0": time.time() * 1000,
                            "t1": time.time() * 1000,
                        }
                    )
            elif a.subject == "D-warp2":
                disturb_warp2(display.d2)
            elif a.subject == "D-focus2":
                ui.disturber("D-keyfocus")()
            proc.wait(timeout=HOLD_MS / 1000 + 10)
            time.sleep(0.5)
    finally:
        display.stop()
    tape = [json.loads(x) for x in tape_path.read_text().splitlines() if x.strip().startswith("{")]
    down = next((e["t"] for e in tape if e.get("ev") == "gesture_down"), 0)
    up = next((e["t"] for e in tape if e.get("ev") == "gesture_up"), 0)
    lines = oracle.read_log(work / "sentinel.jsonl")
    stats = oracle.window_stats(lines, down, up)
    helper_pid = next((e["pid"] for e in tape if e.get("ev") == "start"), -1)
    verdict = oracle.multimon_verdict(stats, tape, a.variant, helper_pid, display.d1, display.d2)
    t_first = oracle.first_disturbance_ms(lines, tape, down, up)
    cause = oracle.attribute(drv.results, t_first)
    done = task_done(work)
    codes = [
        c
        for r in drv.results
        if r["is_error"] and not r.get("busy")
        for c in oracle.codes_of_text(r["text"])
    ]
    return {
        **verdict,
        "stats": stats,
        "agent": a.agent,
        "side": a.side,
        "task_done": done,
        "action_done": all(done.values()) if a.subject == "driver" else True,
        "refusal_codes": sorted(set(codes)),
        "first_disturbance_ms": None if t_first is None else round(t_first - down, 1),
        "cause": None
        if cause is None
        else {
            k: cause.get(k)
            for k in ("tool", "path", "route", "delivery_mode", "args", "is_error", "code")
        },
        "display1": display.d1,
        "display2": display.d2,
        "driver_calls": len(drv.results),
        "driver": [
            {
                "tool": r["tool"],
                "is_error": r["is_error"],
                "t0": round(r.get("t0", 0) - down),
                "t1": round(r.get("t1", 0) - down),
                "delivery_mode": r.get("delivery_mode"),
                "path": r.get("path") or r.get("route"),
                "text": r["text"][:200],
            }
            for r in drv.results
        ],
    }


def cmd_run(a: argparse.Namespace) -> int:
    a.out.mkdir(parents=True, exist_ok=True)
    with (a.out / "rows.jsonl").open("a") as rows:
        for i in range(a.k0, a.k0 + a.n):
            work = a.out / f"multimon-{a.subject}-{a.agent}-{a.variant}-{a.side}-{i:03d}"
            row = {
                "control": "multimon",
                "subject": a.subject,
                "agent": a.agent,
                "variant": a.variant,
                "side": a.side,
                "trial": i,
            }
            try:
                row.update(run_trial(a, work))
            except Exception as error:  # noqa: BLE001
                row.update(verdict="ERROR", error=f"{type(error).__name__}: {error}")
            rows.write(json.dumps(row) + "\n")
            rows.flush()
            print(
                row.get("verdict"),
                row.get("cause", {}) and (row.get("cause") or {}).get("tool"),
                flush=True,
            )
    return 0


def cell(r: dict[str, Any]) -> str:
    return f"multimon/{r['subject']}/{r.get('agent', '-') if r['subject'] == 'driver' else '-'}/{r['variant']}/{r['side']}"


def report(rows: list[dict[str, Any]]) -> str:
    cells: dict[str, list[dict[str, Any]]] = {}
    for r in rows:
        cells.setdefault(cell(r), []).append(r)
    lines = [
        "| cell | n | clean and done | disturbed | not done | error | 95% Wilson (clean and done) | disturbed 95% Wilson | causes |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for label, rs in sorted(cells.items()):
        valid = [r for r in rs if r["verdict"] in ("CLEAN", "DISTURBED")]
        good = [r["verdict"] == "CLEAN" and r.get("action_done", True) for r in valid]
        s = oracle.summarize_trials(good)
        dist = [r["verdict"] == "DISTURBED" for r in valid]
        d = oracle.summarize_trials(dist)
        undone = sum(1 for r in valid if r["verdict"] == "CLEAN" and not r.get("action_done", True))
        err = len(rs) - len(valid)
        causes: dict[str, int] = {}
        for r in valid:
            if r["verdict"] == "DISTURBED":
                c = r.get("cause") or {}
                key = f"{c.get('tool', 'unattributed')}[{c.get('delivery_mode') or '-'}/{c.get('route') or c.get('path') or '-'}]"
                causes[key] = causes.get(key, 0) + 1
        lines.append(
            f"| {label} | {len(rs)} | {s['k']} | {d['k']} | {undone} | {err} | {s['wilson95'][0]:.2f}-{s['wilson95'][1]:.2f} | "
            f"{d['wilson95'][0]:.2f}-{d['wilson95'][1]:.2f} | {', '.join(f'{k} x{v}' for k, v in sorted(causes.items())) or '-'} |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--subject", default="driver")
    r.add_argument("--agent", choices=AGENTS, default="token")
    r.add_argument("--n", type=int, default=20)
    r.add_argument(
        "--k0",
        type=int,
        default=0,
        help="first trial index (a run split into chunks keeps its trial numbers)",
    )
    r.add_argument("--build-dir", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    r.add_argument("--variant", choices=["drag", "typing"], default="drag")
    r.add_argument("--side", choices=["right", "left"], default="right")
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
