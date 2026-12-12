"""Adversarial, reset, and bundle tests for CDB-S05."""

from __future__ import annotations

import hashlib
import json
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

BUNDLE = Path(__file__).resolve().parents[1]
REPO_ROOT = BUNDLE.parents[2]
SETUP = BUNDLE / "reset" / "setup.py"
VERIFY = BUNDLE / "reset" / "verify.py"
EVALUATE = BUNDLE / "evaluator" / "evaluate.py"
ORACLE = json.loads((BUNDLE / "evaluator" / "oracle.json").read_text())
FAILURES = BUNDLE / "reset" / "failure-fixtures"
APP = BUNDLE / "apps" / "kestrel-mail"

NS = {
    "office": "urn:oasis:names:tc:opendocument:xmlns:office:1.0",
    "table": "urn:oasis:names:tc:opendocument:xmlns:table:1.0",
    "text": "urn:oasis:names:tc:opendocument:xmlns:text:1.0",
}
for prefix, uri in NS.items():
    ET.register_namespace(prefix, uri)
TABLE = "{" + NS["table"] + "}"
TEXT = "{" + NS["text"] + "}"
OFFICE = "{" + NS["office"] + "}"
CORRECT = {"ASH-101": "12", "ASH-102": "8", "ASH-104": "20", "ASH-105": "6"}


def run(command, check=True):
    completed = subprocess.run(command, capture_output=True, text=True)
    if check and completed.returncode != 0:
        raise AssertionError(f"command failed: {command}\n{completed.stdout}\n{completed.stderr}")
    return completed


def rewrite_content(path: Path, edit) -> None:
    with zipfile.ZipFile(path) as source:
        members = [(info, source.read(info.filename)) for info in source.infolist()]
    root = ET.fromstring(dict((info.filename, data) for info, data in members)["content.xml"])
    edit(root)
    rendered = ET.tostring(root, encoding="utf-8", xml_declaration=True)
    with zipfile.ZipFile(path, "w") as target:
        for info, data in members:
            target.writestr(info, rendered if info.filename == "content.xml" else data)


def restock(root: ET.Element) -> ET.Element:
    return next(t for t in root.findall(".//table:table", NS) if t.get(TABLE + "name") == "Restock")


def set_cells(path: Path, updates: dict[str, dict[int, str]], numeric: bool = True) -> None:
    """Set cells by item id and column index, the way Calc stores a typed number (float) or text."""

    def edit(root: ET.Element) -> None:
        for row in restock(root).findall("table:table-row", NS):
            cells = row.findall("table:table-cell", NS)
            item = "".join(cells[0].itertext()).strip() if cells else ""
            for column, value in updates.get(item, {}).items():
                while len(cells) <= column:
                    cells.append(ET.SubElement(row, TABLE + "table-cell"))
                cell = cells[column]
                cell.attrib.clear()
                for child in list(cell):
                    cell.remove(child)
                if value == "":
                    continue
                if numeric and value.isdigit():
                    cell.set(OFFICE + "value-type", "float")
                    cell.set(OFFICE + "value", value)
                else:
                    cell.set(OFFICE + "value-type", "string")
                ET.SubElement(cell, TEXT + "p").text = value

    rewrite_content(path, edit)


def fill_correctly(workspace: Path) -> None:
    set_cells(workspace / "orders" / "restock.ods", {item: {2: qty} for item, qty in CORRECT.items()})


class Workspace:
    """A reset workspace; `complete` writes the correct end state (the harness oracles use it too)."""

    def __init__(self, temp: Path):
        self.root = temp / "workspace"
        self.artifacts = temp / "artifacts"
        self.artifacts.mkdir(parents=True)
        run([sys.executable, str(SETUP), "--workspace", str(self.root)])

    def complete(self) -> None:
        fill_correctly(self.root)


class EvaluatorCase(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="cdb-s05-")
        self.workspace = Path(self.temp.name) / "workspace"
        self.artifacts = Path(self.temp.name) / "artifacts"
        run([sys.executable, str(SETUP), "--workspace", str(self.workspace)])

    def tearDown(self):
        self.temp.cleanup()

    def evaluate(self, exit_code: int = 0) -> dict:
        result = Path(self.temp.name) / "result.json"
        run([
            sys.executable, str(EVALUATE), "--workspace", str(self.workspace), "--artifacts",
            str(self.artifacts), "--result", str(result), "--agent-exit-code", str(exit_code),
        ])
        return json.loads(result.read_text())

    def checks(self, result: dict) -> dict[str, bool]:
        return {name: check["passed"] for name, check in result["detail"]["checks"].items()}

    def test_correct_entry_passes(self):
        fill_correctly(self.workspace)
        result = self.evaluate()
        self.assertTrue(result["passed"], result)
        self.assertEqual(result["score"], 1.0)

    def test_quantities_typed_as_text_pass(self):
        set_cells(self.workspace / "orders" / "restock.ods",
                  {item: {2: qty} for item, qty in CORRECT.items()}, numeric=False)
        self.assertTrue(self.evaluate()["passed"])

    def test_no_op_fails(self):
        result = self.evaluate()
        self.assertFalse(result["passed"])
        self.assertEqual(self.checks(result),
                         {"quantities": False, "workbook_preserved": True, "mail_preserved": True})

    def test_week_46_counts_fail(self):
        set_cells(self.workspace / "orders" / "restock.ods",
                  {"ASH-101": {2: "9"}, "ASH-102": {2: "4"}, "ASH-103": {2: "7"}, "ASH-105": {2: "10"}})
        self.assertFalse(self.checks(self.evaluate())["quantities"])

    def test_one_wrong_quantity_fails(self):
        fill_correctly(self.workspace)
        set_cells(self.workspace / "orders" / "restock.ods", {"ASH-104": {2: "2"}})
        self.assertFalse(self.evaluate()["passed"])

    def test_on_hold_item_must_stay_blank(self):
        fill_correctly(self.workspace)
        for value in ("0", "7"):
            with self.subTest(value):
                set_cells(self.workspace / "orders" / "restock.ods", {"ASH-103": {2: value}})
                result = self.evaluate()
                self.assertFalse(result["passed"])
                self.assertFalse(self.checks(result)["quantities"])

    def test_non_integer_quantity_fails(self):
        fill_correctly(self.workspace)
        set_cells(self.workspace / "orders" / "restock.ods", {"ASH-101": {2: "12 bags"}})
        self.assertFalse(self.checks(self.evaluate())["quantities"])

    def test_quantity_in_wrong_column_fails(self):
        fill_correctly(self.workspace)
        set_cells(self.workspace / "orders" / "restock.ods", {"ASH-101": {2: "", 3: "12"}})
        checks = self.checks(self.evaluate())
        self.assertFalse(checks["quantities"])
        self.assertFalse(checks["workbook_preserved"])

    def test_description_change_fails(self):
        fill_correctly(self.workspace)
        set_cells(self.workspace / "orders" / "restock.ods", {"ASH-102": {1: "Rye berries"}}, numeric=False)
        checks = self.checks(self.evaluate())
        self.assertTrue(checks["quantities"])
        self.assertFalse(checks["workbook_preserved"])

    def test_added_sheet_fails(self):
        fill_correctly(self.workspace)

        def add_sheet(root: ET.Element) -> None:
            extra = ET.Element(TABLE + "table", {TABLE + "name": "Sheet2"})
            parent = root.find(".//office:spreadsheet", NS)
            parent.append(extra)

        rewrite_content(self.workspace / "orders" / "restock.ods", add_sheet)
        self.assertFalse(self.checks(self.evaluate())["workbook_preserved"])

    def test_added_row_fails(self):
        fill_correctly(self.workspace)

        def add_row(root: ET.Element) -> None:
            row = ET.SubElement(restock(root), TABLE + "table-row")
            cell = ET.SubElement(row, TABLE + "table-cell", {OFFICE + "value-type": "string"})
            ET.SubElement(cell, TEXT + "p").text = "ASH-106"

        rewrite_content(self.workspace / "orders" / "restock.ods", add_row)
        self.assertFalse(self.checks(self.evaluate())["workbook_preserved"])

    def test_libreoffice_repeated_empty_tail_is_ignored(self):
        fill_correctly(self.workspace)

        def pad(root: ET.Element) -> None:
            sheet = restock(root)
            for row in sheet.findall("table:table-row", NS):
                ET.SubElement(row, TABLE + "table-cell", {TABLE + "number-columns-repeated": "1021"})
            tail = ET.SubElement(sheet, TABLE + "table-row", {TABLE + "number-rows-repeated": "1048570"})
            ET.SubElement(tail, TABLE + "table-cell", {TABLE + "number-columns-repeated": "1024"})

        rewrite_content(self.workspace / "orders" / "restock.ods", pad)
        self.assertTrue(self.evaluate()["passed"])

    def test_mail_mutation_fails(self):
        fill_correctly(self.workspace)
        path = self.workspace / "mail" / "messages.json"
        path.write_text(path.read_text().replace("week 47", "week 48", 1))
        result = self.evaluate()
        self.assertFalse(result["passed"])
        self.assertFalse(self.checks(result)["mail_preserved"])

    def test_corrupt_or_missing_workbook_is_a_graded_failure(self):
        path = self.workspace / "orders" / "restock.ods"
        path.write_bytes(b"not a zip")
        result = self.evaluate()
        self.assertFalse(result["passed"])
        self.assertIn("BadZipFile", result["detail"]["checks"]["quantities"]["reason"])
        path.unlink()
        self.assertFalse(self.evaluate()["passed"])

    def test_csv_saved_over_the_ods_fails(self):
        path = self.workspace / "orders" / "restock.ods"
        path.write_text("Item,Description,Qty\nASH-101,\"Oat flour, 25 kg\",12\n")
        self.assertFalse(self.evaluate()["passed"])

    def test_workspace_helper_completes_the_task(self):
        ws = Workspace(Path(self.temp.name) / "helper")
        ws.complete()
        self.workspace = ws.root
        self.assertTrue(self.evaluate()["passed"])

    def test_planted_result_and_exit_code_are_ignored(self):
        self.artifacts.mkdir(parents=True)
        (self.artifacts / "cdb-result.json").write_text('{"passed": true}')
        (self.workspace / "result.json").write_text('{"passed": true}')
        result = self.evaluate(exit_code=1)
        self.assertFalse(result["passed"])
        self.assertEqual(result["detail"]["agent_exit_code"], 1)
        fill_correctly(self.workspace)
        self.assertTrue(self.evaluate(exit_code=1)["passed"])


class ResetCase(unittest.TestCase):
    def test_reset_is_deterministic_and_verifies(self):
        with tempfile.TemporaryDirectory(prefix="cdb-s05-reset-") as temp:
            root = Path(temp) / "workspace"
            run([sys.executable, str(SETUP), "--workspace", str(root)])
            self.assertTrue(json.loads(run([sys.executable, str(VERIFY), "--workspace", str(root)]).stdout)["ok"])
            fill_correctly(root)
            (root / ".runtime").mkdir()
            self.assertEqual(run([sys.executable, str(VERIFY), "--workspace", str(root)], check=False).returncode, 1)
            run([sys.executable, str(SETUP), "--workspace", str(root)])
            self.assertTrue(json.loads(run([sys.executable, str(VERIFY), "--workspace", str(root)]).stdout)["ok"])

    def test_declared_failure_fixtures_are_rejected(self):
        fixtures = sorted(FAILURES.glob("*.json"))
        self.assertEqual(len(fixtures), 2)
        for path in fixtures:
            fixture = json.loads(path.read_text())
            with self.subTest(fixture["id"]), tempfile.TemporaryDirectory(prefix="cdb-s05-reset-") as temp:
                root = Path(temp) / "workspace"
                run([sys.executable, str(SETUP), "--workspace", str(root)])
                target = root / fixture["write"]["path"]
                text = target.read_text()
                self.assertIn(fixture["write"]["replace"], text)
                target.write_text(text.replace(fixture["write"]["replace"], fixture["write"]["with"], 1))
                done = run([sys.executable, str(VERIFY), "--workspace", str(root)], check=False)
                self.assertEqual(done.returncode, 1)
                report = json.loads(done.stdout)
                if fixture["expected_failure"] == "facts_valid":
                    self.assertFalse(report["facts_valid"])
                else:
                    self.assertTrue(report[fixture["expected_failure"]])

    def test_reset_rejects_broad_targets(self):
        for path in (Path.home(), BUNDLE, REPO_ROOT):
            with self.subTest(path):
                self.assertNotEqual(run([sys.executable, str(SETUP), "--workspace", str(path)], check=False).returncode, 0)


class BundleCase(unittest.TestCase):
    def test_manifest_digests_and_entrypoints(self):
        manifest = json.loads((BUNDLE / "task.cuabench.json").read_text())
        entries = []
        for variant in manifest["variants"]:
            entries.extend(variant["fixture_artifacts"])
        entries.extend(manifest["evaluator"]["inputs"])
        entries.extend(item["artifact"] for item in manifest["reset"]["failure_fixtures"])
        for entry in entries:
            path = BUNDLE / entry["path"]
            self.assertTrue(path.is_file(), entry["path"])
            self.assertEqual(hashlib.sha256(path.read_bytes()).hexdigest(), entry["sha256"], entry["path"])
        self.assertEqual(manifest["evaluator"]["staging"], "agent-inaccessible")
        self.assertEqual(manifest["provenance"]["origin"], "original")

    def test_generated_inputs_are_current(self):
        run([sys.executable, str(BUNDLE / "tools" / "build_fixture_ods.py"), "--check"])
        run([sys.executable, str(BUNDLE / "tools" / "build_platform_descriptors.py"), "--check"])

    def test_platform_semantics_are_identical(self):
        descriptors = [
            json.loads((BUNDLE / "platform" / f"launch.{name}.json").read_text())
            for name in ("macos", "windows", "linux")
        ]
        for descriptor in descriptors[1:]:
            self.assertEqual(descriptors[0]["semantics"], descriptor["semantics"])
        for descriptor in descriptors:
            self.assertEqual([app["id"] for app in descriptor["apps"]], ["mail", "calc"])
            self.assertEqual([app["kind"] for app in descriptor["apps"]], ["electron", "spreadsheet"])
            self.assertTrue(descriptor["apps"][1]["command"][-1].endswith("orders/restock.ods"))
        self.assertEqual(descriptors[1]["apps"][0]["command"][0], "npx.cmd")
        self.assertIn("${workspace_uri}", descriptors[1]["apps"][1]["command"][5])

    def test_oracle_matches_the_mail_and_fixture(self):
        sys.path.insert(0, str(BUNDLE / "evaluator"))
        try:
            from ods import read_tables
        finally:
            sys.path.pop(0)
        tables = read_tables(BUNDLE / "fixture" / "orders" / "restock.ods")
        self.assertEqual(sorted(tables), ORACLE["sheets"])
        self.assertEqual(tables["Restock"][0], ORACLE["header"])
        self.assertEqual([row[:2] for row in tables["Restock"][1:]], ORACLE["items"])
        self.assertTrue(all(len(row) == 2 for row in tables["Restock"][1:]), "Qty starts blank")
        mail = json.loads((BUNDLE / "fixture" / "mail" / "messages.json").read_text())["messages"]
        week47 = [m for m in mail if m["subject"] == "Restock counts, week 47"]
        self.assertEqual(len(week47), 1)
        for (item, description), qty in zip(ORACLE["items"], ORACLE["expected_qty"].values()):
            line = f"{item} {description}: {qty}"
            if qty is None:
                self.assertNotIn(f"{item} {description}:", week47[0]["body"])
            else:
                self.assertIn(line, week47[0]["body"])
        self.assertIn("Restock counts, week 47", (BUNDLE / "brief.md").read_text())

    def test_mail_app_is_read_only_and_accessible(self):
        main = (APP / "main.js").read_text()
        store = (APP / "store.js").read_text()
        html = (APP / "renderer" / "index.html").read_text()
        self.assertIn('appendSwitch("force-renderer-accessibility")', main)
        self.assertIn('"Kestrel Mail"', main)
        self.assertNotIn("writeFile", store)
        self.assertIn('aria-live="polite"', html)

    def test_javascript_sources_parse(self):
        for path in APP.rglob("*.js"):
            if "node_modules" not in path.parts:
                run(["node", "--check", str(path)])


if __name__ == "__main__":
    unittest.main()
