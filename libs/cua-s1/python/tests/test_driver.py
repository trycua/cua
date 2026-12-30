from __future__ import annotations

import asyncio
import contextlib
import json
import os
import sys
import types
from pathlib import Path

import pytest

from cua_s1.driver import BaseDriver, DriverError, McpDriver, WindowSnapshot, WindowTarget
from cua_s1.schema import Element


class StubDriver(BaseDriver):
    def __init__(self, windows):
        super().__init__(session="test")
        self.windows = windows

    def call(self, tool, **args):
        assert tool == "list_windows"
        return {"windows": self.windows}


class MutationDriver(BaseDriver):
    def __init__(self, action):
        super().__init__(session="test")
        self.action = action

    def call(self, tool, **args):
        if tool == "click":
            return self.action
        if tool == "get_window_state":
            return {
                "snapshot_id": "snapshot-2",
                "elements_complete": True,
                "elements": [],
            }
        raise AssertionError(tool)


def test_find_window_rejects_ambiguous_and_missing_targets():
    driver = StubDriver(
        [
            {"pid": 10, "window_id": 20, "title": "Application form", "is_on_screen": True},
            {"pid": 10, "window_id": 21, "title": "Application form", "is_on_screen": True},
        ]
    )

    with pytest.raises(DriverError) as ambiguous:
        driver.find_window(title_contains="application")
    assert ambiguous.value.code == "ambiguous_window"
    assert len(ambiguous.value.details["matches"]) == 2

    with pytest.raises(DriverError) as missing:
        driver.find_window(window_id=999)
    assert missing.value.code == "window_not_found"

    assert driver.find_window(pid=10, window_id=21)["window_id"] == 21


def test_find_window_matches_a_large_id_sent_as_a_decimal_string():
    # cua-driver sends ids above 2**53 - 1 as strings (#5617).
    large = 8150598731930175945
    driver = StubDriver(
        [{"pid": 10, "window_id": str(large), "title": "Form", "is_on_screen": True}]
    )

    window = driver.find_window(pid=10, window_id=large)

    assert window["window_id"] == large


def test_snapshot_requires_a_unique_fresh_element_token():
    planned = Element("Edit", "Email", index=4)
    target = WindowTarget(10, 20)
    snapshot = WindowSnapshot(
        target=target,
        elements=[Element("Edit", "Email", index=4, element_token="snapshot-token")],
        snapshot_id="snapshot-1",
        tree_markdown="",
        elements_complete=True,
        raw={},
    )
    assert snapshot.token_for(planned, snapshot) == "snapshot-token"

    duplicate = WindowSnapshot(
        target=target,
        elements=[
            Element("Edit", "Email", index=4, element_token="one"),
            Element("Edit", "Email", index=4, element_token="two"),
        ],
        snapshot_id="snapshot-2",
        tree_markdown="",
        elements_complete=True,
        raw={},
    )
    with pytest.raises(DriverError) as caught:
        duplicate.token_for(planned, snapshot)
    assert caught.value.code == "element_not_uniquely_resolved"


@pytest.mark.parametrize("action", [{}, {"effect": "unverifiable", "route": "accessibility"}])
def test_mutation_requires_a_confirmed_driver_effect(action):
    driver = MutationDriver(action)

    with pytest.raises(DriverError) as caught:
        driver.click(WindowTarget(10, 20), "token", delivery_mode="background")

    assert caught.value.code == "action_effect_unconfirmed"
    assert caught.value.outcome_unknown is True
    assert caught.value.details["post_action_observation"]["snapshot_id"] == "snapshot-2"


def test_set_value_is_optional_and_fails_closed_without_discovery():
    driver = MutationDriver({"effect": "confirmed", "route": "accessibility"})

    assert driver.supports_value_mutation() is False
    with pytest.raises(DriverError) as caught:
        driver.set_value(WindowTarget(10, 20), "token", "value")
    assert caught.value.code == "unsupported_driver_capability"


def test_click_payload_and_effect_expectations_conform_to_portable_manifest():
    manifest_path = Path(__file__).parents[3] / "cua-driver" / "contract" / "manifest.json"
    manifest = json.loads(manifest_path.read_text())
    click = next(tool for tool in manifest["tools"] if tool["name"] == "click")

    assert {"target", "delivery_mode"} <= set(click["input_schema"]["required"])
    effect = click["success_output_schema"]["properties"]["effect"]
    assert "effect" in click["success_output_schema"]["required"]
    assert set(effect["enum"]) == {
        "confirmed",
        "partial",
        "unverifiable",
        "suspected_noop",
        "refused",
    }
    assert all(tool["name"] != "set_value" for tool in manifest["tools"])


def test_window_state_asks_for_the_full_response():
    """cua-driver 0.35 returns lean markdown by default; s1 needs elements."""

    calls = []

    class RecordingDriver(BaseDriver):
        def call(self, tool, **args):
            calls.append((tool, args))
            return {
                "snapshot_id": "s1",
                "elements_complete": True,
                "elements": [],
                "tree_markdown": "",
            }

    snapshot = RecordingDriver(session="test").window_state(WindowTarget(pid=10, window_id=20))
    assert snapshot.elements_complete is True
    assert calls[0][0] == "get_window_state"
    assert calls[0][1]["full_output"] is True


def test_window_state_falls_back_for_drivers_before_0_35():
    calls = []

    class OldDriver(BaseDriver):
        def call(self, tool, **args):
            calls.append(args)
            if "full_output" in args:
                raise DriverError(
                    "driver_tool_refused",
                    "refused",
                    tool=tool,
                    details={
                        "response": {"error": "get_window_state: unknown argument full_output"}
                    },
                )
            return {"snapshot_id": "s1", "elements_complete": True, "elements": []}

    snapshot = OldDriver(session="test").window_state(WindowTarget(pid=10, window_id=20))
    assert snapshot.snapshot_id == "s1"
    assert [("full_output" in args) for args in calls] == [True, False]


def _install_fake_mcp(monkeypatch, *, initialize_error=None):
    """Stand-in for the optional `mcp` package. Its contexts note which task
    entered and left them, because the real ones may only be left by the task
    that entered them."""
    log = []

    @contextlib.asynccontextmanager
    async def stdio_client(params):
        log.append(("start", asyncio.current_task()))
        try:
            yield "read", "write"
        finally:
            log.append(("stop", asyncio.current_task()))

    class ClientSession:
        def __init__(self, read, write):
            pass

        async def __aenter__(self):
            return self

        async def __aexit__(self, *exc_info):
            return None

        async def initialize(self):
            if initialize_error:
                raise initialize_error

        async def list_tools(self):
            return types.SimpleNamespace(tools=[types.SimpleNamespace(name="click")])

        async def call_tool(self, tool, payload):
            await asyncio.sleep(60)

    mcp = types.ModuleType("mcp")
    mcp.ClientSession = ClientSession
    mcp.StdioServerParameters = types.SimpleNamespace
    stdio = types.ModuleType("mcp.client.stdio")
    stdio.stdio_client = stdio_client
    monkeypatch.setitem(sys.modules, "mcp", mcp)
    monkeypatch.setitem(sys.modules, "mcp.client", types.ModuleType("mcp.client"))
    monkeypatch.setitem(sys.modules, "mcp.client.stdio", stdio)
    return log


def test_mcp_timeout_reports_an_unknown_outcome(monkeypatch):
    log = _install_fake_mcp(monkeypatch)
    driver = McpDriver(session="test", binary="cua-driver", timeout_seconds=0.5)
    try:
        with pytest.raises(DriverError) as caught:
            driver.call("click", element_token="token")
    finally:
        driver.close()

    assert caught.value.code == "driver_timeout"
    assert caught.value.tool == "click"
    assert caught.value.outcome_unknown is True
    (_, started_by), (_, stopped_by) = log
    assert started_by is stopped_by


def test_mcp_connection_failure_stops_the_server(monkeypatch):
    log = _install_fake_mcp(monkeypatch, initialize_error=RuntimeError("bad handshake"))

    with pytest.raises(RuntimeError, match="bad handshake"):
        McpDriver(session="test", binary="cua-driver")

    assert [event for event, _ in log] == ["start", "stop"]


def test_mcp_server_process_gets_the_whole_environment(monkeypatch, tmp_path):
    pytest.importorskip("mcp")
    seen = tmp_path / "seen"
    server = tmp_path / "cua-driver"
    server.write_text(f"#!/bin/sh\necho \"$DISPLAY $CUA_DRIVER_HOME\" > '{seen}'\nexec sleep 30\n")
    server.chmod(0o755)
    monkeypatch.setenv("DISPLAY", ":7")
    monkeypatch.setenv("CUA_DRIVER_HOME", "/driver-home")

    with pytest.raises(DriverError):
        McpDriver(session="test", binary=str(server), timeout_seconds=2)

    assert seen.read_text().split() == [":7", "/driver-home"]


def test_mcp_connection_timeout_stops_the_real_server_process(tmp_path):
    pytest.importorskip("mcp")
    pid_file = tmp_path / "pid"
    server = tmp_path / "cua-driver"
    # Answers nothing, and outlives a closed stdin.
    server.write_text(f"#!/bin/sh\necho $$ > '{pid_file}'\nexec sleep 30\n")
    server.chmod(0o755)

    with pytest.raises(DriverError) as caught:
        McpDriver(session="test", binary=str(server), timeout_seconds=2)

    assert caught.value.code == "driver_timeout"
    with pytest.raises(ProcessLookupError):
        os.kill(int(pid_file.read_text()), 0)


def _observe(elements, markdown=""):
    class StateDriver(BaseDriver):
        def call(self, tool, **args):
            return {
                "snapshot_id": "s1",
                "elements_complete": True,
                "elements": elements,
                "tree_markdown": markdown,
            }

    return StateDriver(session="test").window_state(WindowTarget(pid=10, window_id=20)).elements


def test_an_empty_field_does_not_get_the_value_of_a_label_naming_its_index():
    markdown = (
        '- [0] Window "Form"\n'
        '  - [7] Edit "Answer [1] of 2" [value="someone else"]\n'
        '  - [1] Edit "Name"\n'
        '  - [2] Edit "City" [value="Rome"]\n'
    )
    elements = [
        {"element_index": 1, "role": "Edit", "label": "Name"},
        {"element_index": 2, "role": "Edit", "label": "City"},
    ]

    assert [element.value for element in _observe(elements, markdown)] == ["", "Rome"]


@pytest.mark.parametrize("selected", [True, False])
def test_a_partly_checked_box_has_no_known_state(selected):
    """cua-driver reports `checked: "mixed"`, and separately whether the row is selected."""

    raw = {"element_index": 1, "role": "check box", "label": "All", "selected": selected}

    assert _observe([{**raw, "checked": "mixed"}])[0].checked is None
    assert _observe([{**raw, "checked": None}])[0].checked is selected
    assert _observe([{**raw, "checked": True}])[0].checked is True
