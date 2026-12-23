#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Pool raw samples for the comparison and retain each run's statistics in CSV."""

import argparse
import csv
import json
from collections import defaultdict
from pathlib import Path
from statistics import mean

from run import percentiles

METRICS = ("uds", "mcp", "direct", "cli", "ping", "stop", "frame")
ROLES = ("daemon", "proxy", "probe")


def summary(group, runs, duration, index):
    kind, hz, pause, variant = group
    row = dict(mode=kind, hz=hz, pause_ms=pause, variant=variant, run=index)
    failures = [r["failure"] for r in runs if "failure" in r]
    row.update(attempts=len(runs), failed=len(failures), failure=" | ".join(failures))
    runs = [r for r in runs if "failure" not in r]
    if not runs:
        return row
    for metric in METRICS:
        values = [elapsed for run in runs for elapsed in run.get(metric, [])]
        if not values:
            continue
        row[f"{metric}_n"] = len(values)
        for p, value in zip((50, 90, 99), percentiles(values)):
            row[f"{metric}_p{p}_us"] = value
    if kind == "idle":
        return row
    if kind == "admission":
        for path in ("direct", "mcp"):
            for i, key, scale in ((1, "cpu_us", 1000), (3, "allocs", 1), (4, "bytes", 1)):
                total = sum(
                    last[i] - first[i]
                    for run in runs
                    for first, last in run["counters"][path].values()
                )
                row[f"{path}_{key}_per_call"] = round(total / row[f"{path}_n"] / scale, 2)
        return row

    row.update(
        seconds=duration * len(runs),
        fps=round(row.get("frame_n", 0) / duration / len(runs), 2),
        stale=sum(run["stale"] for run in runs),
        interrupted=sum(run["interrupted"] for run in runs),
        frame_line_bytes=max(run["frame_line_bytes"] for run in runs),
        descriptor_bytes=max(run["descriptor_bytes"] for run in runs),
    )
    for key in ("cpu_pct", "alloc_s", "alloc_mib_s"):
        row[key] = round(mean(sum(r["usage"][role][key] for role in ROLES) for r in runs), 2)
    for role in ROLES:
        stats = [run["usage"][role] for run in runs]
        row[f"{role}_peak_rss_mib"] = round(max(s["peak_rss_mib"] for s in stats), 2)
        for key in ("cpu_pct", "alloc_s", "alloc_mib_s"):
            row[f"{role}_{key}"] = round(mean(s[key] for s in stats), 2)
    row["source_hz"] = round(mean(r["usage"]["daemon"]["publish_fps"] for r in runs), 2)
    return row


def rows(path):
    data = json.loads(path.read_text())
    kind = data["fixture"] + ("-continuous" if data["continuous"] else "")
    groups = defaultdict(list)
    for run in data["results"]:
        group = (kind, run["fps"], data["pause_ms"], run["variant"])
        groups[group].append(run)
        yield summary(group, [run], data["duration"], run["round"])
    if {group[1] for group in groups} != set(data["rates"]):
        raise ValueError(f"incomplete frame-rate sweep in {path}")
    for group, runs in sorted(groups.items()):
        rounds = sorted(r["round"] for r in runs)
        if rounds != list(range(1, data["rounds"] + 1)):
            raise ValueError(f"incomplete comparison in {path}")
        if not all((*group[:3], variant) in groups for variant in ("v1", "main")):
            raise ValueError(f"missing pair in {path}")
        yield summary(group, runs, data["duration"], "all")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    parser.add_argument("inputs", type=Path, nargs="+")
    args = parser.parse_args()
    results = [row for path in args.inputs for row in rows(path)]
    columns = dict.fromkeys(key for row in results for key in row)
    with args.output.open("w", newline="") as file:
        writer = csv.DictWriter(file, fieldnames=list(columns), lineterminator="\n")
        writer.writeheader()
        writer.writerows(results)
    for row in results:
        if row["run"] == "all":
            print(row)
