"""Security unit tests for docs/scripts/docs-mcp-server/main.py."""

import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import importlib.util
import json
import os
from pathlib import Path
import sqlite3
import sys
from types import ModuleType, SimpleNamespace
import uuid

import pytest
from starlette.testclient import TestClient

SERVER_DIR = Path(__file__).resolve().parents[1]
MCP_INIT_HEADERS = {
    "Content-Type": "application/json",
    "Accept": "application/json, text/event-stream",
}
MCP_INIT_BODY = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "pytest", "version": "0.1.0"},
    },
}


def _import_main(docs_dir: Path, code_dir: Path, cors_origins: str | None = None):
    """Import main.py offline with lancedb and opentelemetry stubbed out."""
    fake_lancedb = ModuleType("lancedb")
    fake_lancedb.connect = lambda *_args, **_kwargs: SimpleNamespace(open_table=lambda _name: None)

    fake_embeddings = ModuleType("lancedb.embeddings")

    class _FakeModelSpec:
        def create(self, **_kwargs):
            return SimpleNamespace(name="stub-model")

    class _FakeRegistry:
        def get(self, _name):
            return _FakeModelSpec()

    fake_embeddings.get_registry = lambda: _FakeRegistry()
    fake_lancedb.embeddings = fake_embeddings

    env_updates = {
        "DOCS_DB_PATH": str(docs_dir),
        "CODE_DB_PATH": str(code_dir),
    }
    saved_env = {k: os.environ.get(k) for k in (*env_updates, "CORS_ALLOWED_ORIGINS")}
    saved_modules = {
        name: sys.modules.get(name)
        for name in (
            "lancedb",
            "lancedb.embeddings",
            "opentelemetry.exporter",
            "opentelemetry.sdk",
        )
    }
    added_path = str(SERVER_DIR) not in sys.path
    if added_path:
        sys.path.insert(0, str(SERVER_DIR))

    try:
        os.environ.update(env_updates)
        if cors_origins is None:
            os.environ.pop("CORS_ALLOWED_ORIGINS", None)
        else:
            os.environ["CORS_ALLOWED_ORIGINS"] = cors_origins

        sys.modules["lancedb"] = fake_lancedb
        sys.modules["lancedb.embeddings"] = fake_embeddings
        sys.modules["opentelemetry.exporter"] = None
        sys.modules["opentelemetry.sdk"] = None

        module_name = f"docs_mcp_main_{uuid.uuid4().hex}"
        spec = importlib.util.spec_from_file_location(module_name, SERVER_DIR / "main.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        for key, value in saved_env.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        for name, mod in saved_modules.items():
            if mod is None:
                sys.modules.pop(name, None)
            else:
                sys.modules[name] = mod
        if added_path and str(SERVER_DIR) in sys.path:
            sys.path.remove(str(SERVER_DIR))


def _create_docs_sqlite(db_path: Path, build_id: str) -> None:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(db_path)) as conn:
        conn.executescript(
            """
            CREATE TABLE pages (
                id INTEGER PRIMARY KEY,
                url TEXT UNIQUE NOT NULL,
                title TEXT,
                category TEXT,
                content TEXT,
                build_id TEXT NOT NULL,
                description TEXT,
                subcategory TEXT,
                page_name TEXT,
                raw_markdown TEXT
            );
            CREATE VIRTUAL TABLE pages_fts USING fts5(
                content,
                url UNINDEXED,
                title UNINDEXED,
                category UNINDEXED,
                content='pages',
                content_rowid='id'
            );
            CREATE TABLE index_metadata (
                build_id TEXT NOT NULL,
                corpus_id TEXT NOT NULL,
                captured_at TEXT NOT NULL,
                source TEXT NOT NULL
            );
            """
        )
        conn.execute(
            "INSERT INTO index_metadata VALUES (?, ?, ?, ?)",
            (build_id, "corpus-1", "2026-01-01T00:00:00+00:00", "https://cua.ai/docs"),
        )
        conn.executemany(
            "INSERT INTO pages (url, title, category, content, build_id, description, "
            "subcategory, page_name, raw_markdown) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            [
                (
                    "https://cua.ai/docs/agent-loop",
                    "Agent Loop",
                    "guides",
                    "The agent loop executes autonomous steps with a computer.",
                    build_id,
                    "Agent loop guide",
                    None,
                    "agent-loop",
                    "# Agent Loop",
                ),
                (
                    "https://cua.ai/docs/quickstart",
                    "Quickstart",
                    "tutorials",
                    "Get started fast with sandboxes and quickstart commands.",
                    build_id,
                    "Quickstart guide",
                    None,
                    "quickstart",
                    "# Quickstart",
                ),
            ],
        )
        conn.execute("INSERT INTO pages_fts(pages_fts) VALUES ('rebuild')")
        conn.commit()


def _create_verified_docs_root(root: Path, docs_index_mod) -> Path:
    build_id = "a" * 32
    gen_dir = root / "generations" / build_id
    db_path = gen_dir / "docs.sqlite"
    _create_docs_sqlite(db_path, build_id)
    manifest = {
        "format_version": docs_index_mod.FORMAT_VERSION,
        "build_id": build_id,
        "corpus_id": "corpus-1",
        "source": "https://cua.ai/docs",
        "captured_at": "2026-01-01T00:00:00+00:00",
        "embedding": docs_index_mod.EMBEDDING,
        "writer_versions": docs_index_mod.WRITER_VERSIONS,
        "expected_urls": [
            "https://cua.ai/docs/agent-loop",
            "https://cua.ai/docs/quickstart",
        ],
        "included_urls": [
            "https://cua.ai/docs/agent-loop",
            "https://cua.ai/docs/quickstart",
        ],
        "exclusions": [],
        "chunk_count": 2,
        "files": {"docs.sqlite": docs_index_mod.file_hash(db_path)},
    }
    docs_index_mod.write_json(gen_dir / "manifest.json", manifest)
    docs_index_mod.write_json(root / "current.json", docs_index_mod.pointer_for(manifest))
    return db_path


def _create_code_sqlite(db_path: Path) -> None:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(db_path)) as conn:
        conn.executescript(
            """
            CREATE TABLE code_files (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                component TEXT NOT NULL,
                version TEXT NOT NULL,
                file_path TEXT NOT NULL,
                content TEXT NOT NULL,
                language TEXT NOT NULL,
                UNIQUE(component, version, file_path)
            );
            CREATE VIRTUAL TABLE code_files_fts USING fts5(
                content,
                component UNINDEXED,
                version UNINDEXED,
                file_path UNINDEXED,
                content='code_files',
                content_rowid='id'
            );
            """
        )
        conn.execute(
            "INSERT INTO code_files (component, version, file_path, content, language) "
            "VALUES (?, ?, ?, ?, ?)",
            ("agent", "0.7.3", "agent/core.py", "class ComputerAgent:\n    pass\n", "python"),
        )
        conn.execute("INSERT INTO code_files_fts(code_files_fts) VALUES ('rebuild')")
        conn.commit()


class _FakeVectorSearch:
    def __init__(self, rows: list[dict], recorder: dict):
        self._rows = rows
        self._recorder = recorder

    def limit(self, value: int):
        self._recorder["limit"] = value
        return self

    def where(self, expr: str):
        self._recorder.setdefault("where", []).append(expr)
        return self

    def select(self, cols: list[str]):
        self._recorder["select"] = cols
        return self

    def to_list(self) -> list[dict]:
        return list(self._rows)


class _FakeVectorTable:
    def __init__(self, rows: list[dict]):
        self.rows = rows
        self.recorder: dict = {}

    def search(self, query=None):
        self.recorder["query"] = query
        return _FakeVectorSearch(self.rows, self.recorder)


@pytest.fixture()
def server_env(tmp_path):
    docs_root = tmp_path / "docs_db"
    code_root = tmp_path / "code_db"
    code_db = code_root / "code_index.sqlite"
    _create_code_sqlite(code_db)

    if str(SERVER_DIR) not in sys.path:
        sys.path.insert(0, str(SERVER_DIR))
    import docs_index

    docs_db = _create_verified_docs_root(docs_root, docs_index)
    main = _import_main(docs_root, code_root)
    build_id = "a" * 32
    fake_vector_rows = [
        {"url": "https://cua.ai/docs/agent-loop", "build_id": build_id},
        {"url": "https://cua.ai/docs/quickstart", "build_id": build_id},
    ]
    main.docs_reader = docs_index.GenerationReader(
        docs_root, vector_opener=lambda _path: _FakeVectorTable(fake_vector_rows)
    )
    return SimpleNamespace(
        main=main,
        docs_index=docs_index,
        docs_root=docs_root,
        code_root=code_root,
        docs_db=docs_db,
        code_db=code_db,
        tmp_path=tmp_path,
    )


def test_valid_docs_and_code_queries_including_fts5(server_env):
    main = server_env.main

    rows = main.query_docs_db("SELECT url, title, category FROM pages ORDER BY category, title;")
    assert [r["url"] for r in rows] == [
        "https://cua.ai/docs/agent-loop",
        "https://cua.ai/docs/quickstart",
    ]

    snippet_rows = main.query_docs_db(
        "SELECT p.url, p.title, snippet(pages_fts, 0, '>>>', '<<<', '...', 64) AS snippet "
        "FROM pages_fts JOIN pages p ON pages_fts.rowid = p.id "
        "WHERE pages_fts MATCH 'agent loop' ORDER BY rank LIMIT 10"
    )
    assert len(snippet_rows) == 1
    assert snippet_rows[0]["url"] == "https://cua.ai/docs/agent-loop"
    assert ">>>agent<<<" in snippet_rows[0]["snippet"]

    highlight_rows = main.query_docs_db(
        "SELECT url, highlight(pages_fts, 0, '[', ']') AS h "
        "FROM pages_fts WHERE pages_fts MATCH 'sandboxes' ORDER BY bm25(pages_fts)"
    )
    assert len(highlight_rows) == 1
    assert "[sandboxes]" in highlight_rows[0]["h"]

    tvf_rows = main.query_docs_db("SELECT url FROM pages_fts('autonomous*')")
    assert tvf_rows == [{"url": "https://cua.ai/docs/agent-loop"}]

    like_rows = main.query_docs_db("SELECT url FROM pages WHERE url LIKE '%quickstart%'")
    assert like_rows == [{"url": "https://cua.ai/docs/quickstart"}]

    cte_rows = main.query_docs_db(
        "-- leading line comment\n/* leading block comment */\n"
        "WITH c AS (SELECT category, COUNT(*) AS n FROM pages GROUP BY category) "
        "SELECT category, n, ROW_NUMBER() OVER (ORDER BY category) AS rn FROM c"
    )
    assert cte_rows == [
        {"category": "guides", "n": 1, "rn": 1},
        {"category": "tutorials", "n": 1, "rn": 2},
    ]

    bounded_rec = main.query_docs_db(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 4) SELECT x FROM r"
    )
    assert bounded_rec == [{"x": 1}, {"x": 2}, {"x": 3}, {"x": 4}]

    literal_rows = main.query_docs_db("SELECT 'INSERT INTO pages; DROP TABLE x;' AS text_val")
    assert literal_rows == [{"text_val": "INSERT INTO pages; DROP TABLE x;"}]

    assert main.query_docs_db("SELECT COUNT(*) AS c FROM pages") == [{"c": 2}]
    assert main.query_docs_db("SELECT EXISTS(SELECT 1 FROM pages) AS e") == [{"e": 1}]
    assert main.query_docs_db("SELECT 1 AS one FROM pages LIMIT 1") == [{"one": 1}]

    code_rows = main.query_code_db(
        "SELECT f.component, f.version, f.file_path "
        "FROM code_files_fts JOIN code_files f ON code_files_fts.rowid = f.id "
        "WHERE code_files_fts MATCH 'ComputerAgent'"
    )
    assert code_rows == [{"component": "agent", "version": "0.7.3", "file_path": "agent/core.py"}]


def test_open_readonly_sqlite_encodes_uri_special_chars(server_env):
    main = server_env.main
    special_path = server_env.tmp_path / "dir with space" / "a#b?c.sqlite"
    _create_code_sqlite(special_path)
    with closing(main.open_readonly_sqlite(special_path)) as conn:
        rows = main.execute_readonly_sql(conn, "SELECT component FROM code_files")
    assert rows == [{"component": "agent"}]


@pytest.mark.parametrize(
    "sql",
    [
        "ATTACH DATABASE ':memory:' AS mem",
        "ATTACH DATABASE '' AS tmpdb",
        "DETACH DATABASE main",
        "PRAGMA database_list",
        "PRAGMA table_info(pages)",
        "PRAGMA query_only = OFF",
        "PRAGMA user_version = 1",
        "PRAGMA data_version",
        "PRAGMA main.data_version",
        "PRAGMA main.data_version = 1",
        "SELECT * FROM pragma_database_list",
        "SELECT COUNT(*) FROM pragma_database_list",
        "SELECT * FROM pragma_table_info('pages')",
        "SELECT * FROM pragma_data_version('main')",
        "SELECT * FROM sqlite_temp_master",
        "SELECT COUNT(*) FROM sqlite_temp_master",
        "INSERT INTO pages (url, build_id) VALUES ('https://evil.example', 'x')",
        "INSERT INTO pages_fts(pages_fts) VALUES ('rebuild')",
        "INSERT INTO pages_fts(pages_fts) VALUES ('delete-all')",
        "UPDATE pages SET title = 'pwned'",
        "DELETE FROM pages",
        "DROP TABLE pages",
        "ALTER TABLE pages ADD COLUMN extra TEXT",
        "CREATE TABLE evil (id INT)",
        "CREATE TEMP TABLE evil (id INT)",
        "VACUUM",
        "REINDEX",
        "ANALYZE",
        "BEGIN",
        "SAVEPOINT sp1",
        "EXPLAIN SELECT 1",
        "VALUES (1)",
        "/* comment */ PRAGMA database_list",
        "-- comment\nATTACH DATABASE ':memory:' AS mem",
        "/* unterminated comment SELECT 1",
        "WITH c AS (SELECT 1) INSERT INTO pages (url, build_id) VALUES ('https://evil', 'x')",
        "WITH c AS (SELECT 1) DELETE FROM pages",
        "WITH c AS (SELECT 1) UPDATE pages SET title = 'x'",
        "SELECT 1; DROP TABLE pages",
        "SELECT 1; ATTACH DATABASE ':memory:' AS mem",
    ],
)
def test_readonly_and_authorizer_block_disallowed_statements(server_env, sql):
    main = server_env.main
    with pytest.raises((ValueError, sqlite3.Error)):
        main.query_docs_db(sql)

    with closing(sqlite3.connect(server_env.docs_db)) as conn:
        count = conn.execute("SELECT COUNT(*) FROM pages").fetchone()[0]
    assert count == 2


def test_raw_readonly_connection_blocks_attach_pragma_and_writes(server_env):
    main = server_env.main
    attached_file = server_env.tmp_path / "should_not_exist.sqlite"
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        for stmt in (
            f"ATTACH DATABASE '{attached_file}' AS ext",
            "ATTACH DATABASE ':memory:' AS mem",
            "PRAGMA database_list",
            "PRAGMA table_info(pages)",
            "PRAGMA query_only = OFF",
            "PRAGMA data_version",
            "PRAGMA main.data_version = 1",
            "CREATE TEMP TABLE t (x INT)",
            "INSERT INTO pages (url, build_id) VALUES ('https://evil', 'x')",
            "DELETE FROM pages",
        ):
            with pytest.raises(sqlite3.Error):
                conn.execute(stmt)
    assert not attached_file.exists()


@pytest.mark.parametrize(
    "expr",
    [
        "load_extension('evil')",
        "zeroblob(16)",
        "randomblob(16)",
        "printf('%10s', 'a')",
        "format('%s', 'a')",
        "sqlite_version()",
        "sqlite_source_id()",
        "sqlite_compileoption_get(0)",
        "fts5_source_id()",
        "fts5('x')",
        "last_insert_rowid()",
        "changes()",
        "random()",
    ],
)
def test_authorizer_blocks_non_allowlisted_functions(server_env, expr):
    main = server_env.main
    with pytest.raises(sqlite3.OperationalError):
        main.query_docs_db(f"SELECT {expr}")


def test_recursive_cte_timeout_and_step_limits(server_env):
    main = server_env.main
    infinite_sql = (
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT COUNT(*) FROM r"
    )

    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        with pytest.raises(TimeoutError, match="timeout"):
            main.execute_readonly_sql(
                conn,
                infinite_sql,
                timeout_seconds=0.05,
                max_vm_steps=10_000_000_000,
                progress_interval=1_000,
            )

    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        with pytest.raises(ValueError, match="execution budget"):
            main.execute_readonly_sql(
                conn,
                infinite_sql,
                timeout_seconds=30.0,
                max_vm_steps=5_000,
                progress_interval=1_000,
            )

    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        with pytest.raises(sqlite3.DataError):
            main.execute_readonly_sql(
                conn,
                "WITH RECURSIVE r(x) AS (SELECT 'a' UNION ALL SELECT x || x FROM r) SELECT x FROM r",
                max_response_bytes=10 * 1024 * 1024,
            )

    long_pattern = "a%" * (main.SQLITE_MAX_LIKE_PATTERN_LENGTH + 1)
    with pytest.raises(sqlite3.OperationalError, match="LIKE or GLOB pattern too complex"):
        main.query_docs_db(f"SELECT url FROM pages WHERE content LIKE '{long_pattern}'")


def test_concurrent_timeout_does_not_interrupt_other_queries(server_env, monkeypatch):
    main = server_env.main
    monkeypatch.setattr(main, "SQLITE_QUERY_TIMEOUT_SECONDS", 0.08)
    monkeypatch.setattr(main, "SQLITE_MAX_VM_STEPS", 10_000_000_000)

    def run_slow():
        with pytest.raises(TimeoutError):
            main.query_docs_db(
                "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) "
                "SELECT COUNT(*) FROM r"
            )
        return "timed_out"

    def run_fast():
        results = []
        for _ in range(10):
            results.append(main.query_docs_db("SELECT COUNT(*) AS c FROM pages")[0]["c"])
        return results

    with ThreadPoolExecutor(max_workers=2) as pool:
        slow_future = pool.submit(run_slow)
        fast_future = pool.submit(run_fast)
        assert slow_future.result(timeout=5.0) == "timed_out"
        assert fast_future.result(timeout=5.0) == [2] * 10


def test_sql_length_row_and_response_byte_limits(server_env, monkeypatch):
    main = server_env.main

    for bad_sql in ("", "   ", "-- only comment", "/* only block */", "SELECT 1\x00", 123):
        with pytest.raises(ValueError):
            main.validate_sql(bad_sql)

    prefix = "SELECT '"
    suffix = "'"
    exact_sql = prefix + ("a" * (main.MAX_SQL_LENGTH - len(prefix) - len(suffix))) + suffix
    assert main.validate_sql(exact_sql) == exact_sql
    with pytest.raises(ValueError, match="maximum length"):
        main.validate_sql(exact_sql + " ")

    # Multi-byte UTF-8 counts encoded bytes, not code points
    with pytest.raises(ValueError, match="maximum length"):
        main.validate_sql("SELECT '" + ("e\u0301" * main.MAX_SQL_LENGTH) + "'")

    # Exact row boundary via patched module constant
    monkeypatch.setattr(main, "MAX_SQL_ROWS", 5)
    ok_rows = main.query_docs_db(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5) SELECT x FROM r"
    )
    assert len(ok_rows) == 5
    with pytest.raises(ValueError, match="maximum of 5 rows"):
        main.query_docs_db(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 6) "
            "SELECT x FROM r"
        )

    # Exact response byte boundary
    payload = [{"a": "hello"}, {"a": "world"}]
    exact_bytes = len(json.dumps(payload, separators=(",", ":")).encode("utf-8"))
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        sql = "SELECT 'hello' AS a UNION ALL SELECT 'world' AS a"
        assert main.execute_readonly_sql(conn, sql, max_response_bytes=exact_bytes) == payload
        with pytest.raises(ValueError, match="maximum of"):
            main.execute_readonly_sql(conn, sql, max_response_bytes=exact_bytes - 1)

    # JSON-escaping expansion (quotes become \") is accounted for
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        quotes = '"' * 20
        escaped_len = len(json.dumps([{"a": quotes}], separators=(",", ":")).encode("utf-8"))
        with pytest.raises(ValueError, match="maximum of"):
            main.execute_readonly_sql(
                conn, f"SELECT '{quotes}' AS a", max_response_bytes=escaped_len - 1
            )

    # Duplicate column aliases cannot bypass raw row size check
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        with pytest.raises(ValueError, match="maximum of"):
            main.execute_readonly_sql(
                conn,
                "SELECT 'aaaaaaaaaa' AS a, 'bbbbbbbbbb' AS a, 'cccccccccc' AS a",
                max_response_bytes=25,
            )

    # BLOB values serialize cleanly during byte sizing
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        blob_rows = main.execute_readonly_sql(conn, "SELECT X'deadbeef' AS b")
        assert blob_rows == [{"b": b"\xde\xad\xbe\xef"}]

    # Invalid budget arguments fail closed
    with closing(main.open_readonly_sqlite(server_env.docs_db)) as conn:
        for kwargs in (
            {"max_rows": -1},
            {"max_response_bytes": 1},
            {"timeout_seconds": 0},
            {"timeout_seconds": float("nan")},
            {"timeout_seconds": float("inf")},
            {"max_vm_steps": 0},
            {"progress_interval": 0},
        ):
            with pytest.raises(ValueError):
                main.execute_readonly_sql(conn, "SELECT 1", **kwargs)


def test_path_traversal_and_symlink_guards(server_env, monkeypatch):
    main = server_env.main

    # Invalid build_id in manifest
    fake_reader = SimpleNamespace(
        root=server_env.docs_root,
        get=lambda: (None, None, {"build_id": "../../etc"}),
    )
    monkeypatch.setattr(main, "docs_reader", fake_reader)
    with pytest.raises(RuntimeError, match="Invalid active docs generation build id"):
        main.query_docs_db("SELECT 1")

    # Symlinked docs.sqlite escaping generations directory
    outside = server_env.tmp_path / "outside.sqlite"
    _create_code_sqlite(outside)
    escape_id = "b" * 32
    escape_dir = server_env.docs_root / "generations" / escape_id
    escape_dir.mkdir(parents=True)
    (escape_dir / "docs.sqlite").symlink_to(outside)
    monkeypatch.setattr(
        main,
        "docs_reader",
        SimpleNamespace(
            root=server_env.docs_root,
            get=lambda: (None, None, {"build_id": escape_id}),
        ),
    )
    with pytest.raises(RuntimeError, match="unavailable"):
        main.query_docs_db("SELECT 1")

    # Symlinked code_index.sqlite escaping CODE_DB_PATH
    code_escape = server_env.tmp_path / "code_escape"
    code_escape.mkdir()
    (code_escape / "code_index.sqlite").symlink_to(outside)
    monkeypatch.setattr(main, "CODE_DB_PATH", str(code_escape))
    with pytest.raises(RuntimeError, match="Code SQLite database not found"):
        main.query_code_db("SELECT 1")

    # Missing code_index.sqlite
    monkeypatch.setattr(main, "CODE_DB_PATH", str(server_env.tmp_path / "missing_code"))
    with pytest.raises(RuntimeError, match="Code SQLite database not found"):
        main.query_code_db("SELECT 1")

    # open_readonly_sqlite does not create missing files
    missing = server_env.tmp_path / "nope.sqlite"
    with pytest.raises(FileNotFoundError):
        main.open_readonly_sqlite(missing)
    assert not missing.exists()


def test_vector_query_validation_and_injection_fixes(server_env, monkeypatch):
    main = server_env.main

    docs_table = _FakeVectorTable(
        [
            {
                "text": "agent loop",
                "vector": [0.1, 0.2],
                "url": "https://cua.ai/docs/agent-loop",
                "_distance": 0.1,
            }
        ]
    )
    monkeypatch.setattr(main, "get_lance_table", lambda: docs_table)

    res = main.query_docs_vectors(
        "agent loop",
        limit=500,
        where="category = 'guides' AND (title = 'Agent''s Loop' OR title = 'Agent Loop')",
        select=["url", "vector", "url", "_distance"],
    )
    assert res == [
        {"text": "agent loop", "url": "https://cua.ai/docs/agent-loop", "_distance": 0.1}
    ]
    assert docs_table.recorder["limit"] == 100
    assert docs_table.recorder["select"] == ["url", "_distance"]

    for bad_query in ("", "   ", "a\x00b", "a" * (main.MAX_VECTOR_QUERY_LENGTH + 1)):
        with pytest.raises(ValueError):
            main.query_docs_vectors(bad_query)

    for bad_where in (
        "1=1) OR (1=1",
        "(category = 'a'",
        "category = 'a')",
        "category = 'unterminated",
        "category = 'a' -- comment",
        "category = 'a' /* comment */",
        "category = 'a'; DROP TABLE docs",
        "a\x00b",
        "a" * (main.MAX_VECTOR_WHERE_LENGTH + 1),
    ):
        with pytest.raises(ValueError):
            main.query_docs_vectors("agent", where=bad_where)

    for bad_select in (
        [],
        ["vector"],
        ["unknown_col"],
        ["repeat('a', 1000000)"],
        ["url"] * 20,
    ):
        with pytest.raises(ValueError):
            main.query_docs_vectors("agent", select=bad_select)

    with pytest.raises(ValueError):
        main.query_docs_vectors("agent", limit=True)

    # component escaping and parenthesization of where clause
    code_table = _FakeVectorTable(
        [{"text": "x", "component": "agent", "vector": [0.0], "_distance": 0.0}]
    )
    monkeypatch.setattr(main, "get_code_lance_table", lambda: code_table)
    main.query_code_vectors(
        "screenshot",
        component="agent' OR '1'='1",
        where="version = '1' OR version = '2'",
    )
    assert code_table.recorder["where"] == [
        "(component = 'agent'' OR ''1''=''1') AND (version = '1' OR version = '2')"
    ]

    with pytest.raises(ValueError):
        main.query_code_vectors("screenshot", component="a" * (main.MAX_COMPONENT_LENGTH + 1))

    # Vector response byte cap
    monkeypatch.setattr(main, "MAX_SQL_RESPONSE_BYTES", 32)
    with pytest.raises(ValueError, match="maximum of 32 bytes"):
        main.query_docs_vectors("agent")


def test_parse_cors_origins_validation(server_env):
    main = server_env.main

    assert main.parse_cors_origins(None) == []
    assert main.parse_cors_origins("") == []
    assert main.parse_cors_origins(" ,  , ") == []
    assert main.parse_cors_origins(
        "HTTPS://CUA.AI/, https://cua.ai, http://localhost:3000, http://[::1]:8080/"
    ) == ["https://cua.ai", "http://localhost:3000", "http://[::1]:8080"]

    for bad_origin in (
        "*",
        "https://*.cua.ai",
        "null",
        "NULL",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "https://cua.ai/docs",
        "https://cua.ai?x=1",
        "https://cua.ai#frag",
        "https://user:pass@cua.ai",
        "https://cua.ai:99999",
        "https://cua.ai https://evil.example",
        "https://cua.ai\r\nX-Injected: 1",
        "https://",
        "https://cua.ai\\evil.example",
    ):
        with pytest.raises(ValueError):
            main.parse_cors_origins(bad_origin)

    with pytest.raises(ValueError):
        main.create_app(["*"])
    with pytest.raises(ValueError):
        main.create_app(["https://cua.ai,https://evil.example"])


def test_cors_default_denies_all_cross_origin_and_allows_non_browser(server_env):
    main = server_env.main
    assert main.CORS_ALLOWED_ORIGINS == []

    with TestClient(main.app) as client:
        # Standard non-browser MCP client (no Origin header)
        ok = client.post("/mcp", headers=MCP_INIT_HEADERS, json=MCP_INIT_BODY)
        assert ok.status_code == 200
        assert "access-control-allow-origin" not in ok.headers
        assert "access-control-allow-credentials" not in ok.headers

        # Disallowed browser origins (preflight and actual requests)
        for origin in ("https://evil.example", "https://cua.ai", "null", ""):
            preflight = client.options(
                "/mcp",
                headers={
                    "Origin": origin,
                    "Access-Control-Request-Method": "POST",
                    "Access-Control-Request-Headers": "content-type",
                },
            )
            assert preflight.status_code == 403
            assert "access-control-allow-origin" not in preflight.headers
            assert "access-control-allow-credentials" not in preflight.headers
            assert preflight.headers.get("vary") == "Origin"

            post = client.post(
                "/mcp",
                headers={**MCP_INIT_HEADERS, "Origin": origin},
                json=MCP_INIT_BODY,
            )
            assert post.status_code == 403
            assert "access-control-allow-origin" not in post.headers
            assert "access-control-allow-credentials" not in post.headers

            get = client.get("/mcp", headers={"Origin": origin})
            assert get.status_code == 403
            assert "access-control-allow-origin" not in get.headers


def test_cors_explicit_origin_non_credentialed_and_duplicate_origin_rejected(server_env):
    main = server_env.main
    configured_app = main.create_app(["https://CUA.AI/"])

    with TestClient(configured_app) as client:
        preflight = client.options(
            "/mcp",
            headers={
                "Origin": "https://cua.ai",
                "Access-Control-Request-Method": "POST",
                "Access-Control-Request-Headers": "content-type, mcp-session-id",
            },
        )
        assert preflight.status_code == 200
        assert preflight.headers.get("access-control-allow-origin") == "https://cua.ai"
        assert "access-control-allow-credentials" not in preflight.headers
        assert "PUT" not in preflight.headers.get("access-control-allow-methods", "")

        disallowed_method = client.options(
            "/mcp",
            headers={
                "Origin": "https://cua.ai",
                "Access-Control-Request-Method": "PUT",
            },
        )
        assert disallowed_method.status_code == 400

        post = client.post(
            "/mcp",
            headers={**MCP_INIT_HEADERS, "Origin": "https://cua.ai"},
            json=MCP_INIT_BODY,
        )
        assert post.status_code == 200
        assert post.headers.get("access-control-allow-origin") == "https://cua.ai"
        assert "access-control-allow-credentials" not in post.headers
        assert "Mcp-Session-Id" in post.headers.get("access-control-expose-headers", "")
        assert "Origin" in post.headers.get("vary", "")

        evil = client.post(
            "/mcp",
            headers={**MCP_INIT_HEADERS, "Origin": "https://evil.example"},
            json=MCP_INIT_BODY,
        )
        assert evil.status_code == 403
        assert "access-control-allow-origin" not in evil.headers
        assert "access-control-allow-credentials" not in evil.headers

    # Duplicate Origin headers (even when one is allowed) must be rejected with no ACAO
    sent_messages = []

    async def _send_duplicate_origin():
        scope = {
            "type": "http",
            "asgi": {"version": "3.0"},
            "http_version": "1.1",
            "method": "GET",
            "scheme": "https",
            "path": "/mcp",
            "raw_path": b"/mcp",
            "query_string": b"",
            "headers": [
                (b"origin", b"https://cua.ai"),
                (b"origin", b"https://evil.example"),
            ],
        }

        async def receive():
            return {"type": "http.request", "body": b"", "more_body": False}

        async def send(message):
            sent_messages.append(message)

        await configured_app(scope, receive, send)

    asyncio.run(_send_duplicate_origin())
    start = next(m for m in sent_messages if m["type"] == "http.response.start")
    assert start["status"] == 403
    header_names = {k.lower() for k, _ in start["headers"]}
    assert b"access-control-allow-origin" not in header_names
    assert b"access-control-allow-credentials" not in header_names

    # WebSocket connection with disallowed Origin closes with policy violation (1008)
    ws_messages = []

    async def _send_ws_disallowed():
        scope = {
            "type": "websocket",
            "asgi": {"version": "3.0"},
            "scheme": "wss",
            "path": "/mcp",
            "headers": [(b"origin", b"https://evil.example")],
        }

        async def receive():
            return {"type": "websocket.connect"}

        async def send(message):
            ws_messages.append(message)

        await configured_app(scope, receive, send)

    asyncio.run(_send_ws_disallowed())
    assert ws_messages == [{"type": "websocket.close", "code": 1008}]


def test_cors_env_var_loaded_and_wildcard_rejected_on_import(tmp_path):
    loaded = _import_main(
        tmp_path / "docs",
        tmp_path / "code",
        cors_origins="https://cua.ai, https://docs.cua.ai/",
    )
    assert loaded.CORS_ALLOWED_ORIGINS == ["https://cua.ai", "https://docs.cua.ai"]

    with pytest.raises(ValueError, match="Wildcard"):
        _import_main(tmp_path / "docs", tmp_path / "code", cors_origins="*")


def test_query_code_db_enforces_readonly_and_limits(server_env, monkeypatch):
    main = server_env.main
    for bad in (
        "ATTACH DATABASE ':memory:' AS mem",
        "PRAGMA table_info(code_files)",
        "DELETE FROM code_files",
        "WITH c AS (SELECT 1) DELETE FROM code_files",
    ):
        with pytest.raises((ValueError, sqlite3.Error)):
            main.query_code_db(bad)

    monkeypatch.setattr(main, "MAX_SQL_ROWS", 1)
    with pytest.raises(ValueError, match="maximum of 1 rows"):
        main.query_code_db(
            "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3) "
            "SELECT x FROM r"
        )
