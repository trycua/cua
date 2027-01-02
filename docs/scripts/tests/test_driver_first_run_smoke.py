"""Synthetic result-oracle checks; importing the runner does not install anything."""

import importlib.util
from pathlib import Path
import unittest


spec = importlib.util.spec_from_file_location(
    "driver_first_run", Path(__file__).parents[1] / "verify-driver-first-run-linux.py"
)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


VIEW = """Current view 4 · window 77
- window "galculator"
  - [3] text "42" @(90,20) 180x30
  - [4] push button "4" @(30,90) 40x30
  - [5] push button "×" @(80,90) 40x30
"""


class ViewTests(unittest.TestCase):
    def test_text_rows_show_the_result(self):
        for row in ('- [3] text "42" @(90,20) 180x30', '- static = "42"', '  - [3] entry "Result" = "42"'):
            with self.subTest(row=row):
                self.assertTrue(runner.displays_42(row))

    def test_buttons_other_numbers_and_row_numbers_do_not_pass(self):
        for row in ('- [3] toggle button "42"', '- [3] text "642"', '- [42] text "7"', 'Notice: "42"'):
            with self.subTest(row=row):
                self.assertFalse(runner.displays_42(row))

    def test_a_button_is_found_by_its_label_only(self):
        self.assertEqual(runner.button(VIEW, {"*", "×"}), 5)
        self.assertEqual(runner.view_number(VIEW), 4)
        for labels in ({"42"}, {"9"}):
            with self.subTest(labels=labels), self.assertRaises(RuntimeError):
                runner.button(VIEW, labels)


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
    def test_require_mcp_tools_accepts_the_agent_tools(self):
        runner.require_mcp_tools({"tools": [{"name": "apps"}, {"name": "computer"}, {"name": "browser"}]})

    def test_require_mcp_tools_names_what_is_missing(self):
        with self.assertRaisesRegex(
            RuntimeError,
            r"^MCP discovery lacks required tools: missing=apps, computer; discovered=click$",
        ):
            runner.require_mcp_tools({"tools": [{"name": "click"}]})

    def test_require_mcp_tools_handles_empty_listing(self):
        with self.assertRaisesRegex(RuntimeError, r"discovered=\(none\)$"):
            runner.require_mcp_tools({"tools": []})


if __name__ == "__main__":
    unittest.main()
