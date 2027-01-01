"""Damaged files and odd values neither crash a command nor pass for good data."""

import ast
import importlib
import json
import re
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import SimpleNamespace

import pytest
from cua_bench.adapters import datasets
from cua_bench.cli.commands import prune
from cua_bench.cli.commands.agent import create_agent_scaffold
from cua_bench.computers.remote import RemoteDesktopSession
from cua_bench.netlist_compare import compare_kicad_netlists, compare_schematic_to_netlist
from cua_bench.processors import get_processor
from cua_bench.processors.base import ProcessorArgs
from cua_bench.results import build_atif
from cua_bench.runner import AgentOptions, run_episode
from cua_bench.runner.episode import load_agent_class
from cua_bench.sessions import session_status

from .fakes import png_bytes


def test_truncated_download_is_not_cached(tmp_path, monkeypatch):
    monkeypatch.setenv("no_proxy", "*")

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", "1000")
            self.end_headers()
            self.wfile.write(b"only the start")

        def log_message(self, *args):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with pytest.raises(RuntimeError, match="14 of 1000 bytes"):
            datasets.fetch_url(f"http://127.0.0.1:{server.server_port}/f", tmp_path / "d" / "f")
    finally:
        server.shutdown()
        server.server_close()
    assert list((tmp_path / "d").iterdir()) == []


@pytest.mark.parametrize("damaged", ["[]", '"completed"', "1"])
def test_damaged_result_file_is_a_failed_variant(tmp_path, damaged):
    output_dir = tmp_path / "run" / "task_v0"
    output_dir.mkdir(parents=True)
    (output_dir / "result.json").write_text(damaged)
    session = {"session_id": "s", "status": "running", "output_dir": str(output_dir)}
    assert session_status(session) == {"session_id": "s", "status": "failed", "reward": 0.0}


def test_trajectory_keeps_messages_whose_content_is_a_string(tmp_path):
    row = {
        "event_name": "agent_step",
        "data_json": json.dumps(
            {"output": [{"type": "message", "role": "assistant", "content": "It costs $5. DONE"}]}
        ),
    }
    atif = build_atif(
        [row], tmp_path, session_id="s", agent_name="a", model_name=None, description="d"
    )
    assert atif["steps"][0]["message"] == "It costs $5. DONE"


def _processor(mode, tmp_path, monkeypatch, html):
    screenshot = tmp_path / "shot.png"
    screenshot.write_bytes(png_bytes(100, 80))
    processor = get_processor(mode)(ProcessorArgs(outputs_path=tmp_path))
    monkeypatch.setattr(processor, "_find_task_pairs", lambda: [(screenshot, html, 0, {})])
    return processor


def _box(x, label):
    return (
        f'<button aria-label="{label}" data-bbox-center-hit="true" data-bbox-x="{x}" '
        f'data-bbox-y="10" data-bbox-width="20" data-bbox-height="10">{label}</button>'
    )


@pytest.mark.parametrize("x", ["NaN", "Infinity"])
@pytest.mark.parametrize("mode", ["aguvis-stage-1", "gui-r1"])
def test_element_without_a_finite_box_is_left_out(tmp_path, monkeypatch, mode, x):
    html = _box(x, "broken") + _box("20", "good")
    rows = _processor(mode, tmp_path, monkeypatch, html).process()
    text = json.dumps([{k: v for k, v in row.items() if "images" not in k} for row in rows])
    assert "good" in text
    assert "broken" not in text


@pytest.mark.parametrize(
    "action", ["click(x=1..5, y=7)", "drag(from_coord=[1,2.3.4], to_coord=[5,6])"]
)
def test_action_with_a_malformed_number_does_not_stop_the_build(tmp_path, monkeypatch, action):
    actions = json.dumps([{"user": "go", "assistant": action}]).replace('"', "&quot;")
    html = f'<i data-actions="{actions}"></i>' + _box("20", "good")
    (row,) = _processor("aguvis-stage-1", tmp_path, monkeypatch, html).process()
    assert any("good" in pair["user"] for pair in row["texts"])
    assert not any(pair["assistant"] == action for pair in row["texts"])


@pytest.mark.parametrize("option", [{"keep": 1}, {"older_than": 0.0}])
def test_prune_all_with_a_retention_limit_also_removes_the_image_store(
    tmp_path, monkeypatch, option
):
    images, overlays = tmp_path / "images", tmp_path / "overlays"
    for store in (images, overlays):
        (store / "old").mkdir(parents=True)
    monkeypatch.setattr(prune, "get_images_base_path", lambda: images)
    monkeypatch.setattr(prune, "get_overlays_path", lambda: overlays)
    monkeypatch.setattr(prune, "get_image_registry_path", lambda: tmp_path / "images.json")
    monkeypatch.setattr(prune, "get_runs_dir", lambda: tmp_path / "runs")
    monkeypatch.setattr("cua_bench.sessions.list_sessions", lambda: [])
    assert prune.cmd_prune(SimpleNamespace(all=True, force=True, **option)) == 0
    assert not images.exists()
    assert list(overlays.iterdir()) == []


@pytest.fixture
def scaffold(tmp_path, monkeypatch, capsys):
    """An agent from ``cb agent init`` in an importable directory; yields what it printed."""
    assert create_agent_scaffold("my-agent", str(tmp_path / "agents" / "scaffolded_agent")) == 0
    monkeypatch.syspath_prepend(str(tmp_path / "agents"))
    yield re.sub(r"\033\[[0-9;]*m", "", capsys.readouterr().out)
    for name in [n for n in sys.modules if n.split(".")[0] == "scaffolded_agent"]:
        del sys.modules[name]


def test_scaffold_prints_an_import_path_that_loads(scaffold):
    words = scaffold.split()
    import_path = words[words.index("--agent-import-path") + 1]
    agent = load_agent_class(AgentOptions(oracle=False, agent_import_path=import_path))
    assert agent.name() == "my-agent"


def test_scaffold_imports_only_names_that_exist(scaffold, tmp_path):
    missing = []
    for path in sorted((tmp_path / "agents" / "scaffolded_agent").glob("*.py")):
        for node in ast.walk(ast.parse(path.read_text())):
            if isinstance(node, ast.ImportFrom) and (node.module or "").startswith("cua_bench"):
                module = importlib.import_module(node.module)
                missing += [
                    f"{path.name}: {node.module}.{alias.name}"
                    for alias in node.names
                    if not hasattr(module, alias.name)
                ]
            elif isinstance(node, ast.Attribute) and getattr(node.value, "id", "") == "session":
                if not hasattr(RemoteDesktopSession, node.attr):
                    missing.append(f"{path.name}: session.{node.attr}")
    assert missing == []


async def test_scaffolded_agent_runs_in_an_episode(scaffold, tmp_path):
    async def screenshot():
        return png_bytes()

    env = SimpleNamespace(
        tasks_config_fn=lambda: [SimpleNamespace(description="d")],
        setup_task_fn=None,
        solve_task_fn=None,
        evaluate_task_fn=lambda task_cfg, session: 1.0,
        tracing=SimpleNamespace(start=lambda: "id", record=lambda *a: None, _rows=[]),
    )
    opts = AgentOptions(oracle=False, agent_import_path="scaffolded_agent.agent:MyAgent")
    session = SimpleNamespace(screenshot=screenshot)
    result = await run_episode(env, 0, opts, tmp_path / "out", session=session)
    assert (result.success, result.reward) == (True, 1.0)


# A full, valid KiCad netlist that a proper candidate would match.
_VALID_NETLIST = (
    '(export (version "E")'
    ' (components (comp (ref "R1") (value "1k")'
    ' (libsource (lib "Device") (part "R"))))'
    ' (nets (net (code 1) (name "/GND")'
    ' (node (ref "R1") (pin "1")))))'
)

# A reference that looks like a netlist but is missing a required section. The
# s-expression parser can still pick components or nets out of it, and the
# grader used to give a candidate that happened to line up partial credit.
_REF_NO_NETS_SECTION = (
    '(export (components (comp (ref "R1") (value "1k") (libsource (lib "Device") (part "R")))))'
)
_REF_NO_COMPONENTS_SECTION = (
    '(export (nets (net (code 1) (name "/GND") (node (ref "R1") (pin "1")))))'
)


@pytest.mark.parametrize(
    "reference",
    [_REF_NO_NETS_SECTION, _REF_NO_COMPONENTS_SECTION],
    ids=["missing_nets_section", "missing_components_section"],
)
def test_a_reference_missing_a_section_is_not_a_netlist(reference):
    """A reference with only one of (components ...) and (nets ...) is not a
    KiCad netlist, so it must score 0.0 against any candidate — not leak
    partial credit through the section it does have."""
    assert compare_kicad_netlists(_VALID_NETLIST, reference) == 0.0
    # Identical malformed inputs on both sides are not a match either.
    assert compare_kicad_netlists(reference, reference) == 0.0


def test_a_reference_missing_nets_does_not_pass_a_schematic():
    """``compare_schematic_to_netlist`` asks only for components, so a
    reference that has components but no (nets ...) section used to score
    1.0 against a schematic with the same components. Force it to 0.0."""
    schematic = (
        '(kicad_sch (symbol (lib_id "Device:R")'
        ' (property "Reference" "R1") (property "Value" "1k")))'
    )
    assert compare_schematic_to_netlist(schematic, _REF_NO_NETS_SECTION) == 0.0


def test_a_valid_empty_netlist_still_matches_another_empty_netlist():
    """The explicit-empty case must keep working: a valid (components)/(nets)
    pair with no entries still matches only another valid empty netlist."""
    empty = '(export (version "E") (components) (nets))'
    assert compare_kicad_netlists(empty, empty) == 1.0
    assert compare_kicad_netlists(_VALID_NETLIST, empty) == 0.0
    # A malformed candidate cannot pass off as the empty netlist either.
    assert compare_kicad_netlists("(export)", empty) == 0.0


# A file whose outer s-expression is not (export ...) but that wraps the same
# (components ...) and (nets ...) a real netlist would have. The grader used
# to strip off the wrapper and credit the inner nodes, so an agent could write
# anything at all (a .kicad_pcb, a made-up root) and still score 1.0.
_NETLIST_WRONG_ROOT = (
    '(random_root (version "E")'
    ' (components (comp (ref "R1") (value "1k")'
    ' (libsource (lib "Device") (part "R"))))'
    ' (nets (net (code 1) (name "/GND")'
    ' (node (ref "R1") (pin "1")))))'
)


def test_a_candidate_that_is_not_a_netlist_does_not_pass():
    """Only a file whose outermost s-expression is (export ...) is a KiCad
    netlist. A candidate with any other root must score 0.0, even when it
    wraps the reference's components and nets verbatim."""
    assert compare_kicad_netlists(_NETLIST_WRONG_ROOT, _VALID_NETLIST) == 0.0


# Same contents as a valid schematic but wrapped in (kicad_pcb ...). A .kicad_pcb
# file is not a schematic: grading it with compare_schematic_to_netlist used to
# credit its top-level (symbol ...) nodes the same way.
_SCHEMATIC_WRONG_ROOT = (
    '(kicad_pcb (symbol (lib_id "Device:R") (property "Reference" "R1") (property "Value" "1k")))'
)


def test_a_candidate_that_is_not_a_schematic_does_not_pass():
    """Only a file whose outermost s-expression is (kicad_sch ...) is a KiCad
    schematic. A candidate with any other root must score 0.0, even when it
    wraps matching top-level (symbol ...) nodes."""
    assert compare_schematic_to_netlist(_SCHEMATIC_WRONG_ROOT, _VALID_NETLIST) == 0.0
