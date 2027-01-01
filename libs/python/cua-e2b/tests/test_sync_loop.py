"""The thread behind the synchronous API: whose thread runs the caller's code,
what Ctrl-C leaves behind, and what a forked child gets."""

from __future__ import annotations

import asyncio
import contextlib
import os
import signal
import threading
import warnings

import _thread
import pytest
from e2b import CommandExitException, Sandbox, _backend
from e2b.sandbox_sync._loop import Loop
from fake_backend import FakeBackend


@pytest.fixture
def backend(monkeypatch):
    b = FakeBackend()
    b.permissive = True
    monkeypatch.setattr(_backend, "_backend", b)
    # A test that blocks the loop must not block the ones after it.
    monkeypatch.setattr(Loop, "_loop", None)
    return b


@contextlib.contextmanager
def ctrl_c_works():
    # Python has no handler for SIGINT when it was started as a background job.
    previous = signal.signal(signal.SIGINT, signal.default_int_handler)
    try:
        yield
    finally:
        signal.signal(signal.SIGINT, previous)


def within(seconds, fn):
    """`fn()` in a thread of its own; fails if it does not return in time."""
    done = []

    def work():
        try:
            done.append((fn(), None))
        except BaseException as e:  # noqa: BLE001 - raised below
            done.append((None, e))

    t = threading.Thread(target=work, daemon=True)
    t.start()
    t.join(seconds)
    assert done, "the call hung"
    value, error = done[0]
    if error is not None:
        raise error
    return value


@pytest.mark.parametrize("background", [False, True])
def test_a_callback_can_use_the_sandbox(backend, background):
    sb = Sandbox.create(template="w")
    threads = []

    def save(text):
        threads.append(threading.current_thread())
        sb.files.write("/tmp/log", text)

    def run():
        if background:
            result = sb.commands.run("echo hi", background=True, on_stdout=save).wait()
        else:
            result = sb.commands.run("echo hi", on_stdout=save)
        return result, threading.current_thread()

    result, caller = within(5, run)
    assert result.stdout == "hi\n"
    assert backend.machines[sb.sandbox_id].files["/tmp/log"] == b"hi\n"
    assert threads == [caller]


def test_an_error_in_a_callback_reaches_the_caller_and_stops_the_stream(backend):
    sb = Sandbox.create(template="w")

    def refuse(text):
        raise LookupError(text)

    with pytest.raises(LookupError, match="out"):
        within(5, lambda: sb.commands.run("fail 3", on_stdout=refuse))
    with pytest.raises(CommandExitException) as e:
        within(5, lambda: sb.commands.run("fail 3", on_stdout=lambda t: None))
    assert e.value.exit_code == 3


def test_a_blocking_call_on_the_loop_thread_is_an_error_not_a_hang(backend):
    async def nested():
        return Loop.run(asyncio.sleep(0))

    with pytest.raises(RuntimeError, match="from another thread"):
        within(5, lambda: Loop.run(nested()))


def test_an_interrupted_create_deletes_the_sandbox(backend, monkeypatch):
    from e2b import AsyncSandbox

    async def slow(self, timeout):
        asyncio.get_running_loop().call_later(0.05, _thread.interrupt_main)
        await asyncio.sleep(1.5)

    monkeypatch.setattr(AsyncSandbox, "_set_lifetime", slow)
    with ctrl_c_works(), pytest.raises(KeyboardInterrupt):
        Sandbox.create(template="w")
    (machine,) = backend.machines.values()
    assert machine.deleted


@pytest.mark.skipif(not hasattr(os, "fork"), reason="needs os.fork")
def test_a_forked_child_gets_a_loop_of_its_own(backend):
    async def answer():
        return b"ok"

    assert Loop.run(answer()) == b"ok"
    r, w = os.pipe()
    with warnings.catch_warnings():
        warnings.simplefilter("ignore", DeprecationWarning)  # fork with threads: the case here
        pid = os.fork()
    if pid == 0:
        signal.signal(signal.SIGALRM, signal.SIG_DFL)
        signal.alarm(10)  # a child that hangs ends by itself
        try:
            os.write(w, Loop.run(answer()))
        finally:
            os._exit(0)
    os.close(w)
    with os.fdopen(r, "rb") as out:
        assert out.read() == b"ok"
    os.waitpid(pid, 0)
