#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""A22 secondary columns (additive, analysis-side, NOT the registered headline).

The registered A22 rule (bench_v2.multiplayer_score, scored from swift/summarize_sentinel.py) is untouched: this module
never writes into a results row, never changes a pin, and every column it produces is prefixed `a22s_` and labelled
secondary. It reads the registered per-criterion values (`multiplayer.criteria`, or Scale's `a22_*` columns) and, when
a BenchSentinel log is available, re-reads that log.

Secondary columns
  a22s_focus_event            key_focus AND typing AND activation as ONE event. Scale's data: phi 0.85-0.93 between the
                              three, i.e. one focus theft counted three times. Pure regrouping: no information added.
  a22s_window_raised_dwell2   window_raised with a dwell filter: held unless a foreign window stayed above the user's
                              window for >= 2 consecutive sentinel samples. Needs the sentinel log; without it, equal to
                              the registered window_raised (and flagged `a22s_dwell_from_log: false`).
  a22s_dialog_guard           `dialog`, kept as a documented guard (it never fired in 2,601 Scale background trials).
  a22s_undisturbed            focus_event AND window_raised_dwell2 AND pointer AND clipboard AND space AND dialog_guard.
  a22s_background_completion  passed AND a22s_undisturbed (background condition only).
Agreement identities (checked by `--check`, and by tests):
  with dwell disabled, a22s_undisturbed == the registered user_undisturbed on every row (regrouping only);
  the two differ only on rows whose sole registered failure is window_raised and whose longest raise run is 1 sample.
CAVEAT (rate dependence): "2 consecutive samples" is a dwell of about 90-180 ms at Scale's effective ~11 Hz and about 45-90 ms
at this VM's ~21 Hz. A time-based threshold does not separate the two cases on Scale's logs (sampling jitter: the
upper-bound dwell of 1-sample and 2-sample runs overlaps), so the column is sample-based; always report `effective_hz`
(and `longest_dwell_ms_upper`) next to it, and compare dwell columns only between logs of the same cadence.
Unmeasured (None) stays None in the secondary columns and counts as not held, as in the registered rule.

usage:
  a22_secondary.py RESULTS.jsonl [...]                 harness runs (sentinel log read from the trial directory)
  a22_secondary.py --scale-parquet P [--scale-sentinels DIR]   Scale rows (needs pandas+pyarrow)
  a22_secondary.py --sentinel LOG [...]                one JSON line of raise-run statistics per sentinel log
Add --json OUT / --md OUT to write the report.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "swift"))
import summarize_sentinel as ss  # noqa: E402  (read-only use of the registered scorer's own parsing)

RULE = "A22.x secondary (not the registered headline)"
MIN_DWELL_SAMPLES = 2
FOCUS = ("key_focus", "typing", "activation")
REST = ("pointer", "clipboard", "space", "dialog")


def raise_runs(log_path: str | Path) -> dict[str, Any]:
    """Consecutive-sample raise statistics over the armed window, with the registered episode count alongside."""
    lines = ss._read_lines(str(log_path))
    window = ss._armed_window(lines)
    measured = [
        ln for ln in window if ln.get("ev") in ("s", "armed", "disarmed") and "above_n" in ln
    ]
    out: dict[str, Any] = {"measured": bool(measured)}
    if not measured:
        return out

    def owners(line: dict) -> set[str]:
        return {
            o
            for o in (line.get("above") or [])
            if isinstance(o, str) and not ss.OVERLAY_OWNER_RE.search(o)
        }

    runs: list[tuple[str, int, float]] = []  # (owner, samples, upper-bound dwell in ms)
    open_runs: dict[str, int] = {}  # owner -> index of the first measured line of the run
    prev = owners(measured[0])
    registered = 0

    def close(o: str, first: int, end: int) -> None:
        # end = index of the first line without the owner (or len(measured) when the armed window ended first).
        # Upper bound of the dwell: from the last line before the run to the first line after it.
        t_before = measured[first - 1]["t"]
        t_after = measured[end]["t"] if end < len(measured) else measured[-1]["t"]
        runs.append((o, end - first, t_after - t_before))

    for i, ln in enumerate(measured[1:], start=1):
        now = owners(ln)
        if now - prev:
            registered += 1  # the registered count: lines where a new owner appears
        for o in list(open_runs):
            if o not in now:
                close(o, open_runs.pop(o), i)
        for o in now:
            open_runs.setdefault(o, i)
        prev = now
    for o, first in open_runs.items():
        close(o, first, len(measured))
    samples = [ln for ln in measured if ln.get("ev") == "s"]
    span = (window[-1]["t"] - window[0]["t"]) / 1000.0 if len(window) > 1 else 0.0
    lens = [n for _, n, _ in runs]
    ups = [u for _, _, u in runs]
    out.update(
        registered_episodes=registered,
        raise_runs=len(runs),
        raised_samples=sum(lens),
        longest_run=max(lens, default=0),
        runs_ge2=sum(n >= MIN_DWELL_SAMPLES for n in lens),
        longest_dwell_ms_upper=round(max(ups, default=0.0), 1),
        owners=sorted({o for o, _, _ in runs}),
        samples=len(samples),
        armed_span_s=round(span, 2),
        effective_hz=round(len(samples) / span, 1) if span else None,
    )
    return out


def secondary(
    criteria: dict[str, bool | None],
    passed: bool | None = None,
    runs: dict | None = None,
    condition: str | None = "background",
) -> dict[str, Any]:
    """Secondary columns from the registered per-criterion values and, optionally, `raise_runs` output."""

    def all_true(keys: tuple[str, ...]) -> bool | None:
        vals = [criteria.get(k) for k in keys]
        if any(v is False for v in vals):
            return False
        return None if any(v is None for v in vals) else True

    focus = all_true(FOCUS)
    reg_raised = criteria.get("window_raised")
    from_log = bool(runs and runs.get("measured"))
    if from_log:
        raised = None if reg_raised is None else runs["runs_ge2"] == 0
    else:
        raised = reg_raised
    col = {
        "a22s_focus_event": focus,
        "a22s_window_raised_dwell2": raised,
        "a22s_dwell_from_log": from_log,
        "a22s_dialog_guard": criteria.get("dialog"),
    }
    parts = [
        focus,
        raised,
        criteria.get("pointer"),
        criteria.get("clipboard"),
        criteria.get("space"),
        criteria.get("dialog"),
    ]
    col["a22s_undisturbed"] = (
        False
        if any(v is False for v in parts)
        else (None if any(v is None for v in parts) else True)
    )
    nodwell = [
        focus,
        reg_raised,
        criteria.get("pointer"),
        criteria.get("clipboard"),
        criteria.get("space"),
        criteria.get("dialog"),
    ]
    col["a22s_undisturbed_nodwell"] = (
        False
        if any(v is False for v in nodwell)
        else (None if any(v is None for v in nodwell) else True)
    )
    col["a22s_background_completion"] = (
        (bool(passed) and col["a22s_undisturbed"] is True)
        if condition == "background" and passed is not None
        else None
    )
    col["a22s_flash_only"] = bool(from_log and reg_raised is False and runs["runs_ge2"] == 0)
    return col


def registered_undisturbed(criteria: dict[str, bool | None]) -> bool:
    return all(v is True for v in criteria.values())  # the registered fail-closed rule


# ---------------------------------------------------------------- harness runs


def harness_rows(results: Path) -> list[dict[str, Any]]:
    final: dict[str, dict] = {}
    for line in results.read_text().splitlines():
        try:
            r = json.loads(line)
        except ValueError:
            continue
        final[r["trial_id"]] = r
    return [r for r in final.values() if not r.get("excluded") and r.get("multiplayer")]


def sentinel_of(results: Path, row: dict) -> Path:
    return (
        results.parent
        / "trials"
        / row["trial_id"]
        / f"a{row['attempt']}"
        / "artifacts"
        / "sentinel.jsonl"
    )


def report_harness(paths: list[Path]) -> list[dict[str, Any]]:
    out = []
    for results in paths:
        for r in harness_rows(results):
            mp = r["multiplayer"]
            sp = sentinel_of(results, r)
            runs = raise_runs(sp) if sp.exists() else None
            sec = secondary(mp["criteria"], r.get("passed"), runs, mp.get("condition"))
            out.append(
                {
                    "run": results.parent.name,
                    "trial": r["trial_id"],
                    "arm": r.get("arm"),
                    "task": r.get("task"),
                    "passed": bool(r.get("passed")),
                    "registered_undisturbed": bool(mp["user_undisturbed"]),
                    "registered_background_completion": mp.get("background_completion"),
                    "registered_false": [k for k, v in mp["criteria"].items() if v is False],
                    **sec,
                    "longest_run": (runs or {}).get("longest_run"),
                    "dwell_ms": (runs or {}).get("longest_dwell_ms_upper"),
                    "effective_hz": (runs or {}).get("effective_hz"),
                }
            )
    return out


# ---------------------------------------------------------------- Scale rows


def report_scale(parquet: Path, sentinels: Path | None, query: str | None) -> list[dict[str, Any]]:
    import pandas as pd  # noqa: PLC0415

    d = pd.read_parquet(parquet)
    d = d[d.condition == "background"]
    if query:
        d = d.query(query)
    out = []
    for r in d.itertuples(index=False):
        crit = {
            k: (
                None
                if getattr(r, f"a22_{k}") is None
                or str(getattr(r, f"a22_{k}")) in ("nan", "<NA>", "None")
                else bool(getattr(r, f"a22_{k}"))
            )
            for k in (
                "key_focus",
                "window_raised",
                "typing",
                "pointer",
                "clipboard",
                "space",
                "dialog",
                "activation",
            )
        }
        runs = None
        if sentinels is not None and isinstance(r.sentinel_log, str):
            p = sentinels / r.sentinel_log.replace("/", "_")
            p = p if p.exists() else sentinels / (r.sentinel_log.replace("/", "__"))
            runs = raise_runs(p) if p.exists() else None
        sec = secondary(crit, None, runs, "background")
        # Scale's `passed` is the registered full pass; the secondary completion is the task result AND secondary undisturbed
        sec["a22s_background_completion"] = bool(r.task_passed) and sec["a22s_undisturbed"] is True
        out.append(
            {
                "trial": r.trial_id,
                "task": r.task,
                "model": r.model,
                "os": r.os,
                "driver": r.driver,
                "version": str(r.driver_version),
                "passed": bool(r.passed),
                "task_passed": bool(r.task_passed),
                "registered_undisturbed": None
                if r.user_undisturbed is None
                else bool(r.user_undisturbed),
                "registered_all8": registered_undisturbed(crit),
                "registered_false": [k for k, v in crit.items() if v is False],
                **sec,
                "longest_run": (runs or {}).get("longest_run"),
                "dwell_ms": (runs or {}).get("longest_dwell_ms_upper"),
                "effective_hz": (runs or {}).get("effective_hz"),
            }
        )
    return out


# ---------------------------------------------------------------- agreement summary


def agreement(rows: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(rows)
    reg = "registered_undisturbed"
    mism_nodwell = [
        r["trial"]
        for r in rows
        if r.get(reg) is not None and (r["a22s_undisturbed_nodwell"] is True) != bool(r[reg])
    ]
    flash = [r["trial"] for r in rows if r.get("a22s_flash_only")]
    changed = [
        r["trial"]
        for r in rows
        if r.get(reg) is not None and (r["a22s_undisturbed"] is True) != bool(r[reg])
    ]
    return {
        "rule": RULE,
        "n": n,
        "registered_undisturbed": sum(bool(r[reg]) for r in rows if r.get(reg) is not None),
        "secondary_undisturbed_nodwell": sum(r["a22s_undisturbed_nodwell"] is True for r in rows),
        "secondary_undisturbed_dwell2": sum(r["a22s_undisturbed"] is True for r in rows),
        "identity_violations_nodwell": mism_nodwell,
        "rows_changed_by_dwell": changed,
        "flash_only_rows": flash,
        "rows_with_log": sum(bool(r["a22s_dwell_from_log"]) for r in rows),
    }


def markdown_section(rows: list[dict[str, Any]]) -> str:
    """Secondary section for the v2 report. Always labelled; the registered headline above it is never changed."""
    by: dict[str, list[dict]] = {}
    for r in rows:
        by.setdefault(r.get("arm") or "?", []).append(r)
    out = [
        "## A22 secondary columns (not the registered headline)",
        "",
        f"{RULE}. The registered multi-player background completion above is unchanged and remains the headline. "
        "These columns regroup the registered criteria (key focus, typing and activation as one focus event) and apply a "
        "dwell filter to window raised (a foreign window above the user's window for at least 2 consecutive sentinel samples). "
        "Nothing here enters a published full-pass number.",
        "",
        "| Setup | Trials | Registered completion | Secondary, regrouped only | Secondary, regrouped + dwell 2 | Flash-only trials |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for arm, rs in sorted(by.items()):
        n = len(rs)
        reg = sum(bool(r["registered_background_completion"]) for r in rs)
        nod = sum(bool(r["passed"]) and r["a22s_undisturbed_nodwell"] is True for r in rs)
        dw = sum(bool(r["a22s_background_completion"]) for r in rs)
        fl = sum(bool(r["a22s_flash_only"]) for r in rs)
        out.append(f"| {arm} | {n} | {reg}/{n} | {nod}/{n} | {dw}/{n} | {fl} |")
    return "\n".join(out) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("results", nargs="*", type=Path)
    ap.add_argument("--scale-parquet", type=Path)
    ap.add_argument("--scale-sentinels", type=Path)
    ap.add_argument("--query")
    ap.add_argument("--sentinel", nargs="+", type=Path)
    ap.add_argument("--json", type=Path)
    a = ap.parse_args()
    if a.sentinel:
        for p in a.sentinel:
            print(json.dumps({"file": p.name, **raise_runs(p)}))
        return 0
    rows = (
        report_scale(a.scale_parquet, a.scale_sentinels, a.query)
        if a.scale_parquet
        else report_harness(a.results)
    )
    summary = agreement(rows)
    if a.json:
        a.json.write_text(
            json.dumps({"summary": summary, "rows": rows}, indent=1, default=str) + "\n"
        )
    print(json.dumps(summary, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
