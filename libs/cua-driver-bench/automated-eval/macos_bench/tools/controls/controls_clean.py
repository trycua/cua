# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""C-clean: IR-01 through the cua-driver CLI, background only: element tokens, no pixels, no foreground delivery.
Every call carries one session id so snapshot tokens stay valid between CLI invocations."""

import re
import time
from pathlib import Path

STEP = [0]
DUMP = Path("/tmp")


def vals(prompt):
    out = {}
    for key, label in (
        ("name", "Full name"),
        ("email", "Work email"),
        ("team", "Team"),
        ("seats", "Seats"),
    ):
        out[key] = re.search(rf"- {label}: (.+)", prompt).group(1).strip()
    return out


def window(drv, app="BenchLab"):
    w = drv.call("list_windows", {"on_screen_only": True})
    return [x for x in w["windows"] if x["app_name"] == app][0]


def read(drv, win):
    st = drv.call("get_window_state", {"pid": win["pid"], "window_id": win["window_id"]})
    STEP[0] += 1
    (DUMP / f"ctl_tree_{STEP[0]}.txt").write_text(
        st["tree_markdown"] if isinstance(st, dict) else str(st)
    )
    return st


def find(st, role, name=None):
    for line in st["tree_markdown"].splitlines():
        m = re.search(r"\[(\d+)\] (AX\w+)(?: \"([^\"]*)\")?(?: = \"([^\"]*)\")?", line)
        if not m or m.group(2) != role:
            continue
        # A driver with tree_escaping prints (description "text"), others (text).
        paren = re.search(r"\((?:description \")?([^)\"]*)\"?\)\s*(\[|$)", line)
        label = " ".join(x for x in (m.group(3), m.group(4), paren.group(1) if paren else "") if x)
        if name is not None and not re.search(name, label, re.I):
            continue
        return f"{st['snapshot_id']}:{m.group(1)}"
    raise LookupError(f"no {role} {name!r} in tree")


def press(drv, st, role, name):
    drv.call("click", {"element_token": find(st, role, name)})
    time.sleep(1.0)


def run_clean(prompt, drv, log):
    v = vals(prompt)
    win = window(drv)
    st = read(drv, win)
    for label, key in (("Full name", "name"), ("Work email", "email")):
        drv.call("set_value", {"element_token": find(st, "AXTextField", label), "value": v[key]})
    press(drv, st, "AXButton", "Next")
    st = read(drv, win)
    press(drv, st, "AXButton", "Don.t Allow")
    st = read(drv, win)
    drv.call("set_value", {"element_token": find(st, "AXPopUpButton", "Team"), "value": v["team"]})
    drv.call("set_value", {"element_token": find(st, "AXTextField", "Seats"), "value": v["seats"]})
    press(drv, st, "AXButton", "^Submit")
    read(drv, win)
