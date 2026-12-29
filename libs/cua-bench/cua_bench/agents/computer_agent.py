"""Shared base of the agents that run on the Computer Agent SDK (``cua-agent``)."""

import asyncio
import base64
import contextlib
import json
import os
import re
import sys
import traceback
from io import BytesIO
from pathlib import Path
from typing import TYPE_CHECKING, Any, Dict, List, Optional

from .base import AgentResult, BaseAgent, FailureMode

if TYPE_CHECKING:
    from ..computers import DesktopSession

_DONE = re.compile(r"\bDONE\b")

#: cua-agent's model loops do not agree on what a scroll means. These send a
#: positive ``scroll_y`` for up; every other loop sends a positive one for down.
_POSITIVE_IS_UP = frozenset({"anthropic", "generic_vlm", "qwen35", "qwen3vl", "uitars", "uitars2"})
#: These count wheel notches; every other loop counts pixels.
_SCROLLS_IN_NOTCHES = frozenset({"anthropic", "glm45v", "uitars", "uitars2"})
#: ``ScrollAction.amount`` is in pixels, 100 to a wheel notch.
_PIXELS_PER_NOTCH = 100

_ENVIRONMENTS = {"windows": "windows", "macos": "mac", "darwin": "mac", "mac": "mac"}


def is_retryable_api_error(exc: BaseException) -> bool:
    """Return True if the exception is a transient error that can be retried."""
    if isinstance(exc, (asyncio.TimeoutError, TimeoutError)):
        return True
    try:
        import litellm.exceptions as _le

        if isinstance(
            exc,
            (
                _le.RateLimitError,
                _le.ServiceUnavailableError,
                _le.APIConnectionError,
                _le.Timeout,
                _le.InternalServerError,
            ),
        ):
            return True
    except Exception:
        pass
    msg = str(exc).lower()
    return any(k in msg for k in ("timeout", "rate limit", "503", "502", "429", "connection"))


def _message_text(item: Dict[str, Any]) -> str:
    """The text of an output message (content is a string or a list of parts)."""
    content = item.get("content") or []
    if isinstance(content, str):
        return content
    return "\n".join(str(c.get("text") or "") for c in content if isinstance(c, dict))


class ComputerAgentBase(BaseAgent):
    """Runs a ``cua_agent.ComputerAgent`` on the task's session."""

    default_model: str
    default_max_steps = 50
    system_prompt = (
        "Use the provided computer to complete the task as described. "
        "When the task is complete, indicate so clearly by outputting 'DONE'."
    )

    def __init__(self, **kwargs: Any):
        super().__init__(**kwargs)
        self.model = kwargs.get("model", self.default_model)
        self.max_steps = int(kwargs.get("max_steps", self.default_max_steps))
        # Number of times to retry the entire task when a transient API error occurs.
        # Task-level retry restarts agent.run() from scratch but does NOT reset the
        # desktop environment, so it is unsafe by default for evaluations.
        # Only enable via --agent-kwarg task_retries=N when the task is idempotent.
        self.task_retries = int(kwargs.get("task_retries", 0))

    def _agent_model(self) -> str:
        """The model string given to ``ComputerAgent``."""
        return self.model

    def _agent_kwargs(self) -> Dict[str, Any]:
        """Extra ``ComputerAgent`` arguments."""
        return {}

    def _instruction(self, task_description: str) -> str:
        return self._render_instruction(task_description)

    def _create_custom_computer(self, session: "DesktopSession", loop: str = "") -> Dict[str, Any]:
        """Computer functions for cua-agent over a DesktopSession.

        Args:
            session: The desktop session to wrap
            loop: Name of the cua-agent loop that runs the model (its module
                name); it decides how scroll values are read
        """
        from ..types import (
            ClickAction,
            DoubleClickAction,
            DragAction,
            HotkeyAction,
            KeyAction,
            MiddleClickAction,
            MoveToAction,
            RightClickAction,
            ScrollAction,
            TypeAction,
            WaitAction,
        )

        size: Optional[tuple[int, int]] = None

        async def screenshot() -> str:
            nonlocal size
            from PIL import Image

            raw = await session.screenshot()
            with Image.open(BytesIO(raw)) as image:
                size = image.size
            return base64.b64encode(raw).decode("utf-8")

        async def click(x: int, y: int, button: str = "left"):
            if button == "left":
                action = ClickAction(x=x, y=y)
            elif button == "right":
                action = RightClickAction(x=x, y=y)
            elif button in ("middle", "wheel"):
                action = MiddleClickAction(x=x, y=y)
            else:
                raise ValueError(f"Unknown button type: {button}")
            await session.execute_action(action)

        async def double_click(x: int, y: int):
            await session.execute_action(DoubleClickAction(x=x, y=y))

        async def type_text(text: str):
            await session.execute_action(TypeAction(text=text))

        async def keypress(keys):
            if isinstance(keys, str):
                await session.execute_action(KeyAction(key=keys))
            else:
                await session.execute_action(HotkeyAction(keys=list(keys)))

        async def move(x: int, y: int):
            await session.execute_action(MoveToAction(x=x, y=y))

        async def scroll(x: int, y: int, scroll_x: int, scroll_y: int):
            unit = _PIXELS_PER_NOTCH if loop in _SCROLLS_IN_NOTCHES else 1
            up = scroll_y if loop in _POSITIVE_IS_UP else -scroll_y
            if up:
                await session.execute_action(
                    ScrollAction("up" if up > 0 else "down", abs(up) * unit, x=x, y=y)
                )
            if scroll_x:
                # Anthropic's loop also sends a positive scroll_x for left.
                right = -scroll_x if loop == "anthropic" else scroll_x
                await session.execute_action(
                    ScrollAction("right" if right > 0 else "left", abs(right) * unit, x=x, y=y)
                )

        async def drag(path: List[Dict[str, int]]):
            if len(path) < 2:
                raise ValueError("Path must have at least 2 points")
            start, end = path[0], path[-1]
            await session.execute_action(
                DragAction(from_x=start["x"], from_y=start["y"], to_x=end["x"], to_y=end["y"])
            )

        async def wait(ms: int = 1000):
            await session.execute_action(WaitAction(seconds=ms / 1000.0))

        async def get_dimensions() -> tuple[int, int]:
            # The model's coordinates are scaled by this, so it has to be the
            # size of the real screen.
            if size is None:
                await screenshot()
            assert size is not None
            return size

        async def get_environment() -> str:
            return _ENVIRONMENTS.get(str(getattr(session, "os_type", "")).lower(), "linux")

        return {
            "screenshot": screenshot,
            "dimensions": get_dimensions,
            "environment": get_environment,
            "click": click,
            "double_click": double_click,
            "type": type_text,
            "keypress": keypress,
            "move": move,
            "scroll": scroll,
            "drag": drag,
            "wait": wait,
        }

    async def _record_step(
        self, tracer: Any, session: "DesktopSession", step: int, result: Dict[str, Any]
    ) -> None:
        try:
            usage = result["usage"]
            if hasattr(usage, "model_dump"):
                usage = usage.model_dump()
            elif not isinstance(usage, dict):
                usage = dict(usage)
            tracer.record(
                "agent_step",
                {
                    "step": step,
                    "agent": self.name(),
                    "model": self.model,
                    "usage": usage,
                    "output": result["output"],
                },
                [await session.screenshot()],
            )
        except Exception as e:  # noqa: BLE001 - a trace never fails the task
            print(f"Warning: Failed to record agent step to tracer: {e}")

    async def _run_once(
        self, agent: Any, instruction: str, session: "DesktopSession", tracer: Any, usage: dict
    ) -> FailureMode:
        """One ``agent.run``; leaves the agent's answer and actions on the session."""
        step = 0
        finished = False
        answer = ""
        history: List[str] = []
        async with contextlib.aclosing(agent.run(instruction)) as results:
            async for result in results:
                step += 1
                for k in usage:
                    usage[k] += result["usage"].get(k, 0) or 0
                if tracer:
                    await self._record_step(tracer, session, step, result)

                output = result["output"]
                for item in output:
                    if item.get("type") == "message":
                        text = _message_text(item)
                        answer = text or answer
                        finished = finished or bool(_DONE.search(text))
                    elif item.get("type") == "computer_call":
                        history.append(json.dumps(item.get("action"), default=str))
                # A closing assistant message is how cua-agent ends a run.
                if output and output[-1].get("role") == "assistant":
                    finished = True
                sys.stdout.flush()
                if finished:
                    print(f"\n[Agent finished] at step {step}/{self.max_steps}")
                    break
                if step >= self.max_steps:
                    print(f"\n[Max steps reached] Stopped at step {step}/{self.max_steps}")
                    break

        # What answer-graded benchmarks read (web judges, infeasible tasks).
        session.final_answer = answer
        session.action_history = history
        if not finished and step >= self.max_steps:
            return FailureMode.MAX_STEPS_EXCEEDED
        return FailureMode.NONE

    async def perform_task(
        self,
        task_description: str,
        session: "DesktopSession",
        logging_dir: Path | None = None,
        tracer=None,
    ) -> AgentResult:
        """Run the task with the Computer Agent SDK.

        Args:
            task_description: The task description/instruction
            session: The desktop session to interact with
            logging_dir: Optional directory for logging agent execution
            tracer: Optional tracer object for recording agent actions

        Returns:
            AgentResult with token counts and failure mode
        """
        try:
            from cua_agent import ComputerAgent
            from cua_agent.decorators import find_agent_config
        except ImportError as e:
            raise RuntimeError(
                f"the {self.name()} agent requires the `cua-agent` package to be installed. "
                "Install it with: pip install cua-agent"
            ) from e

        instruction = self._instruction(task_description)
        trajectory_dir = None
        if logging_dir:
            trajectory_dir = logging_dir / "trajectories"
            trajectory_dir.mkdir(parents=True, exist_ok=True)

        model = self._agent_model()
        config = find_agent_config(model)
        loop = (
            config.agent_class.__module__.rpartition("loops.")[2].partition(".")[0]
            if config
            else ""
        )
        agent = ComputerAgent(
            model=model,
            tools=[self._create_custom_computer(session, loop)],
            only_n_most_recent_images=3,
            trajectory_dir=trajectory_dir,
            instructions=self.system_prompt,
            **self._agent_kwargs(),
        )
        print(f"{self.name()} agent initialized with model: {model}")

        usage = {
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "response_cost": 0.0,
        }
        for attempt in range(self.task_retries + 1):
            try:
                failure_mode = await self._run_once(agent, instruction, session, tracer, usage)
                break
            except Exception as exc:  # noqa: BLE001 - reported as the agent's failure
                retryable = is_retryable_api_error(exc)
                if retryable and attempt < self.task_retries:
                    delay = 5.0 * (2**attempt)
                    print(
                        f"[{self.name()}] Retrying task (attempt {attempt + 2}/"
                        f"{self.task_retries + 1}) after transient error: {exc!r}. "
                        f"Waiting {delay:.0f}s ..."
                    )
                    await asyncio.sleep(delay)
                    continue
                print(f"Agent execution failed: {exc}")
                traceback.print_exc()
                failure_mode = FailureMode.API_ERROR if retryable else FailureMode.UNKNOWN
                break

        print(f"\nTotal usage: {usage}")
        return AgentResult(
            total_input_tokens=usage["prompt_tokens"],
            total_output_tokens=usage["completion_tokens"],
            failure_mode=failure_mode,
        )


class OpenAIEndpointAgent(ComputerAgentBase):
    """A model behind an OpenAI-compatible endpoint (``base_url`` / ``OPENAI_ENDPOINT``)."""

    def __init__(self, **kwargs: Any):
        super().__init__(**kwargs)
        self.base_url = kwargs.get("base_url") or os.environ.get("OPENAI_ENDPOINT")
        self.api_key = kwargs.get("api_key") or os.environ.get("OPENAI_API_KEY", "EMPTY")

    def _agent_kwargs(self) -> Dict[str, Any]:
        extra: Dict[str, Any] = {"telemetry_enabled": False}
        if self.base_url:
            extra["base_url"] = self.base_url
        if self.api_key:
            extra["api_key"] = self.api_key
        return extra
