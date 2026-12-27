#!/usr/bin/env python3
"""Check and assemble a guard.json from guard.sh.

Invariants (any host):
  - no create failed (including --keep rollout creates and pool claim short-fills)
    and no rollout step failed;
  - a headless create is at most half a desktop create (p50);
  - an idle headless Space's cua-spacesd uses < 2% of a core;
  - a warm-pool claim (p50, 16 at once) is under a third of the wall time of 16 cold headless creates at once.
With --baseline (the same host's committed numbers): no time metric above
1.5x its baseline and no throughput below baseline / 1.5.
"""
import argparse, json, sys

TIMES = ["headless_create_p50_ms", "headless_b16_wall_ms", "pool_claim_batch_p50_ms"]
RATES = ["rollout_steps_per_sec"]
FACTOR = 1.5


def _parse_json(text):
    text = (text or "").strip()
    return json.loads(text) if text else {}


def _parse_json_lines(text):
    return [json.loads(line) for line in (text or "").splitlines() if line.strip()]


def summary_failures(row, expected_n=None):
    """Count failed or short-filled items from a rollout_bench summary object."""
    if not row:
        return max(0, int(expected_n)) if expected_n is not None else 0
    failed = row.get("failed")
    failed_count = max(0, int(failed)) if failed is not None else 0
    n = row.get("n")
    short_count = 0
    req_vals = [max(0, int(v)) for v in (row.get("n_req"), expected_n) if v is not None]
    if req_vals:
        req = max(req_vals)
        short_count = req if n is None else max(0, req - int(n))
    return max(failed_count, short_count)


def pool_failures(rows, pool_size=16):
    """Count short-filled or missing pool claims across serial and batch modes."""
    half = max(1, int(pool_size) // 2)
    by_mode = {}
    unscoped = []
    for row in rows:
        mode = row.get("mode")
        if mode is None:
            unscoped.append(row)
        else:
            by_mode.setdefault(mode, []).append(row)
    total = sum(summary_failures(row, expected_n=half) for row in unscoped)
    if by_mode or not unscoped:
        for mode in ("serial", "batch"):
            mode_rows = by_mode.get(mode)
            if not mode_rows:
                total += half
            else:
                total += sum(summary_failures(row, expected_n=half) for row in mode_rows)
        for mode, mode_rows in by_mode.items():
            if mode not in ("serial", "batch"):
                total += sum(summary_failures(row) for row in mode_rows)
    return total


def build_guard(desktop, serial, batch, keep, rollout, pool, idle, n_roll, pool_size=16):
    """Build the guard.json payload from rollout_bench summary JSON strings."""
    d = _parse_json(desktop)
    s = _parse_json(serial)
    b = _parse_json(batch)
    k = _parse_json(keep)
    ro = _parse_json(rollout)
    p_rows = _parse_json_lines(pool)
    p_batch = next(
        (r for r in reversed(p_rows) if r.get("mode") == "batch"),
        p_rows[-1] if p_rows and p_rows[-1].get("mode") is None else {},
    )
    keep_fail = summary_failures(k, expected_n=n_roll)
    pool_fail = pool_failures(p_rows, pool_size=pool_size)
    create_fail = (
        summary_failures(d, expected_n=3)
        + summary_failures(s, expected_n=10)
        + summary_failures(b, expected_n=16)
        + keep_fail
        + pool_fail
    )
    return {
        "desktop_create_p50_ms": d.get("p50"),
        "headless_create_p50_ms": s.get("p50"),
        "headless_b16_wall_ms": b.get("wall_ms"),
        "create_failures": create_fail,
        "keep_create_failures": keep_fail,
        "pool_claim_failures": pool_fail,
        "idle_spacesd_cpu_pct": int((idle or "").strip() or -1),
        "rollout_steps_per_sec": ro.get("steps_per_sec"),
        "rollout_errors": ro.get("errors"),
        "pool_claim_batch_p50_ms": p_batch.get("p50"),
        "rollout_sandboxes": int(n_roll),
    }


def check(m, base=None):
    errs = []
    if m.get("create_failures"):
        errs.append(f"{m['create_failures']} creates failed")
    if m.get("keep_create_failures"):
        errs.append(f"{m['keep_create_failures']} rollout (--keep) creates failed")
    if m.get("pool_claim_failures"):
        errs.append(f"{m['pool_claim_failures']} pool claims failed (short-fill)")
    if m.get("rollout_errors"):
        errs.append(f"{m['rollout_errors']} rollout steps failed")
    d, h = m.get("desktop_create_p50_ms"), m.get("headless_create_p50_ms")
    if d and h and h > d / 2:
        errs.append(f"headless create p50 {h} ms is not under half the desktop's {d} ms")
    cpu = m.get("idle_spacesd_cpu_pct")
    if cpu is None or cpu < 0 or cpu >= 2:
        errs.append(f"idle headless cua-spacesd uses {cpu}% of a core (want < 2)")
    p, w = m.get("pool_claim_batch_p50_ms"), m.get("headless_b16_wall_ms")
    if p and w and p > w / 3:
        errs.append(f"pool claim p50 {p} ms is not under a third of 16 cold creates ({w} ms wall)")
    for k in ["headless_create_p50_ms", "rollout_steps_per_sec", "pool_claim_batch_p50_ms"]:
        if m.get(k) is None:
            errs.append(f"{k} missing")
    if base:
        for k in TIMES:
            if m.get(k) and base.get(k) and m[k] > base[k] * FACTOR:
                errs.append(f"{k} {m[k]} > {FACTOR}x baseline {base[k]}")
        for k in RATES:
            if m.get(k) and base.get(k) and m[k] < base[k] / FACTOR:
                errs.append(f"{k} {m[k]:.0f} < baseline {base[k]:.0f} / {FACTOR}")
    return errs


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("guard")
    ap.add_argument("--baseline")
    a = ap.parse_args()
    with open(a.guard, encoding="utf-8") as fh:
        m = json.load(fh)
    if a.baseline:
        with open(a.baseline, encoding="utf-8") as fh:
            base = json.load(fh)
    else:
        base = None
    errs = check(m, base)
    for e in errs:
        print(f"FAIL: {e}")
    print("PASS" if not errs else f"{len(errs)} check(s) failed")
    sys.exit(1 if errs else 0)


if __name__ == "__main__":
    main()
