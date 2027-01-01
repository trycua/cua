"""WinArena graders, setup steps and VM server routes give the answer they stand for."""

import ast
import asyncio
import base64
import json
import re
import subprocess
import types
import xml.etree.ElementTree as ET
from pathlib import Path
from types import SimpleNamespace

import pytest

from .test_winarena_grading_hardening import (  # noqa: F401
    Windows,
    _docx,
    _load_metric,
    _mocks,
    docs,
    grade,
)
from .test_winarena_isolation_and_grading import ADAPTER, waa  # noqa: F401
from .test_winarena_metrics import _chrome

PROFILE = "C:\\Users\\Docker\\AppData\\Local\\Google\\Chrome\\User Data\\Default"

# ------------------------------------------------------------- Chrome's files


def _browser(name, content):
    files = {f"{PROFILE}\\{name}": json.dumps(content).encode()} if content is not None else {}
    vm = Windows(files, lambda script: PROFILE)

    async def read_file(path):
        return (await vm.read_bytes(path)).decode()

    vm.read_file = read_file
    return vm


def _bookmarks(*urls):
    bar = [{"type": "url", "name": "page", "url": url} for url in urls]
    folders = {"bookmark_bar": {"children": bar}, "other": {"children": []}}
    return {"checksum": "0", "roots": folders, "version": 1}


@pytest.mark.parametrize(
    ("url", "score"),
    [("https://jalammar.github.io/illustrated-transformer/", 1.0), ("https://example.com/", 0.0)],
)
def test_the_bookmark_task_can_be_graded(grade, monkeypatch, url, score):  # noqa: F811
    metric, _ = _chrome(grade.waa, monkeypatch)
    grade.waa.metrics.is_expected_bookmarks = metric.is_expected_bookmarks
    assert grade("7a5a7856", _browser("Bookmarks", _bookmarks(url))) == score


@pytest.mark.parametrize(
    ("preferences", "score"),
    [
        ({"default_search_provider": {"guid": "485bf7d3-0215-45af-87dc-538868000003"}}, 1.0),
        ({"default_search_provider": {"guid": "485bf7d3-0215-45af-87dc-538868000001"}}, 0.0),
        ({"default_search_provider_data": {"template_url_data": {"short_name": "Bing"}}}, 1.0),
        ({"browser": {}}, 0.0),
    ],
)
def test_the_search_engine_task_can_be_passed(grade, preferences, score):  # noqa: F811
    assert grade("bb5e4c0d", _browser("Preferences", preferences)) == score


@pytest.mark.parametrize(
    ("host", "score"),
    [
        ("www.amazon.com", 0.0),
        (".pay.Amazon.com", 0.0),
        ("amazon.com", 0.0),
        ("notamazon.com", 1.0),
        ("amazon.com.example.org", 1.0),
    ],
)
def test_cookies_of_a_subdomain_are_left_over(waa, monkeypatch, host, score):  # noqa: F811
    metric, _ = _chrome(waa, monkeypatch)
    rule = {"type": "domains", "domains": [".amazon.com"]}
    assert metric.is_cookie_deleted([(1, host, "n", "/", 2, 1)], rule) == score


def test_a_broken_reference_pdf_is_not_a_wrong_answer(waa, monkeypatch):  # noqa: F811
    metric, _ = _chrome(waa, monkeypatch)

    class Pdf(list):
        def __enter__(self):
            return self

        def __exit__(self, *exc):
            return None

    def read(path):
        if path == "broken":
            raise RuntimeError("cannot open broken document")
        return Pdf([SimpleNamespace(get_text=lambda: path)])

    metric.fitz.open = read
    metric.fuzz.ratio = lambda a, b: 100 * (a == b)
    assert metric.compare_pdfs("a", "a") == 1.0
    assert metric.compare_pdfs("broken", "a") == 0.0
    with pytest.raises(RuntimeError, match="broken document"):
        metric.compare_pdfs("a", "broken")


@pytest.fixture
def utils(monkeypatch):
    heavy = "cssselect formulas lxml lxml.cssselect lxml.etree openpyxl xmltodict".split()
    tree = ast.parse((ADAPTER / "evaluators" / "metrics" / "utils.py").read_text())
    for node in ast.walk(tree):
        if isinstance(node, ast.ImportFrom) and (node.module or "").startswith("openpyxl"):
            parts = node.module.split(".")
            heavy += [".".join(parts[: i + 1]) for i in range(len(parts))]
    return _load_metric(monkeypatch, "utils", **_mocks(*heavy))


def test_a_chart_without_bars_has_no_direction(utils):
    charts = [SimpleNamespace(series=[], barDir="col"), SimpleNamespace(series=[])]
    for chart, direction in zip(charts, ["col", None]):
        book = {"Sheet1": SimpleNamespace(_charts=[chart])}
        info = utils.load_charts(book, "Sheet1", chart_props=["direction"])
        assert info == {"": {"direction": direction}}


def test_each_expected_tab_needs_its_own_tab(utils):
    def same(tabs, expected):
        return utils.are_lists_equal(expected, tabs, utils.compare_urls)

    assert same(["http://b.com", "http://a.com"], ["http://a.com", "http://b.com"])
    assert not same(["http://a.com", "http://b.com"], ["http://a.com", "http://a.com"])


# ------------------------------------------------------------------- VS Code


@pytest.mark.parametrize(
    ("content", "score"),
    [
        ('{"a": "x//y", }', 1.0),
        ('// mine\n{\n  /* why */ "a": "x//y", // because\n}\n', 1.0),
        ('{"a": "x//y", "b": "/* , } */"}', 1.0),
        ('{"a": "x"}', 0.0),
        ('{\n  // "a": "x//y"\n}', 0.0),
        ('{"a": "x//y"', 0.0),
    ],
)
def test_settings_are_read_as_vs_code_reads_them(monkeypatch, tmp_path, content, score):
    vscode = _load_metric(monkeypatch, "vscode", pypdf={})
    path = tmp_path / "file.json"
    path.write_text(content)
    assert vscode.check_json_settings(str(path), {"expected": {"a": "x//y"}}) == score
    path.write_text(f"// Place your key bindings in this file\n[\n{content},\n]")
    bindings = {"expected": {"a": "x//y"}}
    if '"b"' not in content:
        assert vscode.check_json_keybindings(str(path), bindings) == score


# ----------------------------------------------------------------- documents


def _formatted(*paragraphs):
    """A document with paragraphs of (text, formatting) runs."""

    def run(text, italic=None, size=None, **font):
        font = {"strike": None, "subscript": None, **font}
        font["size"] = size and SimpleNamespace(pt=size)
        return SimpleNamespace(text=text, italic=italic, font=SimpleNamespace(**font))

    return SimpleNamespace(
        paragraphs=[
            SimpleNamespace(
                text="".join(text for text, _ in runs), runs=[run(text, **f) for text, f in runs]
            )
            for runs in paragraphs
        ]
    )


def test_italics_have_to_be_resized_not_removed(docs):  # noqa: F811
    check = docs.check_italic_font_size_14
    big = {"italic": True, "size": 14}
    gold = _formatted([("an ", {}), ("AVL tree", big)])
    assert check(gold, gold) == 1
    assert (
        check(_formatted([("an", {}), (" ", {"italic": True}), ("AVL ", big), ("tree", big)]), gold)
        == 1
    )
    assert check(_formatted([("an ", {}), ("AVL tree", {"italic": True, "size": 12})]), gold) == 0
    assert check(_formatted([("an AVL tree", {})]), gold) == 0


def test_the_same_character_has_to_be_a_subscript(docs):  # noqa: F811
    check = docs.compare_subscript_contains
    low = {"subscript": True}
    gold = _formatted([("H", {}), ("2", low), ("O", {})])
    assert check(gold, gold) == 1
    assert check(_formatted([("", {}), ("H", {}), ("2", low), ("O", {})]), gold) == 1
    assert check(_formatted([("H2", {}), ("O", low)]), gold) == 0


def test_only_the_last_paragraph_is_struck_through(docs):  # noqa: F811
    check = docs.evaluate_strike_through_last_paragraph
    struck = {"strike": True}
    gold = _formatted([("one", {})], [("two", struck)])
    assert check(_formatted([("one", {})], [("t", struck), ("wo", struck)]), gold) == 1
    assert check(_formatted([("one", struck)], [("two", struck)]), gold) == 0


def test_highlights_do_not_depend_on_the_split_into_runs(docs, tmp_path):  # noqa: F811
    gold = _docx(tmp_path / "gold.docx", "Read the ", "title.")
    whole = _docx(tmp_path / "whole.docx", "Read the title.")
    part = _docx(tmp_path / "part.docx", "Read the ")
    assert docs.compare_highlighted_text(whole, gold) == 1
    assert docs.compare_highlighted_text(part, gold) == 0


WORD = 'xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"'


@pytest.mark.parametrize(
    ("footer", "score"),
    [
        ("<w:p/><w:p><w:r><w:instrText> PAGE </w:instrText></w:r><w:r><w:t>1</w:t></w:r></w:p>", 1),
        ('<w:p><w:fldSimple w:instr=" PAGE \\* MERGEFORMAT "/></w:p>', 1),
        ("<w:p><w:r><w:t>1</w:t></w:r></w:p>", 0),
        ("<w:p><w:r><w:instrText> NUMPAGES </w:instrText></w:r></w:p>", 0),
        ("<w:p/>", 0),
    ],
)
def test_page_numbers_are_fields(docs, footer, score):  # noqa: F811
    element = ET.fromstring(f"<w:ftr {WORD}>{footer}</w:ftr>")
    word = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"
    paragraphs = [
        SimpleNamespace(text="".join(text.text for text in p.iter(f"{word}t")))
        for p in element.iter(f"{word}p")
    ]
    section = SimpleNamespace(footer=SimpleNamespace(paragraphs=paragraphs, _element=element))
    assert docs.has_page_numbers_in_footers(SimpleNamespace(sections=[section])) == score


def test_tab_stops_far_off_score_zero_not_less(docs):  # noqa: F811
    def document(position):
        stops = [SimpleNamespace(alignment="right", position=position)]
        paragraph = SimpleNamespace(text="a\tb", paragraph_format=SimpleNamespace(tab_stops=stops))
        section = SimpleNamespace(page_width=100, left_margin=0, right_margin=0)
        return SimpleNamespace(paragraphs=[paragraph], sections=[section])

    assert docs.check_tabstops(document(50), document(50)) == 1
    assert docs.check_tabstops(document(75), document(50)) == 0.75
    assert docs.check_tabstops(document(900), document(50)) == 0


# --------------------------------------------------------------------- setup


@pytest.mark.parametrize(
    ("step", "parameters", "literal"),
    [
        ("close_window", {"window_name": "Bob's [1] \u2019note"}, "'Bob''s [1] \u2019\u2019note'"),
        ("recycle_file", {"path": "C:\\it's.txt"}, "'C:\\it''s.txt'"),
        ("change_wallpaper", {"path": "C:\\it's.jpg"}, "'C:\\it''s.jpg'"),
    ],
)
def test_setup_steps_reach_powershell_whole(waa, step, parameters, literal):  # noqa: F811
    """The VM refuses a command with a newline, which cmd.exe would cut off there."""
    controller = waa.load("setup_controller").WAASetupController
    vm = Windows(powershell=lambda script: "")
    asyncio.run(controller(vm).setup([{"type": step, "parameters": parameters}]))
    assert literal in vm.scripts[-1]

    failing = Windows(powershell=lambda script: None)
    with pytest.raises(RuntimeError, match="it broke"):
        asyncio.run(controller(failing).setup([{"type": step, "parameters": parameters}]))


# ----------------------------------------------------------------- VM server


def _route(name, request, **names):
    """One route of the VM's server, which itself only starts on Windows."""
    source = (ADAPTER / "infra/vm/setup/server/main.py").read_text()
    [function] = [
        node
        for node in ast.parse(source).body
        if isinstance(node, ast.FunctionDef) and node.name == name
    ]
    function.decorator_list = []
    import os
    import shlex
    from typing import List, Optional

    scope = {
        "base64": base64,
        "jsonify": lambda *args, **kwargs: dict(*args, **kwargs),
        "List": List,
        "Optional": Optional,
        "os": os,
        "Path": Path,
        "re": re,
        "request": SimpleNamespace(json=request, form=request),
        "shlex": shlex,
        "subprocess": subprocess,
        **names,
    }
    exec(compile(ast.Module([function], []), name, "exec"), scope)
    return scope[name]()


@pytest.mark.parametrize(
    ("route", "system"), [("close_window", "Windows"), ("activate_window", "Darwin")]
)
def test_strict_window_names_are_found(monkeypatch, route, system):
    done = []

    def window(title):
        act = lambda: done.append(title)  # noqa: E731
        return SimpleNamespace(title=title, close=act, activate=act, unminimize=lambda: None)

    gw = types.ModuleType("pygetwindow")
    gw.Window = object
    gw.getWindowsWithTitle = lambda name: [window("Notes - old"), window("Notes")]
    monkeypatch.setitem(__import__("sys").modules, "pygetwindow", gw)
    names = {"platform": SimpleNamespace(system=lambda: system)}
    assert _route(route, {"window_name": "Notes", "strict": True}, **names)[1] == 200
    assert done == ["Notes"]
    assert _route(route, {"window_name": "notes", "strict": True}, **names)[1] == 404


def test_the_cursor_position_is_a_response():
    """Flask reads a pair as (body, status)."""
    mouse = SimpleNamespace(position=lambda: SimpleNamespace(x=3, y=4))
    assert _route("get_cursor_position", {}, pyautogui=mouse) == {"x": 3, "y": 4}


def test_a_window_that_is_not_there_has_no_size():
    root = SimpleNamespace(get_full_property=lambda *args: SimpleNamespace(value=[]))
    screen = SimpleNamespace(
        screen=lambda: SimpleNamespace(root=root), intern_atom=lambda name: name
    )
    names = {
        "display": SimpleNamespace(Display=lambda: screen),
        "X": SimpleNamespace(AnyPropertyType=0),
    }
    assert _route("get_window_size", {"app_class_name": "vlc"}, **names)[1] == 404


@pytest.mark.parametrize(("code", "status"), [(0, "success"), (1, None)])
def test_snapshots_are_made_by_powershell_under_their_name(monkeypatch, code, status):
    commands = []

    def run(command, **kwargs):
        assert not kwargs.get("shell")
        commands.append(command)
        return SimpleNamespace(stdout="", stderr="", returncode=code)

    monkeypatch.setattr(subprocess, "run", run)
    answer = _route("save_state", {"snapshot_name": "Bob's; calc"})
    [[program, *_, encoded]] = commands
    assert program == "powershell"
    assert "-Description 'Bob''s; calc' " in base64.b64decode(encoded).decode("utf-16-le")
    assert answer["status"] == status if status else answer[1] == 500


def test_a_bare_file_name_is_created_on_the_desktop(monkeypatch, tmp_path):
    home, server = tmp_path / "home", tmp_path / "server"
    server.mkdir()
    monkeypatch.chdir(server)
    monkeypatch.setattr(Path, "home", lambda: home)
    assert _route("create_file", {"path": "note.txt", "content": "hi"})[1] == 200
    assert (home / "Desktop" / "note.txt").read_text() == "hi"
    assert _route("create_file", {"path": str(tmp_path / "a" / "b.txt")})[1] == 200
    assert (tmp_path / "a" / "b.txt").is_file() and not list(server.iterdir())


def test_no_images_are_not_all_tagged(monkeypatch, tmp_path):
    tags = types.ModuleType("fileexplorer_utils")
    tags.check_tag_in_image = lambda path, tag: Path(path).read_text() == tag
    monkeypatch.setitem(__import__("sys").modules, "fileexplorer_utils", tags)
    request = {"directory": str(tmp_path), "tag": "2023"}
    assert _route("are_all_images_tagged", request)[1] == 400
    (tmp_path / "a.jpg").write_text("2023")
    assert _route("are_all_images_tagged", request)[1] == 200
    (tmp_path / "b.jpg").write_text("")
    assert _route("are_all_images_tagged", request)[1] == 400
