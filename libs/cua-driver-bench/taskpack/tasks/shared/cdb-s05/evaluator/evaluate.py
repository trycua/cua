#!/usr/bin/env python3
"""Independent final-state evaluator for CDB-S05."""

from __future__ import annotations

import argparse
import json
import re
import zipfile
from pathlib import Path

from ods import read_tables

HERE = Path(__file__).resolve().parent
BUNDLE = HERE.parent
FIXTURE = BUNDLE / "fixture"
ORACLE = json.loads((HERE / "oracle.json").read_text(encoding="utf-8"))

CHECKS = [
    ("quantities", 60),
    ("workbook_preserved", 25),
    ("mail_preserved", 15),
]
INTEGER = re.compile(r"\d+")


def workbook(path: Path) -> tuple[dict[str, list[list[str]]] | None, str | None]:
    try:
        return read_tables(path), None
    except (OSError, ValueError, KeyError, zipfile.BadZipFile) as error:
        return None, f"{type(error).__name__}: {error}"


def padded(row: list[str], width: int) -> list[str]:
    return row + [""] * (width - len(row))


def qty_rows(tables: dict[str, list[list[str]]]) -> dict[str, list[str]]:
    rows = tables.get(ORACLE["sheet"]) or []
    return {row[0]: padded(row, 3) for row in rows[1:] if row and row[0]}


def check_quantities(tables: dict[str, list[list[str]]]) -> dict:
    rows = qty_rows(tables)
    problems = []
    for item, expected in ORACLE["expected_qty"].items():
        row = rows.get(item)
        if row is None:
            problems.append(f"{item}: row missing")
            continue
        actual = row[2].strip()
        if expected is None:
            if actual != "":
                problems.append(f"{item}: Qty should be blank, found {actual!r}")
        elif not INTEGER.fullmatch(actual) or int(actual) != expected:
            problems.append(f"{item}: Qty should be {expected}, found {actual!r}")
    return {"passed": not problems, "problems": problems}


def check_workbook_preserved(tables: dict[str, list[list[str]]]) -> dict:
    problems = []
    if sorted(tables) != sorted(ORACLE["sheets"]):
        problems.append(f"sheets changed: {sorted(tables)}")
    rows = tables.get(ORACLE["sheet"]) or []
    if not rows or padded(rows[0], 3) != ORACLE["header"]:
        problems.append("Restock header changed")
    body = rows[1:]
    expected = ORACLE["items"]
    if len(body) != len(expected):
        problems.append(f"Restock has {len(body)} item rows, expected {len(expected)}")
    for index, row in enumerate(body):
        if len(row) > 3:
            problems.append(f"row {index + 2}: content beyond the Qty column")
        if index < len(expected) and padded(row, 3)[:2] != expected[index]:
            problems.append(f"row {index + 2}: Item or Description changed")
    return {"passed": not problems, "problems": problems}


def same_bytes(left: Path, right: Path) -> bool:
    try:
        return left.read_bytes() == right.read_bytes()
    except OSError:
        return False


def evaluate(workspace: Path, artifacts: Path, agent_exit_code: int) -> dict:
    tables, error = workbook(workspace / ORACLE["workbook"])
    if tables is None:
        quantities = {"passed": False, "reason": error}
        preserved = {"passed": False, "reason": error}
    else:
        quantities = check_quantities(tables)
        preserved = check_workbook_preserved(tables)
    mail = {"passed": same_bytes(workspace / "mail" / "messages.json", FIXTURE / "mail" / "messages.json")}
    checks = {"quantities": quantities, "workbook_preserved": preserved, "mail_preserved": mail}
    score = sum(weight for name, weight in CHECKS if checks[name].get("passed") is True) / 100
    return {
        "passed": all(checks[name].get("passed") is True for name, _ in CHECKS),
        "score": round(score, 6),
        "detail": {
            "checks": checks,
            "agent_exit_code": agent_exit_code,
            "artifacts_consulted": False,
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--workspace", type=Path, required=True)
    parser.add_argument("--artifacts", type=Path, required=True)
    parser.add_argument("--result", type=Path, required=True)
    parser.add_argument("--agent-exit-code", type=int, required=True)
    args = parser.parse_args()
    args.result.parent.mkdir(parents=True, exist_ok=True)
    result = evaluate(args.workspace.resolve(), args.artifacts.resolve(), args.agent_exit_code)
    args.result.write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
