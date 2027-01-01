"""``cb prune`` and retention report what they could not delete."""

import os
import shutil
import time

import pytest
from cua_bench import retention
from cua_bench.cli.commands import prune
from cua_bench.retention import Retention

from .test_cli_golden import cli_env, run_cb  # noqa: F401

DAY = 86_400


@pytest.fixture
def stuck(monkeypatch):
    """Files named ``stuck`` cannot be deleted, as in a directory of another user."""
    unlink = os.unlink

    def refuse(path, *args, **kwargs):
        if os.path.basename(os.fspath(path)) == "stuck":
            raise PermissionError(13, "Permission denied", os.fspath(path))
        return unlink(path, *args, **kwargs)

    monkeypatch.setattr(os, "unlink", refuse)


def make_run(root, name, age_days, *files):
    run = root / name
    run.mkdir(parents=True)
    for file in files:
        (run / file).write_bytes(b"x" * 1024)
    stamp = time.time() - age_days * DAY
    os.utime(run, (stamp, stamp))
    return run


@pytest.mark.parametrize("limit", [["--keep", "1"], ["--older-than", "2"]])
def test_retention_reports_a_run_it_could_not_delete(
    cli_env,  # noqa: F811
    stuck,
    capsys,
    limit,
):
    runs = prune.get_runs_dir()
    new = make_run(runs, "new", 1, "a")
    gone = make_run(runs, "gone", 5, "a")
    kept = make_run(runs, "kept", 9, "a", "stuck", "z")

    assert run_cb(["prune", "--runs", *limit]) == 1

    out = capsys.readouterr().out
    assert f"Failed to remove {kept}" in out and "Permission denied" in out
    assert f"Removed {kept}" not in out and f"Removed {gone}" in out
    # One run of 1 KiB, and the two files of the other that could be deleted.
    assert "Removed 1 run(s), 3.0 KiB" in out
    assert new.exists() and not gone.exists()
    assert [p.name for p in kept.iterdir()] == ["stuck"]


def test_a_stuck_run_does_not_stop_the_other_stores(cli_env, stuck, capsys):  # noqa: F811
    make_run(prune.get_runs_dir(), "kept", 9, "stuck")
    images = prune.get_images_base_path()
    (images / "old").mkdir(parents=True)

    assert run_cb(["prune", "--all", "--force", "--keep", "0"]) == 1
    assert not images.exists()


@pytest.mark.parametrize("store", ["runs", "images", "overlays"])
def test_prune_exits_1_when_a_store_could_not_be_removed(
    cli_env,  # noqa: F811
    stuck,
    capsys,
    store,
):
    entry = make_run(prune.get_data_dir() / store, "kept", 9, "stuck")
    assert run_cb(["prune", f"--{store}", "--force"]) == 1
    assert "Failed" in capsys.readouterr().out and entry.exists()


def test_apply_returns_only_the_runs_that_are_gone(tmp_path, stuck):
    gone = make_run(tmp_path, "gone", 5, "a")
    make_run(tmp_path, "kept", 9, "stuck")
    assert retention.apply(tmp_path, Retention(keep_runs=0)) == [gone]


def test_a_run_another_process_deletes_meanwhile_is_not_a_failure(tmp_path, monkeypatch):
    run = make_run(tmp_path, "run", 5, "a", "b")
    rmtree, unlink = shutil.rmtree, os.unlink

    def deleted_meanwhile(path, *args, **kwargs):
        monkeypatch.setattr(os, "unlink", unlink)
        rmtree(run)
        return unlink(path, *args, **kwargs)

    monkeypatch.setattr(os, "unlink", deleted_meanwhile)
    assert retention.remove_tree(run) is None
    assert not run.exists()
