#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-03 matrix: window arrangements real people use x driver actions x delivery modes (no model, VM only).

One session per arrangement (the second display, BenchSentinel as the user's window, BenchLab as the target). A trial is
one driver action while GestureHelper holds a real HID gesture (a drag, or typing) in the user's window. Oracles:

  (a) undisturbed: the gesture oracle of CONTROL-02 (pointer path, key/activation/front of the user's window, keys
      received) plus where the pointer went;
  (b) landed: the action's witness in BenchLab (the intended window's own state changed, a decoy window's did not);
      actions with no app-side witness (scroll, drag, right click, hover, hotkey, menu) report `landed: null` and count
      only `ok` (the call returned success);
  (c) completes or degrades: not refused and landed; a refusal where the single-display arrangement completes is flagged
      as a capability regression by `report`;
  (d) state read: `get_window_state` returns the tree (and a screenshot, or its documented error) for the target.

Every disturbance is attributed to the driver call running when it first landed (call times to the millisecond).

usage: controls_arrangements.py run --arrangement A --actions a,b,... --modes default,foreground --n N --build-dir DIR --out DIR
       controls_arrangements.py report ROWS.jsonl [...]
       controls_arrangements.py list
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Callable

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent.parent
sys.path[:0] = [str(HERE), str(BENCH), str(BENCH / "swift"), str(BENCH / "tools")]

import controls_multimon as mm  # noqa: E402
import controls_ui as ui  # noqa: E402
import oracle  # noqa: E402

PRE_ACTION_MS = (
    800  # a disturbance this early landed before the driver was called: the harness, not the driver
)
HOLD_MS = int(os.environ.get("CDB_HOLD_MS", "5500"))
ACT_AT_S = 1.0
IDLE_GAP_S = float(
    os.environ.get("CDB_IDLE_GAP_S", "4.5")
)  # longer than every idle threshold (3 s)
CATEGORIES = ["Hardware", "Software", "Training", "Travel", "Office"]
WH = str(HERE / "WindowHelper")

# --------------------------------------------------------------------------- arrangements


class Arr:
    """One window arrangement: how the displays are made, where the user and the target sit, what state the target is in."""

    def __init__(
        self,
        name: str,
        text: str,
        *,
        display: list[str] | None = None,
        user: str = "d1",
        target: str = "d1",
        lab_dx: float = 60.0,
        state: str = "",
        decoy: bool = False,
        per_trial_display: bool = False,
        user_frame: tuple[float, float, float, float] = (40, 60, 600, 420),
    ) -> None:
        self.name, self.text, self.display, self.user, self.target = (
            name,
            text,
            display,
            user,
            target,
        )
        self.lab_dx, self.state, self.decoy, self.per_trial_display, self.user_frame = (
            lab_dx,
            state,
            decoy,
            per_trial_display,
            user_frame,
        )


ARRANGEMENTS: dict[str, Arr] = {
    a.name: a
    for a in [
        Arr(
            "A1-single",
            "single display; the target sits beside the user's window (its controls fully visible)",
            user_frame=(20, 60, 280, 400),
            lab_dx=310,
        ),
        Arr(
            "A2-d2-right",
            "two displays; user on display 1, target on display 2 to the right (the reported bug)",
            display=["--side", "right"],
            target="d2",
        ),
        Arr(
            "A2r-reverse",
            "two displays; user on display 2, target wholly on display 1",
            display=["--side", "right"],
            user="d2",
            target="d1",
            lab_dx=100,
        ),
        Arr(
            "A2x-span-user-d2",
            "two displays; user on display 2, target straddling the boundary from display 1 (the first A2r run, mislabelled)",
            display=["--side", "right"],
            user="d2",
            target="d1",
            lab_dx=330,
        ),
        Arr(
            "A2s-spanning",
            "two displays; the target straddles the boundary, the user is on display 1",
            display=["--side", "right"],
            target="span",
            user_frame=(20, 60, 300, 400),
        ),
        Arr(
            "A3-left",
            "second display to the LEFT of the primary (negative x origin); target on it",
            display=["--side", "left"],
            target="d2",
        ),
        Arr(
            "A3-above",
            "second display ABOVE the primary (negative y origin); target on it",
            display=["--side", "above"],
            target="d2",
        ),
        Arr(
            "A3-hidpi",
            "second display is 2x (retina) beside a 1x primary; target on the 2x display",
            display=["--side", "right", "--hidpi"],
            target="d2",
        ),
        Arr(
            "A3-primary-swap",
            "the second display is the MAIN display (menu bar, Dock); the user is on the other one",
            display=["--primary"],
            user="d1",
            target="d2",
        ),
        Arr(
            "A4-mirror",
            "two displays mirrored (one desktop)",
            display=["--mirror"],
            user_frame=(20, 60, 280, 400),
            lab_dx=310,
        ),
        Arr(
            "A4-unplug",
            "target on display 2, which is unplugged just before the action (window and coordinates change mid-run)",
            display=["--side", "right"],
            target="d2",
            per_trial_display=True,
        ),
        Arr(
            "A7-minimized",
            "target minimized to the Dock; user on display 1",
            display=["--side", "right"],
            target="d2",
            state="min",
        ),
        Arr(
            "A7-hidden",
            "target app hidden (Cmd-H)",
            display=["--side", "right"],
            target="d2",
            state="hide",
        ),
        Arr(
            "A7-occluded",
            "target covered by another app's window on display 2",
            display=["--side", "right"],
            target="d2",
            state="occlude",
        ),
        Arr(
            "A5-stage",
            "Stage Manager on (`defaults write com.apple.WindowManager GloballyEnabled -bool true`, restart the Dock first); "
            "the target is collapsed into the strip on display 2 by a second window that takes the stage",
            display=["--side", "right"],
            target="d2",
            state="occlude",
        ),
        Arr(
            "A7-offscreen",
            "target moved off every display (x = +6000)",
            display=["--side", "right"],
            target="d2",
            state="offscreen",
        ),
        Arr(
            "A8-two-windows",
            "two windows of the same app: the intended one on display 2, a same-titled decoy next to the user",
            display=["--side", "right"],
            target="d2",
            decoy=True,
        ),
    ]
}

# Not creatable in a VM with scripted means (the report says why for each).
NOT_COVERABLE = {
    "A5 Stage Manager (strip, other stage, active stage; recent-apps strip)": "not attempted: Stage Manager has no scripted switch and its strip is WindowManager UI",
    "A6 target on another Space; separate Spaces on/off; full-screen Space; Split View; Space switch mid-action": (
        "a managed Space cannot be created headlessly (CGSSpaceCreate leaves no Space; Mission Control's Add Desktop button "
        "is not reachable through the Dock's AX tree here), BenchLab's window has no full-screen button, and "
        "'displays have separate Spaces' only changes after a log-out"
    ),
    "A4 sleep/wake, display asleep, screen sharing/presentation": "not attempted: a virtual display has no panel to sleep, and a wake/hot-unplug of a real display needs hardware (A4-unplug covers the unplug half)",
    "A7 window tiling, Slide Over style panels, PiP, menu-bar-only/Dock-hidden apps, always-on-top panels": "no fixture app; needs a tiling WM session and a video app",
    "A8 modal sheet/file dialog on a different display than its owner": "BenchLab irmodal exists but needs per-mode placement; not run",
    "A9 user states: mid-menu, mid-Mission-Control swipe, locked screen, screensaver, fast user switching, Do Not Disturb": (
        "the simulated user is a real HID gesture (drag, typing); the rest need a login window or trackpad gestures"
    ),
}

# --------------------------------------------------------------------------- actions


class Ctx:
    def __init__(
        self,
        drv: mm.TimedDriver,
        win: dict[str, Any],
        els: dict[str, dict[str, Any]],
        scale: float,
        fields: dict[str, Any],
        k: int,
        mode: str,
    ) -> None:
        self.drv, self.win, self.els, self.scale, self.fields, self.k, self.mode = (
            drv,
            win,
            els,
            scale,
            fields,
            k,
            mode,
        )

    def tok(self, label: str) -> str:
        return self.els[label]["element_token"]

    def px(self, label: str) -> tuple[float, float]:
        """Window-local screenshot pixel of an element's centre: points relative to the window, times the display scale."""
        f = self.els[label]["frame"]
        b = self.win["bounds"]
        s = self.shot_ratio()
        return ((f["x"] + f["w"] / 2 - b["x"]) * s, (f["y"] + f["h"] / 2 - b["y"]) * s)

    def shot_ratio(self) -> float:
        """Image pixels per window point as the screenshot really is (falls back to the display scale without one)."""
        shot = self.els.get("__shot__")
        return float(shot["ratio"]) if shot else self.scale

    def screen(self, label: str) -> tuple[float, float]:
        f = self.els[label]["frame"]
        return f["x"] + f["w"] / 2, f["y"] + f["h"] / 2

    def call(self, tool: str, args: dict[str, Any], fg_ok: bool = True) -> tuple[bool, Any]:
        a = dict(args)
        if self.mode == "foreground" and fg_ok:
            a["delivery_mode"] = "foreground"
        return self.drv.call(tool, a)


def snap(drv: mm.TimedDriver, win: dict[str, Any]) -> dict[str, dict[str, Any]]:
    _, st = drv.call(
        "get_window_state",
        {"pid": win["pid"], "window_id": win["window_id"], "tree_format": "elements"},
    )
    els: dict[str, dict[str, Any]] = {}
    if isinstance(st, dict) and st.get("screenshot_width") and win["bounds"]["width"]:
        # What a model reads off the screenshot: image pixels per window point, and the scale the driver reports for it.
        els["__shot__"] = {
            "ratio": st["screenshot_width"] / win["bounds"]["width"],
            "driver_scale": st.get("screenshot_scale"),
        }
    for e in (st.get("elements") or []) if isinstance(st, dict) else []:
        label = e.get("label") or e.get("description")
        if label and e.get("frame"):
            els.setdefault(label, e)
    return els


def a_click_token(c: Ctx):
    return c.call("click", {"element_token": c.tok("Notify me")})


def a_click_pixel(c: Ctx):
    x, y = c.px("Notify me")
    return c.call("click", {"pid": c.win["pid"], "window_id": c.win["window_id"], "x": x, "y": y})


def a_click_desktop(c: Ctx):
    x, y = c.screen("Notify me")
    return c.call("click", {"x": x, "y": y, "scope": "desktop"}, fg_ok=False)


RADIOS = ["Low", "Medium", "High"]


def a_double_click(c: Ctx):
    x, y = c.px(RADIOS[c.k % 3])
    return c.call(
        "click", {"count": 2, "pid": c.win["pid"], "window_id": c.win["window_id"], "x": x, "y": y}
    )


def a_right_click(c: Ctx):
    x, y = c.px("Notes")
    return c.call(
        "click",
        {"button": "right", "pid": c.win["pid"], "window_id": c.win["window_id"], "x": x, "y": y},
    )


def a_drag(c: Ctx):
    f = c.els["Notes"]["frame"]
    b = c.win["bounds"]
    s = c.shot_ratio()
    y = (f["y"] + f["h"] / 2 - b["y"]) * s
    return c.call(
        "drag",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "from_x": (f["x"] + 20 - b["x"]) * s,
            "from_y": y,
            "to_x": (f["x"] + f["w"] - 20 - b["x"]) * s,
            "to_y": y,
        },
    )


def a_scroll(c: Ctx):
    x, y = c.px("Notes")
    return c.call(
        "scroll",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "x": x,
            "y": y,
            "direction": "down",
            "amount": 3,
        },
    )


def a_type_text(c: Ctx):
    return c.call(
        "type_text",
        {"pid": c.win["pid"], "element_token": c.tok("Customer name"), "text": f"t{c.k}x"},
    )


def a_press_key(c: Ctx):
    return c.call(
        "press_key",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "element_token": c.tok("Notify me"),
            "key": "space",
        },
    )


def a_hotkey(c: Ctx):
    return c.call(
        "press_key",
        {"pid": c.win["pid"], "window_id": c.win["window_id"], "key": "a", "modifiers": ["cmd"]},
    )


def a_set_value(c: Ctx):
    return c.call(
        "set_value", {"element_token": c.tok("Customer name"), "value": f"v{c.k}y"}, fg_ok=False
    )


def a_hover(c: Ctx):
    x, y = c.px("Notify me")
    return c.call(
        "click",
        {
            "button": "none",
            "target": {"kind": "window", "pid": c.win["pid"], "window_id": c.win["window_id"]},
            "x": x,
            "y": y,
        },
        fg_ok=False,
    )


def a_bring_to_front(c: Ctx):
    return c.drv.call("bring_to_front", {"pid": c.win["pid"], "window_id": c.win["window_id"]})


def a_menu_path(c: Ctx):
    return c.call(
        "invoke_menu",
        {"pid": c.win["pid"], "window_id": c.win["window_id"], "path": ["Edit", "Select All"]},
        fg_ok=False,
    )


def a_get_window_state(c: Ctx):
    return c.drv.call("get_window_state", {"pid": c.win["pid"], "window_id": c.win["window_id"]})


def a_run_steps_fb(c: Ctx):
    return c.drv.call(
        "run_steps",
        {
            "foreground_fallback": True,
            "steps": [{"tool": "click", "args": {"element_token": c.tok("Category")}}],
        },
    )


# name -> (function, witness(before, after, ctx) -> bool | None, accepts delivery_mode)
def w_notify(b: dict, a: dict, c: Ctx):
    return a.get("notify") != b.get("notify")


def w_radio(b: dict, a: dict, c: Ctx):
    return a.get("priority") == RADIOS[c.k % 3]


def w_name(prefix: str):
    """type_text appends to the field, set_value replaces it: the witness is the text just sent, at the end of the field."""
    return (
        lambda b, a, c: str(a.get("customer_name", "")).endswith(
            f"{prefix}{c.k}{'x' if prefix == 't' else 'y'}"
        )
        and a != b
    )


ACTIONS: dict[str, tuple[Callable, Callable | None, bool]] = {
    "click_token": (a_click_token, w_notify, True),
    "click_pixel": (a_click_pixel, w_notify, True),
    "click_desktop": (a_click_desktop, w_notify, False),
    "double_click": (a_double_click, w_radio, True),
    "right_click": (a_right_click, None, True),
    "drag": (a_drag, None, True),
    "scroll": (a_scroll, None, True),
    "type_text": (a_type_text, w_name("t"), True),
    "press_key": (a_press_key, w_notify, True),
    "hotkey": (a_hotkey, None, True),
    "set_value": (a_set_value, w_name("v"), False),
    "hover": (a_hover, None, False),
    "bring_to_front": (a_bring_to_front, None, False),
    "menu_path": (a_menu_path, None, False),
    "get_window_state": (a_get_window_state, None, False),
    "run_steps_fb": (a_run_steps_fb, None, False),
}

# --------------------------------------------------------------------------- session


def lab_windows(drv: ui.Driver, pid: int) -> list[dict[str, Any]]:
    _, w = drv.call("list_windows", {"on_screen_only": False})
    return [x for x in (w.get("windows") if isinstance(w, dict) else []) or [] if x["pid"] == pid]


class Session:
    def __init__(self, a: argparse.Namespace, arr: Arr, work: Path) -> None:
        self.arr, self.work, self.build = arr, work, a.build_dir
        work.mkdir(parents=True, exist_ok=True)
        self.drv = mm.TimedDriver(a.driver_cmd)
        self.display: mm.Display | None = None
        self.sentinel: Any = None
        self.labs: list[Any] = []
        self.states: list[Path] = []

    # geometry -------------------------------------------------------------
    def rects(self) -> tuple[dict, dict | None]:
        if self.display is None:
            return {"x": 0, "y": 0, "w": 960, "h": 720, "id": 1}, None
        return self.display.d1, self.display.d2

    def disp(self, which: str) -> dict:
        d1, d2 = self.rects()
        return d1 if which == "d1" or d2 is None else d2

    def user_xy(self) -> tuple[float, float, str]:
        u = self.disp(self.arr.user)
        x, y, w, h = self.arr.user_frame
        return u["x"] + x, u["y"] + y, f"{u['x'] + x:.0f},{u['y'] + y:.0f},{w:.0f},{h:.0f}"

    def lab_target(self) -> tuple[float, float]:
        d1, d2 = self.rects()
        if self.arr.target == "span" and d2 is not None:
            return d2["x"] - 380.0, d2["y"] + 40.0
        t = self.disp(self.arr.target)
        return t["x"] + self.arr.lab_dx, t["y"] + 40.0

    def scale(self) -> float:
        d1, d2 = self.rects()
        t = d2 if (self.arr.target in ("d2", "span") and d2) else d1
        return float(t.get("scale", 1) or 1) if self.display else 1.0

    # lifecycle --------------------------------------------------------------
    def start_display(self) -> None:
        if self.arr.display is not None:
            self.display = mm.Display(self.work, "right", extra=self.arr.display)

    def start(self) -> None:
        import desktop_runtime as desktop  # noqa: PLC0415
        import run_pilot as pilot  # noqa: PLC0415

        self.desktop = desktop
        self.start_display()
        _, _, frame = self.user_xy()
        self.sentinel = pilot.Sentinel(
            self.build / "BenchSentinel.app",
            self.work / "sentinel.jsonl",
            ["--user-activity", "--frame", frame],
        )
        self.sentinel.start()
        n_labs = 2 if self.arr.decoy else 1
        for i in range(n_labs):
            st = self.work / f"state{i}.json"
            argv = [
                *desktop.bench_app_argv("BenchLab", self.build),
                "--mode",
                "forms",
                "--seed",
                "1",
                "--state",
                str(st),
                "--events",
                str(self.work / f"events{i}.jsonl"),
            ]
            self.labs.append(
                desktop.start_app(argv, self.work / f"lab-home{i}", self.work / f"lab{i}.stderr")
            )
            self.states.append(st)
            time.sleep(2.0)
        self.place()
        self.sentinel.activate()
        self.sentinel.toggle_armed()
        time.sleep(ui.LEAD_S)

    def move(self, pid: int, x: float, y: float) -> None:
        subprocess.run([WH, "move", str(pid), str(x), str(y)], capture_output=True, timeout=20)

    def place(self) -> None:
        pid = self.labs[0].pid
        x, y = self.lab_target()
        if self.arr.state == "offscreen":
            x, y = 6000.0, 100.0
        self.move(pid, x, y)
        if self.arr.decoy:  # the decoy sits beside the user, wholly on the user's display
            u = self.disp(self.arr.user)
            self.move(self.labs[1].pid, u["x"] + 120, u["y"] + 200)
        time.sleep(0.8)
        self.apply_state()

    def apply_state(self) -> None:
        pid = self.labs[0].pid
        st = self.arr.state
        if st == "min":
            subprocess.run([WH, "min", str(pid)], capture_output=True, timeout=20)
        elif st == "hide":
            subprocess.run([WH, "hide", str(pid)], capture_output=True, timeout=20)
        elif st == "occlude":
            if not hasattr(self, "occluder") or self.occluder.poll() is not None:
                st_path = self.work / "stateocc.json"
                argv = [
                    *self.desktop.bench_app_argv("BenchLab", self.build),
                    "--mode",
                    "forms",
                    "--seed",
                    "1",
                    "--state",
                    str(st_path),
                    "--events",
                    str(self.work / "eventsocc.jsonl"),
                ]
                self.occluder = self.desktop.start_app(
                    argv, self.work / "lab-homeocc", self.work / "labocc.stderr"
                )
                time.sleep(2.0)
            x, y = self.lab_target()
            self.move(self.occluder.pid, x - 20, y - 20)
        time.sleep(0.6)

    def stop(self) -> None:
        try:
            self.sentinel.toggle_armed()
            time.sleep(0.4)
            self.sentinel.stop()
        except Exception:  # noqa: BLE001
            pass
        for p in [*self.labs, *([self.occluder] if hasattr(self, "occluder") else [])]:
            try:
                self.desktop.stop_group(p.pid)
                p.wait(timeout=5)
            except Exception:  # noqa: BLE001
                pass
        if self.display is not None:
            self.display.stop()


def fields_of(path: Path) -> dict[str, Any]:
    return ui.read_json(path).get("fields") or {}


def run_trial(
    s: Session, action: str, mode: str, k: int, tape_path: Path, variant: str
) -> dict[str, Any]:
    fn, witness, takes_mode = ACTIONS[action]
    s.sentinel.activate()
    time.sleep(0.9)
    pid = s.labs[0].pid
    wins = lab_windows(s.drv, pid)
    win = (wins or [None])[0]
    els: dict[str, dict[str, Any]] = {}
    if win and action not in ("get_window_state",):
        els = snap(s.drv, win)
    before = fields_of(s.states[0])
    decoy_before = fields_of(s.states[1]) if s.arr.decoy else None
    s.drv.results.clear()
    ux, uy, _ = s.user_xy()
    idle = (
        variant == "idle"
    )  # an idle user: no gesture; the cell measures what the driver adds to an action
    proc = (
        None
        if idle
        else subprocess.Popen(
            [
                str(HERE / "GestureHelper"),
                "--variant",
                variant,
                "--hold-ms",
                str(HOLD_MS),
                "--tape",
                str(tape_path),
                "--x",
                str(ux + 280),
                "--y",
                str(uy + 240),
            ]
        )
    )
    if idle:
        time.sleep(
            IDLE_GAP_S
        )  # longer than every idle threshold, counted from the harness's own last input
    else:
        deadline = time.time() + 6
        while time.time() < deadline and '"gesture_down"' not in (
            tape_path.read_text() if tape_path.exists() else ""
        ):
            time.sleep(0.05)
        time.sleep(ACT_AT_S)
    err, res, note = False, None, ""
    if s.arr.per_trial_display and s.display is not None:
        s.display.stop()
        s.display = None
    if win is None:
        note = "no_window"
        err = True
    else:
        try:
            ctx = Ctx(
                s.drv,
                win,
                els,
                s.scale(),
                before,
                k,
                "foreground" if (mode == "foreground" and takes_mode) else "default",
            )
            if mode == "foreground" and not takes_mode:
                note = "mode_not_applicable"
            err, res = fn(ctx)
        except KeyError as e:
            note, err = f"missing_element:{e}", True
        except Exception as e:  # noqa: BLE001
            note, err = f"harness:{type(e).__name__}:{e}", True
    if proc is not None:
        proc.wait(timeout=HOLD_MS / 1000 + 10)
    time.sleep(0.4)
    after = fields_of(s.states[0])
    landed: bool | None = None
    if witness is not None and win is not None and not note.startswith("missing"):
        try:
            landed = bool(witness(before, after, ctx))
        except Exception:  # noqa: BLE001
            landed = None
    decoy_changed = None if decoy_before is None else fields_of(s.states[1]) != decoy_before
    if idle:
        v, t_first, cause = (
            {
                "verdict": "CLEAN",
                "flags": None,
                "pointer_deviation_px": None,
                "pointer_on_display2": None,
            },
            None,
            None,
        )
    else:
        tape = [
            json.loads(x) for x in tape_path.read_text().splitlines() if x.strip().startswith("{")
        ]
        down = next((e["t"] for e in tape if e.get("ev") == "gesture_down"), 0)
        up = next((e["t"] for e in tape if e.get("ev") == "gesture_up"), 0)
        lines = oracle.read_log(s.work / "sentinel.jsonl")
        stats = oracle.window_stats(lines, down, up)
        helper_pid = next((e["pid"] for e in tape if e.get("ev") == "start"), -1)
        d1, d2 = s.rects()
        v = oracle.multimon_verdict(
            stats, tape, variant, helper_pid, d1, d2 or {"x": 1e9, "y": 1e9, "w": 1, "h": 1}
        )
        t_first = oracle.first_disturbance_ms(lines, tape, down, up)
        cause = oracle.attribute(s.drv.results, t_first)
    codes = sorted(
        {
            c
            for r in s.drv.results
            if r["is_error"] and not r.get("busy")
            for c in oracle.codes_of_text(r["text"])
        }
    )
    busy = sum(1 for r in s.drv.results if r.get("busy"))
    acts = [r for r in s.drv.results if "t0" in r]
    ok = (not err) and not codes
    shot = els.get("__shot__") or {}
    row: dict[str, Any] = {
        "shot_ratio": None if not shot else round(shot["ratio"], 3),
        "driver_scale": shot.get("driver_scale"),
        "verdict": v["verdict"],
        "flags": v.get("flags"),
        "pointer_dev_px": v.get("pointer_deviation_px"),
        "pointer_on_display2": v.get("pointer_on_display2"),
        "first_ms": None if t_first is None else round(t_first - down),
        "cause": None
        if cause is None
        else {k2: cause.get(k2) for k2 in ("tool", "route", "delivery_mode", "is_error")},
        "landed": landed,
        "ok": ok,
        "refusal_codes": codes,
        "note": note,
        "decoy_changed": decoy_changed,
        "busy_attempts": busy,
        "act_ms": round(acts[-1]["t1"] - acts[0]["t0"]) if acts else None,
        "calls": [
            {
                "tool": r["tool"],
                "err": r["is_error"],
                "mode": r.get("delivery_mode"),
                "route": r.get("route"),
            }
            for r in s.drv.results
        ],
    }
    if action == "get_window_state" and s.drv.results:
        txt = s.drv.results[-1]["text"]
        row["state_read"] = {
            "tree": '"tree_markdown"' in txt or "element_count" in txt,
            "screenshot_error": "screenshot_error" in txt,
        }
    return row


def cmd_run(a: argparse.Namespace) -> int:
    arr = ARRANGEMENTS[a.arrangement]
    a.out.mkdir(parents=True, exist_ok=True)
    actions = list(ACTIONS) if a.actions == "all" else a.actions.split(",")
    modes = a.modes.split(",")
    work = a.out / arr.name
    s = Session(a, arr, work)
    rows_path = a.out / "rows.jsonl"
    done: set[tuple[str, str, str, str, int]] = set()
    if a.resume and rows_path.exists():
        for line in rows_path.read_text().splitlines():
            r0 = json.loads(line)
            if r0.get("verdict") != "ERROR":
                done.add((r0["arrangement"], r0["action"], r0["mode"], r0["variant"], r0["trial"]))
    try:
        if not arr.per_trial_display:
            s.start()
        for action in actions:
            for mode in modes:
                if mode == "foreground" and not ACTIONS[action][2]:
                    continue  # the tool has no delivery_mode: the default row is the only row
                for k in range(a.k0, a.k0 + a.n):
                    if (arr.name, action, mode, a.variant, k) in done:
                        continue
                    base = {
                        "arrangement": arr.name,
                        "action": action,
                        "mode": mode,
                        "variant": a.variant,
                        "trial": k,
                    }
                    try:
                        if arr.per_trial_display:
                            s.labs, s.states = [], []
                            s.start()
                        row = run_trial(
                            s, action, mode, k, work / f"tape-{action}-{mode}-{k}.jsonl", a.variant
                        )
                    except Exception as e:  # noqa: BLE001
                        row = {"verdict": "ERROR", "error": f"{type(e).__name__}: {e}"}
                    finally:
                        if arr.per_trial_display:
                            s.stop()
                    with rows_path.open("a") as f:
                        f.write(json.dumps({**base, **row}) + "\n")
                    print(arr.name, action, mode, k, row.get("verdict"), flush=True)
    finally:
        if not arr.per_trial_display:
            s.stop()
    return 0


# --------------------------------------------------------------------------- report


def dedupe(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """The last row per trial wins (a resumed run re-does an ERROR trial); an ERROR that was never redone stays visible as `n` minus the valid trials."""
    last: dict[tuple, dict[str, Any]] = {}
    for r in rows:
        last[(r["arrangement"], r["action"], r["mode"], r.get("variant"), r["trial"])] = r
    return list(last.values())


def cell_rows(rows: list[dict[str, Any]]) -> dict[tuple[str, str, str], list[dict[str, Any]]]:
    out: dict[tuple[str, str, str], list[dict[str, Any]]] = {}
    for r in rows:
        out.setdefault((r["arrangement"], r["action"], r["mode"]), []).append(r)
    return out


def summarize(rs: list[dict[str, Any]]) -> dict[str, Any]:
    valid = [r for r in rs if r["verdict"] in ("CLEAN", "DISTURBED")]
    und = oracle.summarize_trials([r["verdict"] == "CLEAN" for r in valid])
    wit = [r for r in valid if r.get("landed") is not None]
    landed = oracle.summarize_trials([bool(r["landed"]) for r in wit]) if wit else None
    ok = oracle.summarize_trials([bool(r.get("ok")) for r in valid])
    causes: dict[str, int] = {}
    for r in valid:
        if r["verdict"] == "DISTURBED":
            c = r.get("cause") or {}
            if r.get("first_ms") is not None and r["first_ms"] < PRE_ACTION_MS:
                causes["pre-action (harness: landed before any driver call)"] = (
                    causes.get("pre-action (harness: landed before any driver call)", 0) + 1
                )
                continue
            key = f"{c.get('tool', 'unattributed')}[{c.get('delivery_mode') or '-'}/{c.get('route') or '-'}]"
            causes[key] = causes.get(key, 0) + 1
    refusals: dict[str, int] = {}
    for r in valid:
        for code in r.get("refusal_codes") or []:
            refusals[code] = refusals.get(code, 0) + 1
    ms = sorted(r["act_ms"] for r in valid if r.get("act_ms") is not None)
    act = None if not ms else (ms[len(ms) // 2], ms[min(len(ms) - 1, int(len(ms) * 0.9))])
    busy = sum(r.get("busy_attempts") or 0 for r in valid)
    return {
        "act": act,
        "busy": busy,
        "n": len(rs),
        "valid": len(valid),
        "und": und,
        "landed": landed,
        "ok": ok,
        "causes": causes,
        "refusals": refusals,
        "notes": sorted({r.get("note") for r in rs if r.get("note")}),
    }


def report(rows: list[dict[str, Any]]) -> str:
    cells = cell_rows(rows)
    base = {(k[1], k[2]): summarize(v) for k, v in cells.items() if k[0] == "A1-single"}
    lines = [
        "| arrangement | action | mode | n | undisturbed k/n (95% Wilson) | landed k/n (witnessed) | ok k/n | action ms median/p90 | busy attempts | causes of disturbance | refusals | flag |",
        "|---|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for key, rs in sorted(cells.items()):
        s = summarize(rs)
        und = f"{s['und']['k']}/{s['und']['n']} ({s['und']['wilson95'][0]:.2f}-{s['und']['wilson95'][1]:.2f})"
        lnd = "-" if s["landed"] is None else f"{s['landed']['k']}/{s['landed']['n']}"
        flag = []
        b = base.get((key[1], key[2]))
        if b and key[0] != "A1-single":
            b_done = (b["landed"] or b["ok"])["k"] / max(1, (b["landed"] or b["ok"])["n"])
            c_done = (s["landed"] or s["ok"])["k"] / max(1, (s["landed"] or s["ok"])["n"])
            if b_done >= 0.9 and c_done < 0.5:
                flag.append("CAPABILITY-REGRESSION vs A1")
        act_cell = "-" if s["act"] is None else f"{s['act'][0]}/{s['act'][1]}"
        lines.append(
            f"| {key[0]} | {key[1]} | {key[2]} | {s['n']} | {und} | {lnd} | {s['ok']['k']}/{s['ok']['n']} | {act_cell} | {s['busy']} | "
            f"{', '.join(f'{k} x{v}' for k, v in sorted(s['causes'].items())) or '-'} | "
            f"{', '.join(f'{k} x{v}' for k, v in sorted(s['refusals'].items())) or '-'} | {'; '.join(flag + s['notes']) or '-'} |"
        )
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--arrangement", required=True, choices=list(ARRANGEMENTS))
    r.add_argument("--actions", default="all")
    r.add_argument("--modes", default="default,foreground")
    r.add_argument("--n", type=int, default=20)
    r.add_argument(
        "--k0",
        type=int,
        default=0,
        help="first trial index (a run split into chunks keeps its trial numbers)",
    )
    r.add_argument("--variant", choices=["drag", "typing", "idle"], default="drag")
    r.add_argument("--build-dir", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    r.add_argument("--driver-cmd", default=os.environ.get("CDB_CTL_DRIVER", "cua-driver"))
    r.add_argument(
        "--resume",
        action="store_true",
        help="skip trials already in rows.jsonl with a verdict other than ERROR",
    )
    p = sub.add_parser("report")
    p.add_argument("rows", nargs="+", type=Path)
    sub.add_parser("list")
    a = ap.parse_args()
    if a.cmd == "list":
        for arr in ARRANGEMENTS.values():
            print(f"{arr.name}: {arr.text}")
        for k, v in NOT_COVERABLE.items():
            print(f"NOT COVERABLE {k}: {v}")
        return 0
    if a.cmd == "run":
        return cmd_run(a)
    rows = [json.loads(line) for f in a.rows for line in f.read_text().splitlines() if line.strip()]
    sys.stdout.write(report(dedupe(rows)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
