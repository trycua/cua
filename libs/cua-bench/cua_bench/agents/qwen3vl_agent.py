"""Qwen3-VL agent on the Computer Agent SDK."""

from . import register_agent
from .computer_agent import OpenAIEndpointAgent


@register_agent("qwen3vl")
class Qwen3VLAgent(OpenAIEndpointAgent):
    """Agent implementation using a Qwen3-VL model via the CUA Computer Agent SDK."""

    default_model = "openai/qwen3-vl"

    @staticmethod
    def name() -> str:
        return "qwen3vl"
