"""``scripts/run_calibration.py`` removes its own containers and no others."""

from __future__ import annotations

import importlib.util
import re
from pathlib import Path
from types import SimpleNamespace

import pytest
from cua_bench import sandboxes
from cua_bench.targets import EnvSpec, Target

SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "run_calibration.py"

spec = importlib.util.spec_from_file_location("run_calibration", SCRIPT)
calibration = importlib.util.module_from_spec(spec)
spec.loader.exec_module(calibration)

MINE = calibration.CALIBRATION_ID


class FakeDocker:
    """Answers ``docker ps`` from ``containers`` and records everything else."""

    def __init__(self, containers):
        self.rows = [(f"{i:064x}", *row) for i, row in enumerate(containers, 1)]
        self.commands: list[list[str]] = []

    def __call__(self, argv, **_kwargs):
        if argv[:2] == ["docker", "ps"]:
            out = "".join("\t".join(row) + "\n" for row in self.rows)
            return SimpleNamespace(returncode=0, stdout=out, stderr="")
        self.commands.append(argv)
        return SimpleNamespace(returncode=0, stdout="", stderr="")


def test_only_this_calibrations_containers_are_removed(monkeypatch):
    docker = FakeDocker(
        [
            (f"{MINE}-0123abcd", "true"),
            ("cua-space-of-a-colleague", "true"),
            ("cua-calibration-ffffffffffffffff-0123abcd", "true"),  # another calibration
            (f"x{MINE}-0123abcd", "true"),
            (f"{MINE}-0123abcd-db", "true"),
            (f"{MINE}-89abcdef", ""),  # not made by the cua SDK
            ("cua-postgres", ""),
        ]
    )
    monkeypatch.setattr(calibration.subprocess, "run", docker)
    calibration.remove_lingering_containers()
    assert docker.commands == [
        ["docker", "stop", "--time", "10", f"{1:064x}"],
        ["docker", "rm", "-f", f"{1:064x}"],
    ]


def test_nothing_is_removed_when_only_others_containers_exist(monkeypatch):
    # They appeared after this script started: being new does not make them ours.
    docker = FakeDocker([("cua-new-space", "true"), ("cua-other", "")])
    monkeypatch.setattr(calibration.subprocess, "run", docker)
    calibration.remove_lingering_containers()
    assert docker.commands == []


def test_a_failing_or_missing_docker_removes_nothing(monkeypatch):
    def failing(argv, **_kwargs):
        assert argv[:2] == ["docker", "ps"]
        return SimpleNamespace(returncode=1, stdout=f"{1:064x}\t{MINE}-0123abcd\ttrue\n")

    monkeypatch.setattr(calibration.subprocess, "run", failing)
    calibration.remove_lingering_containers()

    def missing(argv, **_kwargs):
        raise FileNotFoundError("docker")

    monkeypatch.setattr(calibration.subprocess, "run", missing)
    calibration.remove_lingering_containers()


def test_runs_name_their_sandboxes_after_the_calibration(monkeypatch):
    seen = {}

    def cb(argv, *, env, **_kwargs):
        seen.update(env)
        return SimpleNamespace(stdout="  Run ID:  abcd1234\n", stderr="")

    monkeypatch.setattr(calibration.subprocess, "run", cb)
    assert calibration.start_run(Path("tasks/x"), "m", 1) == "abcd1234"
    assert seen[sandboxes.NAME_PREFIX_ENV] == MINE

    env_spec = EnvSpec(image="img", provider="local", os_type="linux", kind="container")
    target = Target(on="local")
    monkeypatch.delenv(sandboxes.NAME_PREFIX_ENV, raising=False)
    assert "name" not in sandboxes.ephemeral_kwargs(env_spec, target)
    monkeypatch.setenv(sandboxes.NAME_PREFIX_ENV, MINE)
    names = {sandboxes.ephemeral_kwargs(env_spec, target)["name"] for _ in range(5)}
    assert len(names) == 5
    assert all(re.fullmatch(re.escape(MINE) + "-[0-9a-f]{8}", n) and len(n) <= 64 for n in names)


def test_cleanup_runs_when_calibration_fails(monkeypatch):
    cleaned = []
    monkeypatch.setattr(calibration, "load_env", lambda: None)
    monkeypatch.setattr(calibration, "remove_lingering_containers", lambda: cleaned.append(1))

    def boom(_args):
        raise RuntimeError("boom")

    monkeypatch.setattr(calibration, "calibrate", boom)
    monkeypatch.setattr("sys.argv", ["run_calibration.py", "--tasks", "x"])
    with pytest.raises(RuntimeError, match="boom"):
        calibration.main()
    assert cleaned == [1]
