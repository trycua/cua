"""Results retention and the size warning (hermetic: temp dirs only)."""

import os
import time

import pytest
from cua_bench import retention
from cua_bench.retention import Retention


def make_run(root, name, mib, age_days, now):
    run = root / name
    run.mkdir(parents=True)
    (run / "summary.json").write_bytes(b"x" * (mib << 20))
    stamp = now - age_days * 86_400
    os.utime(run, (stamp, stamp))
    return run


def test_parse_and_format_sizes():
    assert retention.parse_size("20G") == 20 * 1024**3
    assert retention.parse_size("1.5t") == int(1.5 * 1024**4)
    assert retention.parse_size("512MiB") == 512 * 1024**2
    assert retention.parse_size("17") == 17
    with pytest.raises(ValueError):
        retention.parse_size("lots")
    assert retention.format_size(3 * 1024**3 / 2) == "1.5 GiB"


def test_format_size_never_shows_1024_of_a_unit():
    """Values near a unit boundary must not round to '1024 B' or '1024.0 <unit>'."""
    assert retention.format_size(0) == "0 B"
    assert retention.format_size(1023) == "1023 B"
    assert retention.format_size(1023.4) == "1023 B"
    assert retention.format_size(1023.5) == "1.0 KiB"
    assert retention.format_size(1024) == "1.0 KiB"

    assert retention.format_size(1048524) == "1023.9 KiB"
    assert retention.format_size(1048525) == "1.0 MiB"
    assert retention.format_size(1048575) == "1.0 MiB"
    assert retention.format_size(1048576) == "1.0 MiB"

    mib_threshold = int(1023.95 * 1024**2)
    assert retention.format_size(mib_threshold) == "1023.9 MiB"
    assert retention.format_size(mib_threshold + 1) == "1.0 GiB"
    assert retention.format_size(1023.95 * 1024**2) == "1.0 GiB"
    assert retention.format_size(1024**3 - 1) == "1.0 GiB"
    assert retention.format_size(1024**3) == "1.0 GiB"

    gib_threshold = int(1023.95 * 1024**3)
    assert retention.format_size(gib_threshold) == "1023.9 GiB"
    assert retention.format_size(gib_threshold + 1) == "1.0 TiB"
    assert retention.format_size(1023.95 * 1024**3) == "1.0 TiB"
    assert retention.format_size(1024**4 - 1) == "1.0 TiB"
    assert retention.format_size(1024**4) == "1.0 TiB"

    forbidden = {"1024 B", "1024.0 KiB", "1024.0 MiB", "1024.0 GiB"}
    samples = [0, 1023, 1023.4, 1023.49, 1023.5, 1023.95, 1024]
    for scale in (1024, 1024**2, 1024**3):
        threshold = int(1023.95 * scale)
        samples.extend(range(threshold - 8, threshold + 9))
        samples.extend([1023.94 * scale, 1023.949999 * scale, 1023.95 * scale])
        samples.extend(range(1024 * scale - 8, 1024 * scale + 9))
    for n in samples:
        assert retention.format_size(n) not in forbidden


def test_prune_format_size_uses_retention_and_never_shows_1024():
    """The prune command must use retention.format_size, not a local copy.

    prune.py once carried its own format_size that displayed "1024.0 KB" for
    sizes in [1023.95*scale, 1024*scale) because it used 1024.0 as the
    promotion threshold. That copy also used SI-style unit names (KB, MB)
    while dividing by 1024 (binary).  Verify it now uses the fixed function.
    """
    from cua_bench.cli.commands.prune import format_size as prune_fmt

    assert prune_fmt is retention.format_size

    boundary_values = [
        1023.5,
        1023.95 * 1024,
        1023.95 * 1024**2,
        1023.95 * 1024**3,
        1024,
        1024**2,
        1024**3,
    ]
    for n in boundary_values:
        result = prune_fmt(n)
        assert "1024" not in result, f"prune format_size({n}) = {result!r}"


def test_nothing_is_deleted_without_explicit_retention(tmp_path):
    now = time.time()
    for i in range(5):
        make_run(tmp_path, f"r{i}", 1, 100 + i, now)
    assert not Retention().enabled
    assert retention.apply(tmp_path, Retention()) == []
    assert len(list(tmp_path.iterdir())) == 5


def test_keep_runs_age_and_size_delete_oldest_first(tmp_path):
    now = time.time()
    runs = [make_run(tmp_path, f"r{i}", 1, i, now) for i in range(5)]  # r0 newest
    assert retention.plan(tmp_path, Retention(keep_runs=3), now=now) == [runs[4], runs[3]]
    assert retention.plan(tmp_path, Retention(max_age_days=2.5), now=now) == [runs[4], runs[3]]
    # 5 MiB total, keep at most 2 MiB: the three oldest go.
    doomed = retention.plan(tmp_path, Retention(max_bytes=2 << 20), now=now)
    assert doomed == [runs[4], runs[3], runs[2]]


def test_the_current_run_and_live_runs_are_never_deleted(tmp_path):
    now = time.time()
    current = make_run(tmp_path, "current", 1, 50, now)
    live = make_run(tmp_path, "live", 1, 60, now)
    (live / "run.pid").write_text(str(os.getpid()))
    old = make_run(tmp_path, "old", 1, 70, now)
    done = retention.apply(tmp_path, Retention(keep_runs=0), protect=[current])
    assert done == [old]
    assert current.exists() and live.exists() and not old.exists()


def test_dry_run_deletes_nothing(tmp_path):
    now = time.time()
    make_run(tmp_path, "a", 1, 10, now)
    make_run(tmp_path, "b", 1, 20, now)
    assert len(retention.apply(tmp_path, Retention(keep_runs=0), dry_run=True)) == 2
    assert len(list(tmp_path.iterdir())) == 2


def test_env_and_flags_merge():
    env = Retention.from_env({"CUA_BENCH_KEEP_RUNS": "10", "CUA_BENCH_MAX_RESULTS_SIZE": "5G"})
    assert env == Retention(keep_runs=10, max_bytes=5 * 1024**3)
    merged = env.merged(Retention(keep_runs=3))
    assert merged == Retention(keep_runs=3, max_bytes=5 * 1024**3)


def test_size_warning(tmp_path, monkeypatch):
    now = time.time()
    make_run(tmp_path, "a", 2, 1, now)
    assert retention.size_warning(tmp_path, threshold=10 << 20) is None
    warning = retention.size_warning(tmp_path, threshold=1 << 20)
    assert warning and "cb prune --runs --keep" in warning
    monkeypatch.setenv("CUA_BENCH_WARN_SIZE", "0")
    assert retention.size_warning(tmp_path) is None
    monkeypatch.setenv("CUA_BENCH_WARN_SIZE", "1M")
    assert retention.size_warning(tmp_path) is not None


def test_interact_traces_are_bounded_and_stale_temp_dirs_go(tmp_path, monkeypatch):
    import tempfile

    monkeypatch.setenv("XDG_DATA_HOME", str(tmp_path / "data"))
    monkeypatch.setattr(tempfile, "tempdir", str(tmp_path / "tmp"))
    (tmp_path / "tmp").mkdir()
    stale = tmp_path / "tmp" / "cua_trace_old"
    fresh = tmp_path / "tmp" / "cua_trace_new"
    stale.mkdir()
    fresh.mkdir()
    old = time.time() - 3 * 86_400
    os.utime(stale, (old, old))
    made = []
    for i in range(retention.INTERACT_TRACES_KEPT + 3):
        d = retention.new_interact_trace_dir()
        stamp = time.time() - 1000 + i
        os.utime(d, (stamp, stamp))
        made.append(d)
    kept = retention.run_dirs(retention.interact_traces_dir())
    assert len(kept) == retention.INTERACT_TRACES_KEPT
    assert made[-1] in kept and made[0] not in kept
    assert not stale.exists() and fresh.exists()
