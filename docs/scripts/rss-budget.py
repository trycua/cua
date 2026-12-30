#!/usr/bin/env python3
"""Run a command and enforce a memory budget on its whole process tree.

    python3 scripts/rss-budget.py --budget-mb 6144 -- pnpm build
    python3 scripts/rss-budget.py --budget-mb 4096 --report peak.json -- next dev -p 8190

Samples the resident set size of the command and every descendant every
second (`ps`, so it works on macOS and Linux). Prints the peak when the command
exits. When the tree exceeds the budget it is killed and the exit status is 99,
so CI fails instead of the runner (or a laptop) running out of memory.

The command runs in its own session, where a Ctrl-C in the terminal does not
reach it, so an interrupt or termination of this script stops the tree too.
"""

from __future__ import annotations

import argparse
import json
import os
import signal
import subprocess
import sys
import time


def tree_rss_kb(root: int) -> int:
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,rss="], capture_output=True, text=True, check=True).stdout
    children: dict[int, list[int]] = {}
    rss: dict[int, int] = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) != 3:
            continue
        pid, ppid, kb = (int(p) for p in parts)
        children.setdefault(ppid, []).append(pid)
        rss[pid] = kb
    total, stack, seen = 0, [root], set()
    while stack:
        pid = stack.pop()
        if pid in seen:
            continue
        seen.add(pid)
        total += rss.get(pid, 0)
        stack.extend(children.get(pid, []))
    return total


class Stopped(Exception):
    """This script was told to stop."""

    def __init__(self, signum: int) -> None:
        self.signum = signum


def on_stop_signal(signum: int, _frame) -> None:
    # One stop at a time: a second Ctrl-C must not abandon the cleanup.
    for name in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(name, signal.SIG_IGN)
    raise Stopped(signum)


def signal_tree(proc: subprocess.Popen, signum: int) -> None:
    """Signal the process group this script created for `proc`, and no other."""
    if proc.poll() is not None:
        return
    # `proc` is unreaped, so its pid cannot have been reused.
    group = os.getpgid(proc.pid)
    if group <= 1 or group != proc.pid:
        raise RuntimeError(f"refusing to signal process group {group}: not started here")
    os.killpg(group, signum)


def stop_tree(proc: subprocess.Popen, grace: float = 10.0) -> None:
    signal_tree(proc, signal.SIGTERM)
    try:
        proc.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        signal_tree(proc, signal.SIGKILL)
        proc.wait()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--budget-mb", type=int, required=True)
    ap.add_argument("--interval", type=float, default=1.0)
    ap.add_argument("--report", help="write {peak_mb, budget_mb, exceeded, status} as JSON")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    a = ap.parse_args()
    cmd = a.cmd[1:] if a.cmd[:1] == ["--"] else a.cmd
    if not cmd:
        ap.error("missing command")
    env = dict(os.environ)
    env.setdefault("NODE_OPTIONS", "--max-old-space-size=4096")
    proc = subprocess.Popen(cmd, env=env, start_new_session=True)
    peak, exceeded = 0, False
    try:
        for name in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            signal.signal(name, on_stop_signal)
        while proc.poll() is None:
            kb = tree_rss_kb(proc.pid)
            peak = max(peak, kb)
            if kb > a.budget_mb * 1024:
                exceeded = True
                print(f"[rss-budget] {kb // 1024} MB > budget {a.budget_mb} MB: killing {cmd[0]}", file=sys.stderr)
                signal_tree(proc, signal.SIGKILL)
                break
            time.sleep(a.interval)
        status = proc.wait()
    except Stopped as stopped:
        stop_tree(proc)
        return 128 + stopped.signum
    except BaseException:
        # Without a working measurement there is no budget to enforce.
        stop_tree(proc)
        raise
    result = {"peak_mb": peak // 1024, "budget_mb": a.budget_mb, "exceeded": exceeded, "status": status}
    print(f"[rss-budget] peak {result['peak_mb']} MB (budget {a.budget_mb} MB), exit {status}", file=sys.stderr)
    if a.report:
        with open(a.report, "w") as f:
            json.dump(result, f)
    if exceeded:
        return 99
    return status


if __name__ == "__main__":
    sys.exit(main())
