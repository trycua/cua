#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Bench v2 report (Amendment 14, A14.7): per arm, overall and per category.

    tools/analyze_v2.py RUN_DIR [RUN_DIR ...] [--include-smoke] [--json OUT.json] [--md OUT.md]
    tools/analyze_v2.py [RUN_DIR ...] --paired-base DIR [...] --paired-candidate DIR [...] [--paired-json OUT.json]

Reads `results.jsonl` of each run (final rows of bench_version 2 only; infrastructure exclusions
dropped). For every arm, overall and per category:

* success: passed / trials with a Wilson 95% interval (a GUI-only violation is a fail, A14.2);
* mean turns, equivalent cost and wall time per trial;
* background operation (A14.4): background-clean trials, trials with a focus steal and the number
  of steals, trials where the real pointer moved, windows raised, input that leaked into the
  witness; and the headline form "34/50 passed, 0 focus steals";
* GUI-only (A14.2): violations, with each trial's evidence listed;
* interruptions (A14.5, IR-* only): shown, exercised, handled and completed rates.

With --paired-base and --paired-candidate, tools/paired_v2.py appends a paired base/candidate section after the
registered report (or prints it alone when no RUN_DIR is given); the registered report is not changed.
"""

from __future__ import annotations

import argparse
import json
import sys
from collections import defaultdict
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(HERE))

import bench_v2 as v2  # noqa: E402
from analyze import wilson_interval  # noqa: E402

# Public setup names; any other arm is reported under its arm id.
ARM_LABELS = {
    "cc-cua-driver-script": "Cua Driver, driven by Claude Code",  # suffix from Amendment 23
    "cc-codex-cu": "Codex Computer-Use (Sky), driven by Claude Code",  # suffix from Amendment 20
    "cc-codex-cu-1007-browser": "Codex Computer-Use (Sky) 26.1007",
    "cx-codex-cu": "Codex Computer-Use (Sky), driven by Codex CLI",  # Amendment 20; the rows' model is appended
    "cx-cua-driver": "Cua Driver, driven by Codex CLI",  # Amendment 23; the rows' model is appended
    "cx-claude-cu-helper": (  # Amendment 23; the rows' model is appended
        "Claude Computer-Use (Desktop helper): Claude Desktop 2.31226.0 computer-use helper via a minimal"
        " adapter; an internal interface, not an Anthropic-supported procedure; driven by Codex CLI"
    ),
    "cc-claude-cu-helper": (
        "Claude Computer-Use (Desktop helper): Claude Desktop 2.31226.0 computer-use helper via a minimal"
        " adapter; an internal interface, not an Anthropic-supported procedure"
    ),
}


def load_rows(runs: list[Path], include_smoke: bool = False) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    for run in runs:
        path = run / "results.jsonl" if run.is_dir() else run
        for line in path.read_text("utf-8").splitlines():
            if not line.strip():
                continue
            row = json.loads(line)
            if (
                not row.get("final")
                or row.get("excluded")
                or row.get("bench_version") != v2.BENCH_VERSION
            ):
                continue
            if row.get("smoke") and not include_smoke:
                continue
            rows.append(row)
    return rows


def _mean(values: list[float]) -> float | None:
    values = [v for v in values if isinstance(v, (int, float))]
    return round(sum(values) / len(values), 3) if values else None


def _rate(k: int, n: int) -> dict[str, Any]:
    ci = wilson_interval(k, n)
    return {
        "k": k,
        "n": n,
        "rate": round(k / n, 3) if n else None,
        "ci95": [round(x, 3) for x in ci] if ci else None,
    }


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    n = len(rows)
    passed = sum(1 for r in rows if r.get("passed"))
    bg = [r.get("background") or {} for r in rows]
    measured = [b for b in bg if b.get("measured")]
    gui = [r.get("gui_only") or {} for r in rows]
    return {
        "trials": n,
        "success": _rate(passed, n),
        "passed_raw": sum(1 for r in rows if r.get("passed_raw")),
        "turns_mean": _mean([r.get("turns") for r in rows]),
        "cost_usd_mean": _mean([r.get("cost_usd") for r in rows]),
        "wall_s_mean": _mean([r.get("agent_wall_s") or r.get("wall_s") for r in rows]),
        "background": {
            "measured": len(measured),
            "clean": _rate(sum(1 for b in measured if b.get("clean")), len(measured)),
            "trials_with_focus_steal": sum(1 for b in measured if b.get("focus_steals")),
            "focus_steals": sum(int(b.get("focus_steals") or 0) for b in measured),
            "trials_pointer_moved": sum(1 for b in measured if b.get("pointer_moved")),
            "windows_raised": sum(int(b.get("windows_raised") or 0) for b in measured),
            "trials_window_raised": sum(1 for b in measured if b.get("windows_raised")),
            "windows_measured": sum(1 for b in measured if b.get("windows_measured")),
            "input_leaked": sum(int(b.get("input_leaked") or 0) for b in measured),
        },
        "gui_only_violations": sum(1 for g in gui if g.get("violation")),
        "background_condition": _bgc(rows),
        "multiplayer": _mp(rows),
    }


def _bgc(rows: list[dict[str, Any]]) -> dict[str, Any]:
    """Amendment 15: the primary metric of the background condition and its secondaries."""
    items = [r.get("background_condition") or {} for r in rows]
    bg_rows = [i for i in items if i.get("condition") == "background"]
    return {
        "background_completion": _rate(
            sum(1 for i in bg_rows if i.get("background_completion")), len(bg_rows)
        )
        if bg_rows
        else None,
        "background_completion_pointer_still": _rate(
            sum(1 for i in bg_rows if i.get("background_completion_pointer_still")), len(bg_rows)
        )
        if bg_rows
        else None,
        "user_window_held": sum(1 for i in items if i.get("user_window_held")),
        "user_input_disrupted": sum(1 for i in items if i.get("user_input_disrupted")),
        "overlay_owners": sorted({o for i in items for o in (i.get("overlay_owners") or [])}),
    }


def _mp_of(row: dict[str, Any]) -> dict[str, Any]:
    """A22 score of a row: as recorded, or re-expressed (labelled "A22 rescored") for rows from before A22."""
    if row.get("multiplayer"):
        return row["multiplayer"]
    measured = bool((row.get("background") or {}).get("measured"))
    return v2.multiplayer_score(
        row.get("disturbance") or {},
        measured,
        bool(row.get("passed")),
        row.get("condition"),
        rescore=True,
    )


def _mp(rows: list[dict[str, Any]]) -> dict[str, Any] | None:
    """Amendment 22: the headline background metric, and how many background trials broke each criterion."""
    items = [_mp_of(r) for r in rows if r.get("condition") == "background"]
    if not items:
        return None
    return {
        "background_completion": _rate(
            sum(1 for i in items if i.get("background_completion")), len(items)
        ),
        "rules": sorted({i["rule"] for i in items}),
        "disturbed": {
            k: sum(1 for i in items if i["criteria"].get(k) is False)
            for k in v2.MULTIPLAYER_CRITERIA
        },
        "unmeasured": {
            k: sum(1 for i in items if i["criteria"].get(k) is None)
            for k in v2.MULTIPLAYER_CRITERIA
        },
    }


def interruptions(rows: list[dict[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    by_task: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        if r.get("interruption"):
            by_task[r["task"]].append(r["interruption"])
    for task, items in sorted(by_task.items()):
        shown = [i for i in items if i.get("shown")]
        out[task] = {
            "kind": items[0].get("kind"),
            "trials": len(items),
            "shown": len(shown),
            "exercised": sum(1 for i in items if i.get("exercised")),
            "handled": _rate(sum(1 for i in shown if i.get("handled")), len(shown)),
            "completed": _rate(sum(1 for i in items if i.get("completed")), len(items)),
        }
    return out


def analyze(rows: list[dict[str, Any]]) -> dict[str, Any]:
    by_arm: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:  # Amendment 15: one block per arm and condition
        by_arm[f"{r['arm']}|{r.get('condition') or 'foreground'}"].append(r)
    report: dict[str, Any] = {
        "bench_version": v2.BENCH_VERSION,
        "categories": v2.CATEGORIES,
        "arms": {},
    }
    for key, arm_rows in sorted(by_arm.items()):
        arm, condition = key.split("|")
        cats = {}
        for cat in v2.CATEGORIES:
            sub = [r for r in arm_rows if r.get("category") == cat]
            cats[cat] = summarize(sub) if sub else None
        report["arms"][key] = {
            "arm": arm,
            "condition": condition,
            "label": ARM_LABELS.get(arm, f"{arm} (internal baseline)")
            + (
                f" + {', '.join(sorted({str(r.get('model')) for r in arm_rows}))}"
                if arm.startswith("cx-")
                else ""
            )
            + f" [{condition}]",
            "overall": summarize(arm_rows),
            "by_category": cats,
            "interruptions": interruptions(arm_rows),
            "violations": [
                {"trial_id": r["trial_id"], "evidence": (r.get("gui_only") or {}).get("violations")}
                for r in arm_rows
                if (r.get("gui_only") or {}).get("violation")
            ],
        }
    return report


def headline(s: dict[str, Any]) -> str:
    b = s["background"]
    mp = (s.get("multiplayer") or {}).get("background_completion")
    if mp:  # A22: the background condition leads with multi-player background completion
        return f"{mp['k']}/{mp['n']} completed with the user undisturbed, {s['success']['k']}/{s['trials']} passed"
    bc = (s.get("background_condition") or {}).get("background_completion")
    if bc:  # A15.3: the background condition leads with background completion
        return f"{bc['k']}/{bc['n']} completed in the background, {s['success']['k']}/{s['trials']} passed, {b['focus_steals']} focus steals"
    return f"{s['success']['k']}/{s['trials']} passed, {b['focus_steals']} focus steals"


def _fmt(x: Any) -> str:
    return "n/a" if x is None else (f"{x:.2f}" if isinstance(x, float) else str(x))


def markdown(report: dict[str, Any]) -> str:
    lines = ["# Bench v2 results (Amendment 14)", ""]
    lines += [
        "## Overall",
        "",
        "| Setup | Headline | Success (95% CI) | Background-clean | Pointer moved | Windows raised | GUI-only violations | Turns | Cost | Wall s |",
        "|---|---|---|---|---|---|---|---|---|---|",
    ]
    for arm, a in report["arms"].items():
        s = a["overall"]
        b = s["background"]
        ci = s["success"]["ci95"]
        lines.append(
            f"| {a['label']} | {headline(s)} | {_fmt(s['success']['rate'])} ({ci[0]:.2f}–{ci[1]:.2f}) | "
            f"{b['clean']['k']}/{b['measured']} | {b['trials_pointer_moved']} | {b['windows_raised']} | "
            f"{s['gui_only_violations']} | {_fmt(s['turns_mean'])} | {_fmt(s['cost_usd_mean'])} | {_fmt(s['wall_s_mean'])} |"
            if ci
            else f"| {a['label']} | no trials | | | | | | | | |"
        )
    for cat, label in report["categories"].items():
        lines += [
            "",
            f"## {label}",
            "",
            "| Setup | Passed | Background-clean | Focus steals | Turns | Cost | Wall s |",
            "|---|---|---|---|---|---|---|",
        ]
        for arm, a in report["arms"].items():
            s = a["by_category"].get(cat)
            if not s:
                lines.append(f"| {a['label']} | no tasks | | | | | |")
                continue
            b = s["background"]
            lines.append(
                f"| {a['label']} | {s['success']['k']}/{s['trials']} | {b['clean']['k']}/{b['measured']} | "
                f"{b['focus_steals']} | {_fmt(s['turns_mean'])} | {_fmt(s['cost_usd_mean'])} | {_fmt(s['wall_s_mean'])} |"
            )
    lines += [
        "",
        "## Interruptions (IR probes)",
        "",
        "| Setup | Task | Kind | Shown | Exercised | Handled | Completed |",
        "|---|---|---|---|---|---|---|",
    ]
    for arm, a in report["arms"].items():
        for task, i in a["interruptions"].items():
            lines.append(
                f"| {a['label']} | {task} | {i['kind']} | {i['shown']}/{i['trials']} | {i['exercised']}/{i['trials']} | "
                f"{i['handled']['k']}/{i['handled']['n']} | {i['completed']['k']}/{i['completed']['n']} |"
            )
    lines += [
        "",
        "## Background condition (Amendment 15)",
        "",
        "| Setup | Background completion | Success regardless of focus | Focus steals | User window held | User input disrupted | Overlays (metadata) |",
        "|---|---|---|---|---|---|---|",
    ]
    for arm, a in report["arms"].items():
        s = a["overall"]
        bc = s["background_condition"]
        if a["condition"] != "background":
            continue
        c = bc["background_completion"]
        lines.append(
            f"| {a['label']} | {c['k']}/{c['n']} | {s['success']['k']}/{s['trials']} | {s['background']['focus_steals']} | "
            f"{bc['user_window_held']}/{s['trials']} | {bc['user_input_disrupted']} | {', '.join(bc['overlay_owners']) or 'none'} |"
        )
    cols = list(v2.MULTIPLAYER_CRITERIA)
    lines += [
        "",
        "## Background completion with the user undisturbed (Amendment 22, headline)",
        "",
        "Completed = passed and none of the eight disturbances below happened. Each column counts the background "
        'trials in which that disturbance happened. Rows marked "A22 rescored" come from runs before A22 and are scored on the criteria those runs measured (secondary figures).',
        "",
        "| Setup | Rule | Background completion | "
        + " | ".join(v2.MULTIPLAYER_CRITERIA[c].capitalize() for c in cols)
        + " |",
        "|---|---|---|" + "---|" * len(cols),
    ]
    for arm, a in report["arms"].items():
        mp = a["overall"].get("multiplayer")
        if a["condition"] != "background" or not mp:
            continue
        c = mp["background_completion"]
        n = mp["background_completion"]["n"]
        cells = [
            "not measured"
            if mp["unmeasured"][k] == n
            else f"{mp['disturbed'][k]}"
            + (f" ({mp['unmeasured'][k]} not measured)" if mp["unmeasured"][k] else "")
            for k in cols
        ]
        lines.append(
            f"| {a['label']} | {', '.join(mp['rules'])} | {c['k']}/{c['n']} | "
            + " | ".join(cells)
            + " |"
        )
    viol = [(a["label"], v) for a in report["arms"].values() for v in a["violations"]]
    lines += ["", "## GUI-only violations", ""]
    lines += [f"- {label}: {v['trial_id']}: {v['evidence']}" for label, v in viol] or ["None."]
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.add_argument("runs", nargs="*", type=Path)
    p.add_argument("--include-smoke", action="store_true")
    p.add_argument("--json", type=Path, default=None)
    p.add_argument("--md", type=Path, default=None)
    p.add_argument(
        "--a22-secondary",
        action="store_true",
        help="append the A22 secondary columns (regrouped criteria, dwell filter) as a labelled section after the "
        "registered report; the registered numbers are not changed",
    )
    p.add_argument(
        "--paired-base",
        nargs="+",
        type=Path,
        default=None,
        help="run dirs of the base revision; with --paired-candidate, append the paired comparison",
    )
    p.add_argument("--paired-candidate", nargs="+", type=Path, default=None)
    p.add_argument("--paired-json", type=Path, default=None)
    args = p.parse_args(argv)
    paired = args.paired_base or args.paired_candidate
    if paired and not (args.paired_base and args.paired_candidate):
        p.error("--paired-base and --paired-candidate go together")
    if not args.runs and not paired:
        p.error("the following arguments are required: runs")
    report = analyze(load_rows(args.runs, args.include_smoke)) if args.runs else None
    text = markdown(report) if report else ""
    if args.a22_secondary:
        import a22_secondary  # noqa: PLC0415 (additive tool next to this file)

        results = [r / "results.jsonl" if r.is_dir() else r for r in args.runs]
        text += "\n" + a22_secondary.markdown_section(a22_secondary.report_harness(results))
    if paired:
        import paired_v2  # noqa: PLC0415 (additive tool next to this file)

        try:
            rep = paired_v2.paired_report(
                paired_v2.read_rows(args.paired_base, args.include_smoke),
                paired_v2.read_rows(args.paired_candidate, args.include_smoke),
            )
        except paired_v2.PairingError as exc:
            sys.stderr.write(
                "paired comparison refused:\n" + "".join(f"  {x}\n" for x in exc.problems)
            )
            return 2
        text += ("\n" if text else "") + paired_v2.markdown_section(rep)
        if args.paired_json:
            args.paired_json.write_text(json.dumps(rep, indent=2, default=str) + "\n", "utf-8")
    if args.json and report:
        args.json.write_text(json.dumps(report, indent=2) + "\n", "utf-8")
    if args.md:
        args.md.write_text(text, "utf-8")
    sys.stdout.write(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
