"""OpenCUA agent on the Computer Agent SDK."""

from . import register_agent
from .computer_agent import OpenAIEndpointAgent


@register_agent("opencua")
class OpenCUAAgent(OpenAIEndpointAgent):
    """Agent implementation using an OpenCUA model via the CUA Computer Agent SDK."""

    default_model = "openai/opencua-7b"

    @staticmethod
    def name() -> str:
        return "opencua"

    def _agent_model(self) -> str:
        # OpenCUAConfig only declares the "click" capability, so it cannot be
        # the top-level agent loop. "model+model" routes through
        # ComposedGroundedConfig ("click" and "step"), which uses the same
        # model for grounding and for reasoning.
        return f"{self.model}+{self.model}"
