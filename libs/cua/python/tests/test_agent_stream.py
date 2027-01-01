"""`run.stream()` over a scripted run: every event is delivered, and the loop
neither spins nor stops early."""

from __future__ import annotations

import asyncio
from types import SimpleNamespace

import cua


class ScriptedRun:
    """Answers `events()` from `log`; `status()` may append to it, as a run does."""

    stream = cua.AgentRun.stream

    def __init__(self, kinds, status="running", page_size=100):
        self.log = list(kinds)
        self.state = status
        self.page_size = page_size
        self.polls = 0
        self.on_status = lambda: None

    async def events(self, cursor, _limit):
        self.polls += 1
        kinds = self.log[cursor : cursor + self.page_size]
        end = cursor + len(kinds)
        return SimpleNamespace(
            events=[SimpleNamespace(kind=k) for k in kinds],
            cursor=end,
            caught_up=end == len(self.log),
        )

    async def status(self):
        self.on_status()
        return SimpleNamespace(status=self.state)


def collect(run, **options):
    async def main():
        return [e.kind async for e in run.stream(poll=0, **options)]

    return asyncio.run(asyncio.wait_for(main(), 10))


def test_events_written_as_the_run_exits_are_delivered():
    run = ScriptedRun(["turn_started", "message"])

    def exits():
        if run.state == "running":
            run.state = "finished"
            run.log += ["message", "exited"]

    run.on_status = exits
    assert collect(run) == ["turn_started", "message", "message", "exited"]


def test_a_run_that_stopped_without_an_end_event_ends_the_stream():
    assert collect(ScriptedRun(["message"], status="crashed")) == ["message"]


def test_a_resumed_stream_goes_on_past_an_older_turn():
    run = ScriptedRun(["turn_ended", "turn_started"])
    run.on_status = lambda: run.log.extend(["message", "turn_ended"])
    assert collect(run) == ["turn_ended", "turn_started", "message", "turn_ended"]


def test_max_polls_counts_only_empty_polls():
    run = ScriptedRun(["message"] * 5 + ["turn_ended"], page_size=1)
    assert len(collect(run, max_polls=2)) == 6
    silent = ScriptedRun([])
    assert collect(silent, max_polls=3) == []
    assert silent.polls == 3


def test_a_page_without_progress_waits_before_the_next_poll(monkeypatch):
    run = ScriptedRun([])
    events = run.events

    async def behind(cursor, limit):
        page = await events(cursor, limit)
        page.caught_up = False
        return page

    run.events = behind
    waits = []
    sleep = asyncio.sleep

    async def record(seconds):
        waits.append(seconds)
        await sleep(0)

    monkeypatch.setattr(asyncio, "sleep", record)
    assert collect(run, max_polls=4) == []
    assert len(waits) == 4


def test_an_event_resets_the_empty_poll_watchdog():
    """Empty polls broken by new events must not count toward `max_polls`:
    on a long run that emits an event every few polls, the watchdog is for
    an uninterrupted stall, not cumulative idle time."""
    # The run starts with one event and appends another on every third
    # status check, ending on the ninth. With empty polls counted
    # cumulatively the stream would stop after the first two events;
    # counted as a run of consecutive silence it yields every event.
    run = ScriptedRun(["message"], page_size=1)
    tick = [0]

    def every_third():
        tick[0] += 1
        if tick[0] % 3 == 0:
            run.log.append("message" if tick[0] < 9 else "turn_ended")

    run.on_status = every_third
    assert collect(run, max_polls=3) == ["message", "message", "message", "turn_ended"]


def test_a_sandbox_that_could_not_be_read_does_not_end_the_stream():
    run = ScriptedRun(["turn_started"], status="unknown")

    def recovers():
        run.on_status = lambda: None
        run.log += ["message", "turn_ended"]

    # Two failed reads in a row, then the run is readable again.
    run.on_status = lambda: setattr(run, "on_status", recovers)
    assert collect(run) == ["turn_started", "message", "turn_ended"]
