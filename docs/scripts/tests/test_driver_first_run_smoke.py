"""Synthetic result-oracle checks; importing the runner does not install anything."""

import importlib.util
from pathlib import Path
import unittest


spec = importlib.util.spec_from_file_location(
    "driver_first_run", Path(__file__).parents[1] / "verify-driver-first-run-linux.py"
)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class DisplayResultTests(unittest.TestCase):
    def test_gtk_text_label(self):
        self.assertTrue(runner.displays_42({
            "elements": [{"role": "text", "label": "42", "value": None}]
        }))

    def test_accessible_text_value(self):
        self.assertTrue(runner.displays_42({
            "elements": [{"role": "entry", "label": "Result", "value": "42"}]
        }))

    def test_other_controls_numbers_and_snapshot_indices_do_not_pass(self):
        for element in (
            {"role": "toggle button", "label": "42"},
            {"role": "text", "label": "642"},
            {"role": "text", "label": "7", "element_index": 42},
        ):
            with self.subTest(element=element):
                self.assertFalse(runner.displays_42({
                    "elements": [element], "tree_markdown": '[42] text "7"'
                }))


class AssetUrlTests(unittest.TestCase):
    def test_accepts_slim_cli_and_legacy_binary_urls(self):
        slim = (
            "https://github.com/trycua/cua/releases/download/"
            "cua-driver-rs-v0.81.1/cua-driver-rs-0.81.1-linux-x86_64-cli.tar.gz"
        )
        legacy = (
            "https://github.com/trycua/cua/releases/download/"
            "cua-driver-rs-v0.79.3/cua-driver-rs-0.79.3-linux-x86_64-binary.tar.gz"
        )
        self.assertEqual(runner.matched_component_asset_url("0.81.1", f"Downloading {slim}\n"), slim)
        self.assertEqual(runner.matched_component_asset_url("0.79.3", f"Downloading {legacy}\n"), legacy)
        self.assertIsNone(runner.matched_component_asset_url("0.81.1", f"Downloading {legacy}\n"))


class McpDiscoveryTests(unittest.TestCase):
    def test_mcp_command_requests_legacy_registry_over_socket(self):
        self.assertEqual(
            runner.mcp_command(Path("bin/cua-driver"), Path("driver.sock")),
            ["bin/cua-driver", "mcp", "--legacy-mcp", "--socket", "driver.sock"],
        )

    def test_require_mcp_tools_accepts_full_registry(self):
        listing = {
            "tools": [
                {"name": name}
                for name in ("launch_app", "get_window_state", "click", "get_desktop_state", "list_windows")
            ]
        }
        runner.require_mcp_tools(listing)

    def test_require_mcp_tools_rejects_packed_surface_with_details(self):
        listing = {"tools": [{"name": "apps"}, {"name": "computer"}, {"name": "browser"}]}
        with self.assertRaisesRegex(
            RuntimeError,
            r"^MCP discovery lacks required tools: "
            r"missing=click, get_desktop_state, get_window_state, launch_app; "
            r"discovered=apps, browser, computer$",
        ):
            runner.require_mcp_tools(listing)

    def test_require_mcp_tools_handles_empty_listing(self):
        with self.assertRaisesRegex(RuntimeError, r"discovered=\(none\)$"):
            runner.require_mcp_tools({"tools": []})


if __name__ == "__main__":
    unittest.main()
