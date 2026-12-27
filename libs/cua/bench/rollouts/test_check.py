"""Unit tests of check.py (no Spaces): `python3 -m pytest test_check.py`."""
import json
import os
import pathlib
import stat
import subprocess

from check import build_guard, check, pool_failures, summary_failures

GOOD = {"desktop_create_p50_ms": 3000, "headless_create_p50_ms": 200, "headless_b16_wall_ms": 1800,
        "create_failures": 0, "idle_spacesd_cpu_pct": 0, "rollout_steps_per_sec": 350,
        "rollout_errors": 0, "pool_claim_batch_p50_ms": 90}


def test_good_numbers_pass():
    assert check(GOOD) == []
    assert check(GOOD, dict(GOOD)) == []


def test_each_invariant_fails():
    assert check(dict(GOOD, create_failures=3))
    assert check(dict(GOOD, rollout_errors=1))
    assert check(dict(GOOD, headless_create_p50_ms=2000))
    assert check(dict(GOOD, idle_spacesd_cpu_pct=9))
    assert check(dict(GOOD, pool_claim_batch_p50_ms=700))
    assert check({k: v for k, v in GOOD.items() if k != "rollout_steps_per_sec"})


def test_baseline_threshold():
    assert check(dict(GOOD, headless_b16_wall_ms=2800), GOOD), "1.55x slower"
    assert not check(dict(GOOD, headless_b16_wall_ms=2600), GOOD), "1.44x is within"
    assert check(dict(GOOD, rollout_steps_per_sec=200), GOOD)


def test_guard_runs_with_no_background_warmers():
    # Anything that keeps a Space ready while guard.sh times cold creates
    # competes with them for the runner's CPUs (#7624: Warm start's prepared
    # Space took over a minute of install during every create).
    import pathlib, re
    guard = (pathlib.Path(__file__).parent / "guard.sh").read_text()
    exported = dict(re.findall(r"\b(CUA_[A-Z_]+)=(\S+)", "\n".join(
        l for l in guard.splitlines() if l.startswith("export "))))
    assert exported.get("CUA_POOL_AUTO") == "off"
    assert exported.get("CUA_GVISOR_WARM") == "0"
    assert exported.get("CUA_WARM_START") == "0"


def test_committed_baselines_meet_the_invariants():
    # A baseline that breaks an invariant would make the guard red on a
    # run that matches it exactly.
    for f in sorted((pathlib.Path(__file__).parent / "baseline").glob("*.json")):
        with open(f, encoding="utf-8") as fh:
            base = json.load(fh)
        assert check(base, base) == [], f.name


def test_keep_and_pool_failure_invariants():
    assert check(dict(GOOD, keep_create_failures=0, pool_claim_failures=0)) == []

    keep_errs = check(dict(GOOD, keep_create_failures=2))
    assert any("keep" in e and "2" in e for e in keep_errs), keep_errs

    pool_errs = check(dict(GOOD, pool_claim_failures=3))
    assert any("pool" in e and "3" in e for e in pool_errs), pool_errs


def test_summary_and_pool_failure_counting():
    assert summary_failures({"n": 32, "n_req": 32, "failed": 0}) == 0
    assert summary_failures({"n": 30, "n_req": 32, "failed": 2}) == 2
    assert summary_failures({"n": 30, "n_req": 32}) == 2
    assert summary_failures({"n": 31, "n_req": 32, "failed": 3}) == 3
    assert summary_failures({}, expected_n=4) == 4
    assert summary_failures(None, expected_n=4) == 4
    assert summary_failures({"n": 2}, expected_n=4) == 2
    assert summary_failures({"n": 0, "n_req": 0, "failed": 0}, expected_n=32) == 32
    assert summary_failures({"n": 4, "n_req": 4, "failed": 0}, expected_n=10) == 6
    assert summary_failures({"n": 30, "n_req": 40, "failed": 0}, expected_n=32) == 10

    ok_pool = [
        {"mode": "serial", "n": 8, "n_req": 8, "p50": 40.0},
        {"mode": "batch", "n": 8, "n_req": 8, "p50": 90.0},
    ]
    assert pool_failures(ok_pool, pool_size=16) == 0
    assert pool_failures([ok_pool[0], {"mode": "batch", "n": 5, "n_req": 8}], pool_size=16) == 3
    assert pool_failures([{"mode": "serial", "n": 6, "n_req": 8}, ok_pool[1]], pool_size=16) == 2
    assert pool_failures(
        [{"mode": "serial", "n": 4, "n_req": 8}, {"mode": "batch", "n": 0, "n_req": 8}],
        pool_size=16,
    ) == 12
    assert pool_failures([ok_pool[0]], pool_size=16) == 8
    assert pool_failures([], pool_size=16) == 16
    assert pool_failures([{"n": 5, "n_req": 8}], pool_size=16) == 3
    assert pool_failures([{"p50": 50.0}], pool_size=16) == 8
    assert pool_failures([{}], pool_size=16) == 8
    assert pool_failures([{"n": 0, "n_req": 0, "failed": 0}], pool_size=16) == 8


def test_build_guard_serial_only_pool_and_short_n_req():
    desktop = json.dumps({"p50": 3000.0, "n": 3, "n_req": 3, "failed": 0})
    serial = json.dumps({"p50": 200.0, "n": 10, "n_req": 10, "failed": 0})
    batch = json.dumps({"wall_ms": 1800.0, "n": 16, "n_req": 16, "failed": 0})
    rollout = json.dumps({"steps_per_sec": 350.0, "errors": 0})
    keep_short = json.dumps({"n": 0, "n_req": 0, "failed": 0})
    pool_serial_only = json.dumps({"mode": "serial", "n": 8, "n_req": 8, "p50": 25.0})
    g = build_guard(desktop, serial, batch, keep_short, rollout, pool_serial_only, "0", n_roll=32)
    assert g["pool_claim_batch_p50_ms"] is None
    assert g["pool_claim_failures"] == 8
    assert g["keep_create_failures"] == 32
    assert g["create_failures"] == 40
    errs = check(g)
    assert any("pool_claim_batch_p50_ms missing" in e for e in errs), errs
    assert any("32 rollout (--keep) creates failed" in e for e in errs), errs
    assert any("8 pool claims failed" in e for e in errs), errs

    pool_unscoped = json.dumps({"n": 8, "n_req": 8, "p50": 55.0})
    g_unscoped = build_guard(
        desktop, serial, batch, json.dumps({"n": 4, "n_req": 4}), rollout, pool_unscoped, "0", n_roll=4
    )
    assert g_unscoped["pool_claim_batch_p50_ms"] == 55.0
    assert g_unscoped["pool_claim_failures"] == 0


def test_build_guard_counts_keep_and_pool_short_fills():
    desktop = json.dumps({"p50": 3000.0, "n": 3, "n_req": 3, "failed": 0})
    serial = json.dumps({"p50": 200.0, "n": 10, "n_req": 10, "failed": 0})
    batch = json.dumps({"wall_ms": 1800.0, "n": 16, "n_req": 16, "failed": 0})
    rollout = json.dumps({"steps_per_sec": 350.0, "errors": 0})
    keep_bad = json.dumps({"n": 30, "n_req": 32, "failed": 2})
    pool_bad = "\n".join([
        json.dumps({"mode": "serial", "n": 7, "n_req": 8, "p50": 25.0}),
        json.dumps({"mode": "batch", "n": 6, "n_req": 8, "p50": 90.0}),
    ])
    g = build_guard(desktop, serial, batch, keep_bad, rollout, pool_bad, "0", n_roll=32)
    assert g["keep_create_failures"] == 2
    assert g["pool_claim_failures"] == 3
    assert g["create_failures"] == 5
    assert g["pool_claim_batch_p50_ms"] == 90.0
    errs = check(g)
    assert any("5 creates failed" in e for e in errs), errs
    assert any("2 rollout (--keep) creates failed" in e for e in errs), errs
    assert any("3 pool claims failed" in e for e in errs), errs


def _run_guard_with_stubs(tmp_path, keep_failed=0, keep_n=4, pool_serial_n=8, pool_batch_n=8):
    cua = tmp_path / "cua"
    cua.write_text(
        "#!/usr/bin/env bash\n"
        "if [ \"${1:-}\" = sb ] && [ \"${2:-}\" = exec ]; then echo 0; fi\n"
        "exit 0\n",
        encoding="utf-8",
    )
    cua.chmod(cua.stat().st_mode | stat.S_IXUSR)

    rb = tmp_path / "rollout_bench"
    rb.write_text(
        "#!/usr/bin/env python3\n"
        "import json, sys\n"
        "args = sys.argv[1:]\n"
        "cmd = args[0]\n"
        "label = args[args.index('--label') + 1] if '--label' in args else ''\n"
        "if cmd == 'create':\n"
        "    rows = {\n"
        "        'warmup': {'summary': True, 'cmd': 'create', 'label': 'warmup', 'n': 1, 'n_req': 1, 'failed': 0},\n"
        "        'desktop': {'summary': True, 'cmd': 'create', 'label': 'desktop', 'n': 3, 'n_req': 3, 'failed': 0, 'p50': 3000.0},\n"
        "        'headless-serial': {'summary': True, 'cmd': 'create', 'label': 'headless-serial', 'n': 10, 'n_req': 10, 'failed': 0, 'p50': 200.0},\n"
        "        'headless-b16': {'summary': True, 'cmd': 'create', 'label': 'headless-b16', 'n': 16, 'n_req': 16, 'failed': 0, 'wall_ms': 1800.0},\n"
        f"        'keep': {{'summary': True, 'cmd': 'create', 'label': 'keep', 'n': {keep_n}, 'n_req': 4, 'failed': {keep_failed}}},\n"
        "    }\n"
        "    print(json.dumps(rows[label], separators=(',', ':')))\n"
        "elif cmd == 'rollout':\n"
        "    print(json.dumps({'summary': True, 'cmd': 'rollout', 'label': 'rollout', 'steps_per_sec': 350.0, 'errors': 0}, separators=(',', ':')))\n"
        "elif cmd == 'pool':\n"
        f"    print(json.dumps({{'summary': True, 'cmd': 'pool', 'mode': 'serial', 'label': 'pool', 'n': {pool_serial_n}, 'n_req': 8, 'p50': 30.0}}, separators=(',', ':')))\n"
        f"    print(json.dumps({{'summary': True, 'cmd': 'pool', 'mode': 'batch', 'label': 'pool', 'n': {pool_batch_n}, 'n_req': 8, 'p50': 95.0}}, separators=(',', ':')))\n",
        encoding="utf-8",
    )
    rb.chmod(rb.stat().st_mode | stat.S_IXUSR)

    out_dir = tmp_path / "out"
    home_dir = tmp_path / "home"
    home_dir.mkdir()
    env = dict(
        os.environ,
        CUA=str(cua),
        ROLLOUT_BENCH=str(rb),
        OUT=str(out_dir),
        CUA_HOME=str(home_dir),
        N_ROLL="4",
        BENCH_HOST="none",
    )
    guard_sh = pathlib.Path(__file__).parent / "guard.sh"
    proc = subprocess.run(["bash", str(guard_sh)], env=env, capture_output=True, text=True, check=False)
    data = json.loads((out_dir / "guard.json").read_text(encoding="utf-8"))
    return proc, data


def test_guard_sh_surfaces_keep_and_pool_failures(tmp_path):
    for name in ("ok", "keep_fail", "pool_fail"):
        (tmp_path / name).mkdir()

    proc, data = _run_guard_with_stubs(tmp_path / "ok")
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert data["create_failures"] == 0
    assert data["keep_create_failures"] == 0
    assert data["pool_claim_failures"] == 0
    assert data["pool_claim_batch_p50_ms"] == 95.0

    proc, data = _run_guard_with_stubs(tmp_path / "keep_fail", keep_failed=2, keep_n=2)
    assert proc.returncode == 1, proc.stdout + proc.stderr
    assert data["keep_create_failures"] == 2
    assert data["create_failures"] == 2
    assert "rollout (--keep) creates failed" in proc.stdout

    proc, data = _run_guard_with_stubs(tmp_path / "pool_fail", pool_serial_n=7, pool_batch_n=6)
    assert proc.returncode == 1, proc.stdout + proc.stderr
    assert data["pool_claim_failures"] == 3
    assert data["create_failures"] == 3
    assert "pool claims failed" in proc.stdout
