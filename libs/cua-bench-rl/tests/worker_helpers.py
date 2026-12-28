"""Helpers shared by the worker tests."""

import base64
import io
from pathlib import Path

from cua_bench_rl.workers.worker_server import app
from fastapi.testclient import TestClient
from PIL import Image

TOKEN = "test-token-0123456789"

# The task replaces the sandbox with an in-memory desktop, inside the worker process.
TASK_MAIN = """
import io

import cua_bench as cb
from cua_bench.environment import Environment
from PIL import Image


class MemoryDesktop:
    page = None

    def __init__(self):
        self.actions = 0

    async def screenshot(self):
        buffer = io.BytesIO()
        Image.new("RGB", (80, 60), (self.actions % 256, 0, 0)).save(buffer, format="PNG")
        return buffer.getvalue()

    async def execute_action(self, action):
        self.actions += 1

    async def close(self):
        pass


async def create_sandbox(self, **kwargs):
    self.session = MemoryDesktop()


Environment.create_sandbox = create_sandbox


@cb.tasks_config(split="train")
def get_tasks():
    return [cb.Task(description="Click the button", computer={"provider": "native"})]


@cb.evaluate_task(split="train")
async def evaluate(task, session):
    EVALUATE
"""


def create_test_task(
    tmp_path: Path, name: str = "test-task", evaluate: str = "return [1.0]"
) -> Path:
    """Create a task whose grader body is ``evaluate``."""
    task_dir = tmp_path / name
    task_dir.mkdir(parents=True)
    (task_dir / "main.py").write_text(TASK_MAIN.replace("EVALUATE", evaluate))
    return task_dir


def make_client(token: str | None = TOKEN, peer: str = "127.0.0.1", **kwargs) -> TestClient:
    """A TestClient that looks like a local client holding ``token``."""
    headers = {"Authorization": f"Bearer {token}"} if token is not None else {}
    return TestClient(
        app,
        base_url="http://127.0.0.1:8001",
        client=(peer, 50000),
        headers=headers,
        **kwargs,
    )


def screenshot_b64(color=(0, 0, 255)) -> str:
    buffer = io.BytesIO()
    Image.new("RGB", (80, 60), color).save(buffer, format="PNG")
    return base64.b64encode(buffer.getvalue()).decode()
