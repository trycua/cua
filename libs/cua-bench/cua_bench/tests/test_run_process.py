"""``cb run stop`` and ``cb prune --runs`` against live, dead and reused pids.

The only processes signalled here are children this file starts itself.
"""

from __future__ import annotations

import json
import os
import signal
import subprocess
import sys
import time
from pathlib import Path

import pytest
from cua_bench.cli.commands import run as run_cmd
from cua_bench.sessions import manager, process, session_status
from cua_bench.sessions.process import RunProcess, State

from .test_cli_golden import HELLO, cli_env, run_cb  # noqa: F401 - cli_env is a fixture

if sys.platform == "win32":  # pragma: no cover
    pytestmark = pytest.mark.skip("fcntl-based run bookkeeping")


@pytest.fixture
def runs(cli_env, tmp_path):  # noqa: F811
    root = tmp_path / "data" / "cua-bench" / "runs"
    root.mkdir(parents=True)
    return root


@pytest.fixture
def child():
    """A process of ours that runs until its stdin closes (or it is stopped)."""
    code = "import sys; print(1, flush=True); sys.stdin.read()"
    with subprocess.Popen(
        [sys.executable, "-c", code], stdin=subprocess.PIPE, stdout=subprocess.PIPE
    ) as proc:
        proc.stdout.readline()  # it has started, so its command line is final
        yield proc
        # Leaving closes stdin: no signal needed, and os.kill may be patched.


@pytest.fixture
def kills(monkeypatch):
    """Records os.kill instead of signalling anything."""
    sent = []
    monkeypatch.setattr(os, "kill", lambda pid, sig: sent.append((pid, sig)))
    return sent


def add_run(root, run_id, status="running", parent=None):
    run = (parent or root) / run_id
    out = run / "task_v0"
    out.mkdir(parents=True)
    (out / "run.log").write_text("log")
    manager.add_session(
        {"session_id": f"s-{run_id}", "run_id": run_id, "status": status, "output_dir": str(out)}
    )
    return run


def status(run_id):
    return manager.get_session(f"s-{run_id}")["status"]


def forge(run, **fields):
    path = run / process.PROCESS_FILE
    path.write_text(json.dumps({**json.loads(path.read_text()), **fields}))


# -- identity ----------------------------------------------------------------


def test_identity_of_live_dead_and_reused_pids(tmp_path, child):
    process.record(tmp_path, child.pid)
    assert process.check(tmp_path)[0] is State.RUNNING
    assert process.identify(child.pid) == process.identify(child.pid)

    forge(tmp_path, command="something else")
    assert process.check(tmp_path)[0] is State.UNVERIFIED and process.active(tmp_path)
    forge(tmp_path, started="another time")
    assert process.check(tmp_path)[0] is State.GONE and not process.active(tmp_path)

    process.record(tmp_path, child.pid)
    child.terminate()
    child.wait()
    assert process.check(tmp_path)[0] is State.GONE
    process.clear(tmp_path)
    assert process.check(tmp_path) == (State.ABSENT, None)
    process.clear(tmp_path)


def test_a_zombie_is_not_running(tmp_path):
    code = "import sys; sys.stdin.read()"
    proc = subprocess.Popen([sys.executable, "-c", code], stdin=subprocess.PIPE)
    process.record(tmp_path, proc.pid)
    proc.stdin.close()
    deadline = time.monotonic() + 20
    while process.check(tmp_path)[0] is not State.GONE and time.monotonic() < deadline:
        time.sleep(0.02)
    # It exited and nobody has reaped it, so its pid is still taken.
    assert process.check(tmp_path)[0] is State.GONE
    assert proc.returncode is None
    os.kill(proc.pid, 0)
    proc.wait()


def test_an_unreadable_process_table_proves_nothing(tmp_path, monkeypatch):
    process.record(tmp_path)

    def broken(pid):
        raise process.CannotInspect("no ps")

    monkeypatch.setattr(process, "identify", broken)
    assert process.check(tmp_path)[0] is State.UNVERIFIED and process.active(tmp_path)


def test_linux_identity_comes_from_proc(tmp_path, monkeypatch):
    def fake_proc(path):
        return tmp_path / str(path).lstrip("/")

    def write(path, text):
        fake_proc(path).parent.mkdir(parents=True, exist_ok=True)
        fake_proc(path).write_text(text)

    # Fields 3 (state) to 22 (start time) follow a name that may hold ")".
    fields = " ".join(["{state}", *(str(n) for n in range(4, 22)), "987654", "23"])
    write("/proc/sys/kernel/random/boot_id", "boot-1\n")
    write("/proc/7/stat", "7 (a) R (b) " + fields.format(state="S"))
    write("/proc/7/cmdline", "python3\0-m\0x y\0")
    write("/proc/8/stat", "8 (cb) " + fields.format(state="Z"))
    write("/proc/8/cmdline", "")
    monkeypatch.setattr(process, "Path", fake_proc)
    with pytest.raises(process.CannotInspect):  # no /proc/self: not mounted
        process._identify_linux(9)
    write("/proc/self/stat", "")
    assert process._identify_linux(7) == RunProcess(7, "boot-1:987654", "python3 -m x y")
    assert process._identify_linux(8) is None
    assert process._identify_linux(9) is None


def test_linux_missing_boot_id_and_malformed_stat_cannot_inspect(tmp_path, monkeypatch):
    def fake_proc(path):
        return tmp_path / str(path).lstrip("/")

    def write(path, text):
        fake_proc(path).parent.mkdir(parents=True, exist_ok=True)
        fake_proc(path).write_text(text)

    fields_20 = " ".join(["S", *(str(n) for n in range(4, 22)), "987654"])
    write("/proc/self/stat", "")
    write("/proc/7/stat", "7 (cb) " + fields_20)
    write("/proc/7/cmdline", "python3\0")
    monkeypatch.setattr(process, "Path", fake_proc)

    # Missing boot_id must raise CannotInspect, never return None (State.GONE).
    with pytest.raises(process.CannotInspect):
        process._identify_linux(7)

    # Empty boot_id also fails closed.
    write("/proc/sys/kernel/random/boot_id", "   \n")
    with pytest.raises(process.CannotInspect):
        process._identify_linux(7)

    # Unreadable boot_id (directory) fails closed.
    fake_proc("/proc/sys/kernel/random/boot_id").unlink()
    fake_proc("/proc/sys/kernel/random/boot_id").mkdir()
    with pytest.raises(process.CannotInspect):
        process._identify_linux(7)

    fake_proc("/proc/sys/kernel/random/boot_id").rmdir()
    write("/proc/sys/kernel/random/boot_id", "boot-1\n")
    # Exactly 20 fields after ")" succeeds.
    assert process._identify_linux(7) == RunProcess(7, "boot-1:987654", "python3")

    fields_19 = " ".join(["S", *(str(n) for n in range(4, 22))])
    for bad_stat in [
        "",
        "7 (cb)",
        "7 (cb) S 1 2 3",
        "7 (cb) " + fields_19,
        "7 cb " + fields_20,
    ]:
        write("/proc/7/stat", bad_stat)
        with pytest.raises(process.CannotInspect):
            process._identify_linux(7)


def test_macos_python_changing_its_executable_path_is_the_same_run():
    before = "/x/bin/python3 -m cua_bench.cli.main run t --run-id a"
    after = "/x/Python.app/Contents/MacOS/Python -m cua_bench.cli.main run t --run-id a"
    assert process._signature(before) == process._signature(after)
    assert process._signature(before) != process._signature(before + "b")


# -- cb run stop -------------------------------------------------------------


@pytest.mark.parametrize("pid", ["1", "0", "-1", "-4242", "", "junk"])
def test_stop_refuses_pids_that_are_not_one_process(runs, kills, pid, capsys):
    run = add_run(runs, "r1")
    (run / process.PID_FILE).write_text(pid)
    assert run_cb(["run", "stop", "r1"]) == 1
    assert kills == [] and status("r1") == "running"
    assert "not stopping" in capsys.readouterr().out


def test_stop_refuses_pid_1_even_when_it_matches(runs, kills, monkeypatch):
    run = add_run(runs, "r1")
    init = RunProcess(1, "boot", "/sbin/init")
    monkeypatch.setattr(process, "identify", lambda pid: init)
    process.record(run, 1)
    assert process.compare(init) is State.UNVERIFIED
    assert process.check(run) == (State.UNVERIFIED, None)
    assert run_cb(["run", "stop", "r1"]) == 1
    assert kills == []


@pytest.mark.parametrize("pid", [1, 0, -1, -4242, True, False])
def test_compare_refuses_system_and_non_int_pids(monkeypatch, pid):
    def should_not_inspect(_pid):
        raise AssertionError("identify should not be called for invalid pids")

    monkeypatch.setattr(process, "identify", should_not_inspect)
    assert process.compare(RunProcess(pid, "boot", "cmd")) is State.UNVERIFIED


@pytest.mark.parametrize(
    "raw",
    [b"", b"junk", b"\xff\xfe", b"1", b"0", b"-1", b"-4242"],
)
def test_corrupt_or_invalid_pid_file_is_unverified(tmp_path, raw):
    assert process.check(tmp_path) == (State.ABSENT, None)
    (tmp_path / process.PID_FILE).write_bytes(raw)
    assert process.check(tmp_path) == (State.UNVERIFIED, None)
    assert process.active(tmp_path)


def test_unreadable_pid_file_is_unverified(tmp_path, monkeypatch):
    pid_file = tmp_path / process.PID_FILE
    pid_file.write_text("99999")
    real_read_text = type(pid_file).read_text

    def deny(self, *args, **kwargs):
        if self == pid_file:
            raise PermissionError("denied")
        return real_read_text(self, *args, **kwargs)

    monkeypatch.setattr(type(pid_file), "read_text", deny)
    assert process.check(tmp_path) == (State.UNVERIFIED, None)
    assert process.active(tmp_path)


@pytest.mark.parametrize(
    "make_payload",
    [
        lambda _pid: {"pid": True, "started": "t", "command": "c"},
        lambda _pid: {"pid": False, "started": "t", "command": "c"},
        lambda pid: {"pid": str(pid), "started": "t", "command": "c"},
        lambda pid: {"pid": float(pid), "started": "t", "command": "c"},
        lambda pid: {"pid": pid, "started": 123, "command": "c"},
        lambda pid: {"pid": pid, "started": ["t"], "command": "c"},
        lambda pid: {"pid": pid, "started": "t", "command": 123},
        lambda pid: {"pid": pid, "started": None, "command": "c"},
        lambda pid: {"pid": pid, "started": "t", "command": None},
        lambda pid: {"pid": pid},
        lambda _pid: [1, 2, 3],
    ],
)
def test_recorded_rejects_malformed_process_json_types(tmp_path, child, make_payload):
    process.record(tmp_path, child.pid)
    (tmp_path / process.PROCESS_FILE).write_text(json.dumps(make_payload(child.pid)))
    assert process.check(tmp_path) == (State.UNVERIFIED, RunProcess(child.pid))
    assert process.active(tmp_path)


def test_stop_never_signals_a_reused_pid(runs, kills, child, capsys):
    run = add_run(runs, "r1")
    process.record(run, child.pid)
    forge(run, started="when the crashed run started")
    assert run_cb(["run", "stop", "r1"]) == 0
    assert kills == [] and child.poll() is None
    assert "already gone" in capsys.readouterr().out and status("r1") == "cancelled"


@pytest.mark.parametrize("how", ["other command", "no record", "other pid recorded"])
def test_stop_refuses_a_process_it_cannot_verify(runs, kills, child, how):
    run = add_run(runs, "r1")
    process.record(run, child.pid)
    if how == "other command":
        forge(run, command="cb run something")
    elif how == "no record":  # a run started by cua-bench 0.4.51 or older
        (run / process.PROCESS_FILE).unlink()
    else:
        forge(run, pid=child.pid + 1)
    assert run_cb(["run", "stop", "r1"]) == 1
    assert kills == [] and status("r1") == "running"


def test_stop_terminates_the_run_it_recorded(runs, child):
    run = add_run(runs, "r1")
    process.record(run, child.pid)
    assert run_cb(["run", "stop", "r1"]) == 0
    assert child.wait(10) == -signal.SIGTERM
    assert status("r1") == "cancelled"


def test_stop_reports_a_run_that_does_not_exit(runs, kills, child, monkeypatch):
    run = add_run(runs, "r1")
    process.record(run, child.pid)
    monkeypatch.setattr(run_cmd.time, "sleep", lambda _s: None)
    monkeypatch.setattr(process, "compare", lambda recorded: State.RUNNING)
    assert run_cb(["run", "stop", "r1"]) == 1
    assert kills == [(child.pid, signal.SIGTERM)] and status("r1") == "running"


def test_stop_does_not_signal_a_later_run_in_the_same_output_dir(runs, kills, child, capsys):
    shared = add_run(runs, "shared", status="completed")
    for run_id, state in (("first", "running"), ("queued", "queued"), ("second", "running")):
        manager.add_session(
            {
                "session_id": f"s-{run_id}",
                "run_id": run_id,
                "status": state,
                "output_dir": str(shared / "task_v0"),
            }
        )
    process.record(shared, child.pid, "second")
    result = {"session_id": "s-second", "status": "completed", "reward": 1.0}
    (shared / "task_v0" / "result.json").write_text(json.dumps(result))

    for run_id in ("first", "queued"):
        assert session_status(manager.get_session(f"s-{run_id}"))["status"] == "failed"
        assert run_cb(["run", "stop", run_id]) == 0
        # The second run's result is not taken for this one's.
        assert status(run_id) == "cancelled"
    assert kills == [] and child.poll() is None
    assert "another run" in capsys.readouterr().out
    assert status("second") == "running"


def test_stop_tells_runs_apart_by_pid_without_a_recorded_run_id(runs, kills, child):
    run = add_run(runs, "r1")  # cua-bench 0.4.86 and older record no run id
    manager.update_session("s-r1", {"pid": child.pid + 1})
    process.record(run, child.pid)
    assert run_cb(["run", "stop", "r1"]) == 0
    assert kills == [] and status("r1") == "cancelled"


def leave_relative_run(tmp_path, monkeypatch, child):
    """A live run started with ``--output-dir results``, seen from another directory."""
    for name in ("started-here", "elsewhere"):
        (tmp_path / name).mkdir()
    monkeypatch.chdir(tmp_path / "started-here")
    run = add_run(None, "r1", parent=Path("results"))
    process.record(run, child.pid)
    monkeypatch.chdir(tmp_path / "elsewhere")


def test_stop_from_another_directory_stops_the_run(runs, tmp_path, child, monkeypatch):
    leave_relative_run(tmp_path, monkeypatch, child)
    assert run_cb(["run", "stop", "r1"]) == 0
    assert child.poll() == -signal.SIGTERM
    assert status("r1") == "cancelled"


# -- cb prune --runs ---------------------------------------------------------


@pytest.mark.parametrize(
    "argv", [["--runs", "--force"], ["--all", "--force"], ["--runs", "--keep", "0"]]
)
def test_prune_never_deletes_a_live_run(runs, tmp_path, child, argv, capsys):
    live = add_run(runs, "live")
    process.record(live, child.pid)
    old = add_run(runs, "old", status="completed")
    crashed = add_run(runs, "crashed")
    process.record(crashed, child.pid)
    forge(crashed, started="before the pid was reused")
    legacy = add_run(runs, "legacy")  # started by cua-bench 0.4.51 or older
    (legacy / process.PID_FILE).write_text(str(child.pid))
    nested = add_run(runs, "nested", parent=runs / "group")
    process.record(nested, child.pid)

    assert run_cb(["prune", *argv]) == 0
    for run in (live, legacy, nested):
        assert (run / "task_v0" / "run.log").exists(), run
    assert not old.exists() and not crashed.exists()
    assert child.poll() is None
    if "--force" in argv:
        kept = {s["run_id"] for s in manager.list_sessions()}
        assert kept == {"live", "legacy", "nested"}
        assert "still running" in capsys.readouterr().out


def test_prune_keeps_the_registry_entry_of_a_live_run_elsewhere(runs, tmp_path, child):
    elsewhere = add_run(runs, "custom", parent=tmp_path / "output-dir")
    process.record(elsewhere, child.pid)
    assert run_cb(["prune", "--runs", "--force"]) == 0
    assert [s["run_id"] for s in manager.list_sessions()] == ["custom"]
    child.terminate()
    child.wait()
    assert run_cb(["prune", "--runs", "--force"]) == 0
    assert not manager.RUNS_FILE.exists()
    assert (elsewhere / "task_v0" / "run.log").exists()  # not in the runs directory


def test_prune_from_another_directory_keeps_a_live_run(runs, tmp_path, child, monkeypatch):
    leave_relative_run(tmp_path, monkeypatch, child)
    assert run_cb(["prune", "--runs", "--force"]) == 0
    assert [s["run_id"] for s in manager.list_sessions()] == ["r1"]


def test_prune_does_not_follow_links_out_of_the_runs_directory(runs, tmp_path):
    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "keep").write_text("x")
    (runs / "link").symlink_to(outside)
    (runs / "stray.txt").write_text("x")
    assert run_cb(["prune", "--runs", "--force"]) == 0
    assert list(runs.iterdir()) == [] and (outside / "keep").exists()


def test_prune_keeps_runs_with_unreadable_corrupt_or_invalid_pid_files(runs):
    old = add_run(runs, "old", status="completed")
    corrupt = add_run(runs, "corrupt")
    (corrupt / process.PID_FILE).write_text("not-a-pid")
    sys_pid = add_run(runs, "syspid")
    (sys_pid / process.PID_FILE).write_text("1")
    unreadable = add_run(runs, "unreadable")
    (unreadable / process.PID_FILE).mkdir()  # IsADirectoryError (OSError)

    assert run_cb(["prune", "--runs", "--force"]) == 0
    assert not old.exists()
    for run in (corrupt, sys_pid, unreadable):
        assert run.exists(), run
    assert {s["run_id"] for s in manager.list_sessions()} == {"corrupt", "syspid", "unreadable"}


# -- cb run records itself ---------------------------------------------------


def test_a_run_is_recorded_before_it_is_listed_and_cleared_after(cli_env, tmp_path, monkeypatch):  # noqa: F811
    out = tmp_path / "out"
    states = []
    add_session = manager.add_session

    def add(session):
        states.append(process.check(out)[0])
        add_session(session)

    monkeypatch.setattr(manager, "add_session", add)
    assert run_cb(["run", str(HELLO), "--output-dir", str(out)]) == 0
    assert states and set(states) == {State.RUNNING}
    assert process.check(out) == (State.ABSENT, None)


def test_a_run_does_not_start_in_the_directory_of_a_live_run(cli_env, tmp_path, child, capsys):  # noqa: F811
    out = tmp_path / "out"
    out.mkdir()
    (out / "summary.json").write_text("{}")
    process.record(out, child.pid, "first")
    argv = ["run", str(HELLO), "--run-id", "second", "--output-dir", str(out)]
    assert run_cb(argv) == 1
    assert "still using" in capsys.readouterr().out
    assert process.check(out)[1].run_id == "first"
    assert (out / "summary.json").exists() and manager.list_sessions() == []

    child.terminate()
    child.wait()
    assert run_cb(argv) == 0


def test_logs_from_another_directory(cli_env, tmp_path, monkeypatch, capsys):  # noqa: F811
    monkeypatch.chdir(tmp_path)
    assert run_cb(["run", str(HELLO), "--run-id", "r1", "--output-dir", "results"]) == 0
    (tmp_path / "elsewhere").mkdir()
    monkeypatch.chdir(tmp_path / "elsewhere")
    capsys.readouterr()
    assert run_cb(["run", "logs", "r1"]) == 0
    assert "completed successfully" in capsys.readouterr().out


def test_a_detached_run_records_the_child(cli_env, tmp_path, child, monkeypatch):  # noqa: F811
    out = tmp_path / "out"
    monkeypatch.setattr(run_cmd.subprocess, "Popen", lambda *a, **k: child)
    # process.identify runs `ps` through the same subprocess module.
    monkeypatch.setattr(process, "identify", lambda pid: RunProcess(pid, "t", "c"))
    assert run_cb(["run", str(HELLO), "--detach", "--output-dir", str(out)]) == 0
    state, recorded = process.check(out)
    assert (state, recorded) == (State.RUNNING, RunProcess(child.pid, "t", "c"))
    assert recorded.run_id == manager.list_sessions()[0]["run_id"]
