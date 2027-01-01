"""What must survive a failure: a sandbox whose delete failed, the records
file, and a template while it is rebuilt. Each on both API surfaces."""

from __future__ import annotations

import asyncio
import contextlib
import errno
import inspect
import json
import multiprocessing
import os
import sys
import threading
import time
import types
from datetime import datetime, timezone

import pytest
from e2b import (
    AsyncSandbox,
    AsyncTemplate,
    Sandbox,
    SandboxException,
    Template,
    _backend,
)
from e2b._backend import CuaBackend, StateFileError, set_backend
from e2b.exceptions import BuildException
from e2b.sandbox_sync._loop import Loop
from e2b.template import _engine
from e2b.template.main import TemplateBase
from fake_backend import FakeBackend, NotFound, Transport


def do(x):
    """The result of a call on either surface."""
    return Loop.run(x) if inspect.isawaitable(x) else x


@pytest.fixture(params=["async", "sync"])
def surface(request, monkeypatch):
    monkeypatch.setattr(TemplateBase, "_logs_refresh_frequency", 0.01)
    if request.param == "async":
        return types.SimpleNamespace(Sandbox=AsyncSandbox, Template=AsyncTemplate)
    return types.SimpleNamespace(Sandbox=Sandbox, Template=Template)


@pytest.fixture
def backend():
    b = FakeBackend()
    b.permissive = True
    set_backend(b)
    yield b
    set_backend(None)


@pytest.fixture
def home(monkeypatch, tmp_path):
    monkeypatch.setenv("CUA_HOME", str(tmp_path))
    return tmp_path


# -- a delete that fails ------------------------------------------------------


def _fail_deletes(machine, *errors):
    """The next deletes of `machine` raise `errors`, then it works."""
    left, real = list(errors), machine.delete

    async def delete():
        if left:
            raise left.pop(0)
        return await real()

    machine.delete = delete


def test_a_failed_kill_can_be_repeated(backend, surface):
    sb = do(surface.Sandbox.create("w", timeout=300))
    m = backend.machines[sb.sandbox_id]
    _fail_deletes(m, Transport("connection reset"), Transport("connection reset"))
    for _ in range(2):
        with pytest.raises(SandboxException, match="connection reset"):
            do(sb.kill())
        assert backend.record(sb.sandbox_id) and not m.deleted
        assert do(sb.commands.run("echo hi")).stdout == "hi\n"  # still a usable handle
    assert do(sb.kill()) is True
    assert m.deleted and backend.record(sb.sandbox_id) == {}
    assert do(sb.kill()) is False
    with pytest.raises(Exception, match="was not found"):
        do(sb.commands.run("echo hi"))


def test_a_kill_that_times_out_can_be_repeated(backend, surface):
    sb = do(surface.Sandbox.create("w"))
    m = backend.machines[sb.sandbox_id]
    real = m.delete

    async def slow():
        await asyncio.sleep(60)

    m.delete = slow
    with pytest.raises(SandboxException, match="timed out"):
        do(sb.kill(request_timeout=0.05))
    m.delete = real
    assert do(sb.kill()) is True and m.deleted


def test_a_sandbox_that_is_already_gone_is_not_killed_again(backend, surface):
    sb = do(surface.Sandbox.create("w"))
    _fail_deletes(backend.machines[sb.sandbox_id], NotFound("no such space"))
    assert do(sb.kill()) is False
    assert do(sb.kill()) is False  # not asked for a second time: that would succeed
    assert not backend.machines[sb.sandbox_id].deleted


def test_a_failed_kill_by_id_keeps_the_record(backend, surface, monkeypatch):
    sb = do(surface.Sandbox.create("w"))
    real = backend.kill

    async def broken(sandbox_id):
        raise Transport("connection reset")

    monkeypatch.setattr(backend, "kill", broken)
    with pytest.raises(SandboxException, match="connection reset"):
        do(surface.Sandbox.kill(sb.sandbox_id))
    assert backend.record(sb.sandbox_id)
    monkeypatch.setattr(backend, "kill", real)
    assert do(surface.Sandbox.kill(sb.sandbox_id)) is True
    assert backend.record(sb.sandbox_id) == {}


async def test_concurrent_kills_delete_once(backend):
    sb = await AsyncSandbox.create("w")
    m = backend.machines[sb.sandbox_id]
    real, calls = m.delete, []

    async def delete():
        calls.append(1)
        await asyncio.sleep(0.02)
        return await real()

    m.delete = delete
    assert sorted(await asyncio.gather(sb.kill(), sb.kill())) == [False, True]
    assert len(calls) == 1


def _no_daemon(machine):
    """An embedded runtime: the handles keep the time themselves."""

    async def set_lifetime(seconds, on_expire):
        machine.lifetime = (seconds, on_expire)
        return False

    machine.set_lifetime = set_lifetime


async def test_a_failed_kill_keeps_the_local_lifetime_and_expiry_is_retried(backend, monkeypatch):
    monkeypatch.setattr("e2b.sandbox_async.main.EXPIRE_RETRY_S", 0.02)
    sb = await AsyncSandbox.create("w")
    m = backend.machines[sb.sandbox_id]
    _no_daemon(m)
    _fail_deletes(m, Transport("one"), Transport("two"))
    await sb._set_lifetime(0.05)
    with pytest.raises(SandboxException):
        await sb.kill()
    for _ in range(100):
        if m.deleted:
            break
        await asyncio.sleep(0.01)
    assert m.deleted


async def test_a_lifetime_extended_through_another_handle_is_not_cut_short(backend):
    sb = await AsyncSandbox.create("w")
    m = backend.machines[sb.sandbox_id]
    _no_daemon(m)
    await sb._set_lifetime(0.05)
    await AsyncSandbox.set_timeout(sb.sandbox_id, 60)
    await asyncio.sleep(0.15)
    assert not m.deleted and not sb._expired()
    # The first handle still ends it at the new time.
    backend.annotate(sb.sandbox_id, end_at=datetime.now(timezone.utc).isoformat())
    await sb._expire(0)
    assert m.deleted


@pytest.mark.parametrize("daemon", [True, False])
@pytest.mark.parametrize("by_id", [True, False])
async def test_connecting_to_a_running_sandbox_never_shortens_its_lifetime(backend, by_id, daemon):
    sb = await AsyncSandbox.create("w", timeout=3600)
    m = backend.machines[sb.sandbox_id]
    if not daemon:
        _no_daemon(m)

    async def connect(timeout):
        target = AsyncSandbox if by_id else sb
        return await target.connect(*([sb.sandbox_id] if by_id else []), timeout=timeout)

    def left(handle):
        return (handle._end_at - datetime.now(timezone.utc)).total_seconds()

    for shorter in (0, 0.05, 60):
        again = await connect(shorter)
        await asyncio.sleep(0.1)
        assert not m.deleted
        assert m.lifetime == (pytest.approx(3600, abs=30), "delete")
        assert left(again) == pytest.approx(3600, abs=30)
    # A longer one extends it, and set_timeout() still shortens it.
    again = await connect(7200)
    assert m.lifetime == (7200, "delete")
    assert left(again) == pytest.approx(7200, abs=30)
    await again.set_timeout(60)
    assert m.lifetime == (60, "delete")
    await again.kill()


async def test_connecting_to_a_paused_sandbox_starts_the_given_lifetime(backend):
    sb = await AsyncSandbox.create("w", timeout=3600)
    m = backend.machines[sb.sandbox_id]
    for connect in (sb.connect, lambda timeout: AsyncSandbox.connect(sb.sandbox_id, timeout)):
        await sb.pause()
        await connect(timeout=60)
        assert not m.suspended and m.lifetime == (60, "delete")
    await sb.kill()


@pytest.mark.parametrize("daemon", [True, False])
async def test_a_paused_sandbox_is_kept_until_it_is_resumed(backend, daemon):
    sb = await AsyncSandbox.create("w")
    m = backend.machines[sb.sandbox_id]
    if not daemon:
        _no_daemon(m)
    await sb._set_lifetime(0.05)
    assert await AsyncSandbox.pause(sb.sandbox_id)  # another handle than the one with the timer
    await asyncio.sleep(0.15)
    assert m.suspended and not m.deleted
    await AsyncSandbox.connect(sb.sandbox_id)
    assert not m.suspended and m.lifetime == (300, "delete")


async def test_concurrent_forwards_of_a_port_share_one():
    opened = []

    class Forward:
        def __init__(self):
            opened.append(self)
            self.address, self.stopped = f"127.0.0.1:{40000 + len(opened)}", False

        def local_addr(self):
            return self.address

        async def stop(self):
            self.stopped = True

    class Env:
        async def forward_tcp(self, port, bind):
            fwd = Forward()
            await asyncio.sleep(0.01)
            return fwd

    m = _backend.CuaMachine(None, "e2b-x", Env())
    first, second = await asyncio.gather(m.forward(80), m.forward(80))
    assert first == second == await m.forward(80)
    assert [f.address for f in opened if not f.stopped] == [first]


class _Spaces:
    def __init__(self):
        self.fail, self.deleted = 0, []

    async def add(self, url, token, name):
        return types.SimpleNamespace(id="direct:m", name=name)

    async def space(self, ref):
        return types.SimpleNamespace(spacesd=lambda: object())

    async def delete(self, ref):
        if self.fail:
            self.fail -= 1
            raise Transport("connection reset")
        self.deleted.append(ref)

    async def list(self):
        return []


async def test_a_direct_machine_keeps_its_claim_when_the_delete_fails(home, monkeypatch):
    monkeypatch.setenv("CUA_E2B_ON", "direct:http://1.2.3.4:5")
    spaces = _Spaces()
    b = CuaBackend(client=types.SimpleNamespace(spaces=lambda: spaces))
    m = await b.create(None)
    spaces.fail = 1
    with pytest.raises(Transport):
        await m.delete()
    assert b.record(m.sandbox_id) and await b.state(m.sandbox_id) == "running"
    assert await m.delete() is True
    assert spaces.deleted == ["direct:m"] and b.record(m.sandbox_id) == {}


# -- the records file -----------------------------------------------------------


@pytest.mark.parametrize("content", [b'{"e2b-a": {"templ', b"", b"[]", b"\xff\xfe\x00"])
def test_a_corrupt_file_is_an_error_and_is_never_overwritten(home, content):
    path = home / "e2b-sandboxes.json"
    path.write_bytes(content)
    b = CuaBackend(client=object())
    for call in (
        lambda: _backend._save_record("e2b-b", {"template": "t"}),
        lambda: _backend._update_record("e2b-b", resume="cold"),
        lambda: b.annotate("e2b-b", metadata={}),
        lambda: b.record("e2b-b"),
        lambda: b.template("t"),
        lambda: b.edit_templates(lambda t: t.clear()),
        lambda: Loop.run(b.create(None)),
    ):
        with pytest.raises(StateFileError, match="left as it is|as it was"):
            call()
    b.forget("e2b-b")  # the sandbox is gone: logged, not raised
    assert path.read_bytes() == content
    assert sorted(os.listdir(home)) == ["e2b-sandboxes.json", "e2b-sandboxes.json.lock"]


def test_an_unreadable_file_is_an_error(home):
    (home / "e2b-sandboxes.json").mkdir()  # open() fails, for root too
    with pytest.raises(StateFileError):
        _backend._load_records()
    with pytest.raises(StateFileError):
        _backend._save_record("e2b-b", {})


def test_both_surfaces_report_corrupt_records(home, surface):
    (home / "e2b-sandboxes.json").write_text("{")
    set_backend(CuaBackend(client=object()))
    try:
        with pytest.raises(StateFileError):
            do(surface.Sandbox.create())
        with pytest.raises(StateFileError):
            do(surface.Template.exists("t"))
    finally:
        set_backend(None)
    assert (home / "e2b-sandboxes.json").read_text() == "{"


async def test_a_corrupt_file_does_not_stop_a_live_sandbox_from_being_deleted(home):
    (home / "e2b-sandboxes.json").write_text("{")
    deleted = []

    class Spaces:
        async def list(self):
            return [types.SimpleNamespace(id="s1", name="e2b-a", power_state="running")]

        async def delete(self, ref):
            deleted.append(ref)

    client = types.SimpleNamespace(spaces=Spaces)
    set_backend(CuaBackend(client))
    try:
        m = _backend.CuaMachine(client, "e2b-a", object(), space_id="s1")
        assert await AsyncSandbox(m).kill() is True
    finally:
        set_backend(None)
    assert deleted == ["s1"]


def test_a_missing_file_starts_empty(home):
    assert _backend._load_records() == {}
    _backend._save_record("e2b-a", {"template": "t"})
    assert _backend._load_records() == {"e2b-a": {"template": "t"}}


@pytest.mark.parametrize("broken", ["fsync", "replace"])
def test_a_failed_write_keeps_the_old_file_and_leaves_no_temp_file(home, monkeypatch, broken):
    _backend._save_record("e2b-a", {"template": "t"})

    def fail(*a, **k):
        raise OSError(errno.ENOSPC, "disk full")

    with monkeypatch.context() as mp:
        mp.setattr(_backend.os, broken, fail)
        with pytest.raises(OSError, match="disk full"):
            _backend._save_record("e2b-b", {})
    assert _backend._load_records() == {"e2b-a": {"template": "t"}}
    assert sorted(os.listdir(home)) == ["e2b-sandboxes.json", "e2b-sandboxes.json.lock"]


def test_windows_locks_the_file_too(home, monkeypatch):
    """`msvcrt.locking` as Windows has it: one holder of a byte per open file,
    EACCES for the others, unlocked at the position it was locked."""
    guard, busy, refused = threading.Lock(), [], []

    def locking(fd, mode, count):
        assert count == 1 and os.lseek(fd, 0, os.SEEK_CUR) == 0
        with guard:
            if mode == fake.LK_NBLCK:
                if busy:
                    refused.append(fd)
                    raise OSError(errno.EACCES, "Permission denied")
                busy.append(fd)
            else:
                busy.remove(fd)

    fake = types.SimpleNamespace(LK_NBLCK=2, LK_UNLCK=0, locking=locking)
    monkeypatch.setitem(sys.modules, "fcntl", None)  # `import fcntl` raises ImportError
    monkeypatch.setitem(sys.modules, "msvcrt", fake)
    inside, most = [], []

    def add(i):
        def change(records):
            inside.append(i)
            most.append(len(inside))
            time.sleep(0.01)
            records[f"e2b-{i}"] = {}
            inside.remove(i)

        _backend._edit_records(change)

    threads = [threading.Thread(target=add, args=(i,)) for i in range(6)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(20)
    assert len(_backend._load_records()) == 6 and max(most) == 1
    assert refused and not busy  # somebody waited, everybody unlocked


# -- templates ----------------------------------------------------------------------


def _snapshots(backend) -> set:
    return {n for m in backend.machines.values() for n in m.cold_snapshots}


def _build(surface, name, tpl=None, **kw):
    return do(surface.Template.build(tpl or surface.Template().from_base_image(), name, **kw))


def _build_worker(home, i):
    os.environ["CUA_HOME"] = home
    b = CuaBackend(client=object())
    set_backend(b)
    for k in range(5):

        def add(root, k=k):
            root["builds"][f"{i}-{k}"] = {"snapshot": f"s-{i}-{k}", "created_at": "t"}
            root["tags"][f"t{i}-{k}"] = {"build_id": f"{i}-{k}", "created_at": "t"}

        _engine._edit_root("app", add)


def test_builds_in_many_processes_keep_each_others_tags(home):
    ctx = multiprocessing.get_context("spawn")
    procs = [ctx.Process(target=_build_worker, args=(str(home), i)) for i in range(4)]
    for p in procs:
        p.start()
    for p in procs:
        p.join(60)
        assert p.exitcode == 0
    records = json.loads((home / "e2b-sandboxes.json").read_text())
    assert len(records["template/app"]["tags"]) == len(records["template/app"]["builds"]) == 20
    assert len(records) == 21


def test_simultaneous_builds_of_one_template_both_stay(backend, surface, tmp_path):
    (tmp_path / "f").write_text("same files")

    def build(tag):
        t = surface.Template(file_context_path=tmp_path).from_base_image().copy("f", "/f")
        infos[tag] = _build(surface, f"app:{tag}", t)

    infos = {}
    threads = [threading.Thread(target=build, args=(f"v{i}",)) for i in range(4)]
    for t in threads:
        t.start()
    for t in threads:
        t.join(30)
    tags = {t.tag: t.build_id for t in do(surface.Template.get_tags("app"))}
    assert {k: v for k, v in tags.items() if k != "default"} == {
        k: v.build_id for k, v in infos.items()
    }
    assert len(infos) == 4
    assert _snapshots(backend) == {f"app-{i.build_id}" for i in infos.values()}
    assert _engine._UPLOADS == {}


def test_old_snapshots_are_deleted_after_the_new_record_is_saved(backend, surface, monkeypatch):
    first = _build(surface, "app")
    seen = []
    real = backend.delete_snapshot

    async def delete(name):
        seen.append((name, backend.template("app")["snapshot"]))
        return await real(name)

    monkeypatch.setattr(backend, "delete_snapshot", delete)
    second = _build(surface, "app")
    assert seen == [(f"app-{first.build_id}", f"app-{second.build_id}")]
    assert _snapshots(backend) == {f"app-{second.build_id}"}
    assert backend.template("app")["superseded"] == []


def test_a_record_that_cannot_be_saved_leaves_the_old_template_working(
    backend, surface, monkeypatch
):
    first = _build(surface, "app")
    before = backend.template("app")

    def fail(change):
        raise OSError(errno.ENOSPC, "disk full")

    with monkeypatch.context() as mp:
        mp.setattr(backend, "edit_templates", fail)
        with pytest.raises(BuildException, match="disk full"):
            _build(surface, "app")
    assert backend.template("app") == before
    assert _snapshots(backend) == {f"app-{first.build_id}"}  # and the new one is not left over


def test_a_cleanup_that_cannot_read_the_records_does_not_fail_a_saved_build(
    backend, surface, monkeypatch
):
    real_edit, real_read, saved = backend.edit_templates, backend.template, []

    def edit(change):
        saved.append(1)
        return real_edit(change)

    def read(name):
        if saved:
            raise StateFileError("cannot read")
        return real_read(name)

    monkeypatch.setattr(backend, "edit_templates", edit)
    monkeypatch.setattr(backend, "template", read)
    info = _build(surface, "app")
    assert backend.templates["app"]["snapshot"] == f"app-{info.build_id}"


def test_a_crash_before_the_cleanup_is_cleaned_up_by_the_next_change(backend, surface, monkeypatch):
    first = _build(surface, "app")

    async def killed(base):
        raise asyncio.CancelledError  # the process ends between the save and the cleanup

    with monkeypatch.context() as mp:
        mp.setattr(_engine, "_sweep", killed)
        response = do(_engine.request_build(_engine.BuildClient(), "app", None, None, None, None))
        build = _engine._BUILDS[response.build_id]
        with pytest.raises(BaseException):  # noqa: B017 - the cancellation
            do(_engine._run(build, {"steps": [], "force": False}))
    second = f"app-{response.build_id}"
    assert backend.template("app")["snapshot"] == second
    assert _snapshots(backend) == {f"app-{first.build_id}", second}
    do(surface.Template.assign_tags("app", "v1"))
    assert _snapshots(backend) == {second}


def test_a_snapshot_that_cannot_be_deleted_is_tried_again(backend, surface, monkeypatch):
    first = _build(surface, "app")

    async def broken(name):
        raise Transport("connection reset")

    with monkeypatch.context() as mp:
        mp.setattr(backend, "delete_snapshot", broken)
        second = _build(surface, "app")  # the template itself is fine
        assert backend.template("app")["superseded"] == [f"app-{first.build_id}"]
        assert do(surface.Template.delete("app")) is True
    assert not do(surface.Template.exists("app"))
    assert _snapshots(backend) == {f"app-{i.build_id}" for i in (first, second)}
    assert do(surface.Template.delete("app")) is False  # gone, but this removes the leftovers
    assert _snapshots(backend) == set() and backend.templates == {}


# -- the files of a build --------------------------------------------------------------


@pytest.mark.parametrize("steps", [["echo ok"], ["fail 3"]])
def test_uploaded_files_are_released_when_the_build_ends(backend, surface, tmp_path, steps):
    backend.permissive = False
    (tmp_path / "f").write_text("x" * 1000)
    t = surface.Template(file_context_path=tmp_path).from_base_image().copy("f", "/f")
    for s in steps:
        t = t.run_cmd(s)
    before = set(_engine._BUILDS)
    with contextlib.suppress(BuildException):
        _build(surface, "files", t)
    (build_id,) = set(_engine._BUILDS) - before
    assert _engine._BUILDS[build_id].files == {} and _engine._UPLOADS == {}


@pytest.mark.parametrize("step", ["upload_file", "trigger_build"])
def test_files_of_a_build_that_never_starts_are_released(
    backend, surface, tmp_path, monkeypatch, step
):
    for n in "ab":
        (tmp_path / n).write_text(n)
    t = surface.Template(file_context_path=tmp_path).from_base_image().copy("a", "/a")
    t = t.copy("b", "/b")
    module = sys.modules[surface.Template.__module__]
    real, held = getattr(module, step), []

    def fail(*a, **k):
        if step == "upload_file" and a[1] == "a":
            return real(*a, **k)
        held.append(len(_engine._UPLOADS))
        raise RuntimeError("stopped")

    monkeypatch.setattr(module, step, fail)
    with pytest.raises(RuntimeError, match="stopped"):
        _build(surface, "files", t)
    assert held[0] >= 1 and _engine._UPLOADS == {}


def test_files_are_released_when_the_loop_ends_before_the_build_runs(backend, tmp_path):
    (tmp_path / "f").write_text("f")
    t = AsyncTemplate(file_context_path=tmp_path).from_base_image().copy("f", "/f")
    info = asyncio.run(AsyncTemplate.build_in_background(t, "bg"))
    assert _engine._BUILDS[info.build_id].files == {} and _engine._UPLOADS == {}
