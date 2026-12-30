"""CUA Agent implementation using the Computer Agent SDK."""

from . import register_agent
from .computer_agent import ComputerAgentBase


@register_agent("cua-agent")
class CuaAgent(ComputerAgentBase):
    """Agent implementation using the CUA Computer Agent SDK."""

    default_model = "anthropic/claude-sonnet-4-20250514"
    default_max_steps = 100

    @staticmethod
    def name() -> str:
        return "cua-agent"
