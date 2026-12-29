"""``runs.json``: a damaged file is reported, never wiped; writes are atomic and locked."""

import errno
import json
import os
import stat
import subprocess
import sys

import pytest
from cua_bench.sessions import manager


@pytest.fixture(autouse=True)
def runs_file(tmp_path, monkeypatch):
    path = tmp_path / "state" / "runs.json"
    monkeypatch.setattr(manager, "RUNS_FILE", path)
    return path


OPERATIONS = {
    "add": lambda: manager.add_session({"session_id": "new"}),
    "update": lambda: manager.update_session("a", {"status": "x"}),
    "remove": lambda: manager.remove_session("a"),
    "prune": lambda: manager.prune_sessions(lambda session: False),
    "list": lambda: manager.list_sessions(),
    "get": lambda: manager.get_session("a"),
}


@pytest.mark.parametrize("operation", OPERATIONS.values(), ids=OPERATIONS.keys())
@pytest.mark.parametrize(
    "damaged",
    [b'{"a": {"session_id": "a"', b"", b"\xff\xfe\x00", b"[]", b'{"a": 1}'],
    ids=["truncated", "empty", "binary", "list", "not-a-session"],
)
def test_damaged_state_raises_and_is_kept(runs_file, damaged, operation):
    runs_file.parent.mkdir()
    runs_file.write_bytes(damaged)
    with pytest.raises(manager.SessionStateError, match="runs.json"):
        operation()
    assert runs_file.read_bytes() == damaged


def test_unreadable_state_raises(runs_file):
    runs_file.mkdir(parents=True)  # reading a directory fails for every user
    with pytest.raises(manager.SessionStateError, match="cannot read"):
        manager.add_session({"session_id": "new"})


def test_missing_state_is_empty():
    assert manager.list_sessions() == []


@pytest.mark.skipif(os.name == "nt", reason="POSIX modes")
def test_state_is_private(runs_file):
    manager.add_session({"session_id": "a"})
    assert stat.S_IMODE(runs_file.stat().st_mode) == 0o600


def test_failed_write_keeps_the_old_state(runs_file, monkeypatch):
    manager.add_session({"session_id": "a"})
    before = runs_file.read_bytes()

    def full_disk(fd):
        raise OSError(errno.ENOSPC, "disk full")

    with monkeypatch.context() as patch:
        patch.setattr(manager.os, "fsync", full_disk)
        with pytest.raises(OSError, match="disk full"):
            manager.add_session({"session_id": "b"})
    assert runs_file.read_bytes() == before
    assert sorted(p.name for p in runs_file.parent.iterdir()) == ["runs.json", "runs.lock"]


def test_concurrent_processes_lose_no_session(runs_file):
    code = (
        "import sys; from pathlib import Path; from cua_bench.sessions import manager\n"
        "manager.RUNS_FILE = Path(sys.argv[1])\n"
        "for i in range(15): manager.add_session({'session_id': f'{sys.argv[2]}-{i}'})\n"
    )
    children = [
        subprocess.Popen([sys.executable, "-c", code, str(runs_file), str(n)]) for n in range(4)
    ]
    assert [child.wait(timeout=60) for child in children] == [0] * 4
    assert len(json.loads(runs_file.read_text())) == 60


def test_windows_lock_waits_until_it_is_free(monkeypatch):
    calls = []

    class FakeMsvcrt:
        LK_NBLCK, LK_UNLCK = "lock", "unlock"

        @staticmethod
        def locking(fd, mode, size):
            calls.append((mode, os.lseek(fd, 0, os.SEEK_CUR), size))
            if len(calls) < 3:
                raise OSError(errno.EACCES, "locked")

    monkeypatch.setattr(manager, "fcntl", None)
    monkeypatch.setattr(manager, "msvcrt", FakeMsvcrt, raising=False)
    manager.add_session({"session_id": "a"})
    assert calls == [("lock", 0, 1)] * 3 + [("unlock", 0, 1)]
