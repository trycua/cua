#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""controls_typing.py: extra typing cells for controls_targets.py (chrome / electron), full call log.
usage: same as controls_targets.py; set CDB_FULLLOG=/path.jsonl to record every driver call with its full structured result."""

import json
import os
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import controls_targets as ct  # noqa
import controls_arrangements as arr  # noqa
import controls_ui as ui  # noqa

LOG = os.environ.get("CDB_FULLLOG")
_orig = ui.Driver.call


def logged(self, tool, args):
    t0 = time.time()
    err, parsed = _orig(self, tool, args)
    if LOG:
        a = {k: v for k, v in args.items() if k != "element_token"}
        with open(LOG, "a") as f:
            f.write(
                json.dumps(
                    {
                        "t": t0,
                        "dt": round(time.time() - t0, 3),
                        "tool": tool,
                        "args": a,
                        "err": err,
                        "res": (
                            None
                            if tool in ("get_window_state", "list_windows")
                            else parsed
                            if not isinstance(parsed, str)
                            else parsed[:1500]
                        ),
                    }
                )
                + "\n"
            )
    return err, parsed


ui.Driver.call = logged


def txt(c, p="t"):
    return f"{p}{c.k}{'x' if p == 't' else 'y'}"


def end(key, p="t"):
    return lambda b, a, c: str(a.get(key, "")).endswith(txt(c, p)) and a.get(key) != b.get(key)


def a_pixel(c):
    x, y = c.px("Customer name")
    return c.call(
        "type_text",
        {"pid": c.win["pid"], "window_id": c.win["window_id"], "x": x, "y": y, "text": txt(c)},
    )


def a_notes(c):
    c.call("click", {"element_token": c.tok("Notes")})
    return c.call(
        "type_text", {"pid": c.win["pid"], "element_token": c.tok("Notes"), "text": txt(c)}
    )


def a_rich(c):
    c.call("click", {"element_token": c.tok("Rich")})
    return c.call(
        "type_text", {"pid": c.win["pid"], "element_token": c.tok("Rich"), "text": txt(c)}
    )


def a_sv_rich(c):
    return c.call("set_value", {"element_token": c.tok("Rich"), "value": txt(c, "v")}, fg_ok=False)


def a_sv_notes(c):
    return c.call("set_value", {"element_token": c.tok("Notes"), "value": txt(c, "v")}, fg_ok=False)


def a_keys(c):
    c.call("click", {"element_token": c.tok("Customer name")})
    last = (False, None)
    for ch in txt(c):
        last = c.call(
            "press_key",
            {
                "pid": c.win["pid"],
                "window_id": c.win["window_id"],
                "element_token": c.tok("Customer name"),
                "key": ch,
            },
        )
        if last[0]:
            break
    return last


def a_paste(c):
    c.drv.call("clipboard_write", {"text": txt(c)})
    c.call("click", {"element_token": c.tok("Customer name")})
    return c.call(
        "press_key",
        {"pid": c.win["pid"], "window_id": c.win["window_id"], "key": "v", "modifiers": ["cmd"]},
    )


def a_focused(c):
    # no element: type into the pid's focused element (after a token click)
    c.call("click", {"element_token": c.tok("Customer name")})
    return c.call(
        "type_text", {"pid": c.win["pid"], "window_id": c.win["window_id"], "text": txt(c)}
    )


_snap0 = arr.snap
EDITABLE = {"AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"}


def snap_pref_editable(drv, win):
    """The page's label text and its input share a name; the original bench kept the first (the static text). Keep the editable one."""
    _, st = drv.call(
        "get_window_state",
        {"pid": win["pid"], "window_id": win["window_id"], "tree_format": "elements"},
    )
    els = {}
    if isinstance(st, dict) and st.get("screenshot_width") and win["bounds"]["width"]:
        els["__shot__"] = {
            "ratio": st["screenshot_width"] / win["bounds"]["width"],
            "driver_scale": st.get("screenshot_scale"),
        }
    for e in (st.get("elements") or []) if isinstance(st, dict) else []:
        label = e.get("label") or e.get("description")
        if label and e.get("frame"):
            if label not in els or (
                e.get("role") in EDITABLE and els[label].get("role") not in EDITABLE
            ):
                els[label] = e
    return els


if os.environ.get("CDB_FIX_SNAP", "1") == "1":
    arr.snap = snap_pref_editable

WLOG = os.environ.get("CDB_WITNESS")
LONG = 'Hi, I\'m Dr. Q-Bert: 50% off! (a+b)*c = d/e; {x:[1,2]} <tag> "q" @me #1 $9.99 ~z^&|\\ _end'
NONASCII = "caf\u00e9 \u00f1 \u65e5\u672c\u8a9e \u20ac5 \U0001f600"


def exact(key, text_of):
    """What this call added to the field is exactly the text sent (fields accumulate across trials, so compare the delta)."""

    def w(b, a, c):
        want = text_of(c)
        got = str(a.get(key, ""))
        was = str(b.get(key, ""))
        delta = got[len(was) :] if got.startswith(was) else got
        if WLOG:
            with open(WLOG, "a") as f:
                f.write(
                    json.dumps(
                        {"k": c.k, "mode": c.mode, "key": key, "want": want, "delta": delta},
                        ensure_ascii=False,
                    )
                    + "\n"
                )
        return delta == want

    return w


def a_comment(c):
    c.call("click", {"element_token": c.tok("Comment")})
    return c.call(
        "type_text", {"pid": c.win["pid"], "element_token": c.tok("Comment"), "text": f"c{c.k}x"}
    )


def a_comment_px(c):
    x, y = c.px("Comment")
    return c.call(
        "type_text",
        {"pid": c.win["pid"], "window_id": c.win["window_id"], "x": x, "y": y, "text": f"c{c.k}x"},
    )


def a_url(c):
    c.call("click", {"element_token": c.tok("Address and search bar")})
    return c.call(
        "type_text",
        {
            "pid": c.win["pid"],
            "element_token": c.tok("Address and search bar"),
            "text": f"127.0.0.1:8765/hit/u{c.k}x\n",
        },
    )


def a_long(c):
    c.call("click", {"element_token": c.tok("Customer name")})
    return c.call(
        "type_text",
        {"pid": c.win["pid"], "element_token": c.tok("Customer name"), "text": f"{c.k}:" + LONG},
    )


def a_long_px(c):
    x, y = c.px("Customer name")
    return c.call(
        "type_text",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "x": x,
            "y": y,
            "text": f"{c.k}:" + LONG,
        },
    )


def a_nonascii(c):
    x, y = c.px("Customer name")
    return c.call(
        "type_text",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "x": x,
            "y": y,
            "text": f"n{c.k} " + NONASCII,
        },
    )


def a_mixed(c):
    x, y = c.px("Customer name")
    return c.call(
        "type_text",
        {
            "pid": c.win["pid"],
            "window_id": c.win["window_id"],
            "x": x,
            "y": y,
            "text": f"m{c.k} ok " + NONASCII + " end",
        },
    )


A = arr.ACTIONS
A["tt_pixel"] = (a_pixel, end("customer_name"), True)
A["tt_notes"] = (
    a_notes,
    lambda b, a, c: (
        txt(c) in str(a.get("notes_extra", "")) and a.get("notes_extra") != b.get("notes_extra")
    ),
    True,
)
A["tt_rich"] = (a_rich, end("rich"), True)
A["sv_rich"] = (a_sv_rich, end("rich", "v"), False)
A["sv_notes"] = (a_sv_notes, end("notes_extra", "v"), False)
A["pk_keys"] = (a_keys, end("customer_name"), True)
A["paste"] = (a_paste, end("customer_name"), True)
A["tt_focused"] = (a_focused, end("customer_name"), True)
A["tt_comment"] = (a_comment, exact("comment", lambda c: f"c{c.k}x"), True)
A["tt_comment_px"] = (a_comment_px, exact("comment", lambda c: f"c{c.k}x"), True)
A["tt_url"] = (
    a_url,
    lambda b, a, c: a.get("nav") == f"u{c.k}x" and a.get("nav") != b.get("nav"),
    True,
)
A["tt_long"] = (a_long, exact("customer_name", lambda c: f"{c.k}:" + LONG), True)
A["tt_long_px"] = (a_long_px, exact("customer_name", lambda c: f"{c.k}:" + LONG), True)
A["tt_nonascii"] = (a_nonascii, exact("customer_name", lambda c: f"n{c.k} " + NONASCII), True)
A["tt_mixed"] = (a_mixed, exact("customer_name", lambda c: f"m{c.k} ok " + NONASCII + " end"), True)
A["click_then_type"] = (ct.a_click_then_type, end("customer_name"), True)

if __name__ == "__main__":
    sys.exit(ct.main())
