"""The agents read untrusted web pages, so they get no file or shell tools of the host."""

from __future__ import annotations

import asyncio

import pytest

claude_agent_sdk = pytest.importorskip("claude_agent_sdk")


@pytest.fixture
def options(monkeypatch):
    """The options of every ``query`` call."""
    from cua_sandbox_apps.pipeline import creator_agent

    seen = []

    async def query(*, prompt, options):
        seen.append(options)
        for message in ():
            yield message

    monkeypatch.setattr(claude_agent_sdk, "query", query)
    monkeypatch.setattr(creator_agent, "query", query)
    return seen


def _discover(tmp_path):
    from cua_sandbox_apps.discovery.discover import discover_software_for_group

    return discover_software_for_group("11-0000", "Management", tmp_path / "raw.jsonl")


def _enrich(tmp_path):
    from cua_sandbox_apps.discovery.enrich import enrich_app

    return enrich_app({"name": "App"}, tmp_path / "enriched.jsonl")


def _create(tmp_path):
    from cua_sandbox_apps.pipeline.creator_agent import create_app_installer

    return create_app_installer({"id": "app", "name": "App"}, "linux", tmp_path / "apps")


@pytest.mark.parametrize("run", [_discover, _enrich, _create])
def test_agents_have_only_the_web_and_their_own_tools(options, tmp_path, run):
    asyncio.run(run(tmp_path))
    assert options
    for given in options:
        assert given.tools == ["WebSearch", "WebFetch"]
        assert given.setting_sources == []
        assert given.strict_mcp_config is True
        assert "no-chrome" in given.extra_args
        assert given.permission_mode == "dontAsk"
        (server,) = given.mcp_servers
        own = set(given.allowed_tools) - {"WebSearch", "WebFetch"}
        assert own and all(tool.startswith(f"mcp__{server}__") for tool in own)
