"""State files may hold tokens: private, whole or absent, and never a symlink."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import textwrap
import threading
from pathlib import Path

import pytest
from cua_sandbox import sandbox_state

posix_only = pytest.mark.skipif(os.name != "posix", reason="POSIX modes and flock")


def save(name="box", **fields):
    sandbox_state.save(
        name, runtime_type="docker", image={}, host="127.0.0.1", api_port=3211, **fields
    )


def state_file(name="box") -> Path:
    return sandbox_state.state_dir() / f"{name}.json"


def mode(path: Path) -> int:
    return stat.S_IMODE(path.stat().st_mode)


@pytest.fixture
def loose_umask():
    old = os.umask(0)
    yield
    os.umask(old)


@posix_only
def test_new_state_is_private_whatever_the_umask(loose_umask):
    save()
    sandbox_state.update("box", env_token="secret")
    assert mode(sandbox_state.state_dir()) == 0o700
    assert mode(state_file()) == 0o600
    assert mode(sandbox_state.state_dir() / ".lock") == 0o600


@posix_only
def test_the_content_is_only_ever_written_to_a_private_file(loose_umask, monkeypatch):
    seen = []
    write_text = Path.write_text

    def spy(path, *args, **kwargs):
        seen.append((path, mode(path), path.stat().st_size))
        return write_text(path, *args, **kwargs)

    save()
    monkeypatch.setattr(Path, "write_text", spy)
    sandbox_state.update("box", env_token="secret")
    save()
    assert [(m, size) for _, m, size in seen] == [(0o600, 0)] * 2
    assert state_file() not in [path for path, _, _ in seen]


@posix_only
@pytest.mark.parametrize("use", [sandbox_state.load, lambda name: sandbox_state.list_all()])
def test_reading_tightens_what_an_older_release_wrote(use):
    directory = sandbox_state.state_dir()
    directory.mkdir(parents=True)
    state_file().write_text('{"name": "box", "env_token": "secret"}')
    directory.chmod(0o755)
    state_file().chmod(0o644)
    assert use("box")
    assert mode(directory) == 0o700 and mode(state_file()) == 0o600


def test_update_keeps_other_fields_and_ignores_unknown_sandboxes():
    save(vnc_port=5900)
    sandbox_state.update("box", status="suspended")
    state = sandbox_state.load("box")
    assert (state["status"], state["vnc_port"]) == ("suspended", 5900)
    sandbox_state.update("other", status="running")
    assert sandbox_state.load("other") is None
    sandbox_state.delete("box")
    assert sandbox_state.load("box") is None and sandbox_state.list_all() == []


def test_reading_and_deleting_do_not_create_the_directory():
    assert sandbox_state.load("box") is None and sandbox_state.list_all() == []
    sandbox_state.update("box", status="running")
    sandbox_state.delete("box")
    assert not sandbox_state.state_dir().exists()


@pytest.mark.parametrize("content", [b"", b'{"name": "b', b"[]", b"\xff"])
def test_a_damaged_record_is_no_record(content):
    save()
    state_file().write_bytes(content)
    assert sandbox_state.load("box") is None and sandbox_state.list_all() == []


# -- symlinks ------------------------------------------------------------------


@pytest.fixture
def victim(tmp_path) -> Path:
    path = tmp_path / "victim.json"
    path.write_text('{"name": "victim"}')
    path.chmod(0o644)
    return path


@pytest.mark.parametrize("dangling", [False, True])
def test_a_symlinked_state_file_is_refused(victim, dangling):
    save("other")
    if dangling:
        victim.unlink()
    state_file().symlink_to(victim)
    for use in (save, lambda: sandbox_state.load("box"), lambda: sandbox_state.update("box", a=1)):
        with pytest.raises(sandbox_state.UnsafeStatePathError):
            use()
    assert [s["name"] for s in sandbox_state.list_all()] == ["other"]
    assert victim.exists() != dangling
    if not dangling:
        assert victim.read_text() == '{"name": "victim"}'
        if os.name == "posix":
            assert mode(victim) == 0o644
    sandbox_state.delete("box")  # removes the link, not what it names
    assert not state_file().is_symlink() and victim.exists() != dangling


def test_a_symlinked_lock_file_is_refused(victim):
    sandbox_state.state_dir().mkdir(parents=True)
    (sandbox_state.state_dir() / ".lock").symlink_to(victim)
    with pytest.raises(sandbox_state.UnsafeStatePathError):
        save()
    assert victim.read_text() == '{"name": "victim"}' and not state_file().exists()


def test_a_symlinked_state_directory_is_refused(tmp_path):
    elsewhere = tmp_path / "elsewhere"
    elsewhere.mkdir(mode=0o755)
    (elsewhere / "box.json").write_text('{"name": "box"}')
    sandbox_state.state_dir().symlink_to(elsewhere, target_is_directory=True)
    for use in (
        save,
        sandbox_state.list_all,
        lambda: sandbox_state.load("box"),
        lambda: sandbox_state.update("box", a=1),
        lambda: sandbox_state.delete("box"),
    ):
        with pytest.raises(sandbox_state.UnsafeStatePathError):
            use()
    assert [p.name for p in elsewhere.iterdir()] == ["box.json"]
    assert (elsewhere / "box.json").read_text() == '{"name": "box"}'


@posix_only
def test_a_fifo_is_refused_without_waiting_for_a_writer():
    save("other")
    os.mkfifo(state_file())
    with pytest.raises(sandbox_state.UnsafeStatePathError):
        sandbox_state.load("box")


# -- interrupted and concurrent writers ----------------------------------------


@pytest.mark.parametrize("error", [OSError, KeyboardInterrupt])
@pytest.mark.parametrize("step", ["write_text", "replace"])
def test_an_interrupted_write_keeps_the_old_record(monkeypatch, error, step):
    save()
    before = state_file().read_bytes()

    def half(path, text, **kwargs):
        path.write_bytes(text[:20].encode())
        raise error

    def fail(*args):
        raise error

    with monkeypatch.context() as patch:
        if step == "write_text":
            patch.setattr(Path, "write_text", half)
        else:
            patch.setattr(os, "replace", fail)
        with pytest.raises(error):
            sandbox_state.update("box", status="stopped")
    assert state_file().read_bytes() == before
    assert sorted(p.name for p in sandbox_state.state_dir().iterdir()) == [".lock", "box.json"]
    sandbox_state.update("box", status="stopped")  # the lock was released
    assert sandbox_state.load("box")["status"] == "stopped"


def test_concurrent_processes_lose_no_update_and_readers_see_whole_records():
    save()
    sandbox_state.update("box", env_token="x" * 20_000)
    writer = textwrap.dedent("""
        import sys
        from cua_sandbox import sandbox_state
        for i in range(25):
            sandbox_state.update("box", **{f"w{sys.argv[1]}_{i}": i})
        """)
    processes = [subprocess.Popen([sys.executable, "-c", writer, str(n)]) for n in range(4)]
    reads = 0
    while any(p.poll() is None for p in processes):
        state = sandbox_state.load("box")
        assert state is not None and len(state["env_token"]) == 20_000
        reads += 1
    assert [p.returncode for p in processes] == [0] * 4 and reads
    state = sandbox_state.load("box")
    assert all(state.get(f"w{n}_{i}") == i for n in range(4) for i in range(25))


@posix_only
def test_writers_wait_for_the_lock_the_rust_core_takes():
    import fcntl

    save()
    threads = [
        threading.Thread(target=sandbox_state.update, args=("box",), kwargs={"status": "stopped"}),
        threading.Thread(target=sandbox_state.delete, args=("box",)),
    ]
    for thread in threads:
        # What Rust's File::lock() does with <state dir>/.lock.
        with open(sandbox_state.state_dir() / ".lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            before = state_file().read_bytes()
            thread.start()
            thread.join(0.2)
            assert thread.is_alive() and state_file().read_bytes() == before
        thread.join(10)
        assert not thread.is_alive()
    assert not state_file().exists()


def test_the_format_the_rust_core_reads_is_unchanged():
    save(exposed_ports={3000: 41041})
    text = state_file().read_text()
    assert text == json.dumps(json.loads(text), indent=2)
    assert list(json.loads(text))[:5] == ["name", "runtime_type", "image", "host", "api_port"]
