"""WAA metrics and getters: no false pass, no shared files, matching shapes."""

import asyncio
import contextlib
import difflib
import importlib.util
import sqlite3
import sys
import types
import zipfile
from pathlib import Path

import pytest

from .test_winarena_isolation_and_grading import ADAPTER, Session, waa  # noqa: F401


def _load_metric(monkeypatch, name, **modules):
    """One metric file, with stand-ins for its heavy imports."""
    for package, path in (
        ("waa_evaluators", [str(ADAPTER / "evaluators")]),
        ("waa_evaluators.metrics", []),
    ):
        module = types.ModuleType(package)
        module.__path__ = path
        monkeypatch.setitem(sys.modules, package, module)
    for module, attributes in modules.items():
        stub = types.ModuleType(module)
        vars(stub).update(attributes)
        monkeypatch.setitem(sys.modules, module, stub)
    spec = importlib.util.spec_from_file_location(
        f"waa_evaluators.metrics.{name}", ADAPTER / "evaluators" / "metrics" / f"{name}.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# ---------------------------------------------------------------------- EPUB


def _diff(result, expected):
    a, b = Path(result).read_text().splitlines(), Path(expected).read_text().splitlines()
    return difflib.SequenceMatcher(a=a, b=b).ratio()


@pytest.fixture
def others(monkeypatch):
    def page(data):
        return data

    html = types.ModuleType("lxml.html")
    html.HtmlElement = object
    html.fromstring = page
    html.tostring = lambda data, **_: data.decode()
    etree = types.ModuleType("lxml.etree")
    etree.LxmlError = type("LxmlError", (Exception,), {})
    lxml = types.ModuleType("lxml")
    lxml.html, lxml.etree = html, etree
    for module in (lxml, html, etree):
        monkeypatch.setitem(sys.modules, module.__name__, module)
    return _load_metric(
        monkeypatch,
        "others",
        **{
            "mutagen": {},
            "mutagen.easyid3": {"EasyID3": object},
            "waa_evaluators.metrics.general": {"diff_text_file": _diff},
            "waa_evaluators.metrics.utils": {"_match_value_to_rule": None},
        },
    )


def _epub(path, pages):
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr("toc.ncx", "toc")
        archive.writestr("content.opf", "opf")
        for name, text in pages.items():
            archive.writestr(name, text)
    return str(path)


def test_epub_scores(others, tmp_path):
    gold = _epub(tmp_path / "gold", {"a.html": "a", "text/b.html": "b"})
    same = _epub(tmp_path / "same", {"text/b.html": "b", "a.html": "a"})
    other = _epub(tmp_path / "other", {"a.html": "a", "text/b.html": "x"})
    assert others.compare_epub(same, gold) == 1.0
    assert others.compare_epub(other, gold) == 0.0


def test_epub_without_the_reference_pages_fails(others, tmp_path):
    gold = _epub(tmp_path / "gold", {"a.html": "a", "z.html": "z"})
    assert others.compare_epub(_epub(tmp_path / "short", {"a.html": "a"}), gold) == 0.0


def test_corrupt_epub_fails_and_a_corrupt_reference_is_an_error(others, tmp_path):
    gold = _epub(tmp_path / "gold", {"a.html": "a"})
    (tmp_path / "bad").write_bytes(b"not a zip")
    with zipfile.ZipFile(tmp_path / "bare", "w") as archive:
        archive.writestr("a.html", "a")
    assert others.compare_epub(str(tmp_path / "bad"), gold) == 0.0
    assert others.compare_epub(str(tmp_path / "bare"), gold) == 0.0
    with pytest.raises(zipfile.BadZipFile):
        others.compare_epub(gold, str(tmp_path / "bad"))


def test_epub_members_cannot_leave_their_directory(others, tmp_path):
    run = tmp_path / "run"
    run.mkdir()
    absolute = tmp_path / "absolute.html"
    pages = {"../../escaped.html": "x", str(absolute): "x"}
    others.compare_epub(_epub(run / "result", pages), _epub(run / "gold", pages))
    assert not absolute.exists() and not (tmp_path / "escaped.html").exists()
    assert [p.name for p in tmp_path.iterdir()] == ["run"]


# ----------------------------------------------------------------------- PDF


def test_pdf_comparison_shares_no_file_between_runs(monkeypatch, tmp_path):
    class Page:
        def __init__(self, text):
            self.extract_text = lambda: text

    class PdfReader:
        def __init__(self, stream):
            self.pages = [Page(stream.read().decode())]

    vscode = _load_metric(monkeypatch, "vscode", pypdf={"PdfReader": PdfReader})
    monkeypatch.chdir(tmp_path)
    assert vscode.compare_pdf_content(b"one", b"one", 0.9)
    assert not vscode.compare_pdf_content(b"one", b"two", 0.9)
    assert list(tmp_path.iterdir()) == []


# -------------------------------------------------------------------- Chrome

PROFILE = r"C:\Users\Docker\AppData\Local\Google\Chrome\User Data\Default"


def _database(tmp_path, schema, table, rows):
    path = tmp_path / table
    with contextlib.closing(sqlite3.connect(path)) as connection, connection:
        connection.execute(schema)
        marks = ",".join("?" * len(rows[0]))
        connection.executemany(f"INSERT INTO {table} VALUES ({marks})", rows)
    return path.read_bytes()


def _chrome(waa, monkeypatch):  # noqa: F811
    metric = _load_metric(
        monkeypatch,
        "chrome",
        **{
            "rapidfuzz": {},
            "rapidfuzz.fuzz": {},
            "fitz": {},
            "borb": {},
            "borb.pdf": {"PDF": object, "Document": object},
            "bs4": {"BeautifulSoup": object, "Tag": object},
            "waa_evaluators.metrics.utils": {
                "are_lists_equal": None,
                "compare_urls": lambda a, b: a == b,
            },
        },
    )
    sys.modules["rapidfuzz"].fuzz = sys.modules["rapidfuzz.fuzz"]
    return metric, waa.load("evaluators.getters_async")


def _get(waa, getter, name, content):  # noqa: F811
    session = Session({f"{PROFILE}\\{name}": content})
    wrapper = waa.load("evaluator").SessionInterfaceWrapper(session)
    return asyncio.run(getter(wrapper, {"dest": name}))


def test_deleted_history_is_gradable_and_old_entries_count(
    waa, monkeypatch, tmp_path
):  # noqa: F811
    metric, getters = _chrome(waa, monkeypatch)
    schema = "CREATE TABLE urls (url, title, visit_count, last_visit_time)"
    rows = [(f"https://example.com/{i}", "t", 1, i) for i in range(1, 151)]
    rule = {"type": "keywords", "keywords": ["youtube"]}

    clean = _database(tmp_path, schema, "urls", rows)
    history = _get(waa, getters.get_history, "History", clean)
    assert metric.check_history_deleted(history, rule) == 1.0

    (tmp_path / "urls").unlink()
    kept = _database(tmp_path, schema, "urls", [("https://youtube.com/w", "t", 1, 0), *rows])
    history = _get(waa, getters.get_history, "History", kept)
    assert metric.check_history_deleted(history, rule) == 0.0


@pytest.mark.parametrize(("host", "score"), [(".example.com", 1.0), (".amazon.com", 0.0)])
def test_deleted_cookies_are_gradable(waa, monkeypatch, tmp_path, host, score):  # noqa: F811
    metric, getters = _chrome(waa, monkeypatch)
    schema = "CREATE TABLE cookies (creation_utc, host_key, name, path, expires_utc, is_secure)"
    content = _database(tmp_path, schema, "cookies", [(1, host, "n", "/", 2, 1)])
    cookies = _get(waa, getters.get_cookie_data, "Network\\Cookies", content)
    rule = {"type": "domains", "domains": [".amazon.com"]}
    assert metric.is_cookie_deleted(cookies, rule) == score
