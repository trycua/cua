"""Qwen3.5 agent on the Computer Agent SDK."""

from . import register_agent
from .computer_agent import OpenAIEndpointAgent


@register_agent("qwen35")
class Qwen35Agent(OpenAIEndpointAgent):
    """Agent implementation using a Qwen3.5 model via the CUA Computer Agent SDK."""

    default_model = "openai/qwen35-4b"
    system_prompt = (
        "Use the provided tools to interact with the computer (click, type, scroll, etc.) "
        "to accomplish the task. When the task is complete, indicate so clearly by "
        "outputting 'DONE'."
    )

    @staticmethod
    def name() -> str:
        return "qwen35"

    def _instruction(self, task_description: str) -> str:
        return f"Task: {super()._instruction(task_description)}"
