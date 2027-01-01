from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import platform
import socket
import tempfile
import threading
import unittest
from pathlib import Path


def _library_name() -> str:
    if os.name == "nt":
        return "cua_driver_sdk.dll"
    if platform.system() == "Darwin":
        return "libcua_driver_sdk.dylib"
    return "libcua_driver_sdk.so"


LIBRARY = Path(__file__).parents[1] / "src" / "cua_driver" / _library_name()


@unittest.skipUnless(LIBRARY.exists(), "host-native UniFFI library is not staged")
class GeneratedOptionsTests(unittest.TestCase):
    def test_public_constructors_keep_released_signatures(self) -> None:
        import inspect

        from cua_driver import CuaDriver

        # Released callers pass these by keyword; embedded is an additive keyword-only option.
        self.assertEqual(str(inspect.signature(CuaDriver.connect)), "(socket_path)")
        self.assertEqual(str(inspect.signature(CuaDriver.create)), "(options=None, *, embedded=False)")

    def test_action_target_is_public_and_uses_the_generated_contract(self) -> None:
        import cua_driver
        from cua_driver import (
            ActionTarget, ClickButton, ClickInput, ClickPosition, InputDeliveryMode,
        )
        from cua_driver._native_contract import ActionTarget as GeneratedActionTarget

        self.assertIn("ActionTarget", cua_driver.__all__)
        self.assertIs(ActionTarget, GeneratedActionTarget)
        target = ActionTarget.DESKTOP(display_id="primary")
        click = ClickInput(
            position=ClickPosition.COORDINATES(x=10.0, y=20.0), target=target,
            delivery_mode=InputDeliveryMode.FOREGROUND, session=None,
            button=ClickButton.LEFT, count=1,
        )
        self.assertIs(click.target, target)
        captured = ClickInput(
            position=ClickPosition.CAPTURED_COORDINATES(
                x=10.0, y=20.0, capture_id="capture-1"
            ),
            target=target, delivery_mode=InputDeliveryMode.FOREGROUND,
            session=None, button=ClickButton.LEFT, count=1,
        )
        self.assertEqual(captured.position.capture_id, "capture-1")
        self.assertTrue(ActionTarget.WINDOW(pid=1, window_id=2).is_WINDOW())
        with self.assertRaises(TypeError):
            ClickInput(x=10.0, y=20.0)
        for name in (
            "ActionCommit",
            "AppInfo", "ClickPosition", "ElementFrame", "GetWindowStateInput",
            "InputDeliveryMode", "ListAppsInput", "ListAppsOutput", "ListWindowsInput",
            "ListWindowsOutput", "SnapshotImage", "WindowBounds", "WindowElement",
            "WindowInfo", "WindowStateOutput",
            "ParseVisualRegionsInput", "ParseVisualRegionsOptions",
            "ParseVisualRegionsOutput", "VisualCaptureProvenance",
            "VisualParseError", "VisualParseErrorCode", "VisualRegion",
        ):
            self.assertIn(name, cua_driver.__all__)
            self.assertIsNotNone(getattr(cua_driver, name))

    def test_embedded_overlay_option_defaults_false_and_accepts_true(self) -> None:
        from cua_driver import EmbeddedDriverHostOptions

        required = {
            "binary_path": "/example/cua-driver",
            "host_bundle_id": "com.example.host",
            "socket_path": None,
            "startup_timeout_ms": None,
            "shutdown_timeout_ms": None,
            "permission_mode": None,
            "dangerously_bypass_approvals": False,
            "environment": [],
            "inherit_stderr": False,
        }

        self.assertFalse(EmbeddedDriverHostOptions(**required).no_overlay)


@unittest.skipUnless(LIBRARY.exists(), "host-native UniFFI library is not staged")
@unittest.skipIf(os.name == "nt", "Unix socket fixture")
class SdkLoaderTests(unittest.TestCase):
    def test_generated_python_embedded_host_owns_the_rust_lifecycle(self) -> None:
        from cua_driver import CuaDriver, EmbeddedCuaDriverHost

        with tempfile.TemporaryDirectory() as directory:
            binary_path = Path(directory) / "fake cua-driver"
            binary_path.write_text(
                """#!/usr/bin/env python3
import json
import os
import select
import socket
import sys

args = sys.argv[1:]
socket_path = args[args.index("--socket") + 1]
host_bundle_id = args[args.index("--host-bundle-id") + 1]
server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
server.bind(socket_path)
os.chmod(socket_path, 0o600)
server.listen(8)
while True:
    readable, _, _ = select.select([server, sys.stdin.buffer], [], [], 1)
    if sys.stdin.buffer in readable:
        if not sys.stdin.buffer.read(1):
            break
    if server in readable:
        connection, _ = server.accept()
        with connection:
            request = json.loads(connection.makefile("r", encoding="utf-8").readline())
            if request["method"] == "metadata":
                result = {
                    "driver_version": "0.10.0",
                    "contract_version": "0.12.0",
                    "tools_list_schema_version": "1",
                    "capability_version": "1",
                    "mcp_protocol_version": "2025-06-18",
                    "pid": os.getpid(),
                    "embedded": True,
                    "host_bundle_id": host_bundle_id,
                }
            else:
                result = {"tools": [{"name": "embedded_fixture"}]}
            connection.sendall((json.dumps({"ok": True, "result": result}) + "\\n").encode())
server.close()
try:
    os.unlink(socket_path)
except FileNotFoundError:
    pass
""",
                encoding="utf-8",
            )
            binary_path.chmod(0o755)

            async def scenario() -> str:
                host = EmbeddedCuaDriverHost(
                    str(binary_path), "com.example.python-embedded"
                )
                connection = await host.start()
                driver = CuaDriver.connect(connection.socket_path)
                metadata = await driver.metadata()
                self.assertTrue(metadata.embedded)
                self.assertEqual(metadata.pid, connection.pid)
                self.assertEqual(
                    metadata.host_bundle_id, "com.example.python-embedded"
                )
                self.assertEqual(
                    json.loads(await driver.list_tools_json()),
                    {"tools": [{"name": "embedded_fixture"}]},
                )
                await host.stop()
                return connection.socket_path

            socket_path = asyncio.run(scenario())
            self.assertFalse(Path(socket_path).exists())

    def test_generated_python_sdk_calls_the_rust_daemon_interface(self) -> None:
        import cua_driver
        from cua_driver import (
            ActionEffect,
            ActionRoute,
            ActionTarget,
            ClickPosition,
            InputDeliveryMode,
            ClickButton,
            ClickInput,
            CuaDriver,
            GetDesktopStateInput,
            ParseVisualRegionsInput,
            ParseVisualRegionsOptions,
        )

        self.assertFalse(hasattr(cua_driver, "AsyncCuaDriver"))
        self.assertFalse(hasattr(cua_driver, "StdioMcpTransport"))
        self.assertIsNone(importlib.util.find_spec("cua_driver.sdk"))
        self.assertIsNone(importlib.util.find_spec("cua_driver.native"))

        with tempfile.TemporaryDirectory() as directory:
            socket_path = str(Path(directory) / "driver.sock")
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(socket_path)
            listener.listen(4)
            captured: list[dict[str, object]] = []

            def serve() -> None:
                while len(captured) < 5:
                    connection, _ = listener.accept()
                    with connection:
                        line = connection.makefile("r", encoding="utf-8").readline()
                        request = json.loads(line)
                        if request["method"] == "metadata":
                            result = {
                                "driver_version": "0.12.6",
                                "contract_version": "0.12.0",
                                "tools_list_schema_version": "1",
                                "capability_version": "1",
                                "mcp_protocol_version": "2025-06-18",
                                "pid": os.getpid(),
                                "embedded": False,
                            }
                        else:
                            captured.append(request)
                            if request["name"] == "get_desktop_state":
                                structured = {"screenshot_width": 2, "screenshot_height": 2}
                            elif request["name"] == "browser_window_tabs":
                                structured = {
                                    "pid": 42, "window_id": 123, "is_browser": True,
                                    "product": "helium", "family": "chromium",
                                    "status": "available", "is_private": False,
                                    "tabs": [{"tab_ref": "native-tab", "title": "Tab", "active": True}],
                                    "active_tab_ref": "native-tab",
                                    "page": {"title": "Tab", "host": "example.org", "url": "https://example.org"},
                                }
                            elif request["name"] == "select_browser_tab":
                                structured = request["args"]
                            elif request["name"] == "parse_visual_regions":
                                structured = {
                                    "schema": "cua.visual_regions_v1",
                                    "capture": {
                                        "capture_id": "capture-123",
                                        "source": {"kind": "primary_desktop", "display_id": "primary"},
                                        "screenshot": {
                                            "reference": "sha256:abc",
                                            "width": 2,
                                            "height": 2,
                                            "mime_type": "image/png",
                                            "sha256": "abc",
                                        },
                                        "action_coordinate_space": {"kind": "identity"},
                                    },
                                    "parser": {
                                        "extension_id": "cua-perception",
                                        "extension_version": "1.0.0",
                                        "model_id": "fixture",
                                        "model_version": "1",
                                        "runtime": "fixture",
                                    },
                                    "regions": [],
                                    "timing": {"duration_ms": 1},
                                }
                            else:
                                structured = {
                                    "effect": "unverifiable",
                                    "route": "global_input",
                                    "delivery": {"mode": "not_applicable"},
                                }
                            result = {
                                "content": [
                                    {"type": "text", "text": "python ffi"},
                                    {
                                        "type": "image",
                                        "mimeType": "image/png",
                                        "data": "cG5n",
                                    },
                                ],
                                "structuredContent": structured,
                                "isError": False,
                            }
                        response = {"ok": True, "result": result}
                        connection.sendall((json.dumps(response) + "\n").encode())

            server = threading.Thread(target=serve)
            server.start()
            driver = CuaDriver.connect(socket_path)
            expected_methods = {
                "start_session",
                "get_session",
                "list_sessions",
                "end_session",
                "get_desktop_state",
                "set_agent_cursor",
                "get_agent_cursor_state",
                "click",
                "hover",
                "drag",
                "scroll",
                "type_text",
                "press_key",
                "parse_visual_regions",
            }
            self.assertTrue(all(hasattr(driver, name) for name in expected_methods))
            desktop_result = asyncio.run(
                driver.get_desktop_state(
                    GetDesktopStateInput(
                        metadata_only=None,
                        session="python-run",
                        screenshot_out_file=None,
                        max_image_dimension=1600,
                    )
                )
            )
            action_result = asyncio.run(
                driver.click(
                    ClickInput(
                        position=ClickPosition.COORDINATES(x=12.0, y=34.0),
                        target=ActionTarget.DESKTOP(display_id="primary"),
                        delivery_mode=InputDeliveryMode.FOREGROUND,
                        session="python-run",
                        button=ClickButton.LEFT,
                        count=1,
                    )
                )
            )
            visual_result = asyncio.run(
                driver.parse_visual_regions(
                    ParseVisualRegionsInput(
                        capture_id="capture-123",
                        options=ParseVisualRegionsOptions(
                            kinds=None, min_confidence=None, max_regions=None
                        ),
                    )
                )
            )
            tabs = asyncio.run(driver.browser_window_tabs(42, 123))
            self.assertIsInstance(tabs, cua_driver.BrowserWindowTabs)
            self.assertEqual(tabs.family, cua_driver.BrowserEngineFamily.CHROMIUM)
            self.assertEqual(tabs.status, cua_driver.BrowserTabsStatus.AVAILABLE)
            self.assertEqual(tabs.page.host, "example.org")
            selected = asyncio.run(driver.select_browser_tab(42, 123, tabs.tabs[0].tab_ref))
            self.assertIsInstance(selected, cua_driver.BrowserTabSelection)
            self.assertEqual(selected.tab_ref, "native-tab")
            server.join(timeout=5)
            listener.close()

        self.assertEqual(desktop_result.text, "python ffi")
        self.assertEqual(desktop_result.images[0].mime_type, "image/png")
        self.assertIsNone(desktop_result.action)
        self.assertEqual(json.loads(desktop_result.structured_json)["screenshot_width"], 2)
        self.assertEqual(action_result.effect, ActionEffect.UNVERIFIABLE)
        self.assertEqual(action_result.route, ActionRoute.GLOBAL_INPUT)
        self.assertFalse(hasattr(action_result, "verified"))
        self.assertEqual(
            json.loads(visual_result.structured_json)["schema"],
            "cua.visual_regions_v1",
        )
        self.assertEqual(captured[0]["name"], "get_desktop_state")
        self.assertEqual(
            captured[0]["args"], {"session": "python-run", "max_image_dimension": 1600}
        )
        self.assertEqual(captured[0]["client_kind"], "python_sdk")
        self.assertEqual(captured[1]["name"], "click")
        self.assertEqual(
            captured[1]["args"],
            {
                "x": 12.0,
                "y": 34.0,
                "target": {"kind": "desktop", "display_id": "primary"},
                "delivery_mode": "foreground",
                "session": "python-run",
                "button": "left",
                "count": 1,
            },
        )
        self.assertEqual(captured[2]["name"], "parse_visual_regions")
        self.assertEqual(
            captured[2]["args"],
            {"capture_id": "capture-123", "options": {}},
        )

        self.assertEqual(captured[3]["name"], "browser_window_tabs")
        self.assertEqual(captured[3]["args"], {"pid": 42, "window_id": 123})
        self.assertEqual(captured[4]["name"], "select_browser_tab")
        self.assertEqual(captured[4]["args"], {"pid": 42, "window_id": 123, "tab_ref": "native-tab"})

    def test_legacy_authorization_host_answers_live_policy_asks(self) -> None:
        from cua_driver import (
            ConfiguredDriverOptions, CuaDriver, DriverAuthorizationAction,
            DriverAuthorizationDecision, DriverAuthorizationHost,
            DriverAuthorizationRequest, Policy, PolicyDecision, PolicyRule,
            RuntimeAuthorizationOptions, SessionPermissionMode,
        )

        seen = []

        class Host(DriverAuthorizationHost):
            async def authorize(self, request):
                seen.append(request)
                return DriverAuthorizationDecision(
                    action=DriverAuthorizationAction.ALLOW,
                    request_digest=request.request_digest,
                )

        standard = SessionPermissionMode.STANDARD
        options = ConfiguredDriverOptions(authorization=RuntimeAuthorizationOptions(
            allowed_modes=[standard], compatibility_mode=standard,
            unrestricted_acknowledged=False, max_session_ttl_seconds=60,
            max_idle_ttl_seconds=30,
        ))
        driver = CuaDriver.create_configured_with_authorization_host(options, Host())

        async def scenario() -> None:
            try:
                await driver.set_policy(Policy(rules=[
                    PolicyRule(tool="get_config", decision=PolicyDecision.ASK),
                ]))
                for _ in range(2):
                    result = await driver.call_tool("get_config", "{}")
                    self.assertFalse(result.is_error, result.text)
                self.assertEqual(len(seen), 1)
                self.assertIsInstance(seen[0], DriverAuthorizationRequest)
                self.assertEqual(seen[0].adapter_id, "get_config")
                self.assertEqual(seen[0].schema, "cua-driver-authorization-request-v1")
            finally:
                await driver.shutdown()

        asyncio.run(asyncio.wait_for(scenario(), 10), debug=True)

    def test_live_policy_prompts_run_on_the_callers_loop(self) -> None:
        from cua_driver import (
            AskReply, CuaDriver, PermissionUI, PermissionOnboarding, Policy,
            PolicyDecision, PolicyRule,
        )

        prompts = []
        onboarded = []

        class Ui(PermissionUI, PermissionOnboarding):
            async def show_prompt(self, request):
                prompts.append((request.tool, asyncio.get_running_loop()))
                if len(prompts) > 1:
                    raise RuntimeError("dismissed")
                return AskReply.ALLOW_FOR(ttl_ms=30000)

            async def show_onboarding(self, status):
                onboarded.append(status.pid)

        ui = Ui()
        # Synchronous construction before asyncio.run must also work.
        driver = CuaDriver.create_with_permission_ui(ui)

        async def scenario() -> None:
            try:
                status = await driver.daemon_status()
                self.assertEqual(status.pid, os.getpid())
                self.assertFalse(onboarded)
                await driver.show_onboarding_if_needed(ui)
                self.assertEqual(onboarded, [os.getpid()] if status.permissions_pending else [])
                policy = Policy(rules=[PolicyRule(tool="get_config", decision=PolicyDecision.ASK)])
                await driver.set_policy(policy)
                for _ in range(2):
                    result = await driver.call_tool("get_config", "{}")
                    self.assertFalse(result.is_error, result.text)
                self.assertEqual(prompts, [("get_config", asyncio.get_running_loop())])
                await driver.set_policy(policy)
                refused = await driver.call_tool("get_config", "{}")
                self.assertEqual(refused.error_code, "authorization_required")
                self.assertEqual(len(prompts), 2)
                await driver.set_policy(Policy())
                refused = await driver.call_tool("get_config", "{}")
                self.assertEqual(refused.error_code, "permission_denied")
            finally:
                await driver.shutdown()

        asyncio.run(asyncio.wait_for(scenario(), 10), debug=True)

    def test_embedded_exclusion_and_lock_surface(self) -> None:
        from cua_driver import (
            ActiveContext, CaptureFilter, CuaDriver, DefaultApps, ExcludedAppsPolicy,
            PreferredApp, PreferredAppSource,
            ScreenLockState, ScreenLockStatus,
        )

        async def scenario() -> None:
            self.assertEqual(CaptureFilter().include_window_ids, [])
            self.assertIs(CaptureFilter().include_menu_bar, False)
            policy = ExcludedAppsPolicy(password_managers=True)
            driver = CuaDriver.create_with_excluded_apps(policy)
            try:
                defaults = await driver.default_apps()
                self.assertIsInstance(defaults, DefaultApps)
                if defaults.browser is not None:
                    self.assertIsInstance(defaults.browser, PreferredApp)
                    self.assertIsInstance(defaults.browser.source, PreferredAppSource)
                state = await driver.screen_lock()
                self.assertIsInstance(state, ScreenLockStatus)
                self.assertEqual(state.screen_locked, state.state == ScreenLockState.LOCKED)
                context = await driver.active_context()
                self.assertIsInstance(context, ActiveContext)
                if context.excluded or context.screen_locked:
                    self.assertIsNone(context.window_title)
                    self.assertIsNone(context.url_or_document)
            finally:
                await driver.shutdown()

        asyncio.run(scenario())

    def test_generated_python_sdk_can_own_the_runtime_in_process(self) -> None:
        from cua_driver import CuaDriver, DriverExecutionMode

        async def scenario() -> None:
            driver = CuaDriver.create(embedded=True)
            self.assertEqual(driver.execution_mode(), DriverExecutionMode.EMBEDDED)
            self.assertEqual(driver.socket_path(), "")
            self.assertTrue(driver.is_available())
            metadata = await driver.metadata()
            self.assertTrue(metadata.embedded)
            self.assertEqual(metadata.pid, os.getpid())
            await driver.shutdown()
            self.assertFalse(driver.is_available())

        asyncio.run(scenario())


if os.environ.get("CUA_DRIVER_REQUIRE_UNIFFI") == "1" and not LIBRARY.exists():
    raise RuntimeError(f"required staged UniFFI library is missing: {LIBRARY}")


if __name__ == "__main__":
    unittest.main()
