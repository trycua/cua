#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-04: the multi-display controls against a Chrome or an Electron target (no model, VM only).

Same oracles as CONTROL-03 (controls_arrangements.py actions x delivery modes, controls_multimon.py agent policies); only
the target differs. The target shows a small form (Customer name, Notify me, Category, Notes) served by
fixture_server.py, which writes every change the page makes to a state file (the witness that an action landed in the
intended window). Chrome is the installed Google Chrome (a fresh profile); Electron is an Electron.app prepared by the
caller at --electron-app (an app dir with main.js is dropped into Resources/app by this script).

  actions: controls_targets.py arrangement --target chrome|electron --arrangement A2-d2-right --actions click_token,... \
             --modes default,foreground --n N --build-dir DIR --out DIR
  policies: controls_targets.py policy --target chrome|electron --agent token|obedient|foreground --n N ...
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
BENCH = HERE.parent.parent
sys.path[:0] = [str(HERE), str(BENCH), str(BENCH / "swift"), str(BENCH / "tools")]

import controls_arrangements as arr  # noqa: E402
import controls_multimon as mm  # noqa: E402
import controls_ui as ui  # noqa: E402

CHROME = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
arr_lab_windows = arr.lab_windows
arr.lab_windows = lambda drv, pid: lab_windows_fixture(drv, pid)  # type: ignore[assignment]
PORT = 8765
WIN_W, WIN_H = 820.0, 620.0
MAIN_JS = """const {app, BrowserWindow} = require('electron');
const [x, y] = [Number(process.argv[2]), Number(process.argv[3])];
app.whenReady().then(() => {
  const w = new BrowserWindow({x, y, width: %d, height: %d, title: 'Fixture'});
  w.loadURL('http://127.0.0.1:%d/');
});
app.on('window-all-closed', () => app.quit());
""" % (WIN_W, WIN_H, PORT)


class Target:
    """The fixture server plus the app showing it."""

    def __init__(self, kind: str, work: Path, state: Path, electron_app: Path | None) -> None:
        self.kind, self.work, self.state, self.electron_app = kind, work, state, electron_app
        self.procs: list[subprocess.Popen] = []

    def start(self, x: float, y: float) -> subprocess.Popen:
        import desktop_runtime as desktop  # noqa: PLC0415

        subprocess.run(["pkill", "-f", "fixture_server.py"], capture_output=True)
        server = subprocess.Popen(
            [sys.executable, str(HERE / "fixture_server.py"), str(PORT), str(self.state)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.procs.append(server)
        time.sleep(0.8)
        if self.kind == "dnd":
            server.terminate()
            self.procs.clear()
        home = self.work / "target-home"
        if self.kind == "dnd":
            argv = [
                str(HERE / "DndFixture"),
                "--state",
                str(self.state),
                "--x",
                str(int(x)),
                "--y",
                str(int(y)),
            ]
        elif self.kind == "chrome":
            argv = [
                CHROME,
                f"--user-data-dir={self.work / 'chrome-profile'}",
                "--no-first-run",
                "--no-default-browser-check",
                "--use-mock-keychain",
                "--password-store=basic",
                f"--window-position={int(x)},{int(y)}",
                f"--window-size={int(WIN_W)},{int(WIN_H)}",
                "--new-window",
                f"http://127.0.0.1:{PORT}/",
            ]
        else:
            app = self.work / "Electron.app"
            if not app.exists():
                shutil.copytree(self.electron_app, app, symlinks=True)
                res = app / "Contents/Resources/app"
                res.mkdir(parents=True, exist_ok=True)
                (res / "package.json").write_text('{"name":"fixture","main":"main.js"}')
                (res / "main.js").write_text(MAIN_JS)
            argv = [str(app / "Contents/MacOS/Electron"), ".", str(int(x)), str(int(y))]
            argv = [argv[0], str(app / "Contents/Resources/app"), str(int(x)), str(int(y))]
        p = desktop.start_app(argv, home, self.work / "target.stderr")
        self.procs.append(p)
        return p

    def stop(self) -> None:
        import desktop_runtime as desktop  # noqa: PLC0415

        for p in reversed(self.procs):
            try:
                desktop.stop_group(p.pid)
                p.wait(timeout=5)
            except Exception:  # noqa: BLE001
                pass
        self.procs.clear()


def target_window(drv: ui.Driver, pid: int, tries: int = 40) -> dict[str, Any]:
    for _ in range(tries):
        _, w = drv.call("list_windows", {"on_screen_only": False})
        ws = [x for x in (w.get("windows") if isinstance(w, dict) else []) or [] if x["pid"] == pid]
        ws = [x for x in ws if x["bounds"]["width"] > 200 and x["bounds"]["height"] > 200]
        ws = [x for x in ws if "Fixture" in (x.get("title") or "")] or ws
        if ws:
            return ws[0]
        time.sleep(0.5)
    raise RuntimeError(f"no window for pid {pid}")


def place(drv: ui.Driver, pid: int, d2: dict[str, Any]) -> None:
    win = target_window(drv, pid)
    drv.call(
        "set_window_frame",
        {
            "pid": pid,
            "window_id": win["window_id"],
            "x": d2["x"] + 60.0,
            "y": d2["y"] + 40.0,
            "width": WIN_W,
            "height": WIN_H,
        },
    )
    time.sleep(0.8)
    b = target_window(drv, pid)["bounds"]
    cx, cy = b["x"] + b["width"] / 2, b["y"] + b["height"] / 2
    if not (d2["x"] <= cx < d2["x"] + d2["w"] and d2["y"] <= cy < d2["y"] + d2["h"]):
        raise RuntimeError(f"target not on display 2: bounds {b}, display {d2}")


def lab_windows_fixture(drv: ui.Driver, pid: int) -> list[dict[str, Any]]:
    """The fixture's own window first (Chrome also shows a "Can't update Chrome" bubble window in the guest)."""
    ws = arr_lab_windows(drv, pid)
    return sorted(ws, key=lambda x: "Fixture" not in (x.get("title") or ""))


def dismiss_nag(drv: ui.Driver, pid: int) -> None:
    """Close Chrome's "Can't update Chrome" bubble (the guest has no updater): setup, not part of a trial."""
    for w in arr_lab_windows(drv, pid):
        if "update" in (w.get("title") or "").lower():
            _, st = drv.call("get_window_state", {"pid": pid, "window_id": w["window_id"]})
            try:
                from controls_clean import find  # noqa: PLC0415

                drv.call("click", {"element_token": find(st, "AXButton", "^Close$")})
            except Exception:  # noqa: BLE001
                pass
            time.sleep(0.8)


KIND = ["chrome"]


def a_dnd_drag(c: arr.Ctx):
    """Drag the source onto the target: a native drag-and-drop session (the brief foreground step's case)."""
    s = c.shot_ratio()
    return c.call(
        "drag",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "from_x": 150 * s,
            "from_y": (150 + 28) * s,
            "to_x": 450 * s,
            "to_y": (150 + 28) * s,
        },
    )


arr.ACTIONS["dnd_drag"] = (
    a_dnd_drag,
    lambda b, a, c: (a.get("dropped") or 0) > (b.get("dropped") or 0),
    True,
)


def wait_page(drv: ui.Driver, pid: int, tries: int = 12) -> None:
    """Chrome and Electron build the page's accessibility tree on the first reads: snapshot until the form is in it."""
    if KIND[0] == "dnd":
        time.sleep(1.0)
        return
    for _ in range(tries):
        win = target_window(drv, pid, tries=6)
        _, st = drv.call(
            "get_window_state",
            {"pid": pid, "window_id": win["window_id"], "tree_format": "elements"},
        )
        if "Notify me" in json.dumps(st):
            dismiss_nag(drv, pid)
            return
        time.sleep(1.0)
    raise RuntimeError("the page's accessibility tree never showed the form")


def apply_extra_state(drv: ui.Driver, pid: int, name: str) -> None:
    """Extra window states for the target (WindowHelper, as in CONTROL-03): minimized, hidden, native full screen."""
    if not name:
        return
    wh = str(HERE / "WindowHelper")
    cmd = {"min": "min", "hide": "hide", "fullscreen": "fullscreen", "otherspace": "fullscreen"}[
        name
    ]
    r = subprocess.run([wh, cmd, str(pid)], capture_output=True, text=True, timeout=30)
    if r.returncode:
        raise RuntimeError(f"WindowHelper {cmd}: {r.stderr.strip()}")
    time.sleep(3.0 if name in ("fullscreen", "otherspace") else 1.0)
    if name == "otherspace":
        switch_display_space_left(drv, pid)


def switch_display_space_left(drv: ui.Driver, pid: int) -> None:
    """Native full screen put the target in its own Space on display 2; switch display 2 back to its Desktop (ctrl+left with the
    pointer on display 2), so the target is on another Space than the one showing. The pointer is moved by this setup step only."""
    import ctypes  # noqa: PLC0415

    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")

    class Pt(ctypes.Structure):
        _fields_ = [("x", ctypes.c_double), ("y", ctypes.c_double)]

    cg.CGWarpMouseCursorPosition.argtypes = [Pt]
    cg.CGEventCreateKeyboardEvent.restype = ctypes.c_void_p
    cg.CGEventCreateKeyboardEvent.argtypes = [ctypes.c_void_p, ctypes.c_uint16, ctypes.c_bool]
    cg.CGEventSetFlags.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
    cg.CGEventPost.argtypes = [ctypes.c_uint32, ctypes.c_void_p]
    _, w = drv.call("list_windows", {"pid": pid, "on_screen_only": False})
    b = next(x["bounds"] for x in w["windows"] if x["pid"] == pid)
    cg.CGWarpMouseCursorPosition(Pt(b["x"] + b["width"] / 2, b["y"] + b["height"] / 2))
    time.sleep(0.5)
    for down in (True, False):
        e = cg.CGEventCreateKeyboardEvent(None, 123, down)  # left arrow
        cg.CGEventSetFlags(e, 0x40000)  # control
        cg.CGEventPost(0, e)
    time.sleep(2.5)


class TargetSession(arr.Session):
    """arrangements.Session whose target (labs[0]) is Chrome or Electron instead of BenchLab."""

    kind = "chrome"
    electron_app: Path | None = None
    extra_state = ""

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
        st = self.work / "state0.json"
        self.tgt = Target(self.kind, self.work, st, self.electron_app)
        x, y = self.lab_target()
        p = self.tgt.start(x, y)
        self.labs.append(p)
        self.states.append(st)
        time.sleep(3.0)
        place(self.drv, p.pid, self.disp(self.arr.target))
        wait_page(self.drv, p.pid)
        apply_extra_state(self.drv, p.pid, self.extra_state)
        self.sentinel.activate()
        self.sentinel.toggle_armed()
        time.sleep(ui.LEAD_S)

    def stop(self) -> None:
        try:
            self.sentinel.toggle_armed()
            time.sleep(0.4)
            self.sentinel.stop()
        except Exception:  # noqa: BLE001
            pass
        self.tgt.stop()
        if self.display is not None:
            self.display.stop()


class TargetMulti(mm.MultiSession):
    """controls_multimon.MultiSession with the target in place of BenchLab (agent-policy cells)."""

    kind = "chrome"
    electron_app: Path | None = None

    def __enter__(self) -> TargetMulti:
        self.sentinel.start()
        self.tgt = Target(self.kind, self.work, self.state, self.electron_app)
        p = self.tgt.start(self.display.d2["x"] + 60.0, self.display.d2["y"] + 40.0)
        self.lab = p
        time.sleep(3.0)
        place(self.drv, p.pid, self.display.d2)
        TARGET_PID[0] = p.pid
        wait_page(self.drv, p.pid)
        self.sentinel.activate()
        self.sentinel.toggle_armed()
        time.sleep(ui.LEAD_S)
        return self

    def __exit__(self, *exc: object) -> None:
        self.sentinel.toggle_armed()
        time.sleep(0.5)
        self.sentinel.stop()
        self.tgt.stop()


TARGET_PID = [0]


def patched_lab_window(drv: ui.Driver) -> dict[str, Any]:
    return target_window(drv, TARGET_PID[0], tries=6)


def a_click_then_type(c: arr.Ctx):
    """What an agent does in a web form: click the field, then type into it."""
    c.call("click", {"element_token": c.tok("Customer name")})
    return c.call(
        "type_text",
        {"pid": c.win["pid"], "element_token": c.tok("Customer name"), "text": f"t{c.k}x"},
    )


arr.ACTIONS["click_then_type"] = (a_click_then_type, arr.w_name("t"), True)


def _common(a: argparse.Namespace) -> None:
    for cls in (TargetSession, TargetMulti):
        cls.kind = a.target
        cls.extra_state = getattr(a, "state", "")
        KIND[0] = a.target
        cls.electron_app = a.electron_app


def cmd_arrangement(a: argparse.Namespace) -> int:
    _common(a)
    arr.Session = TargetSession  # type: ignore[misc,assignment]
    return arr.cmd_run(a)


def cmd_policy(a: argparse.Namespace) -> int:
    _common(a)
    mm.MultiSession = TargetMulti  # type: ignore[misc,assignment]
    ui.lab_window = patched_lab_window  # type: ignore[assignment]
    a.subject, a.side = "driver", "right"
    return mm.cmd_run(a)


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("arrangement", "policy"):
        r = sub.add_parser(name)
        r.add_argument("--target", choices=["chrome", "electron", "dnd"], required=True)
        r.add_argument(
            "--electron-app", type=Path, default=Path.home() / "mm/electron/Electron.app"
        )
        r.add_argument("--n", type=int, default=10)
        r.add_argument("--k0", type=int, default=0)
        r.add_argument("--build-dir", type=Path, required=True)
        r.add_argument("--out", type=Path, required=True)
        r.add_argument("--driver-cmd", default=os.environ.get("CDB_CTL_DRIVER", "cua-driver"))
        if name == "arrangement":
            r.add_argument("--arrangement", default="A2-d2-right", choices=list(arr.ARRANGEMENTS))
            r.add_argument("--actions", default="click_token,click_pixel,type_text,bring_to_front")
            r.add_argument("--modes", default="default,foreground")
            r.add_argument("--variant", choices=["drag", "typing", "idle"], default="drag")
            r.add_argument("--resume", action="store_true")
            r.add_argument(
                "--state", choices=["", "min", "hide", "fullscreen", "otherspace"], default=""
            )
        else:
            r.add_argument("--agent", choices=mm.AGENTS, default="token")
            r.add_argument("--variant", choices=["drag", "typing"], default="drag")
    a = ap.parse_args()
    return cmd_arrangement(a) if a.cmd == "arrangement" else cmd_policy(a)


if __name__ == "__main__":
    raise SystemExit(main())
