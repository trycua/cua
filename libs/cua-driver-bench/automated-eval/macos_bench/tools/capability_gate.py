#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Capability-regression gate (additive, analysis-side; never part of a scored run).

A change that makes the background agent less capable must not ship. This compares two result directories (the previous
release and the candidate), each holding the bench's `results.jsonl` files, and lists what the candidate lost:

  task     a (arm, task) that passed in the previous release and has no passing trial now (`LOST`), or whose pass rate fell
           so far that the Wilson intervals no longer overlap (`DROP`), or that was not run at all (`MISSING`)
  route    a tool-call route (tool, delivery mode, target role) that took effect before (>= 1 successful call) and only refuses now
  code     a refusal code (`code` or `reason` of a structured refusal) that appears in a task now and did not before

Exit status: 0 no regression, 1 regression (a table is printed), 2 unusable input. A deliberate change is allowed through
an allowlist file that must give a reason for every entry; an allowlisted regression is listed but does not fail the gate.

Per-trial refusal codes. The results rows carry only `tool_calls.failed` counts, and the runner's source hash
(`bench_src_sha256`, over `macos_bench/*.py`) is part of a run's identity, so the codes are NOT added to the row (that would
change the hash and the resume check). They are read from what is already on disk: the trial's `claude-stream.tsv` (each
`tool_use` with its `tool_result`), via `trial_calls`. `--write-sidecars` stores the result next to it as
`refusal_codes.json` (`refusals_by_code`, `routes`), so later comparisons need no stream. Rows are never rewritten.

usage:
  capability_gate.py PREVIOUS_DIR CANDIDATE_DIR [--allowlist FILE] [--json OUT] [--min-n N] [--allow-missing]
  capability_gate.py --write-sidecars RUN_DIR [RUN_DIR ...]

Allowlist (JSON): {"allow": [{"kind": "task|route|code|missing", "reason": "why", ...selector...}]} where the selector keys are
`arm`, `task` (kind task, code, missing), `tool`, `delivery`, `role` (kind route) and `code` (kind code); an absent key matches any.
"""

from __future__ import annotations

import argparse
import json
import math
import re
import sys
from collections import Counter, defaultdict
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parent))

import posthoc_calls as ph  # noqa: E402  (stream parsing shared with the other post-hoc tools)

WILSON_Z = 1.96
SIDECAR = "refusal_codes.json"
# Bare tokens that name a refusal when the result text is not structured (an MCP client that flattened it).
CODE_TOKEN = re.compile(
    r"\b(background_unavailable|background_occluded|foreground_unavailable|target_occluded|not_possible|"
    r"permission_denied|unsupported_target|unsupported_platform|unsupported|"
    r"[a-z]+(?:_[a-z]+)*_would_raise_window|[a-z]+(?:_[a-z]+)*_unavailable)\b"
)
FAILED_EFFECTS = {"refused", "failed", "error"}


def wilson(successes: int, n: int, z: float = WILSON_Z) -> tuple[float, float]:
    if n <= 0:
        return (0.0, 1.0)
    p = successes / n
    d = 1 + z * z / n
    c = (p + z * z / (2 * n)) / d
    h = z * math.sqrt(p * (1 - p) / n + z * z / (4 * n * n)) / d
    return (max(0.0, c - h), min(1.0, c + h))


# ---------------------------------------------------------------- reading results


def load_rows(root: Path) -> list[dict[str, Any]]:
    """Final attempt of every trial in every results.jsonl under root; excluded (infra) trials dropped."""
    files = [root] if root.is_file() else sorted(root.rglob("results.jsonl"))
    if not files:
        raise FileNotFoundError(f"no results.jsonl under {root}")
    out: list[dict[str, Any]] = []
    for path in files:
        final: dict[str, dict[str, Any]] = {}
        for line in path.read_text("utf-8", "replace").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict) and row.get("trial_id"):
                row["_run_dir"] = str(path.parent)
                final[row["trial_id"]] = row  # the last attempt wins
        out += [r for r in final.values() if not r.get("excluded") and not r.get("smoke")]
    return out


def cell(row: dict[str, Any]) -> tuple[str, str]:
    return (str(row.get("arm") or "?"), str(row.get("task") or "?"))


# ---------------------------------------------------------------- refusal codes and routes


def codes_of_text(text: str) -> list[str]:
    """Refusal codes in one tool_result: structured `code` / `reason` first, bare vocabulary tokens as a fallback."""
    found: list[str] = []

    def walk(obj: Any) -> None:
        if isinstance(obj, dict):
            for key in ("code", "reason"):
                v = obj.get(key)
                if isinstance(v, str) and re.fullmatch(r"[a-z][a-z0-9_]*", v):
                    found.append(v)
            for v in obj.values():
                walk(v)
        elif isinstance(obj, list):
            for v in obj:
                walk(v)

    for start in [m.start() for m in re.finditer(r"\{", text)][:20]:
        try:
            obj, _ = json.JSONDecoder().raw_decode(text[start:])
        except ValueError:
            continue
        walk(obj)
        if found:
            break
    if not found:
        found = CODE_TOKEN.findall(text)
    return list(dict.fromkeys(found))


def effect_of(text: str, is_error: bool, codes: list[str]) -> str:
    m = re.search(r'"effect"\s*:\s*"([a-z_]+)"', text)
    if m:
        return m.group(1)
    if is_error:
        return "refused" if codes else "error"
    return "ok"


ROLE_LINE = re.compile(r"\[(\d+)\] (AX\w+)")


def classify_stream(calls: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Classify the MCP calls of one trial in order. The target's accessibility role is looked up in the most recent
    result that lists elements (`[3] AXMenuButton ...`), so a menu-button press is a different route from a plain click."""
    roles: dict[str, str] = {}
    out = []
    for call in calls:
        if not str(call["name"]).startswith("mcp__"):
            continue
        inp = call.get("input") if isinstance(call.get("input"), dict) else {}
        token = str(inp.get("element_token") or "")
        index = token.rsplit(":", 1)[-1] if token else str(inp.get("element_index", ""))
        out.append(classify_call(call, roles.get(index, "")))
        found = ROLE_LINE.findall(str(call.get("result") or ""))
        if found:
            roles = {i: r for i, r in found}
    return out


def classify_call(call: dict[str, Any], role: str = "") -> dict[str, Any]:
    name = str(call.get("name", "?"))
    tool = name.split("__", 2)[-1] if name.startswith("mcp__") else name
    inp = call.get("input") if isinstance(call.get("input"), dict) else {}
    text = str(call.get("result") or "")
    is_error = bool(call.get("error"))
    codes = codes_of_text(text) if is_error or '"effect"' in text else []
    effect = effect_of(text, is_error, codes)
    return {
        "tool": tool,
        "delivery": str(inp.get("delivery_mode") or "default"),
        "role": role,
        "effect": effect,
        "ok": effect not in FAILED_EFFECTS,
        "codes": codes if effect in FAILED_EFFECTS else [],
    }


def trial_dir(row: dict[str, Any]) -> Path | None:
    base = Path(row["_run_dir"]) / "trials" / str(row["trial_id"])
    attempts = sorted(base.glob("a*"), key=lambda p: (len(p.name), p.name))  # a10 follows a9
    return attempts[-1] if attempts else None


def trial_calls(row: dict[str, Any]) -> list[dict[str, Any]] | None:
    """Classified MCP calls of one trial, or None when neither a sidecar nor a stream exists (unmeasured)."""
    if isinstance(row.get("route_calls"), list):
        return row["route_calls"]
    d = trial_dir(row)
    if d is None:
        return None
    side = d / SIDECAR
    if side.exists():
        try:
            return json.loads(side.read_text())["calls"]
        except (ValueError, KeyError):
            return None
    stream = d / "claude-stream.tsv"
    if not stream.exists():
        return None
    return classify_stream(ph.calls(ph.events(stream)))


def sidecar_of(calls: list[dict[str, Any]]) -> dict[str, Any]:
    by_code: Counter[str] = Counter(c for call in calls for c in call["codes"])
    routes: Counter[str] = Counter(
        f"{c['tool']}|{c['delivery']}|{c.get('role', '')}|{c['effect']}" for c in calls
    )
    return {"calls": calls, "refusals_by_code": dict(by_code), "routes": dict(routes)}


def write_sidecars(root: Path) -> int:
    n = 0
    for row in load_rows(root):
        calls = trial_calls(row)
        d = trial_dir(row)
        if calls is None or d is None:
            continue
        (d / SIDECAR).write_text(json.dumps(sidecar_of(calls), indent=1) + "\n")
        n += 1
    return n


# ---------------------------------------------------------------- the comparison


def summarize_side(rows: list[dict[str, Any]]) -> dict[str, Any]:
    cells: dict[tuple[str, str], dict[str, int]] = defaultdict(lambda: {"n": 0, "passed": 0})
    routes: dict[tuple[str, str], dict[str, Any]] = {}
    codes: dict[tuple[str, str], Counter[str]] = defaultdict(Counter)
    measured = 0
    for row in rows:
        k = cell(row)
        cells[k]["n"] += 1
        cells[k]["passed"] += bool(row.get("passed"))
        calls = trial_calls(row)
        if calls is None:
            continue
        measured += 1
        for call in calls:
            r = routes.setdefault(
                (call["tool"], call["delivery"], call.get("role", "")),
                {"ok": 0, "refused": 0, "codes": Counter()},
            )
            if call["ok"]:
                r["ok"] += 1
            elif call["effect"] == "refused":
                r["refused"] += 1
                r["codes"].update(call["codes"])
            for c in call["codes"]:
                codes[k][c] += 1
    return {"cells": cells, "routes": routes, "codes": codes, "measured_trials": measured}


def compare(
    prev_rows: list[dict[str, Any]], cand_rows: list[dict[str, Any]], min_n: int = 1
) -> list[dict[str, Any]]:
    a, b = summarize_side(prev_rows), summarize_side(cand_rows)
    out: list[dict[str, Any]] = []
    for k, pa in sorted(a["cells"].items()):
        if pa["n"] < min_n or pa["passed"] == 0:
            continue
        cb = b["cells"].get(k)
        arm, task = k
        if cb is None or cb["n"] == 0:
            out.append(
                {
                    "kind": "missing",
                    "arm": arm,
                    "task": task,
                    "detail": f"{pa['passed']}/{pa['n']} before, not run now",
                }
            )
            continue
        detail = f"{pa['passed']}/{pa['n']} -> {cb['passed']}/{cb['n']}"
        if cb["passed"] == 0:
            out.append({"kind": "task", "arm": arm, "task": task, "detail": f"LOST {detail}"})
        else:
            lo_prev = wilson(pa["passed"], pa["n"])[0]
            hi_cand = wilson(cb["passed"], cb["n"])[1]
            if hi_cand < lo_prev:
                out.append({"kind": "task", "arm": arm, "task": task, "detail": f"DROP {detail}"})
    for (tool, delivery, role), ra in sorted(a["routes"].items()):
        rb = b["routes"].get((tool, delivery, role))
        if ra["ok"] > 0 and rb and rb["ok"] == 0 and rb["refused"] > 0:
            out.append(
                {
                    "kind": "route",
                    "tool": tool,
                    "delivery": delivery,
                    "role": role,
                    "detail": f"ok x{ra['ok']} before, now ok x0 and refused x{rb['refused']} "
                    f"({', '.join(sorted(rb['codes'])) or 'no code'})",
                }
            )
    for k, cnt in sorted(b["codes"].items()):
        before = a["codes"].get(k, Counter())
        for code in sorted(set(cnt) - set(before)):
            out.append(
                {
                    "kind": "code",
                    "arm": k[0],
                    "task": k[1],
                    "code": code,
                    "detail": f"new refusal code x{cnt[code]}",
                }
            )
    out.append(
        {
            "kind": "info",
            "detail": f"trials with call data: previous {a['measured_trials']}/{len(prev_rows)}, "
            f"candidate {b['measured_trials']}/{len(cand_rows)}",
        }
    )
    return out


# ---------------------------------------------------------------- allowlist


def load_allowlist(path: Path | None) -> list[dict[str, Any]]:
    if path is None:
        return []
    entries = json.loads(path.read_text()).get("allow", [])
    for e in entries:
        if not str(e.get("reason", "")).strip():
            raise ValueError(f"allowlist entry without a reason: {e}")
        if e.get("kind") not in ("task", "route", "code", "missing"):
            raise ValueError(f"allowlist entry with unknown kind: {e}")
    return entries


def allowed(finding: dict[str, Any], entry: dict[str, Any]) -> bool:
    if entry["kind"] != finding["kind"]:
        return False
    return all(
        entry[key] in ("*", finding.get(key))
        for key in ("arm", "task", "tool", "delivery", "role", "code")
        if key in entry
    )


def apply_allowlist(
    findings: list[dict[str, Any]], entries: list[dict[str, Any]]
) -> tuple[list[dict[str, Any]], list[dict[str, Any]], list[dict[str, Any]]]:
    failing, waived, used = [], [], set()
    for f in findings:
        if f["kind"] == "info":
            continue
        hit = next((i for i, e in enumerate(entries) if allowed(f, e)), None)
        if hit is None:
            failing.append(f)
        else:
            used.add(hit)
            waived.append({**f, "reason": entries[hit]["reason"]})
    stale = [e for i, e in enumerate(entries) if i not in used]
    return failing, waived, stale


def table(findings: list[dict[str, Any]]) -> str:
    rows = [("kind", "where", "detail")]
    for f in findings:
        where = (
            f"{f.get('arm', '')} {f.get('task', '')} {f.get('code', '')}".strip()
            if f["kind"] != "route"
            else f"{f['tool']}{'/' + f['role'] if f['role'] else ''} [{f['delivery']}]"
        )
        rows.append(
            (
                f["kind"],
                where,
                f["detail"] + (f"  (allowed: {f['reason']})" if "reason" in f else ""),
            )
        )
    w = [max(len(r[i]) for r in rows) for i in range(2)]
    return "\n".join(f"{r[0]:<{w[0]}}  {r[1]:<{w[1]}}  {r[2]}" for r in rows)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("dirs", nargs="*", type=Path)
    ap.add_argument("--allowlist", type=Path)
    ap.add_argument("--json", type=Path)
    ap.add_argument("--min-n", type=int, default=1, help="ignore previous cells with fewer trials")
    ap.add_argument(
        "--allow-missing",
        action="store_true",
        help="a task not run in the candidate is not a failure",
    )
    ap.add_argument("--write-sidecars", action="store_true")
    a = ap.parse_args(argv)
    try:
        if a.write_sidecars:
            total = sum(write_sidecars(d) for d in a.dirs)
            print(f"wrote {total} {SIDECAR}")
            return 0
        if len(a.dirs) != 2:
            ap.error("give PREVIOUS_DIR and CANDIDATE_DIR")
        sides = [load_rows(d) for d in a.dirs]
        for root, rows in zip(a.dirs, sides):
            if not rows:  # nothing to compare is not "no regression"
                raise ValueError(f"no scored trials under {root}")
        findings = compare(sides[0], sides[1], a.min_n)
        entries = load_allowlist(a.allowlist)
    except (OSError, ValueError) as error:
        print(f"capability_gate: {error}", file=sys.stderr)
        return 2
    if a.allow_missing:
        findings = [f for f in findings if f["kind"] != "missing"]
    failing, waived, stale = apply_allowlist(findings, entries)
    info = [f for f in findings if f["kind"] == "info"]
    if a.json:
        a.json.write_text(
            json.dumps({"failing": failing, "waived": waived, "stale_allowlist": stale}, indent=1)
            + "\n"
        )
    for f in info:
        print(f["detail"])
    if waived:
        print("\nallowed regressions:\n" + table(waived))
    for e in stale:
        print(f"warning: allowlist entry matched nothing: {e}", file=sys.stderr)
    if failing:
        print("\nCAPABILITY REGRESSION\n" + table(failing))
        return 1
    print("no capability regression")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
