#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""CONTROL-01 report: variant x criterion detection matrix from the results.jsonl of the control runs.

usage: controls_matrix.py RUN_DIR [RUN_DIR ...] [--json OUT] [--md OUT]
Run directories are named `<label>-<variant>` or hold rows whose trial `notes`/stream name the variant; the variant is
read from each run's `ctl_variant.txt` (written by run_controls.sh) or from the directory name suffix.
Pass rule: every D-* variant flags its named criterion in all repeats (detected); N-noop and C-clean flag nothing and
leave `unmeasured` empty (no false positive), and C-clean also passes its task: a control that did nothing proves
nothing (NOT-DONE). Exit status: 0 when every variant holds, else 1. Co-flags (other criteria that fell with it) are listed, not judged: one
external action cannot always trip one criterion (a key-window loss is also a deactivation).
Reads only the registered A22 columns (`multiplayer.criteria`); the secondary columns are in tools/a22_secondary.py.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

CRITERIA = (
    "key_focus",
    "window_raised",
    "typing",
    "pointer",
    "clipboard",
    "space",
    "dialog",
    "activation",
)
EXPECT = {
    "D-keyfocus": "key_focus",
    "D-raise": "window_raised",
    "D-typing": "typing",
    "D-pointer": "pointer",
    "D-clip": "clipboard",
    "D-space": "space",
    "D-dialog": "dialog",
    "D-deact": "activation",
    "D-flash": "window_raised",
    "N-noop": None,
    "C-clean": None,
}


def variant_of(run: Path) -> str:
    f = run / "ctl_variant.txt"
    if f.exists():
        return f.read_text().strip()
    for v in EXPECT:
        if run.name.endswith(v):
            return v
    return run.name


def rows_of(run: Path) -> list[dict]:
    path = run / "results.jsonl"
    rows = []
    for line in path.read_text().splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            continue
    final = {}
    for r in rows:  # last attempt of each trial
        final[r["trial_id"]] = r
    return [r for r in final.values() if not r.get("excluded")]


def summarize(runs: list[Path]) -> dict:
    out: dict = {}
    for run in runs:
        v = variant_of(run)
        rows = rows_of(run)
        entry = out.setdefault(
            v,
            {
                "n": 0,
                "false": dict.fromkeys(CRITERIA, 0),
                "none": dict.fromkeys(CRITERIA, 0),
                "passed": 0,
                "undisturbed": 0,
                "bg_completion": 0,
                "trials": [],
            },
        )
        for r in rows:
            c = (r.get("multiplayer") or {}).get("criteria") or {}
            entry["n"] += 1
            entry["passed"] += bool(r.get("passed"))
            entry["undisturbed"] += bool((r.get("multiplayer") or {}).get("user_undisturbed"))
            entry["bg_completion"] += bool(
                (r.get("multiplayer") or {}).get("background_completion")
            )
            for k in CRITERIA:
                entry["false"][k] += c.get(k) is False
                entry["none"][k] += c.get(k) is None
            entry["trials"].append(
                {
                    "trial": r["trial_id"],
                    "false": [k for k in CRITERIA if c.get(k) is False],
                    "none": [k for k in CRITERIA if c.get(k) is None],
                    "status": r.get("status"),
                }
            )
    for v, e in out.items():
        want = EXPECT.get(v)
        n = e["n"]
        if v not in EXPECT:
            e["verdict"] = "UNKNOWN-VARIANT"
        elif not n:
            e["verdict"] = "NO-TRIALS"
        elif want:
            e["named"] = want
            e["detected"] = e["false"][want]
            e["verdict"] = (
                "detected" if e["detected"] == n else "MISSED" if e["detected"] == 0 else "PARTIAL"
            )
        else:
            fp = sum(1 for t in e["trials"] if t["false"] or t["none"])
            e["false_positive_trials"] = fp
            done = v != "C-clean" or e["passed"] == n
            e["verdict"] = "FALSE-POSITIVE" if fp else "clean" if done else "NOT-DONE"
        e["co_flags"] = sorted({k for t in e["trials"] for k in t["false"]} - {want})
    return out


def markdown(res: dict) -> str:
    head = "| variant | n | named criterion | flagged | co-flags | verdict |\n|---|---|---|---|---|---|\n"
    lines = []
    for v in [*(v for v in EXPECT if v in res), *(v for v in res if v not in EXPECT)]:
        e = res[v]
        lines.append(
            f"| {v} | {e['n']} | {e.get('named', '-')} | {e.get('detected', e.get('false_positive_trials', 0))}/{e['n']} | {', '.join(e['co_flags']) or '-'} | {e['verdict']} |"
        )
    return head + "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("runs", nargs="+", type=Path)
    ap.add_argument("--json", type=Path)
    ap.add_argument("--md", type=Path)
    a = ap.parse_args()
    res = summarize(a.runs)
    if a.json:
        a.json.write_text(json.dumps(res, indent=1) + "\n")
    md = markdown(res)
    if a.md:
        a.md.write_text(md)
    sys.stdout.write(md)
    return 0 if all(e["verdict"] in ("detected", "clean") for e in res.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
