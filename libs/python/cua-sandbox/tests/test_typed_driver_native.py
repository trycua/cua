"""Optional integration with the matching generated cua-driver native library."""

import importlib
import json
import os
from pathlib import Path

import pytest

from ._driver_env_support import McpTransport, display_input
from ._driver_env_support import records as _records_fixture
from ._driver_env_support import sandbox as mcp_sandbox

records = _records_fixture


@pytest.fixture
def sdk():
    required = os.environ.get("CUA_SANDBOX_REQUIRE_NATIVE_DRIVER") == "1"
    sdk = importlib.import_module("cua_driver") if required else pytest.importorskip("cua_driver")
    if not hasattr(sdk, "connect_remote_channel"):
        if required:
            pytest.fail("Required cua-driver remote channel bridge is missing")
        pytest.skip("cua-driver does not provide the remote channel bridge")
    return sdk


@pytest.fixture
def refusal():
    fixture = Path(__file__).resolve().parents[3] / "cua-driver/contract/fixtures/tool-refusal.json"
    return json.loads(fixture.read_text())["result"]


def native_transport(result=None):
    """A synthetic MCP receiver whose ``exchange`` answers with ``result``."""
    transport = McpTransport()
    transport.response_data["result"] = (
        result
        if result is not None
        else {"content": [{"type": "text", "text": "typed-env-fixture"}], "isError": False}
    )
    return transport


def envelope_of(transport):
    """The typed envelope of the last JSON-RPC request the receiver saw."""
    return transport.events[-1][3]["params"]["envelope"]


async def test_real_canonical_driver_uses_the_env_callback_and_disconnects(sdk, records):
    transport = native_transport()
    sb = await mcp_sandbox(transport)
    try:
        async with sb.driver.connect() as driver:
            assert isinstance(driver, sdk.CuaDriver)
            result = await driver.get_desktop_state(display_input(sdk))
            assert result.text == "typed-env-fixture"
            request = envelope_of(transport)
            assert request["name"] == "get_desktop_state"
            assert request["arguments"] == {"metadata_only": "display"}
            assert request["deadline_unix_ms"] > 0
            session = sb.driver.session_name(driver)
            await driver.get_agent_cursor_state(sdk.GetAgentCursorStateInput(session=session))
            assert envelope_of(transport)["arguments"] == {"session": "session-1"}
            await sb.disconnect()
            assert not transport.sessions
            assert transport.events[-1][1] == "DELETE"
            before = len(transport.events)
            with pytest.raises(sdk.DriverError.Remote, match="closed"):
                await driver.get_desktop_state(display_input(sdk))
            assert len(transport.events) == before
    finally:
        await sb.disconnect()


@pytest.mark.parametrize(
    "variant,fields,expected",
    [
        ("WINDOW", {"pid": 42, "window_id": 123}, {"kind": "window", "pid": 42, "window_id": 123}),
        ("DESKTOP", {"display_id": "primary"}, {"kind": "desktop", "display_id": "primary"}),
    ],
)
async def test_real_canonical_action_target_serializes_over_the_env_carrier(
    sdk, records, refusal, variant, fields, expected
):
    transport = native_transport(result=refusal)
    sandbox = await mcp_sandbox(transport)
    try:
        async with sandbox.driver.connect() as driver:
            with pytest.raises(sdk.DriverError.Tool) as error:
                await driver.click(
                    sdk.ClickInput(
                        position=sdk.ClickPosition.COORDINATES(x=12.5, y=34.5),
                        target=getattr(sdk.ActionTarget, variant)(**fields),
                        delivery_mode=sdk.InputDeliveryMode.FOREGROUND,
                        session=sandbox.driver.session_name(driver),
                        button=None,
                        count=None,
                    )
                )
            assert error.value.tool == "click"
            assert error.value.error_code == "foreground_required"
            name, method, path, rpc, _headers = transport.events[-1]
            assert (name, method, path) == ("mcp", "POST", "/mcp")
            assert rpc["method"] == "cua/driver/v1/exchange"
            # The binding bounds the exchange by the request deadline (120 s by
            # default) plus its own margin.
            assert len(transport.exchange_timeouts) == 1
            assert 0 < transport.exchange_timeouts[0] <= 125
            request = envelope_of(transport)
            assert request["name"] == "click"
            assert request["arguments"] == {
                "x": 12.5,
                "y": 34.5,
                "target": expected,
                "delivery_mode": "foreground",
                "session": "session-1",
            }
    finally:
        await sandbox.disconnect()


async def test_real_canonical_tool_result_preserves_structured_refusal(sdk, records, refusal):
    transport = native_transport(result=refusal)
    sandbox = await mcp_sandbox(transport)
    try:
        async with sandbox.driver.connect() as driver:
            result = await driver.get_desktop_state(display_input(sdk))
            assert isinstance(result, sdk.ToolResult)
            assert result.is_error is True
            assert result.text == refusal["content"][0]["text"]
            assert result.error_code == "foreground_required"
            assert json.loads(result.structured_json) == refusal["structuredContent"]
            assert json.loads(result.raw_json) == refusal
    finally:
        await sandbox.disconnect()
