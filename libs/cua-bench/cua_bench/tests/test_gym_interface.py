"""Tests for the core gym interface (make, reset, step, evaluate).

This module tests the fundamental gym-style environment API using
end-to-end tests with the native provider (in-memory sandbox fake).
"""

import pytest
from cua_bench import ClickAction, WaitAction, make

# Simple HTML for test tasks
SIMPLE_BUTTON_HTML = """
<div class="flex flex-col items-center justify-center h-full w-full bg-gray-100 p-4">
    <h1 class="text-xl mb-4">Test Task</h1>
    <button
        id="test-btn"
        class="btn bg-blue-500 text-white px-4 py-2 rounded"
        onclick="window.__clicked = true"
    >
        Click Me
    </button>
</div>
<script>
    window.__clicked = false;
    window.__score = 0.0;
</script>
"""


@pytest.fixture(autouse=True)
def _fake_sandboxes(monkeypatch):
    """Tasks run in a (fake, in-memory) sandbox: no container, no network."""
    from cua_bench import sandboxes

    from .fakes import FakeSDK

    sdk = FakeSDK()
    monkeypatch.setattr(sandboxes, "_sdk", sdk.pair)
    for var in ("CUA_BENCH_ON", "CUA_BENCH_RUNTIME", "CUA_BENCH_IMAGE"):
        monkeypatch.delenv(var, raising=False)
    return sdk


class TestMakeFunction:
    """Tests for the make() function."""

    def test_make_file_not_found(self):
        """Test make() with non-existent path."""
        with pytest.raises(FileNotFoundError):
            make("/nonexistent/path")

    def test_make_no_main_py(self, tmp_path):
        """Test make() with directory missing main.py."""
        task_dir = tmp_path / "empty-task"
        task_dir.mkdir()

        with pytest.raises(FileNotFoundError):
            make(str(task_dir))

class TestEnvironmentResetE2E:
    """E2E tests for Environment.reset() with a native task (in-memory sandbox fake)."""

    @pytest.mark.asyncio
    async def test_reset_returns_screenshot_and_task(self, tmp_path):
        """Test that reset() returns screenshot bytes and task config."""
        task_dir = tmp_path / "reset-task"
        task_dir.mkdir()
        (task_dir / "main.py").write_text(f'''
import cua_bench as cb

HTML = """{SIMPLE_BUTTON_HTML}"""

@cb.tasks_config(split="train")
def get_tasks():
    return [cb.Task(
        description="Click the button",
        computer={{"provider": "native", "setup_config": {{"os_type": "linux", "width": 800, "height": 600}}}}
    )]

@cb.setup_task(split="train")
async def setup(task, session):
    await session.write_file("/tmp/page.html", HTML)
''')

        env = make(str(task_dir))
        try:
            screenshot, task_cfg = await env.reset(task_id=0)

            assert isinstance(screenshot, bytes)
            assert len(screenshot) > 0
            assert task_cfg is not None
            assert task_cfg.description == "Click the button"
        finally:
            await env.close()

    @pytest.mark.asyncio
    async def test_reset_clears_step_count(self, tmp_path):
        """Test that reset() clears the step counter."""
        task_dir = tmp_path / "reset-steps-task"
        task_dir.mkdir()
        (task_dir / "main.py").write_text(f'''
import cua_bench as cb

HTML = """{SIMPLE_BUTTON_HTML}"""

@cb.tasks_config(split="train")
def get_tasks():
    return [cb.Task(
        description="Test",
        computer={{"provider": "native", "setup_config": {{"os_type": "linux", "width": 800, "height": 600}}}}
    )]

@cb.setup_task(split="train")
async def setup(task, session):
    await session.write_file("/tmp/page.html", HTML)
''')

        env = make(str(task_dir))
        try:
            await env.reset(task_id=0)

            # Take some steps
            await env.step(WaitAction(seconds=0.1))
            await env.step(WaitAction(seconds=0.1))
            assert env.step_count == 2

            # Reset should clear step count
            env.current_task = None  # Allow re-reset
            await env.reset(task_id=0)
            assert env.step_count == 0
        finally:
            await env.close()


class TestEnvironmentStepE2E:
    """E2E tests for Environment.step() with a native task (in-memory sandbox fake)."""

    @pytest.mark.asyncio
    async def test_step_increments_counter(self, tmp_path):
        """Test that step() increments the step counter."""
        task_dir = tmp_path / "step-counter-task"
        task_dir.mkdir()
        (task_dir / "main.py").write_text(f'''
import cua_bench as cb

HTML = """{SIMPLE_BUTTON_HTML}"""

@cb.tasks_config(split="train")
def get_tasks():
    return [cb.Task(
        description="Test",
        computer={{"provider": "native", "setup_config": {{"os_type": "linux", "width": 800, "height": 600}}}}
    )]

@cb.setup_task(split="train")
async def setup(task, session):
    await session.write_file("/tmp/page.html", HTML)
''')

        env = make(str(task_dir))
        try:
            await env.reset(task_id=0)

            assert env.step_count == 0

            await env.step(WaitAction(seconds=0.1))
            assert env.step_count == 1

            await env.step(WaitAction(seconds=0.1))
            assert env.step_count == 2

            await env.step(ClickAction(x=100, y=100))
            assert env.step_count == 3
        finally:
            await env.close()


class TestEnvironmentSolveE2E:
    """E2E tests for Environment.solve() with a native task (in-memory sandbox fake)."""

    @pytest.mark.asyncio
    async def test_solve_runs_solver(self, tmp_path):
        """Test that solve() runs the solver function."""
        task_dir = tmp_path / "solve-task"
        task_dir.mkdir()
        (task_dir / "main.py").write_text(f'''
import cua_bench as cb

HTML = """{SIMPLE_BUTTON_HTML}"""

pid = None

@cb.tasks_config(split="train")
def get_tasks():
    return [cb.Task(
        description="Click the button",
        computer={{"provider": "native", "setup_config": {{"os_type": "linux", "width": 800, "height": 600}}}}
    )]

@cb.setup_task(split="train")
async def setup(task, session):
    global pid
    await session.write_file("/tmp/page.html", HTML)
    pid = 1

@cb.solve_task(split="train")
async def solve(task, session):
    global pid
    # Click the button using bot helper
    await session.write_file("/tmp/clicked", "1")

@cb.evaluate_task(split="train")
async def evaluate(task, session):
    global pid
    clicked = await session.file_exists("/tmp/clicked")
    return [1.0 if clicked else 0.0]
''')

        env = make(str(task_dir))
        try:
            await env.reset(task_id=0)

            # Before solve, button not clicked
            result_before = await env.evaluate()
            assert result_before == [0.0]

            # Run solver
            await env.solve()

            # After solve, button should be clicked
            result_after = await env.evaluate()
            assert result_after == [1.0]
        finally:
            await env.close()
