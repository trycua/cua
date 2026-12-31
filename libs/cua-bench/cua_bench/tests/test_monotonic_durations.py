"""Duration measurement and timeout loops must use time.monotonic, not time.time.

time.time() follows the system wall clock, which NTP corrections or VM
suspend/resume can jump backward or forward. These tests exercise the real
production methods while driving a fake wall clock backward (and forward) and a
fake monotonic clock steadily.
"""

from __future__ import annotations

import ast
import asyncio
import time
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import pytest
from cua_bench import environment as env_mod
from cua_bench import runners
from cua_bench.computers import remote as remote_mod
from cua_bench.core import Task
from cua_bench.environment import Environment
from cua_bench.runners import TaskResult

_BENCH_ROOT = Path(__file__).resolve().parent.parent


def _calls_in_source(path: Path, func_name: str) -> int:
    """Count call expressions matching *func_name* (e.g. ``time.time``) in *path*."""
    tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
    count = 0
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        callee = node.func
        if isinstance(callee, ast.Attribute) and isinstance(callee.value, ast.Name):
            if f"{callee.value.id}.{callee.attr}" == func_name:
                count += 1
    return count


def _make_clocks(mono_start: float, wall_start: float):
    """Return mutable monotonic/wall clock state and reader callables.

    Returning the stored value without incrementing on every call keeps async
    event-loop housekeeping reads of ``time.monotonic`` from perturbing timing.
    """
    state = {"mono": mono_start, "wall": wall_start}
    return state, (lambda: state["mono"]), (lambda: state["wall"])


def _make_env() -> Environment:
    fake_session = SimpleNamespace(
        screenshot=AsyncMock(return_value=b"png"),
        close=AsyncMock(),
    )
    env_holder: dict[str, Environment] = {}

    def setup_task(_task, _session):
        env_holder["env"].session = fake_session

    env = Environment(
        env_name="monotonic-test",
        tasks_config_fn=lambda: [Task(description="test")],
        setup_task_fn=setup_task,
        evaluate_task_fn=lambda _task, _session: {"success": True},
    )
    env.tracing = None
    env_holder["env"] = env
    return env


class TestNoWallClockForDurations:
    """The changed modules must not call time.time()."""

    @pytest.mark.parametrize(
        "rel_path",
        [
            "environment.py",
            "runners.py",
            "computers/remote.py",
        ],
    )
    def test_no_time_time_calls(self, rel_path: str):
        src = _BENCH_ROOT / rel_path
        count = _calls_in_source(src, "time.time")
        assert count == 0, f"{rel_path} still contains {count} call(s) to time.time()"


class TestEnvironmentDuration:
    """Environment.reset() and Environment.evaluate() measure duration monotonically."""

    @pytest.mark.asyncio
    async def test_evaluate_duration_ignores_backward_wall_clock_jump(self, monkeypatch):
        clock, mono, wall = _make_clocks(mono_start=100.0, wall_start=1000.0)
        track_started = MagicMock()
        track_completed = MagicMock()
        monkeypatch.setattr(env_mod, "_telemetry_available", True)
        monkeypatch.setattr(env_mod, "track_task_execution_started", track_started, raising=False)
        monkeypatch.setattr(
            env_mod, "track_task_evaluation_completed", track_completed, raising=False
        )

        env = _make_env()
        with patch.object(time, "monotonic", mono), patch.object(time, "time", wall):
            await env.reset(task_id=0, run_id="run-1")
            clock["mono"] = 107.5
            clock["wall"] = 500.0
            await env.evaluate()

        assert env._execution_start_time == pytest.approx(100.0)
        track_completed.assert_called_once()
        duration = track_completed.call_args.kwargs["duration_seconds"]
        assert duration == pytest.approx(7.5)

    @pytest.mark.asyncio
    async def test_evaluate_duration_handles_zero_monotonic_start(self, monkeypatch):
        clock, mono, wall = _make_clocks(mono_start=0.0, wall_start=1000.0)
        track_started = MagicMock()
        track_completed = MagicMock()
        monkeypatch.setattr(env_mod, "_telemetry_available", True)
        monkeypatch.setattr(env_mod, "track_task_execution_started", track_started, raising=False)
        monkeypatch.setattr(
            env_mod, "track_task_evaluation_completed", track_completed, raising=False
        )

        env = _make_env()
        with patch.object(time, "monotonic", mono), patch.object(time, "time", wall):
            await env.reset(task_id=0, run_id="run-zero")
            clock["mono"] = 4.25
            clock["wall"] = 500.0
            await env.evaluate()

        assert env._execution_start_time == 0.0
        track_completed.assert_called_once()
        duration = track_completed.call_args.kwargs["duration_seconds"]
        assert duration == pytest.approx(4.25)

    @pytest.mark.asyncio
    async def test_evaluate_duration_is_zero_when_start_time_is_none(self, monkeypatch):
        _clock, mono, wall = _make_clocks(mono_start=50.0, wall_start=1000.0)
        track_completed = MagicMock()
        monkeypatch.setattr(env_mod, "_telemetry_available", True)
        monkeypatch.setattr(
            env_mod, "track_task_evaluation_completed", track_completed, raising=False
        )

        env = _make_env()
        env.current_task = Task(description="test")
        assert env._execution_start_time is None
        with patch.object(time, "monotonic", mono), patch.object(time, "time", wall):
            await env.evaluate()

        track_completed.assert_called_once()
        assert track_completed.call_args.kwargs["duration_seconds"] == 0


class TestRunnerDuration:
    """runners.run_benchmark() computes duration_seconds using time.monotonic()."""

    @pytest.mark.asyncio
    async def test_run_benchmark_duration_ignores_backward_wall_clock_jump(
        self, tmp_path: Path, monkeypatch
    ):
        (tmp_path / "main.py").write_text("", encoding="utf-8")
        clock, mono, wall = _make_clocks(mono_start=200.0, wall_start=1000.0)

        fake_env = SimpleNamespace(
            tasks_config_fn=lambda: [object()],
            close=AsyncMock(),
        )
        monkeypatch.setattr(runners, "make", lambda _path, split="train": fake_env)

        async def fake_run_single_task(task_path: Path, *, task_index: int = 0, **_kwargs):
            clock["mono"] = 212.5
            clock["wall"] = 500.0
            return TaskResult(
                task_path=str(task_path),
                variant_id=task_index,
                success=True,
                reward=1.0,
                steps=1,
            )

        monkeypatch.setattr(runners, "run_single_task", fake_run_single_task)

        with patch.object(time, "monotonic", mono), patch.object(time, "time", wall):
            result = await runners.run_benchmark(tmp_path, oracle=True)

        assert result.success_count == 1
        assert result.duration_seconds == pytest.approx(12.5)


class TestRemoteTimeoutLoops:
    """RemoteDesktopSession timeout loops depend on time.monotonic(), not time.time()."""

    @pytest.mark.asyncio
    async def test_get_element_rect_times_out_despite_backward_wall_clock_jump(self, monkeypatch):
        clock, mono, wall = _make_clocks(mono_start=50.0, wall_start=1000.0)
        session = remote_mod.RemoteDesktopSession(os_type="linux")
        monkeypatch.setattr(session, "_ensure_computer", AsyncMock())

        attempts = 0

        async def fake_get_rect(_pid, _selector, _space):
            nonlocal attempts
            attempts += 1
            if attempts > 10:
                pytest.fail("get_element_rect loop did not terminate")
            clock["wall"] -= 500.0
            return None

        async def fake_sleep(delay: float):
            clock["mono"] += delay

        monkeypatch.setattr(session, "_python_command", lambda: (lambda _fn: fake_get_rect))

        with (
            patch.object(time, "monotonic", mono),
            patch.object(time, "time", wall),
            patch.object(asyncio, "sleep", fake_sleep),
        ):
            result = await session.get_element_rect(123, "#missing", timeout=1.0)

        assert result is None
        assert attempts == 3
        assert clock["wall"] < 0.0

    @pytest.mark.asyncio
    async def test_get_element_rect_does_not_timeout_early_on_forward_wall_clock_jump(
        self, monkeypatch
    ):
        clock, mono, wall = _make_clocks(mono_start=50.0, wall_start=1000.0)
        session = remote_mod.RemoteDesktopSession(os_type="linux")
        monkeypatch.setattr(session, "_ensure_computer", AsyncMock())

        expected = {"x": 10, "y": 20, "width": 30, "height": 40}
        attempts = 0

        async def fake_get_rect(_pid, _selector, _space):
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                clock["wall"] = 9999.0
                return None
            return expected

        async def fake_sleep(delay: float):
            clock["mono"] += delay

        monkeypatch.setattr(session, "_python_command", lambda: (lambda _fn: fake_get_rect))

        with (
            patch.object(time, "monotonic", mono),
            patch.object(time, "time", wall),
            patch.object(asyncio, "sleep", fake_sleep),
        ):
            result = await session.get_element_rect(123, "#ready", timeout=1.0)

        assert result == expected
        assert attempts == 2

    @pytest.mark.asyncio
    async def test_wait_until_ready_times_out_despite_backward_wall_clock_jump(self, monkeypatch):
        clock, mono, wall = _make_clocks(mono_start=10.0, wall_start=1000.0)
        session = remote_mod.RemoteDesktopSession(os_type="linux")

        attempts = 0

        async def fake_check_status() -> bool:
            nonlocal attempts
            attempts += 1
            if attempts > 10:
                pytest.fail("wait_until_ready loop did not terminate")
            clock["wall"] -= 500.0
            return False

        async def fake_sleep(delay: float):
            clock["mono"] += delay

        monkeypatch.setattr(session, "check_status", fake_check_status)

        with (
            patch.object(time, "monotonic", mono),
            patch.object(time, "time", wall),
            patch.object(asyncio, "sleep", fake_sleep),
        ):
            ready = await session.wait_until_ready(timeout=2, poll_interval=1.0)

        assert ready is False
        assert attempts == 2
        assert clock["wall"] <= 0.0

    @pytest.mark.asyncio
    async def test_wait_until_ready_does_not_timeout_early_on_forward_wall_clock_jump(
        self, monkeypatch
    ):
        clock, mono, wall = _make_clocks(mono_start=10.0, wall_start=1000.0)
        session = remote_mod.RemoteDesktopSession(os_type="linux")

        attempts = 0

        async def fake_check_status() -> bool:
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                clock["wall"] = 9999.0
                return False
            return True

        async def fake_sleep(delay: float):
            clock["mono"] += delay

        monkeypatch.setattr(session, "check_status", fake_check_status)

        with (
            patch.object(time, "monotonic", mono),
            patch.object(time, "time", wall),
            patch.object(asyncio, "sleep", fake_sleep),
        ):
            ready = await session.wait_until_ready(timeout=2, poll_interval=1.0)

        assert ready is True
        assert attempts == 2
