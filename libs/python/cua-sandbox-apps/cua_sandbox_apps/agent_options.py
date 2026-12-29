"""Options shared by every agent of the pipeline."""

from __future__ import annotations

from typing import Any

_WEB_TOOLS = ["WebSearch", "WebFetch"]


def web_agent_options(*, server_name: str, server: Any, tools: list[str], **options: Any) -> Any:
    """Options for an agent that has the web and the ``tools`` of ``server``, nothing else.

    The agents read untrusted web pages. ``allowed_tools`` only skips the
    permission question: without ``tools`` the agent also has the built-in file
    and shell tools, whose read-only use needs no permission, and the user's own
    settings and MCP servers can allow more.
    """
    from claude_agent_sdk import ClaudeAgentOptions

    return ClaudeAgentOptions(
        tools=list(_WEB_TOOLS),
        allowed_tools=[*_WEB_TOOLS, *(f"mcp__{server_name}__{tool}" for tool in tools)],
        permission_mode="dontAsk",
        setting_sources=[],
        strict_mcp_config=True,
        extra_args={"no-chrome": None},  # The user's browser, with its signed-in sessions
        mcp_servers={server_name: server},
        **options,
    )
