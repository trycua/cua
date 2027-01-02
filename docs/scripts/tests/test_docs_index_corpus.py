"""Offline corpus parity tests, using real SQLite/FTS and synthetic Lance vectors."""

import ast
import asyncio
import importlib.util
import json
import sqlite3
import subprocess
import sys
from pathlib import Path
from types import ModuleType, SimpleNamespace
from unittest.mock import AsyncMock

import lancedb
import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "docs-mcp-server"))
import docs_index as index


SCRIPTS = Path(__file__).resolve().parents[1]


@pytest.fixture
def crawl_docs(monkeypatch):
    """The crawler module, without installing Playwright."""
    playwright = ModuleType("playwright.async_api")
    playwright.Browser = playwright.async_playwright = object
    monkeypatch.setitem(sys.modules, "playwright", ModuleType("playwright"))
    monkeypatch.setitem(sys.modules, "playwright.async_api", playwright)
    spec = importlib.util.spec_from_file_location("crawl_docs", SCRIPTS / "crawl_docs.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


@pytest.fixture
def load_docs_page(crawl_docs):
    return crawl_docs.load_docs_page


def docs_page(response):
    return SimpleNamespace(
        goto=AsyncMock(return_value=response),
        wait_for_selector=AsyncMock(),
        content=AsyncMock(return_value="<main><article>Docs body</article></main>"),
    )


def test_page_readiness_does_not_require_network_idle(load_docs_page):
    page = docs_page(SimpleNamespace(ok=True, status=200))

    async def navigate(url, *, wait_until, timeout):
        if wait_until == "networkidle":
            raise TimeoutError("Background requests never become idle")
        return SimpleNamespace(ok=True, status=200)

    page.goto.side_effect = navigate
    assert (
        asyncio.run(load_docs_page(page, "https://example.com/docs")) == page.content.return_value
    )
    page.goto.assert_awaited_once_with(
        "https://example.com/docs", wait_until="domcontentloaded", timeout=30_000
    )
    page.wait_for_selector.assert_awaited_once_with(
        "article, main", state="attached", timeout=30_000
    )


@pytest.mark.parametrize("status", [None, 404, 500])
def test_page_readiness_rejects_missing_or_failed_response(load_docs_page, status):
    page = docs_page(None if status is None else SimpleNamespace(ok=False, status=status))
    with pytest.raises(RuntimeError, match=f"HTTP {status if status else 'no response'}"):
        asyncio.run(load_docs_page(page, "https://example.com/docs"))
    page.wait_for_selector.assert_not_awaited()
    page.content.assert_not_awaited()


@pytest.mark.parametrize(
    ("tag", "description"),
    [
        ('<meta name="description" content="Cua\'s docs">', "Cua's docs"),
        ("<meta name='description' content='Say \"hi\"'>", 'Say "hi"'),
        ('<meta content="Order" name="description">', "Order"),
        ('<meta name="description" content="A &amp; B &lt;c&gt;"/>', "A & B <c>"),
        ('<meta property="og:description" content="Social">', ""),
        ("", ""),
    ],
)
def test_description_is_read_whole(crawl_docs, tag, description):
    page = f"<html><head><title>T</title>{tag}</head><body><main>x</main></body></html>"
    assert crawl_docs.extract_metadata(page, "T") == {"title": "T", "description": description}


def test_page_readiness_rejects_missing_docs_body(load_docs_page):
    page = docs_page(SimpleNamespace(ok=True, status=200))
    page.wait_for_selector.side_effect = TimeoutError("Docs body never attached")
    with pytest.raises(TimeoutError, match="Docs body never attached"):
        asyncio.run(load_docs_page(page, "https://example.com/docs"))
    page.content.assert_not_awaited()


def test_page_readiness_propagates_navigation_timeout(load_docs_page):
    page = docs_page(SimpleNamespace(ok=True, status=200))
    page.goto.side_effect = TimeoutError("Navigation timeout")
    with pytest.raises(TimeoutError, match="Navigation timeout"):
        asyncio.run(load_docs_page(page, "https://example.com/docs"))
    page.wait_for_selector.assert_not_awaited()
    page.content.assert_not_awaited()


def test_highlighted_code_keeps_its_lines_and_spacing(crawl_docs):
    page = (
        "<article><pre><code><span>lume</span><span> run</span> <span>vm</span>\n"
        "<span>lume</span><span> ssh</span><span>  </span><span>vm</span></code></pre></article>"
    )
    assert "```\nlume run vm\nlume ssh  vm\n```" in crawl_docs.html_to_markdown(page)


def test_table_cells_and_inline_elements_stay_separate_words(crawl_docs):
    page = (
        "<main><table><tr><th>Requirement</th><th>Detail</th></tr>"
        "<tr><td>Host</td> <td>Apple silicon</td></tr></table>"
        "<p><a>Run</a> <code>lume</code></p><div> <div> <div> <p>Body</p></div></div></div></main>"
    )
    markdown = crawl_docs.html_to_markdown(page)
    assert "Requirement | Detail" in markdown
    assert [cell.strip() for cell in markdown.split("Host")[1].splitlines()[0].split("|")] == [
        "",
        "Apple silicon",
    ]
    assert "Run `lume`" in markdown
    assert "    Body" not in markdown


def test_documented_entities_are_decoded_once(crawl_docs):
    page = "<main><p>Write &amp;lt; for &lt;, and open /x?a=1&amp;copy=2</p></main>"
    assert crawl_docs.html_to_markdown(page) == "Write &lt; for <, and open /x?a=1&copy=2"


def test_only_http_docs_pages_are_crawled_and_bad_links_are_ignored(crawl_docs):
    crawler = crawl_docs.CuaDocsCrawler()
    page = """
        <a href="/docs/lume"></a> <a href="quickstart"></a>
        <a href="http://www.cua.ai/docs/lume/#top"></a>
        <a href="file:///docs/secret"></a> <a href="ftp://cua.ai/docs/x"></a>
        <a href="https://evil.example/docs/x"></a> <a href="https://cua.ai@evil.example/docs/x"></a>
        <a href="https://[broken/docs"></a> <a href="mailto:a@cua.ai"></a>
    """
    assert crawler.extract_links(page, "https://cua.ai/docs/spaces") == {
        "https://cua.ai/docs/lume",
        "https://cua.ai/docs/quickstart",
    }
    assert crawler.extract_path_info("https://cua.ai/docs")["category"] == "root"


def test_crawl_leaves_out_a_page_that_redirects_off_the_docs(crawl_docs, tmp_path, monkeypatch):
    monkeypatch.setattr(crawl_docs, "DELAY_BETWEEN_REQUESTS", 0)
    links = '<a href="/docs/moved"></a><a href="/docs/lume"></a>'

    class Page:
        async def goto(self, url, **_):
            self.url = "https://elsewhere.example/landing" if url.endswith("moved") else url
            return SimpleNamespace(ok=True, status=200)

        wait_for_selector = AsyncMock()
        title = AsyncMock(return_value="Title")
        close = AsyncMock()

        async def content(self):
            return f"<main>Body of {self.url} {links}</main>"

    class Playwright:
        async def __aenter__(self):
            browser = SimpleNamespace(new_page=AsyncMock(side_effect=Page), close=AsyncMock())
            return SimpleNamespace(
                chromium=SimpleNamespace(launch=AsyncMock(return_value=browser))
            )

        async def __aexit__(self, *_):
            return False

    monkeypatch.setattr(crawl_docs, "async_playwright", Playwright)
    crawler = crawl_docs.CuaDocsCrawler(tmp_path)
    asyncio.run(crawler.crawl_all())
    saved = index.load_corpus(tmp_path / "_corpus.json")
    assert saved["expected_urls"] == ["https://cua.ai/docs", "https://cua.ai/docs/lume"]
    assert "elsewhere.example" not in json.dumps(saved)


def corpus():
    pages = json.loads((Path(__file__).parent / "fixtures/indexing/pages.json").read_text())
    return index.capture_corpus(pages, [p["url"] for p in pages])


def vector_writer(path, chunks):
    lancedb.connect(path).create_table("docs", data=[{**c, "vector": [0.1] * 384} for c in chunks])


def test_missing_discovered_page_fails():
    source = corpus()
    with pytest.raises(ValueError, match="discovered URLs"):
        index.capture_corpus(source["pages"][:-1], source["expected_urls"])
    with pytest.raises(ValueError, match="failed"):
        index.capture_corpus(
            source["pages"], source["expected_urls"], ["https://example.com/docs/failed"]
        )


def test_corrupted_snapshot_fails(tmp_path):
    source = corpus()
    source["pages"][0]["markdown"] = "Changed after capture"
    index.write_json(tmp_path / "corpus.json", source)
    with pytest.raises(ValueError, match="identity mismatch"):
        index.load_corpus(tmp_path / "corpus.json")


def test_one_corpus_includes_short_pages_in_both_indexes(tmp_path):
    path, manifest = index.build_generation(corpus(), tmp_path, vector_writer)
    table = index.open_vectors(path)
    with index.validate_pair(path, manifest, table) as conn:
        sql_urls = {r[0] for r in conn.execute("SELECT url FROM pages")}
        vector_urls = {r["url"] for r in table.search().select(["url"]).to_list()}
        assert sql_urls == vector_urls == set(manifest["included_urls"])
        assert len(sql_urls) == 3
        assert (
            conn.execute(
                "SELECT COUNT(*) FROM pages_fts WHERE pages_fts MATCH 'searchable'"
            ).fetchone()[0]
            == 2
        )
        for url in sql_urls:
            assert table.search([0.1] * 384).where(f"url = '{url}'").limit(1).to_list()
    assert manifest["exclusions"] == [
        {"url": "https://example.com/docs/empty", "reason": "no searchable text"}
    ]


def test_missing_vector_page_rejects_build(tmp_path):
    def incomplete(path, chunks):
        vector_writer(path, chunks[:-1])

    with pytest.raises(ValueError, match="corpus or build identity"):
        index.build_generation(corpus(), tmp_path, incomplete)
    assert not (tmp_path / "current.json").exists()


def test_mixed_vector_build_id_rejects_build(tmp_path):
    def mixed(path, chunks):
        vector_writer(path, [{**c, "build_id": "old-build"} for c in chunks])

    with pytest.raises(ValueError, match="build identity"):
        index.build_generation(corpus(), tmp_path, mixed)


def test_failed_embedding_build_preserves_previous_generation(tmp_path):
    _, manifest = index.build_generation(corpus(), tmp_path, vector_writer)
    index.activate(tmp_path, manifest)

    def fail(path, chunks):
        raise RuntimeError("Synthetic embedding failure")

    with pytest.raises(RuntimeError, match="embedding failure"):
        index.build_generation(corpus(), tmp_path, fail)
    assert json.loads((tmp_path / "current.json").read_text()) == index.pointer_for(manifest)


def test_reader_writer_dependency_pins_match():
    import tomllib

    scripts = Path(__file__).resolve().parents[1]
    project = tomllib.loads((scripts / "docs-mcp-server/pyproject.toml").read_text())
    lock = tomllib.loads((scripts / "docs-mcp-server/uv.lock").read_text())
    versions = {p["name"]: p["version"] for p in lock["package"]}
    strings = {
        n.value
        for n in ast.walk(ast.parse((scripts / "modal_app.py").read_text()))
        if isinstance(n, ast.Constant) and isinstance(n.value, str)
    }
    for dependency in ("lancedb", "pyarrow", "sentence-transformers"):
        pin = f"{dependency}=={versions[dependency]}"
        assert pin in project["project"]["dependencies"]
        assert pin in strings
        assert index.WRITER_VERSIONS[dependency] == versions[dependency]
    # The Modal image serves docs-mcp-server/main.py and wraps it in
    # docs_mcp_public.py, so it runs the locked FastMCP and MCP SDK.
    for dependency in ("fastmcp", "mcp", "sse-starlette"):
        assert f"{dependency}=={versions[dependency]}" in strings


class Volume:
    def reload(self):
        pass

    def commit(self):
        pass


def fake_modal():
    """Enough of Modal to define the app and call its functions in this process."""

    class App:
        def __init__(self, _name):
            pass

        def function(self, **_):
            return lambda function: function

        local_entrypoint = function

    class Image:
        def __getattr__(self, _name):
            return lambda *_, **__: self

    modal = ModuleType("modal")
    modal.App, modal.Image = App, Image()
    modal.Volume = SimpleNamespace(from_name=lambda *_, **__: Volume())
    modal.Secret = SimpleNamespace(from_name=lambda *_, **__: None)
    modal.Cron = lambda _schedule: None
    modal.concurrent = modal.asgi_app = lambda **_: lambda function: function
    return modal


@pytest.fixture
def modal_app(monkeypatch, tmp_path):
    from pydantic import Field

    # Declares the schema only: rows must bring their own vectors.
    class Embedding:
        ndims = staticmethod(lambda: 4)
        SourceField = VectorField = staticmethod(lambda: Field())

    registry = SimpleNamespace(get=lambda _: SimpleNamespace(create=lambda **__: Embedding()))
    monkeypatch.setattr("lancedb.embeddings.get_registry", lambda: registry)
    monkeypatch.setitem(sys.modules, "modal", fake_modal())
    spec = importlib.util.spec_from_file_location("modal_app", SCRIPTS / "modal_app.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    module.CODE_REPO_PATH = str(tmp_path / "code/repo")
    module.CODE_DB_PATH = str(tmp_path / "code/code_db")
    return module


def code_shard(root, component, *, vectors=True):
    """One component's databases, as index_component leaves them on the volume."""
    root.mkdir(parents=True, exist_ok=True)
    row = (component, "1.0.0", "core.py", f"# {component}", "python")
    with sqlite3.connect(root / f"code_index_{component}.sqlite") as conn:
        conn.execute("CREATE TABLE code_files (component, version, file_path, content, language)")
        conn.execute("INSERT INTO code_files VALUES (?,?,?,?,?)", row)
    lance = root / f"code_index_{component}.lancedb"
    if not vectors:
        lance.mkdir()
        return
    names = ("component", "version", "file_path", "text", "language")
    lancedb.connect(lance).create_table(
        "code", data=[{**dict(zip(names, row)), "vector": [0.1] * 4}]
    )


@pytest.mark.parametrize("existing_clone", [False, True])
def test_github_token_is_never_in_a_git_command_or_config(
    modal_app, monkeypatch, tmp_path, existing_clone
):
    token = "ghp_synthetic"
    monkeypatch.setenv("GITHUB_TOKEN", token)
    repo = Path(modal_app.CODE_REPO_PATH)
    if existing_clone:
        subprocess.run(["git", "init", "-q", "--bare", str(repo)], check=True)
        subprocess.run(
            ["git", "remote", "add", "origin", f"https://{token}@github.com/trycua/cua.git"],
            cwd=repo,
            check=True,
        )
    commands, environments = [], []
    real_run = subprocess.run

    def run(command, **kwargs):
        commands.append(command)
        environments.append(kwargs.get("env") or {})
        if command[1] in ("fetch", "clone", "tag"):
            return SimpleNamespace(stdout="", returncode=0)
        return real_run(command, **kwargs)

    monkeypatch.setattr(subprocess, "run", run)
    modal_app.index_component = SimpleNamespace(starmap=lambda *_, **__: [])
    modal_app.generate_code_index_parallel()
    assert token not in json.dumps(commands)
    assert any("GIT_CONFIG_VALUE_0" in env for env in environments)
    if existing_clone:
        assert token not in (repo / "config").read_text()


def test_component_failure_is_reported_for_the_component_that_failed(modal_app, monkeypatch):
    monkeypatch.setattr(
        subprocess,
        "run",
        lambda command, **_: SimpleNamespace(stdout="agent-v1.0.0\nlume-v1.0.0\n"),
    )

    def starmap(args, order_outputs=True, return_exceptions=False):
        outcomes = [
            {"component": args[0][0], "files": 1, "embedded": 1, "failed_tags": 0},
            RuntimeError("Synthetic failure"),
        ]
        # Unordered results arrive as they finish: here the second component first.
        return outcomes if order_outputs else outcomes[::-1]

    modal_app.index_component = SimpleNamespace(starmap=starmap)
    result = modal_app.generate_code_index_parallel()
    assert [failed["component"] for failed in result["failed_components"]] == ["lume"]


def test_failed_component_build_keeps_its_last_good_databases(modal_app, monkeypatch):
    root = Path(modal_app.CODE_DB_PATH)
    code_shard(root, "agent")

    def run(command, **_):
        if command[1] == "ls-tree":
            return SimpleNamespace(stdout="first.py\nsecond.py\n")
        if command[2].endswith("second.py"):
            raise OSError("Synthetic failure")
        return SimpleNamespace(stdout=b"print('new')")

    monkeypatch.setattr(subprocess, "run", run)
    with pytest.raises(OSError, match="Synthetic failure"):
        modal_app.index_component("agent", ["agent-v2.0.0"], "unused")
    with sqlite3.connect(root / "code_index_agent.sqlite") as conn:
        assert conn.execute("SELECT version FROM code_files").fetchall() == [("1.0.0",)]


def fake_git(monkeypatch, *, fail):
    """git over one agent tag holding first.py and second.py, which may fail to read."""

    def run(command, **_):
        if command[1] == "tag":
            return SimpleNamespace(stdout="agent-v2.0.0\n")
        if command[1] == "ls-tree":
            return SimpleNamespace(stdout="first.py\nsecond.py\n")
        if fail and command[2].endswith("second.py"):
            raise OSError("Synthetic failure")
        return SimpleNamespace(stdout=b"print('new')")

    monkeypatch.setattr(subprocess, "run", run)


def test_failed_sequential_build_keeps_the_last_good_index(modal_app, monkeypatch):
    root = Path(modal_app.CODE_DB_PATH)
    root.mkdir(parents=True)
    (root / "code_index.sqlite").write_bytes(b"last good")
    modal_app.sync_repo = lambda _: None
    fake_git(monkeypatch, fail=True)
    with pytest.raises(OSError, match="Synthetic failure"):
        asyncio.run(modal_app.generate_code_index())
    assert (root / "code_index.sqlite").read_bytes() == b"last good"


def test_sequential_build_publishes_both_databases(modal_app, monkeypatch):
    root = Path(modal_app.CODE_DB_PATH)
    modal_app.sync_repo = lambda _: None
    modal_app.MAX_FILE_SIZE_EMBEDDINGS = -1  # the fake model embeds nothing
    fake_git(monkeypatch, fail=False)
    assert asyncio.run(modal_app.generate_code_index())["files"] == 2
    with sqlite3.connect(root / "code_index.sqlite") as conn:
        rows = conn.execute("SELECT file_path FROM code_files ORDER BY file_path").fetchall()
    assert rows == [("first.py",), ("second.py",)]
    assert lancedb.connect(root / "code_index.lancedb").open_table("code").count_rows() == 0


def test_aggregation_merges_every_component(modal_app):
    root = Path(modal_app.CODE_DB_PATH)
    code_shard(root, "agent")
    code_shard(root, "lume")
    result = modal_app.aggregate_code_databases()
    assert (result["sqlite_rows"], result["lance_vectors"]) == (2, 2)
    with sqlite3.connect(root / "code_index.sqlite") as conn:
        query = "SELECT component FROM code_files_fts WHERE code_files_fts MATCH 'lume'"
        assert conn.execute(query).fetchall() == [("lume",)]


def test_aggregation_fails_rather_than_drop_a_component(modal_app):
    root = Path(modal_app.CODE_DB_PATH)
    code_shard(root, "agent")
    code_shard(root, "lume", vectors=False)
    (root / "code_index.sqlite").write_bytes(b"last good")
    with pytest.raises(ValueError, match="'code' was not found"):
        modal_app.aggregate_code_databases()
    assert (root / "code_index.sqlite").read_bytes() == b"last good"


@pytest.mark.parametrize("fault", ["index", "aggregate", "component"])
def test_scheduled_code_index_fails_when_a_step_fails(modal_app, monkeypatch, fault):
    # The old handler's import; the real package has this error type.
    exception = ModuleType("modal.exception")
    exception.FunctionTimeoutError = type("FunctionTimeoutError", (Exception,), {})
    monkeypatch.setitem(sys.modules, "modal.exception", exception)
    sys.modules["modal"].exception = exception

    published = []
    failed = [{"component": "lume", "error": "Synthetic failure"}] if fault == "component" else []
    index_error = RuntimeError("Synthetic failure") if fault == "index" else None
    modal_app.generate_code_index_parallel = SimpleNamespace(
        remote=SimpleNamespace(
            aio=AsyncMock(return_value={"failed_components": failed}, side_effect=index_error)
        )
    )
    if fault == "component":
        modal_app.aggregate_code_databases = lambda: {"sqlite_rows": 1}
    aggregate = modal_app.aggregate_code_databases
    modal_app.aggregate_code_databases = SimpleNamespace(remote=aggregate)
    modal_app.sync_to_s3 = SimpleNamespace(remote=lambda **kwargs: published.append(kwargs))
    with pytest.raises(RuntimeError):
        asyncio.run(modal_app.scheduled_code_index())
    # Good components still go out; nothing does when there is no unified index.
    assert len(published) == (1 if fault == "component" else 0)
