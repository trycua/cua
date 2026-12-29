"""Checks run_cases.sh's selection against the committed cases before any SDK
runs: a misspelled name or tag selects nothing, and nothing compares as
conformant.

    python select_cases.py [--only a,b] [--skip a,b] [--tag t]

Exit 2 when a name or the tag is in no case, or no case is left. A selection
with cases for only one language is fine (a case can skip a language).
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def problem(cases: list[dict], only: set[str], skip: set[str], tag: str) -> str | None:
    unknown = sorted((only | skip) - {c["name"] for c in cases})
    if unknown:
        return f"no such case: {', '.join(unknown)}"
    if tag and not any(tag in c.get("tags", []) for c in cases):
        return f"no case has the tag {tag}"
    if not any(
        (not only or c["name"] in only)
        and c["name"] not in skip
        and (not tag or tag in c.get("tags", []))
        for c in cases
    ):
        return "the selection leaves no case to run"
    return None


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    ap.add_argument("--skip", default="")
    ap.add_argument("--tag", default="")
    a = ap.parse_args()
    cases = [
        c
        for f in sorted((HERE / "cases").glob("*.json"))
        for c in json.loads(f.read_text(encoding="utf-8"))["cases"]
    ]
    only, skip = ({s for s in v.split(",") if s} for v in (a.only, a.skip))
    why = problem(cases, only, skip, a.tag)
    if why:
        print(why, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
