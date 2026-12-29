"""The memory-budget wrapper never leaves the command it started running."""

import os
from pathlib import Path
import signal
import subprocess
import sys
import time

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "rss-budget.py"
# Prints its own pid, then outlives any test that fails to stop it by a minute at most.
COMMAND = [sys.executable, "-c", "import os,time; print(os.getpid(), flush=True); time.sleep(60)"]


def start(*, budget="4096", env=None):
    return subprocess.Popen(
        [sys.executable, str(SCRIPT), "--budget-mb", budget, "--interval", "0.1", "--", *COMMAND],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=env,
    )


def is_running(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def assert_stops(pid):
    deadline = time.monotonic() + 10
    while is_running(pid):
        assert time.monotonic() < deadline, "the wrapped command is still running"
        time.sleep(0.05)


@pytest.mark.parametrize("signum", [signal.SIGINT, signal.SIGTERM])
def test_stopping_the_wrapper_stops_the_command(signum):
    wrapper = start()
    command = int(wrapper.stdout.readline())
    # Let the first sample finish, so the signal lands in the monitoring loop.
    time.sleep(0.5)
    wrapper.send_signal(signum)
    assert wrapper.wait(timeout=15) == 128 + signum
    assert_stops(command)


def test_exceeding_the_budget_stops_the_command_with_status_99():
    wrapper = start(budget="0")
    assert wrapper.wait(timeout=15) == 99


def test_a_failed_measurement_fails_the_run_instead_of_reporting_zero(tmp_path):
    ps = tmp_path / "ps"
    ps.write_text("#!/bin/sh\nexit 1\n")
    ps.chmod(0o755)
    wrapper = start(env={**os.environ, "PATH": f"{tmp_path}:{os.environ['PATH']}"})
    assert wrapper.wait(timeout=15) not in (0, 99)
    if line := wrapper.stdout.readline():
        assert_stops(int(line))
