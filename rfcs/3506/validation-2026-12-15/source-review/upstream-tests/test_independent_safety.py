"""Independent deterministic safety contracts; failures are findings, not xfails.
No live driver/network. Counts are _call_tool_async invocations, not physical input.
"""
import asyncio
import concurrent.futures
import importlib.util
import builtins
from unittest.mock import Mock
import pytest
from mcp.shared.exceptions import MCPError
from mcp_types.jsonrpc import CONNECTION_CLOSED
from tools.computer_use.cua_backend_session import _CuaDriverSession
import tools.computer_use.cua_backend_session as module

OK = {"isError": False, "structuredContent": {}}

class Bridge:
    def run(self, coro, timeout=None):
        return asyncio.run(coro)

def session(outcomes):
    sess = _CuaDriverSession(Bridge())
    sess._started = True
    sess.sends = []
    iterator = iter(outcomes)
    async def call(name, args):
        sess.sends.append((name, args))
        outcome = next(iterator)
        if isinstance(outcome, Exception):
            raise outcome
        return outcome
    sess._call_tool_async = call
    def recreated(*args, **kwargs):
        sess._timeout_suspect = False
    sess._recreate_session = Mock(side_effect=recreated)
    sess._call_tool_via_cli = Mock(side_effect=AssertionError("No CLI/global fallback permitted"))
    return sess

def closed():
    return MCPError(CONNECTION_CLOSED, "localized connection failure")

@pytest.mark.parametrize("code", [-32602, -32603, -32001])
@pytest.mark.parametrize("name", ["list_windows", "type_text"])
def test_unrelated_mcp_errors_propagate_without_reconnect(code, name):
    error = MCPError(code, "Connection closed")
    s = session([error])
    with pytest.raises(MCPError) as result:
        s.call_tool(name, {})
    assert result.value is error
    assert len(s.sends) == 1
    s._recreate_session.assert_not_called()
    s._call_tool_via_cli.assert_not_called()

@pytest.mark.parametrize("name", sorted(_CuaDriverSession._TRANSPORT_REPLAY_SAFE_TOOLS))
def test_all_whitelisted_reads_retry_once_only(name):
    s = session([closed(), OK])
    assert s.call_tool(name, {}) == OK
    assert len(s.sends) == 2
    assert s._recreate_session.call_count == 1
    s._call_tool_via_cli.assert_not_called()

@pytest.mark.parametrize("name", ["click", "type_text", "key_press", "run_steps", "unknown_future_tool"])
def test_mutations_and_unknown_tools_not_replayed(name):
    s = session([closed()])
    result = s.call_tool(name, {})
    assert result["structuredContent"]["code"] == "transport_outcome_unknown"
    assert result["structuredContent"]["next_step"] == "fresh_state"
    assert len(s.sends) == 1
    assert s._recreate_session.call_count == 1
    s._call_tool_via_cli.assert_not_called()

@pytest.mark.parametrize("name", ["list_windows", "type_text"])
def test_failed_recreation_never_replays(name):
    s = session([closed()])
    s._recreate_session.side_effect = RuntimeError("synthetic recreation failed")
    with pytest.raises(RuntimeError, match="recreation failed"):
        s.call_tool(name, {})
    assert len(s.sends) == 1
    assert s._recreate_session.call_count == 1
    s._call_tool_via_cli.assert_not_called()

def test_failed_recreation_preserves_mutation_uncertainty():
    s = session([closed()])
    s._recreate_session.side_effect = RuntimeError("synthetic recreation failed")
    result = s.call_tool("type_text", {"text": "synthetic"})
    assert len(s.sends) == 1
    assert result["structuredContent"]["code"] == "transport_outcome_unknown"
    assert result["structuredContent"]["next_step"] == "fresh_state"

def test_read_repeated_connection_loss_is_bounded():
    second = closed()
    s = session([closed(), second])
    with pytest.raises(MCPError) as result:
        s.call_tool("list_windows", {})
    assert result.value is second
    assert len(s.sends) == 2
    assert s._recreate_session.call_count == 1
    s._call_tool_via_cli.assert_not_called()

def test_mutation_losses_on_separate_calls_are_not_automatic_replays():
    s = session([closed(), closed()])
    for _ in range(2):
        assert s.call_tool("type_text", {})["structuredContent"]["code"] == "transport_outcome_unknown"
    assert len(s.sends) == 2
    assert s._recreate_session.call_count == 2

def test_timeout_marks_suspect_recovers_before_next_read_without_replay():
    s = session([concurrent.futures.TimeoutError("synthetic timeout"), OK])
    result = s.call_tool("type_text", {})
    assert result["structuredContent"]["code"] == "timeout_outcome_unknown"
    assert s._timeout_suspect is True
    assert len(s.sends) == 1
    s._recreate_session.assert_not_called()
    assert s.call_tool("list_windows", {}) == OK
    assert len(s.sends) == 2
    assert s._recreate_session.call_args.kwargs["clear_timeout_suspect"] is True

def test_unrelated_mcp_error_daemon_proxy_text_must_not_trigger_cli_fallback():
    error = MCPError(-32602, "daemon proxy invalid parameter")
    s = session([error])
    with pytest.raises(MCPError) as result:
        s.call_tool("list_windows", {})
    assert result.value is error
    s._call_tool_via_cli.assert_not_called()

def test_sdk_installed_after_module_import_is_recognized(monkeypatch):
    real_import = builtins.__import__
    def unavailable(name, *args, **kwargs):
        if name == "mcp" or name.startswith("mcp.") or name.startswith("mcp_types"):
            raise ImportError("simulated first run before optional MCP installation")
        return real_import(name, *args, **kwargs)
    spec = importlib.util.spec_from_file_location("isolated_session_probe", module.__file__)
    fresh = importlib.util.module_from_spec(spec)
    with monkeypatch.context() as patch:
        patch.setattr(builtins, "__import__", unavailable)
        spec.loader.exec_module(fresh)
    # Optional SDK now available, with no production installs or module changes.
    assert fresh._CuaDriverSession._is_closed_session_error(closed()) is True
