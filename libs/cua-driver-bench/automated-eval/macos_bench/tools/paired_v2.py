#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Bench v2 paired base/candidate report (additive, offline; not a registered result).

    tools/analyze_v2.py [RUN_DIR ...] --paired-base DIR [...] --paired-candidate DIR [...] [--paired-json OUT]

Reads the `results.jsonl` of two run sets, one per Cua Driver revision (`cua_driver_git_sha`), and pairs their final
bench v2 rows by (task, seed, platform, arm, condition, model, effort, max_turns, timeout_s, category). The arm is the
backend and runner, `condition` the mode, the next four the runner config, `category` the workflow family. The legacy
report, its graders, seeds and exclusions are not touched: this module only reads rows.

The pairing is refused (`PairingError`) when a key has a missing or unknown field, when one set holds two final rows
of one key, or when the revisions are incompatible (a set mixes revisions, a row has none, or both sets share one).
Keys present on one side only are listed as unmatched. A pair whose final row is missing or excluded on either side
is unmeasured, never a failure.

Correct is the existing condition-specific full pass (METHOD.md): `passed` in the foreground condition, the Amendment 22
background completion in the background condition. Over the measured pairs, per side:

* correct: full passes / measured trials;
* cost per correct: summed equivalent cost / full passes (undefined with no full pass; incomplete when a measured trial
  has no cost);
* correct per serial agent-wall-hour: full passes / (summed agent wall seconds / 3600), as if the trials ran one after
  another.

Paired deltas (candidate - base) carry a cluster-robust 95% interval, clustered once by workflow family and once by
seed. An interval needs two clusters; a family with one task carries no claim beyond that task.
"""

from __future__ import annotations

import json
import math
import sys
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

import bench_v2 as v2  # noqa: E402

KEY_FIELDS = (
    "task",
    "seed",
    "platform",
    "arm",
    "condition",
    "model",
    "effort",
    "max_turns",
    "timeout_s",
    "category",
)
REVISION_FIELD = "cua_driver_git_sha"
SIDES = ("base", "candidate")
NO_CLAIM = "singleton family: no generalization claim"

# Two-sided 97.5% Student t quantiles for 1..30 degrees of freedom; above 30 the normal 1.96.
_T975 = (
    12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228,
    2.201, 2.179, 2.160, 2.145, 2.131, 2.120, 2.110, 2.101, 2.093, 2.086,
    2.080, 2.074, 2.069, 2.064, 2.060, 2.056, 2.052, 2.048, 2.045, 2.042,
)  # fmt: skip


class PairingError(ValueError):
    def __init__(self, problems: list[str]) -> None:
        super().__init__("; ".join(problems))
        self.problems = problems


def read_rows(runs: list[Path], include_smoke: bool = False) -> list[dict[str, Any]]:
    """Every bench v2 attempt row of a run set (final or not), smoke rows only on request."""
    rows: list[dict[str, Any]] = []
    for run in runs:
        path = run / "results.jsonl" if run.is_dir() else run
        for line in path.read_text("utf-8").splitlines():
            if not line.strip():
                continue
            row = json.loads(line)
            if row.get("bench_version") != v2.BENCH_VERSION:
                continue
            if row.get("smoke") and not include_smoke:
                continue
            rows.append(row)
    return rows


def full_pass(row: dict[str, Any]) -> bool:
    """The condition-specific full pass the release tables use (analyze_v2's A22 score in the background)."""
    if (row.get("condition") or "foreground") == "background":
        import analyze_v2  # noqa: PLC0415 (shared scorer; analyze_v2 imports this module lazily)

        return bool(analyze_v2._mp_of(row).get("background_completion"))
    return bool(row.get("passed"))


def _key(row: dict[str, Any]) -> tuple[Any, ...]:
    return tuple(row.get(f) for f in KEY_FIELDS)


def _key_label(key: tuple[Any, ...]) -> str:
    return " ".join(f"{f}={v}" for f, v in zip(KEY_FIELDS, key))


def _unknown_fields(row: dict[str, Any]) -> list[str]:
    bad = [f for f in KEY_FIELDS if row.get(f) in (None, "")]
    if row.get("category") not in (None, "") and row["category"] not in v2.CATEGORIES:
        bad.append(f"category={row['category']}")
    if row.get("condition") not in (None, "") and row["condition"] not in v2.CONDITIONS:
        bad.append(f"condition={row['condition']}")
    return bad


def _side(rows: list[dict[str, Any]], side: str, problems: list[str]) -> dict[str, Any]:
    finals = [r for r in rows if r.get("final")]
    by_key: dict[tuple[Any, ...], dict[str, Any]] = {}
    for r in finals:
        bad = _unknown_fields(r)
        if bad:
            problems.append(f"{side}: unknown pairing key on {r.get('trial_id')}: {', '.join(bad)}")
            continue
        k = _key(r)
        if k in by_key:
            problems.append(
                f"{side}: duplicate pairing key ({_key_label(k)}) on "
                f"{by_key[k].get('trial_id')} and {r.get('trial_id')}"
            )
            continue
        by_key[k] = r
    revisions = sorted({str(r.get(REVISION_FIELD)) for r in finals if r.get(REVISION_FIELD)})
    missing_rev = [r.get("trial_id") for r in finals if not r.get(REVISION_FIELD)]
    if missing_rev:
        problems.append(f"{side}: no {REVISION_FIELD} on {', '.join(map(str, missing_rev))}")
    if len(revisions) > 1:
        problems.append(f"{side}: mixes revisions {', '.join(revisions)}")
    excluded = [r for r in finals if r.get("excluded")]
    return {
        "rows": by_key,
        "revision": revisions[0] if len(revisions) == 1 else None,
        "counts": {
            "attempted": len(rows),
            "final": len(finals),
            "excluded": len(excluded),
            "excluded_reasons": dict(
                Counter(str(r.get("excluded_reason") or "unspecified") for r in excluded)
            ),
        },
    }


def _t975(df: int) -> float:
    return _T975[df - 1] if 1 <= df <= len(_T975) else 1.96


def cluster_interval(values: list[float], clusters: list[Any]) -> dict[str, Any]:
    """Mean of paired deltas with a CR1 cluster-robust 95% interval (t with G-1 df); none below two clusters."""
    n = len(values)
    if not n:
        return {"n": 0, "mean": None, "clusters": 0, "ci95": None}
    mean = sum(values) / n
    sums: dict[Any, float] = defaultdict(float)
    for v, c in zip(values, clusters):
        sums[c] += v - mean
    g = len(sums)
    out: dict[str, Any] = {"n": n, "mean": round(mean, 4), "clusters": g, "ci95": None}
    if g < 2:
        out["note"] = "one cluster: no interval"
        return out
    se = math.sqrt(g / (g - 1) * sum(s * s for s in sums.values())) / n
    half = _t975(g - 1) * se
    out["se"] = round(se, 4)
    out["ci95"] = [round(mean - half, 4), round(mean + half, 4)]
    return out


def _efficiency(pairs: list[dict[str, Any]], side: str) -> dict[str, Any]:
    rows = [p[side] for p in pairs]
    n = len(rows)
    correct = sum(1 for r in rows if full_pass(r))
    costs = [r.get("cost_usd") for r in rows]
    walls = [r.get("agent_wall_s") for r in rows]
    missing_cost = sum(1 for c in costs if not isinstance(c, (int, float)))
    missing_wall = sum(1 for w in walls if not isinstance(w, (int, float)))
    out: dict[str, Any] = {
        "measured": n,
        "correct": correct,
        "correct_rate": round(correct / n, 4) if n else None,
        "cost_usd_total": None,
        "cost_per_correct_usd": None,
        "cost_missing": missing_cost,
        "agent_wall_s_total": None,
        "correct_per_serial_agent_wall_hour": None,
        "agent_wall_missing": missing_wall,
    }
    if n and not missing_cost:
        total = sum(costs)
        out["cost_usd_total"] = round(total, 4)
        if correct:
            out["cost_per_correct_usd"] = round(total / correct, 4)
        else:
            out["cost_per_correct_note"] = "undefined: no full pass"
    elif missing_cost:
        out["cost_per_correct_note"] = f"incomplete: {missing_cost} measured trial(s) without cost"
    if n and not missing_wall:
        total = sum(walls)
        out["agent_wall_s_total"] = round(total, 3)
        if total > 0:
            out["correct_per_serial_agent_wall_hour"] = round(correct / (total / 3600.0), 4)
    elif missing_wall:
        out["wall_note"] = f"incomplete: {missing_wall} measured trial(s) without agent wall time"
    return out


def _deltas(pairs: list[dict[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    metrics = {
        "correct": lambda r: 1.0 if full_pass(r) else 0.0,
        "cost_usd": lambda r: r.get("cost_usd"),
        "agent_wall_s": lambda r: r.get("agent_wall_s"),
    }
    for name, get in metrics.items():
        vals, fams, seeds = [], [], []
        for p in pairs:
            b, c = get(p["base"]), get(p["candidate"])
            if isinstance(b, (int, float)) and isinstance(c, (int, float)):
                vals.append(float(c) - float(b))
                fams.append(p["family"])
                seeds.append(p["seed"])
        out[name] = {
            "pairs": len(vals),
            "unmeasured_pairs": len(pairs) - len(vals),
            "by_family": cluster_interval(vals, fams),
            "by_seed": cluster_interval(vals, seeds),
        }
    return out


def paired_report(
    base_rows: list[dict[str, Any]], cand_rows: list[dict[str, Any]]
) -> dict[str, Any]:
    problems: list[str] = []
    sides = {
        "base": _side(base_rows, "base", problems),
        "candidate": _side(cand_rows, "candidate", problems),
    }
    rb, rc = sides["base"]["revision"], sides["candidate"]["revision"]
    if rb and rc and rb == rc:
        problems.append(f"base and candidate share revision {rb}: nothing to compare")
    if problems:
        raise PairingError(problems)
    keys = sorted(set(sides["base"]["rows"]) | set(sides["candidate"]["rows"]), key=repr)
    pairs: list[dict[str, Any]] = []
    unmatched: list[dict[str, Any]] = []
    unmeasured: list[dict[str, Any]] = []
    for k in keys:
        b, c = sides["base"]["rows"].get(k), sides["candidate"]["rows"].get(k)
        if b is None or c is None:
            have = "base" if b is not None else "candidate"
            unmatched.append(
                {"key": _key_label(k), "only_in": have, "trial_id": (b or c).get("trial_id")}
            )
            continue
        reasons = [
            f"{s} excluded: {r.get('excluded_reason') or 'unspecified'}"
            for s, r in (("base", b), ("candidate", c))
            if r.get("excluded")
        ]
        if reasons:
            unmeasured.append({"key": _key_label(k), "reasons": reasons})
            continue
        pairs.append(
            {"key": k, "task": k[0], "seed": k[1], "family": k[-1], "base": b, "candidate": c}
        )
    families: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for p in pairs:
        families[p["family"]].append(p)
    by_family = {}
    for fam in [f for f in v2.CATEGORIES if f in families]:
        fp = families[fam]
        tasks = sorted({p["task"] for p in fp})
        by_family[fam] = {
            "tasks": tasks,
            "base": _efficiency(fp, "base"),
            "candidate": _efficiency(fp, "candidate"),
            "claim": NO_CLAIM if len(tasks) == 1 else None,
        }
    eff = {s: _efficiency(pairs, s) for s in SIDES}
    ratio = {}
    for name in ("cost_per_correct_usd", "correct_per_serial_agent_wall_hour"):
        bv, cv = eff["base"][name], eff["candidate"][name]
        ratio[name] = round(cv / bv, 4) if bv and cv is not None else None
    return {
        "rule": "paired base/candidate comparison (additive, not a registered result)",
        "key_fields": list(KEY_FIELDS),
        "revision_field": REVISION_FIELD,
        "revisions": {"base": rb, "candidate": rc},
        "counts": {s: sides[s]["counts"] for s in SIDES},
        "coverage": {
            "keys": len(keys),
            "measured_pairs": len(pairs),
            "unmatched": len(unmatched),
            "unmeasured": len(unmeasured),
            "rate": round(len(pairs) / len(keys), 4) if keys else None,
        },
        "unmatched": unmatched,
        "unmeasured": unmeasured,
        "efficiency": eff,
        "candidate_over_base": ratio,
        "deltas": _deltas(pairs),
        "families": len(families),
        "generalization": None if len(families) >= 2 else NO_CLAIM if families else None,
        "by_family": by_family,
    }


def _f(x: Any, money: bool = False) -> str:
    if x is None:
        return "n/a"
    return f"${x:.2f}" if money else (f"{x:.2f}" if isinstance(x, float) else str(x))


def _ci(d: dict[str, Any]) -> str:
    if d["mean"] is None:
        return "unmeasured"
    if not d["ci95"]:
        return f"{d['mean']:+.3f} ({d.get('note', 'no interval')})"
    lo, hi = d["ci95"]
    return f"{d['mean']:+.3f} [{lo:+.3f}, {hi:+.3f}] over {d['clusters']} clusters"


def _eff_cells(e: dict[str, Any]) -> str:
    cpc = (
        _f(e["cost_per_correct_usd"], money=True)
        if e["cost_per_correct_usd"] is not None
        else e.get("cost_per_correct_note", "n/a")
    )
    cph = (
        _f(e["correct_per_serial_agent_wall_hour"])
        if e["correct_per_serial_agent_wall_hour"] is not None
        else e.get("wall_note", "n/a")
    )
    return f"{e['correct']}/{e['measured']} | {cpc} | {cph}"


def markdown_section(rep: dict[str, Any]) -> str:
    cov = rep["coverage"]
    lines = [
        "## Paired base/candidate comparison (additive, not a registered result)",
        "",
        f"Base revision `{rep['revisions']['base']}`, candidate revision `{rep['revisions']['candidate']}`. "
        f"Pairs match on {', '.join(rep['key_fields'])}. Correct is the condition-specific full pass. "
        "Cost per correct is summed equivalent cost over full passes; correct per serial agent-wall-hour is full "
        "passes over summed agent wall time, as if the trials ran one after another.",
        "",
        "| Side | Attempted | Final | Excluded | Exclusion reasons |",
        "|---|---|---|---|---|",
    ]
    for s in SIDES:
        c = rep["counts"][s]
        reasons = ", ".join(f"{k}: {v}" for k, v in sorted(c["excluded_reasons"].items())) or "none"
        lines.append(f"| {s} | {c['attempted']} | {c['final']} | {c['excluded']} | {reasons} |")
    lines += [
        "",
        f"Coverage: {cov['measured_pairs']}/{cov['keys']} keys measured on both sides "
        f"({cov['unmatched']} unmatched, {cov['unmeasured']} unmeasured).",
        "",
        "| Side | Correct (full passes / measured) | Cost per correct | Correct per serial agent-wall-hour |",
        "|---|---|---|---|",
    ]
    for s in SIDES:
        lines.append(f"| {s} | {_eff_cells(rep['efficiency'][s])} |")
    r = rep["candidate_over_base"]
    lines += [
        "",
        f"Candidate / base: cost per correct {_f(r['cost_per_correct_usd'])}, "
        f"correct per serial agent-wall-hour {_f(r['correct_per_serial_agent_wall_hour'])}"
        + (" (n/a where either side is undefined or incomplete)." if None in r.values() else "."),
        "",
        "Intervals are cluster-robust (CR1, t with clusters - 1 df); with few clusters they are unstable and can "
        "collapse to zero width, so read them as descriptive.",
        "",
        "| Paired delta (candidate - base) | Pairs | Clustered by family | Clustered by seed |",
        "|---|---|---|---|",
    ]
    for name, label in (
        ("correct", "Full pass (per trial)"),
        ("cost_usd", "Equivalent cost USD (per trial)"),
        ("agent_wall_s", "Agent wall s (per trial)"),
    ):
        d = rep["deltas"][name]
        miss = f" ({d['unmeasured_pairs']} unmeasured)" if d["unmeasured_pairs"] else ""
        lines.append(
            f"| {label} | {d['pairs']}{miss} | {_ci(d['by_family'])} | {_ci(d['by_seed'])} |"
        )
    if rep["generalization"]:
        lines += ["", f"One workflow family measured: {rep['generalization']}."]
    lines += [
        "",
        "| Family | Tasks | Base correct | Base cost per correct | Base correct/agent-wall-hour | Candidate correct "
        "| Candidate cost per correct | Candidate correct/agent-wall-hour | Claim |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for fam, f in rep["by_family"].items():
        lines.append(
            f"| {fam} | {len(f['tasks'])} | {_eff_cells(f['base'])} | {_eff_cells(f['candidate'])} | "
            f"{f['claim'] or '-'} |"
        )
    lines += ["", "Unmatched rows:", ""]
    lines += [
        f"- only in {u['only_in']}: {u['trial_id']} ({u['key']})" for u in rep["unmatched"]
    ] or ["None."]
    lines += ["", "Unmeasured pairs:", ""]
    lines += [f"- {u['key']}: {'; '.join(u['reasons'])}" for u in rep["unmeasured"]] or ["None."]
    return "\n".join(lines) + "\n"
