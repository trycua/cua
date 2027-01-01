"""
CUA Documentation and Code MCP Server

A standalone MCP server that provides read-only query access to:
1. CUA documentation (crawled from cua.ai/docs)
2. Versioned source code indexed across git tags

This server is designed to run as a containerized service, with databases
mounted from external volumes or cloud storage.

Usage:
    # Run the server
    python main.py

    # Or with uvicorn
    uvicorn main:app --host 0.0.0.0 --port 8000
"""

import base64
from contextlib import closing
import json
import math
import os
from pathlib import Path
import re
import sqlite3
import time
from typing import Optional
from urllib.parse import urlsplit

import lancedb
from fastmcp import FastMCP
from lancedb.embeddings import get_registry
from starlette.middleware import Middleware
from starlette.middleware.cors import CORSMiddleware
from starlette.responses import PlainTextResponse

# Configuration from environment variables
OTEL_ENDPOINT = os.environ.get("OTEL_ENDPOINT", "https://otel.cua.ai")
OTEL_SERVICE_NAME = os.environ.get("OTEL_SERVICE_NAME", "cua-docs-mcp")

# Database paths (configurable via environment)
DOCS_DB_PATH = os.environ.get("DOCS_DB_PATH", "/data/docs_db")
CODE_DB_PATH = os.environ.get("CODE_DB_PATH", "/data/code_db")

# SQLite query safety limits
MAX_SQL_LENGTH = 8_192
MAX_SQL_ROWS = 1_000
MAX_SQL_RESPONSE_BYTES = 2 * 1024 * 1024
SQLITE_MAX_VALUE_BYTES = 2 * 1024 * 1024
SQLITE_QUERY_TIMEOUT_SECONDS = 5.0
SQLITE_PROGRESS_INTERVAL = 10_000
SQLITE_MAX_VM_STEPS = 50_000_000
SQLITE_CONNECT_TIMEOUT_SECONDS = 1.0
SQLITE_CACHE_SIZE_KIB = 16_384
SQLITE_TEMP_MAX_PAGE_COUNT = 4_096
SQLITE_HARD_HEAP_LIMIT_BYTES = 64 * 1024 * 1024
SQLITE_SOFT_HEAP_LIMIT_BYTES = 32 * 1024 * 1024
SQLITE_MAX_COLUMNS = 32
SQLITE_MAX_EXPR_DEPTH = 100
SQLITE_MAX_COMPOUND_SELECT = 20
SQLITE_MAX_FUNCTION_ARGS = 16
SQLITE_MAX_LIKE_PATTERN_LENGTH = 256
SQLITE_MAX_VARIABLE_NUMBER = 64
SQLITE_MAX_VDBE_OPS = 25_000

# Vector query safety limits
MAX_VECTOR_LIMIT = 100
MAX_VECTOR_QUERY_LENGTH = 8_192
MAX_VECTOR_WHERE_LENGTH = 2_048
MAX_VECTOR_WHERE_PAREN_DEPTH = 16
MAX_COMPONENT_LENGTH = 256
DOCS_VECTOR_COLUMNS = frozenset(
    {"text", "url", "title", "category", "build_id", "chunk_index", "_distance"}
)
CODE_VECTOR_COLUMNS = frozenset(
    {"text", "component", "version", "file_path", "language", "_distance"}
)

# Explicit non-credentialed CORS settings (no cross-origin browser access unless configured)
CORS_ALLOW_METHODS = ("GET", "POST", "DELETE", "OPTIONS")
CORS_ALLOW_HEADERS = (
    "Accept",
    "Content-Type",
    "Last-Event-ID",
    "Mcp-Protocol-Version",
    "Mcp-Session-Id",
)
CORS_EXPOSE_HEADERS = ("Mcp-Session-Id", "Mcp-Protocol-Version")

_BUILD_ID_RE = re.compile(r"[a-f0-9]{32}")
_SQL_FIRST_KEYWORD_RE = re.compile(r"([A-Za-z_][A-Za-z0-9_]*)\b")
_ALLOWED_SQL_KEYWORDS = frozenset({"SELECT", "WITH"})
_VECTOR_WHERE_IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")
_VECTOR_WHERE_NUMBER_RE = re.compile(r"(?:\d+(?:\.\d+)?|\.\d+)(?:[eE][+-]?\d+)?")
_VECTOR_WHERE_KEYWORDS = frozenset(
    {
        "AND",
        "OR",
        "NOT",
        "IN",
        "IS",
        "LIKE",
        "ILIKE",
        "BETWEEN",
        "TRUE",
        "FALSE",
        "NULL",
    }
)
_VECTOR_WHERE_LPAREN_KEYWORDS = frozenset({"AND", "OR", "NOT", "IN"})
_VECTOR_WHERE_TWO_CHAR_OPS = frozenset({"!=", "<>", "<=", ">="})
_VECTOR_WHERE_ONE_CHAR_OPS = frozenset({"=", "<", ">"})
_VECTOR_WHERE_IS_LITERALS = frozenset({"NULL", "TRUE", "FALSE"})
_VECTOR_WHERE_BOOL_LITERALS = frozenset({"TRUE", "FALSE"})

# Allowlist of deterministic/read-only SQLite functions needed for docs and code queries.
# Excludes extension loaders, filesystem helpers, blob/padding allocators (zeroblob,
# randomblob, printf, format), metadata probes (sqlite_*), and fts5() control helpers.
ALLOWED_SQLITE_FUNCTIONS = frozenset(
    {
        # Core scalar functions
        "abs",
        "char",
        "coalesce",
        "concat",
        "concat_ws",
        "glob",
        "hex",
        "ifnull",
        "iif",
        "instr",
        "length",
        "like",
        "lower",
        "ltrim",
        "max",
        "min",
        "nullif",
        "octet_length",
        "quote",
        "replace",
        "round",
        "rtrim",
        "sign",
        "substr",
        "substring",
        "trim",
        "typeof",
        "unicode",
        "upper",
        # Math functions
        "acos",
        "acosh",
        "asin",
        "asinh",
        "atan",
        "atan2",
        "atanh",
        "ceil",
        "ceiling",
        "cos",
        "cosh",
        "degrees",
        "exp",
        "floor",
        "ln",
        "log",
        "log10",
        "log2",
        "mod",
        "pi",
        "pow",
        "power",
        "radians",
        "sin",
        "sinh",
        "sqrt",
        "tan",
        "tanh",
        "trunc",
        # Aggregate functions
        "avg",
        "count",
        "group_concat",
        "string_agg",
        "sum",
        "total",
        # Window functions
        "cume_dist",
        "dense_rank",
        "first_value",
        "lag",
        "last_value",
        "lead",
        "nth_value",
        "ntile",
        "percent_rank",
        "rank",
        "row_number",
        # Date and time functions
        "date",
        "datetime",
        "julianday",
        "strftime",
        "time",
        "timediff",
        "unixepoch",
        # Read-only JSON functions
        "json",
        "json_array",
        "json_array_length",
        "json_error_position",
        "json_extract",
        "json_group_array",
        "json_group_object",
        "json_object",
        "json_pretty",
        "json_quote",
        "json_type",
        "json_valid",
        # FTS5 auxiliary functions
        "bm25",
        "highlight",
        "match",
        "snippet",
    }
)


class _ResponseTooLargeError(Exception):
    """Internal signal raised when serialized results exceed the response byte cap."""


def _normalize_origin(raw_origin: str) -> str:
    """Validate and normalize a single explicit http/https CORS origin."""
    if not isinstance(raw_origin, str):
        raise ValueError("CORS origin must be a string.")
    origin = raw_origin.strip()
    if not origin:
        raise ValueError("CORS origin must not be empty.")
    if any(ch.isspace() or ord(ch) < 0x20 or ord(ch) == 0x7F for ch in origin):
        raise ValueError(f"Invalid whitespace or control character in CORS origin: {origin!r}")
    if "*" in origin:
        raise ValueError("Wildcard CORS origins are not allowed.")
    if origin.lower() == "null":
        raise ValueError("The 'null' CORS origin is not allowed.")
    if "\\" in origin or "," in origin:
        raise ValueError(f"CORS origin contains invalid characters: {origin!r}")
    parsed = urlsplit(origin)
    scheme = parsed.scheme.lower()
    if scheme not in ("http", "https"):
        raise ValueError(f"CORS origin must use http or https: {origin!r}")
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(f"CORS origin must not include credentials: {origin!r}")
    if (
        parsed.path not in ("", "/")
        or parsed.query
        or parsed.fragment
        or "?" in origin
        or "#" in origin
    ):
        raise ValueError(f"CORS origin must not include a path, query, or fragment: {origin!r}")
    hostname = parsed.hostname
    if not hostname:
        raise ValueError(f"CORS origin must include a host: {origin!r}")
    try:
        port = parsed.port
    except ValueError as exc:
        raise ValueError(f"CORS origin has an invalid port: {origin!r}") from exc
    host_part = f"[{hostname}]" if ":" in hostname else hostname
    if port is not None:
        return f"{scheme}://{host_part}:{port}"
    return f"{scheme}://{host_part}"


def parse_cors_origins(raw: Optional[str]) -> list[str]:
    """Parse a comma-separated list of explicit CORS origins, defaulting to none."""
    if raw is None:
        return []
    origins: list[str] = []
    seen: set[str] = set()
    for part in raw.split(","):
        if not part.strip():
            continue
        normalized = _normalize_origin(part)
        if normalized not in seen:
            seen.add(normalized)
            origins.append(normalized)
    return origins


CORS_ALLOWED_ORIGINS = parse_cors_origins(os.environ.get("CORS_ALLOWED_ORIGINS"))


class _OriginValidationMiddleware:
    """Reject HTTP and WebSocket requests carrying a disallowed Origin header."""

    def __init__(self, asgi_app, allowed_origins: tuple[str, ...]) -> None:
        self.asgi_app = asgi_app
        self.allowed_origins = frozenset(allowed_origins)

    async def __call__(self, scope, receive, send) -> None:
        scope_type = scope.get("type")
        if scope_type in ("http", "websocket"):
            origins = [
                value.decode("latin-1")
                for key, value in scope.get("headers", ())
                if key.lower() == b"origin"
            ]
            if origins and (len(origins) != 1 or origins[0] not in self.allowed_origins):
                if scope_type == "websocket":
                    await send({"type": "websocket.close", "code": 1008})
                    return
                response = PlainTextResponse(
                    "Origin not allowed",
                    status_code=403,
                    headers={"Vary": "Origin"},
                )
                await response(scope, receive, send)
                return
        await self.asgi_app(scope, receive, send)


def _strip_leading_sql_comments(sql: str) -> str:
    """Strip leading whitespace and SQL line/block comments using SQLite lexer rules."""
    index = 0
    length = len(sql)
    while index < length:
        while index < length and sql[index].isspace():
            index += 1
        if sql.startswith("--", index):
            newline = sql.find("\n", index + 2)
            if newline == -1:
                return ""
            index = newline + 1
            continue
        if sql.startswith("/*", index):
            end = sql.find("*/", index + 2)
            if end == -1:
                raise ValueError("SQL query contains an unterminated block comment.")
            index = end + 2
            continue
        break
    return sql[index:]


def validate_sql(sql: str, max_length: Optional[int] = None) -> str:
    """Validate that a SQL query is bounded and starts with SELECT or WITH."""
    limit = MAX_SQL_LENGTH if max_length is None else max_length
    if limit <= 0:
        raise ValueError("max_length must be positive.")
    if not isinstance(sql, str):
        raise ValueError("SQL query must be a string.")
    if "\x00" in sql:
        raise ValueError("SQL query must not contain NUL bytes.")
    if len(sql.encode("utf-8")) > limit:
        raise ValueError(f"SQL query exceeds maximum length of {limit} bytes.")
    stripped = _strip_leading_sql_comments(sql)
    if not stripped:
        raise ValueError("SQL query must not be empty.")
    match = _SQL_FIRST_KEYWORD_RE.match(stripped)
    if match is None or match.group(1).upper() not in _ALLOWED_SQL_KEYWORDS:
        raise ValueError("Only SELECT and WITH read-only SQL queries are allowed.")
    return sql.strip()


def _sqlite_authorizer(
    action: int,
    arg1: Optional[str],
    arg2: Optional[str],
    db_name: Optional[str],
    trigger_or_view: Optional[str],
) -> int:
    """Allow only safe read-only SQLite actions against the main database."""
    if action in (sqlite3.SQLITE_SELECT, sqlite3.SQLITE_RECURSIVE):
        return sqlite3.SQLITE_OK
    if action == sqlite3.SQLITE_READ:
        if arg1 is not None and arg1.lower().startswith(("pragma_", "sqlite_temp_")):
            return sqlite3.SQLITE_DENY
        if db_name == "main":
            return sqlite3.SQLITE_OK
        # SQLite passes db_name=None and column="" for zero-column probes such as
        # COUNT(*) or EXISTS(SELECT 1 FROM ...) on CTEs and main tables. Attached
        # databases and temp tables are forbidden by SQLITE_LIMIT_ATTACHED=0 and the
        # authorizer above, and pragma_*/sqlite_temp_* are rejected first.
        if db_name is None and arg2 == "":
            return sqlite3.SQLITE_OK
        return sqlite3.SQLITE_DENY
    if action == sqlite3.SQLITE_FUNCTION:
        if arg2 is not None and arg2.lower() in ALLOWED_SQLITE_FUNCTIONS:
            return sqlite3.SQLITE_OK
        return sqlite3.SQLITE_DENY
    if action == sqlite3.SQLITE_PRAGMA:
        # FTS5 internally executes `PRAGMA main.data_version` (no argument) when
        # opening a cursor to check whether its cached config is stale. Direct PRAGMA
        # statements are rejected by validate_sql, and pragma_* table-valued functions
        # are blocked under SQLITE_READ above.
        if (
            arg1 is not None
            and arg1.lower() == "data_version"
            and arg2 is None
            and db_name == "main"
        ):
            return sqlite3.SQLITE_OK
        return sqlite3.SQLITE_DENY
    return sqlite3.SQLITE_DENY


def open_readonly_sqlite(db_path: Path | str) -> sqlite3.Connection:
    """Open a strictly hardened, read-only SQLite connection for a single query."""
    resolved = Path(db_path).resolve()
    if not resolved.is_file():
        raise FileNotFoundError("SQLite database file not found.")
    uri = f"{resolved.as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=SQLITE_CONNECT_TIMEOUT_SECONDS)
    try:
        conn.row_factory = sqlite3.Row
        conn.execute("PRAGMA query_only = ON")
        conn.execute("PRAGMA temp_store = MEMORY")
        conn.execute(f"PRAGMA cache_size = -{SQLITE_CACHE_SIZE_KIB}")
        conn.execute(f"PRAGMA temp.max_page_count = {SQLITE_TEMP_MAX_PAGE_COUNT}")
        # SQLite heap limits are process-wide and hard_heap_limit cannot be raised once set.
        hard_limit = conn.execute(
            f"PRAGMA hard_heap_limit = {SQLITE_HARD_HEAP_LIMIT_BYTES}"
        ).fetchone()
        if hard_limit is None or hard_limit[0] <= 0 or hard_limit[0] > SQLITE_HARD_HEAP_LIMIT_BYTES:
            raise RuntimeError("SQLite did not enforce hard_heap_limit.")
        soft_limit = conn.execute(
            f"PRAGMA soft_heap_limit = {SQLITE_SOFT_HEAP_LIMIT_BYTES}"
        ).fetchone()
        if soft_limit is None or soft_limit[0] <= 0 or soft_limit[0] > SQLITE_SOFT_HEAP_LIMIT_BYTES:
            raise RuntimeError("SQLite did not enforce soft_heap_limit.")

        conn.setconfig(sqlite3.SQLITE_DBCONFIG_DEFENSIVE, True)
        conn.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION, False)
        conn.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER, False)
        conn.setconfig(sqlite3.SQLITE_DBCONFIG_TRUSTED_SCHEMA, False)
        conn.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_TRIGGER, False)
        conn.setconfig(sqlite3.SQLITE_DBCONFIG_ENABLE_VIEW, False)

        conn.setlimit(sqlite3.SQLITE_LIMIT_ATTACHED, 0)
        conn.setlimit(sqlite3.SQLITE_LIMIT_LENGTH, SQLITE_MAX_VALUE_BYTES)
        conn.setlimit(sqlite3.SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_LENGTH)
        conn.setlimit(sqlite3.SQLITE_LIMIT_COLUMN, SQLITE_MAX_COLUMNS)
        conn.setlimit(sqlite3.SQLITE_LIMIT_EXPR_DEPTH, SQLITE_MAX_EXPR_DEPTH)
        conn.setlimit(sqlite3.SQLITE_LIMIT_COMPOUND_SELECT, SQLITE_MAX_COMPOUND_SELECT)
        conn.setlimit(sqlite3.SQLITE_LIMIT_FUNCTION_ARG, SQLITE_MAX_FUNCTION_ARGS)
        conn.setlimit(sqlite3.SQLITE_LIMIT_LIKE_PATTERN_LENGTH, SQLITE_MAX_LIKE_PATTERN_LENGTH)
        conn.setlimit(sqlite3.SQLITE_LIMIT_TRIGGER_DEPTH, 0)
        conn.setlimit(sqlite3.SQLITE_LIMIT_WORKER_THREADS, 0)
        # Keep a small variable limit because FTS5 binds internal parameters when reading
        # its shadow tables.
        conn.setlimit(sqlite3.SQLITE_LIMIT_VARIABLE_NUMBER, SQLITE_MAX_VARIABLE_NUMBER)
        conn.setlimit(sqlite3.SQLITE_LIMIT_VDBE_OP, SQLITE_MAX_VDBE_OPS)

        conn.set_authorizer(_sqlite_authorizer)
        return conn
    except BaseException:
        conn.close()
        raise


def _normalize_cell_value(value: object) -> object:
    if isinstance(value, (bytes, bytearray, memoryview)):
        return base64.b64encode(bytes(value)).decode("ascii")
    return value


def _json_size_fallback(value: object) -> str:
    if isinstance(value, (bytes, bytearray, memoryview)):
        return base64.b64encode(bytes(value)).decode("ascii")
    return str(value)


def _estimate_value_bytes(value: object) -> int:
    if value is None:
        return 4
    if isinstance(value, bool):
        return 4 if value else 5
    if isinstance(value, (int, float)):
        return len(str(value))
    if isinstance(value, str):
        return len(value.encode("utf-8")) + 2
    if isinstance(value, (bytes, bytearray, memoryview)):
        nbytes = value.nbytes if isinstance(value, memoryview) else len(value)
        return ((nbytes + 2) // 3) * 4 + 2
    return len(str(value).encode("utf-8")) + 2


def _build_bounded_row(columns: list[str], values, remaining_budget: int) -> tuple[dict, int]:
    """Build a row dict and ensure its serialized UTF-8 byte length fits remaining_budget."""
    raw_size = 2  # {}
    for index, (column, value) in enumerate(zip(columns, values)):
        raw_size += (1 if index > 0 else 0) + len(column.encode("utf-8")) + 3
        raw_size += _estimate_value_bytes(value)
        if raw_size > remaining_budget:
            raise _ResponseTooLargeError
    row_dict = {column: _normalize_cell_value(value) for column, value in zip(columns, values)}
    encoded = json.dumps(
        row_dict,
        ensure_ascii=False,
        separators=(",", ":"),
        default=_json_size_fallback,
    ).encode("utf-8")
    if len(encoded) > remaining_budget:
        raise _ResponseTooLargeError
    return row_dict, len(encoded)


def _is_sqlite_memory_error(exc: sqlite3.Error) -> bool:
    code = getattr(exc, "sqlite_errorcode", None)
    if code is not None and (
        code == sqlite3.SQLITE_IOERR_NOMEM or (code & 0xFF) == sqlite3.SQLITE_NOMEM
    ):
        return True
    return "out of memory" in str(exc).lower()


def _is_sqlite_full_error(exc: sqlite3.Error) -> bool:
    code = getattr(exc, "sqlite_errorcode", None)
    if code is not None and (code & 0xFF) == sqlite3.SQLITE_FULL:
        return True
    return "database or disk is full" in str(exc).lower()


def execute_readonly_sql(
    conn: sqlite3.Connection,
    sql: str,
    *,
    max_sql_length: Optional[int] = None,
    max_rows: Optional[int] = None,
    max_response_bytes: Optional[int] = None,
    timeout_seconds: Optional[float] = None,
    max_vm_steps: Optional[int] = None,
    progress_interval: Optional[int] = None,
) -> list[dict]:
    """Execute a validated read-only SQL query with authorizer, timeout, step, row, and byte caps."""
    sql_length_limit = MAX_SQL_LENGTH if max_sql_length is None else max_sql_length
    row_limit = MAX_SQL_ROWS if max_rows is None else max_rows
    byte_limit = MAX_SQL_RESPONSE_BYTES if max_response_bytes is None else max_response_bytes
    timeout = SQLITE_QUERY_TIMEOUT_SECONDS if timeout_seconds is None else timeout_seconds
    vm_step_limit = SQLITE_MAX_VM_STEPS if max_vm_steps is None else max_vm_steps
    interval = SQLITE_PROGRESS_INTERVAL if progress_interval is None else progress_interval

    if row_limit < 0:
        raise ValueError("max_rows must be non-negative.")
    if byte_limit < 2:
        raise ValueError("max_response_bytes must be at least 2.")
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("timeout_seconds must be positive and finite.")
    if vm_step_limit <= 0 or interval <= 0:
        raise ValueError("max_vm_steps and progress_interval must be positive.")

    validated_sql = validate_sql(sql, max_length=sql_length_limit)
    effective_interval = min(interval, vm_step_limit)
    max_callbacks = max(1, (vm_step_limit + effective_interval - 1) // effective_interval)
    deadline = time.monotonic() + timeout
    callback_count = 0
    abort_reason: Optional[str] = None

    def _progress_handler() -> int:
        nonlocal callback_count, abort_reason
        callback_count += 1
        if time.monotonic() >= deadline:
            abort_reason = "timeout"
            return 1
        if callback_count > max_callbacks:
            abort_reason = "steps"
            return 1
        return 0

    conn.set_authorizer(_sqlite_authorizer)
    conn.set_progress_handler(_progress_handler, effective_interval)
    cursor = conn.cursor()
    memory_error_msg = (
        f"SQL query exceeded maximum memory budget of {SQLITE_HARD_HEAP_LIMIT_BYTES} bytes."
    )
    try:
        try:
            cursor.execute(validated_sql)
        except MemoryError:
            raise ValueError(memory_error_msg) from None
        if cursor.description is None:
            return []
        columns = [desc[0] for desc in cursor.description]
        rows: list[dict] = []
        total_bytes = 2  # JSON array brackets []
        while True:
            if time.monotonic() >= deadline:
                raise TimeoutError(f"SQL query exceeded timeout of {timeout}s.")
            try:
                row = cursor.fetchone()
            except MemoryError:
                raise ValueError(memory_error_msg) from None
            if row is None:
                break
            if len(rows) >= row_limit:
                raise ValueError(
                    f"SQL query exceeded the maximum of {row_limit} rows; "
                    "add a LIMIT clause or narrower filter."
                )
            separator = 1 if rows else 0
            remaining = byte_limit - total_bytes - separator
            try:
                row_dict, row_bytes = _build_bounded_row(columns, row, remaining)
            except _ResponseTooLargeError:
                raise ValueError(
                    f"SQL query output exceeded the maximum of {byte_limit} bytes; "
                    "select fewer columns or add a smaller LIMIT clause."
                ) from None
            total_bytes += separator + row_bytes
            rows.append(row_dict)
        return rows
    except sqlite3.OperationalError as exc:
        if abort_reason == "timeout":
            raise TimeoutError(f"SQL query exceeded timeout of {timeout}s.") from None
        if abort_reason == "steps":
            raise ValueError(
                f"SQL query exceeded maximum execution budget of {vm_step_limit} steps."
            ) from None
        if _is_sqlite_memory_error(exc):
            raise ValueError(memory_error_msg) from None
        if _is_sqlite_full_error(exc):
            raise ValueError("SQL query exceeded maximum temporary storage budget.") from None
        raise
    finally:
        cursor.close()
        conn.set_progress_handler(None, 0)


def validate_vector_query(query: str) -> str:
    """Validate a natural-language vector search query."""
    if not isinstance(query, str):
        raise ValueError("Query must be a string.")
    if "\x00" in query:
        raise ValueError("Query must not contain NUL bytes.")
    if len(query.encode("utf-8")) > MAX_VECTOR_QUERY_LENGTH:
        raise ValueError(f"Query exceeds maximum length of {MAX_VECTOR_QUERY_LENGTH} bytes.")
    if not query.strip():
        raise ValueError("Query must not be empty.")
    return query


def _tokenize_vector_where(text: str, allowed_columns: frozenset[str]) -> list[tuple[str, str]]:
    """Tokenize a LanceDB filter using a strict allowlist of SQL predicate tokens."""
    tokens: list[tuple[str, str]] = []
    depth = 0
    index = 0
    length = len(text)
    while index < length:
        ch = text[index]
        if ch in " \t\r\n":
            index += 1
            continue
        if text.startswith(("--", "/*", "*/"), index):
            raise ValueError("Filter must not contain SQL comments.")
        if ch == ";":
            raise ValueError("Filter must not contain semicolons.")
        if ch == "'":
            index += 1
            start = index
            closed = False
            while index < length:
                if text[index] == "'":
                    if index + 1 < length and text[index + 1] == "'":
                        index += 2
                        continue
                    closed = True
                    index += 1
                    break
                index += 1
            if not closed:
                raise ValueError("Filter contains an unterminated quoted string.")
            tokens.append(("STRING", text[start : index - 1]))
            continue
        two_char = text[index : index + 2]
        if two_char in _VECTOR_WHERE_TWO_CHAR_OPS:
            tokens.append(("OP", two_char))
            index += 2
            continue
        if ch in _VECTOR_WHERE_ONE_CHAR_OPS:
            tokens.append(("OP", ch))
            index += 1
            continue
        if ch in ("+", "-"):
            tokens.append(("SIGN", ch))
            index += 1
            continue
        if ch == "(":
            depth += 1
            if depth > MAX_VECTOR_WHERE_PAREN_DEPTH:
                raise ValueError(
                    "Filter exceeds maximum parenthesis nesting depth of "
                    f"{MAX_VECTOR_WHERE_PAREN_DEPTH}."
                )
            tokens.append(("LPAREN", ch))
            index += 1
            continue
        if ch == ")":
            depth -= 1
            if depth < 0:
                raise ValueError("Filter contains unbalanced parentheses.")
            tokens.append(("RPAREN", ch))
            index += 1
            continue
        if ch == ",":
            tokens.append(("COMMA", ch))
            index += 1
            continue
        num_match = _VECTOR_WHERE_NUMBER_RE.match(text, index)
        if num_match is not None:
            index = num_match.end()
            if index < length and (text[index].isalnum() or text[index] in ("_", ".", "'")):
                raise ValueError("Filter contains an invalid numeric literal.")
            tokens.append(("NUMBER", num_match.group(0)))
            continue
        ident_match = _VECTOR_WHERE_IDENT_RE.match(text, index)
        if ident_match is not None:
            word = ident_match.group(0)
            index = ident_match.end()
            if index < length and text[index] == "'":
                raise ValueError("Prefixed string literals are not allowed in filter.")
            upper = word.upper()
            if upper in _VECTOR_WHERE_KEYWORDS:
                tokens.append(("KW", upper))
            elif word.lower() in allowed_columns:
                tokens.append(("IDENT", word))
            else:
                lookahead = index
                while lookahead < length and text[lookahead] in " \t\r\n":
                    lookahead += 1
                if lookahead < length and text[lookahead] == "(":
                    raise ValueError("Function calls are not allowed in filter.")
                raise ValueError(f"Unsupported column or keyword in filter: {word!r}.")
            continue
        raise ValueError(f"Unsupported character in filter: {ch!r}.")
    if depth != 0:
        raise ValueError("Filter contains unbalanced parentheses.")
    for pos in range(len(tokens) - 1):
        kind, value = tokens[pos]
        if tokens[pos + 1][0] == "LPAREN" and (
            kind == "IDENT" or (kind == "KW" and value not in _VECTOR_WHERE_LPAREN_KEYWORDS)
        ):
            raise ValueError("Function calls are not allowed in filter.")
    return tokens


class _VectorWhereParser:
    """Recursive-descent parser for allowlisted LanceDB boolean filter predicates."""

    def __init__(self, tokens: list[tuple[str, str]]) -> None:
        self._tokens = tokens
        self._pos = 0

    def _peek(self) -> Optional[tuple[str, str]]:
        if self._pos < len(self._tokens):
            return self._tokens[self._pos]
        return None

    def _advance(self) -> tuple[str, str]:
        tok = self._peek()
        if tok is None:
            raise ValueError("Unexpected end of filter expression.")
        self._pos += 1
        return tok

    def _match_kw(self, *keywords: str) -> Optional[str]:
        tok = self._peek()
        if tok is not None and tok[0] == "KW" and tok[1] in keywords:
            self._pos += 1
            return tok[1]
        return None

    def parse(self) -> None:
        self._parse_or()
        trailing = self._peek()
        if trailing is not None:
            raise ValueError(f"Unexpected token in filter: {trailing[1]!r}.")

    def _parse_or(self) -> None:
        self._parse_and()
        while self._match_kw("OR") is not None:
            self._parse_and()

    def _parse_and(self) -> None:
        self._parse_not()
        while self._match_kw("AND") is not None:
            self._parse_not()

    def _parse_not(self) -> None:
        self._match_kw("NOT")
        self._parse_primary()

    def _parse_primary(self) -> None:
        tok = self._peek()
        if tok is None:
            raise ValueError("Unexpected end of filter expression.")
        if tok[0] == "LPAREN":
            self._advance()
            self._parse_or()
            closing_tok = self._advance()
            if closing_tok[0] != "RPAREN":
                raise ValueError(f"Unexpected token in filter: {closing_tok[1]!r}.")
            return
        is_bool_literal = self._parse_value()
        next_tok = self._peek()
        if next_tok is not None and next_tok[0] == "OP":
            self._advance()
            self._parse_value()
            return
        if self._match_kw("IS") is not None:
            self._match_kw("NOT")
            if self._match_kw(*_VECTOR_WHERE_IS_LITERALS) is None:
                raise ValueError("IS must be followed by NULL, TRUE, or FALSE in filter.")
            return
        negated = self._match_kw("NOT") is not None
        if self._match_kw("IN") is not None:
            open_tok = self._advance()
            if open_tok[0] != "LPAREN":
                raise ValueError("IN must be followed by a parenthesized list in filter.")
            self._parse_value()
            while True:
                sep = self._advance()
                if sep[0] == "RPAREN":
                    break
                if sep[0] != "COMMA":
                    raise ValueError("Expected ',' or ')' in IN list.")
                self._parse_value()
            return
        if self._match_kw("LIKE", "ILIKE") is not None:
            pattern = self._advance()
            if pattern[0] != "STRING":
                raise ValueError("LIKE and ILIKE require a string literal pattern in filter.")
            return
        if self._match_kw("BETWEEN") is not None:
            self._parse_value()
            if self._match_kw("AND") is None:
                raise ValueError("BETWEEN must include AND in filter.")
            self._parse_value()
            return
        if negated:
            raise ValueError("NOT must be followed by IN, LIKE, ILIKE, or BETWEEN in filter.")
        if is_bool_literal:
            return
        raise ValueError("Expected comparison or predicate operator in filter.")

    def _parse_value(self) -> bool:
        """Parse an allowlisted column or literal. Return True if it is TRUE or FALSE."""
        kind, value = self._advance()
        if kind in ("IDENT", "STRING", "NUMBER"):
            return False
        if kind == "SIGN":
            num_tok = self._advance()
            if num_tok[0] != "NUMBER":
                raise ValueError("Unary sign must precede a numeric literal in filter.")
            return False
        if kind == "KW":
            if value in _VECTOR_WHERE_BOOL_LITERALS:
                return True
            if value == "NULL":
                return False
        raise ValueError(f"Expected column or literal in filter, got {value!r}.")


def validate_vector_where(where: Optional[str], allowed_columns: frozenset[str]) -> Optional[str]:
    """Validate a LanceDB filter string against an allowlisted SQL predicate grammar."""
    if where is None:
        return None
    if not isinstance(where, str):
        raise ValueError("Filter must be a string.")
    if "\x00" in where:
        raise ValueError("Filter must not contain NUL bytes.")
    if len(where.encode("utf-8")) > MAX_VECTOR_WHERE_LENGTH:
        raise ValueError(f"Filter exceeds maximum length of {MAX_VECTOR_WHERE_LENGTH} bytes.")
    stripped = where.strip()
    if not stripped:
        return None
    normalized_columns = frozenset(col.lower() for col in allowed_columns)
    tokens = _tokenize_vector_where(stripped, normalized_columns)
    _VectorWhereParser(tokens).parse()
    return stripped


def validate_component(component: Optional[str]) -> Optional[str]:
    """Validate a component filter value before SQL-escaping it."""
    if component is None or component == "":
        return None
    if not isinstance(component, str):
        raise ValueError("Component must be a string.")
    if "\x00" in component:
        raise ValueError("Component must not contain NUL bytes.")
    if len(component.encode("utf-8")) > MAX_COMPONENT_LENGTH:
        raise ValueError(f"Component exceeds maximum length of {MAX_COMPONENT_LENGTH} bytes.")
    return component


def validate_vector_select(
    select: Optional[list[str]], allowed_columns: frozenset[str]
) -> Optional[list[str]]:
    """Validate and deduplicate requested vector projection column names."""
    if select is None:
        return None
    if not isinstance(select, list):
        raise ValueError("select must be a list of column names.")
    if not select:
        raise ValueError("select must not be empty when provided.")
    if len(select) > len(allowed_columns) + 1:
        raise ValueError("select specifies too many columns.")
    cleaned: list[str] = []
    seen: set[str] = set()
    for col in select:
        if not isinstance(col, str):
            raise ValueError("select column names must be strings.")
        if col == "vector":
            continue
        if col not in allowed_columns:
            raise ValueError(f"Unsupported select column: {col!r}")
        if col not in seen:
            seen.add(col)
            cleaned.append(col)
    if not cleaned:
        raise ValueError("select must include at least one allowed column.")
    return cleaned


def _format_vector_results(
    results: list[dict], max_response_bytes: Optional[int] = None
) -> list[dict]:
    """Strip embedding vectors and enforce the serialized response byte cap."""
    byte_limit = MAX_SQL_RESPONSE_BYTES if max_response_bytes is None else max_response_bytes
    if byte_limit < 2:
        raise ValueError("max_response_bytes must be at least 2.")
    formatted: list[dict] = []
    total_bytes = 2  # JSON array brackets []
    for row in results:
        columns: list[str] = []
        values: list[object] = []
        for key, value in row.items():
            if key == "vector":
                continue
            columns.append(key)
            values.append(value)
        separator = 1 if formatted else 0
        remaining = byte_limit - total_bytes - separator
        try:
            row_dict, row_bytes = _build_bounded_row(columns, values, remaining)
        except _ResponseTooLargeError:
            raise ValueError(
                f"Vector query output exceeded the maximum of {byte_limit} bytes; "
                "request fewer results with limit or fewer columns with select."
            ) from None
        total_bytes += separator + row_bytes
        formatted.append(row_dict)
    return formatted


# Initialize OpenTelemetry for metrics and tracing
_tracer = None
_meter = None
_request_counter = None
_request_duration = None


def init_telemetry():
    """Initialize OpenTelemetry for metrics and tracing."""
    global _tracer, _meter, _request_counter, _request_duration

    try:
        from opentelemetry import metrics, trace
        from opentelemetry.exporter.otlp.proto.http.metric_exporter import (
            OTLPMetricExporter,
        )
        from opentelemetry.exporter.otlp.proto.http.trace_exporter import (
            OTLPSpanExporter,
        )
        from opentelemetry.sdk.metrics import MeterProvider
        from opentelemetry.sdk.metrics.export import PeriodicExportingMetricReader
        from opentelemetry.sdk.resources import Resource
        from opentelemetry.sdk.trace import TracerProvider
        from opentelemetry.sdk.trace.export import BatchSpanProcessor

        resource = Resource.create(
            {
                "service.name": OTEL_SERVICE_NAME,
                "service.version": "1.0.0",
            }
        )

        # Set up tracing
        trace_exporter = OTLPSpanExporter(endpoint=f"{OTEL_ENDPOINT}/v1/traces")
        tracer_provider = TracerProvider(resource=resource)
        tracer_provider.add_span_processor(BatchSpanProcessor(trace_exporter))
        trace.set_tracer_provider(tracer_provider)
        _tracer = trace.get_tracer(OTEL_SERVICE_NAME)

        # Set up metrics
        metric_exporter = OTLPMetricExporter(endpoint=f"{OTEL_ENDPOINT}/v1/metrics")
        metric_reader = PeriodicExportingMetricReader(metric_exporter, export_interval_millis=60000)
        meter_provider = MeterProvider(resource=resource, metric_readers=[metric_reader])
        metrics.set_meter_provider(meter_provider)
        _meter = metrics.get_meter(OTEL_SERVICE_NAME)

        # Create metrics instruments
        _request_counter = _meter.create_counter(
            name="mcp_requests_total",
            description="Total number of MCP tool requests",
            unit="1",
        )
        _request_duration = _meter.create_histogram(
            name="mcp_request_duration_seconds",
            description="Duration of MCP tool requests in seconds",
            unit="s",
        )

        print(f"OpenTelemetry initialized with endpoint: {OTEL_ENDPOINT}")
    except ImportError as e:
        print(f"OpenTelemetry packages not available: {e}")
    except Exception as e:
        print(f"Failed to initialize OpenTelemetry: {e}")


def record_request(tool_name: str, duration: float, status: str = "success"):
    """Record metrics for a tool request."""
    if _request_counter is not None:
        _request_counter.add(1, {"tool": tool_name, "status": status})
    if _request_duration is not None:
        _request_duration.record(duration, {"tool": tool_name, "status": status})


# Initialize telemetry
init_telemetry()

# Initialize the MCP server
mcp = FastMCP(
    name="CUA Docs & Code",
    instructions="""CUA Documentation and Code Server - provides direct read-only query access to Computer Use Agent (CUA) documentation and versioned source code.

=== AVAILABLE TOOLS ===

Documentation:
- query_docs_db: Execute SQL queries against the documentation SQLite database
- query_docs_vectors: Execute vector similarity searches against the documentation LanceDB

Code:
- query_code_db: Execute SQL queries against the code search SQLite database
- query_code_vectors: Execute vector similarity searches against the code LanceDB

All tools are READ-ONLY. Only SELECT queries are allowed for SQL databases.

=== DOCUMENTATION DATABASE ===

The documentation database contains crawled pages from cua.ai/docs covering:
- CUA SDK: Python library for building computer-use agents
- CUA Bench: Benchmarking framework for evaluating computer-use agents
- Agent Loop: Core execution loop for autonomous agent operation
- Sandboxes: Docker and cloud VM environments for safe agent execution
- Computer interfaces: Screen, mouse, keyboard, and bash interaction APIs

=== CODE DATABASE ===

The code database contains Python, TypeScript, and JavaScript files from indexed git tags.
Enumerate code_files for serving component, version, and language coverage.
Component names identify tag families, not complete standalone product coverage.

=== WORKFLOW EXAMPLES ===

1. Find documentation about a topic:
   - Use query_docs_vectors with a natural language query for semantic search
   - Use query_docs_db with FTS5 MATCH for keyword search

2. Explore code across versions:
   - List components: SELECT component, COUNT(DISTINCT version) FROM code_files GROUP BY component
   - Search code: Use query_code_db with FTS5 on code_files_fts
   - Get file content: SELECT content FROM code_files WHERE component='agent' AND version='0.7.3' AND file_path='...'

3. Semantic code search:
   - Use query_code_vectors with natural language queries like "screenshot capture implementation"

IMPORTANT: Always cite sources - URLs for docs, component@version:path for code.""",
)

# Initialize embedding model - load eagerly to avoid cold start on first search
print("Initializing embedding model...")
model = get_registry().get("sentence-transformers").create(name="all-MiniLM-L6-v2")

# Eagerly initialize database connections at startup to reduce first-request latency
print("Initializing database connections...")

from docs_index import GenerationReader

docs_reader = GenerationReader(DOCS_DB_PATH)

# Code LanceDB
_code_lance_db = None
_code_lance_table = None
code_lance_path = Path(CODE_DB_PATH) / "code_index.lancedb"
if code_lance_path.exists():
    try:
        _code_lance_db = lancedb.connect(code_lance_path)
        _code_lance_table = _code_lance_db.open_table("code")
        print(f"  Code LanceDB loaded from {code_lance_path}")
    except Exception as e:
        print(f"  Warning: Could not load code LanceDB: {e}")


def _get_docs_sqlite_path() -> Path:
    """Resolve the verified active docs generation's SQLite file path."""
    _, _, manifest = docs_reader.get()
    build_id = manifest.get("build_id") if isinstance(manifest, dict) else None
    if not isinstance(build_id, str) or not _BUILD_ID_RE.fullmatch(build_id):
        raise RuntimeError("Invalid active docs generation build id.")
    generations_root = (docs_reader.root / "generations").resolve()
    expected_generation_dir = generations_root / build_id
    generation_dir = expected_generation_dir.resolve()
    if generation_dir != expected_generation_dir or not generation_dir.is_relative_to(
        generations_root
    ):
        raise RuntimeError("Active docs SQLite database is unavailable.")
    db_path = (generation_dir / "docs.sqlite").resolve()
    if (
        not db_path.is_relative_to(generations_root)
        or not db_path.is_relative_to(generation_dir)
        or not db_path.is_file()
    ):
        raise RuntimeError("Active docs SQLite database is unavailable.")
    return db_path


def get_lance_table():
    """Get the vector half of the verified active docs generation."""
    return docs_reader.get()[1]


def get_sqlite_conn() -> sqlite3.Connection:
    """Open a fresh hardened read-only SQLite connection for the active docs generation."""
    return open_readonly_sqlite(_get_docs_sqlite_path())


def get_code_lance_table():
    """Get LanceDB connection for the aggregated code database (eagerly loaded)."""
    if _code_lance_table is None:
        raise RuntimeError(
            "Code LanceDB not found. Ensure code_index.lancedb is present in CODE_DB_PATH."
        )
    return _code_lance_table


def get_code_sqlite_conn() -> sqlite3.Connection:
    """Open a fresh hardened read-only SQLite connection for the aggregated code database."""
    code_root = Path(CODE_DB_PATH).resolve()
    code_path = (code_root / "code_index.sqlite").resolve()
    if not code_path.is_relative_to(code_root) or not code_path.is_file():
        raise RuntimeError(
            "Code SQLite database not found. Ensure code_index.sqlite is present in CODE_DB_PATH."
        )
    return open_readonly_sqlite(code_path)


# Verify code SQLite at startup (queries open fresh hardened connections per call)
code_sqlite_path = Path(CODE_DB_PATH) / "code_index.sqlite"
if code_sqlite_path.exists():
    try:
        with closing(get_code_sqlite_conn()):
            pass
        print(f"  Code SQLite verified at {code_sqlite_path}")
    except Exception as e:
        print(f"  Warning: Could not load code SQLite: {e}")

print("Database initialization complete.")


# =================== DOCUMENTATION QUERY TOOLS (READ-ONLY) ===================


@mcp.tool()
def query_docs_db(sql: str) -> list[dict]:
    """
    Execute a SQL query against the documentation database.
    The database is READ-ONLY.

    Database Schema:

    Table: pages
    - id INTEGER PRIMARY KEY AUTOINCREMENT
    - url TEXT NOT NULL UNIQUE         -- Full URL of the documentation page
    - title TEXT NOT NULL              -- Page title
    - category TEXT NOT NULL           -- URL category (e.g., 'reference', 'tutorials')
    - build_id TEXT NOT NULL           -- Verified paired-generation identifier
    - content TEXT NOT NULL            -- Plain text content (markdown stripped)

    Virtual Table: pages_fts (FTS5 full-text search)
    - content TEXT                     -- Full-text indexed content
    - url TEXT UNINDEXED
    - title TEXT UNINDEXED
    - category TEXT UNINDEXED

    Example queries:

    1. List all pages: SELECT url, title, category FROM pages ORDER BY category, title

    2. Full-text search with snippets:
       SELECT p.url, p.title, snippet(pages_fts, 0, '>>>', '<<<', '...', 64) as snippet
       FROM pages_fts JOIN pages p ON pages_fts.rowid = p.id
       WHERE pages_fts MATCH 'agent loop' ORDER BY rank LIMIT 10

    3. Get page content: SELECT url, title, content FROM pages WHERE url LIKE '%quickstart%'

    Args:
        sql: Read-only SELECT or WITH SQL query to execute (max 8192 bytes, max 1000 rows,
             max 2 MiB serialized output, 5s timeout)

    Returns:
        List of dictionaries, one per row, with column names as keys
    """
    start_time = time.perf_counter()
    status = "success"
    try:
        validated_sql = validate_sql(sql)
        with closing(get_sqlite_conn()) as conn:
            return execute_readonly_sql(conn, validated_sql)
    except Exception:
        status = "error"
        raise
    finally:
        record_request("query_docs_db", time.perf_counter() - start_time, status)


@mcp.tool()
def query_docs_vectors(
    query: str,
    limit: int = 10,
    where: Optional[str] = None,
    select: Optional[list[str]] = None,
) -> list[dict]:
    """
    Execute a vector similarity search against the documentation LanceDB (read-only).

    Schema:
    - text TEXT           -- The document chunk text
    - vector VECTOR       -- Embedding vector (all-MiniLM-L6-v2, 384 dimensions)
    - url TEXT            -- Source URL
    - title TEXT          -- Document title
    - category TEXT       -- URL category (e.g., 'reference', 'tutorials')
    - build_id TEXT       -- Verified paired-generation identifier
    - chunk_index INT     -- Index of chunk within document

    Args:
        query: Natural language query to embed and search for
        limit: Maximum number of results (default: 10, max: 100)
        where: Optional SQL-like filter (e.g., "category = 'reference'")
        select: Optional list of columns to return (default: all except vector)

    Returns:
        List of matching documents with similarity scores (_distance field)
    """
    start_time = time.perf_counter()
    status = "success"
    try:
        validated_query = validate_vector_query(query)
        validated_where = validate_vector_where(where, DOCS_VECTOR_COLUMNS)
        validated_select = validate_vector_select(select, DOCS_VECTOR_COLUMNS)
        if isinstance(limit, bool):
            raise ValueError("limit must be an integer.")
        limit = min(max(1, int(limit)), MAX_VECTOR_LIMIT)
        table = get_lance_table()

        search = table.search(validated_query).limit(limit)

        if validated_where:
            search = search.where(validated_where)
        if validated_select:
            search = search.select(validated_select)

        return _format_vector_results(search.to_list())
    except Exception:
        status = "error"
        raise
    finally:
        record_request("query_docs_vectors", time.perf_counter() - start_time, status)


# =================== CODE QUERY TOOLS (READ-ONLY) ===================


@mcp.tool()
def query_code_db(sql: str) -> list[dict]:
    """
    Execute a SQL query against the code search database.
    The database is READ-ONLY.

    Database Schema:

    Table: code_files
    - id INTEGER PRIMARY KEY AUTOINCREMENT
    - component TEXT NOT NULL          -- Component name (e.g., "agent", "computer")
    - version TEXT NOT NULL            -- Version string (e.g., "0.7.3")
    - file_path TEXT NOT NULL          -- Path to file
    - content TEXT NOT NULL            -- Full source code content
    - language TEXT NOT NULL           -- Programming language
    - UNIQUE(component, version, file_path)

    Virtual Table: code_files_fts (FTS5 full-text search)
    - content TEXT                     -- Full-text indexed content
    - component TEXT UNINDEXED
    - version TEXT UNINDEXED
    - file_path TEXT UNINDEXED

    Example queries:

    1. List components: SELECT component, COUNT(DISTINCT version) as version_count
       FROM code_files GROUP BY component ORDER BY component

    2. List versions: SELECT DISTINCT version FROM code_files
       WHERE component = 'agent' ORDER BY version DESC

    3. Full-text search:
       SELECT f.component, f.version, f.file_path,
              snippet(code_files_fts, 0, '>>>', '<<<', '...', 64) as snippet
       FROM code_files_fts JOIN code_files f ON code_files_fts.rowid = f.id
       WHERE code_files_fts MATCH 'ComputerAgent' ORDER BY rank LIMIT 10

    4. Get file content: SELECT content, language FROM code_files
       WHERE component = 'agent' AND version = '0.7.3' AND file_path = 'agent/core.py'

    Args:
        sql: Read-only SELECT or WITH SQL query to execute (max 8192 bytes, max 1000 rows,
             max 2 MiB serialized output, 5s timeout)

    Returns:
        List of dictionaries, one per row, with column names as keys
    """
    start_time = time.perf_counter()
    status = "success"
    try:
        validated_sql = validate_sql(sql)
        with closing(get_code_sqlite_conn()) as conn:
            return execute_readonly_sql(conn, validated_sql)
    except Exception:
        status = "error"
        raise
    finally:
        record_request("query_code_db", time.perf_counter() - start_time, status)


@mcp.tool()
def query_code_vectors(
    query: str,
    limit: int = 10,
    where: Optional[str] = None,
    select: Optional[list[str]] = None,
    component: Optional[str] = None,
) -> list[dict]:
    """
    Execute a vector similarity search against the code LanceDB (read-only).

    Schema:
    - text TEXT           -- The source code content
    - vector VECTOR       -- Embedding vector (all-MiniLM-L6-v2, 384 dimensions)
    - component TEXT      -- Component name (e.g., "agent", "computer")
    - version TEXT        -- Version string (e.g., "0.7.3")
    - file_path TEXT      -- Path to file within the component
    - language TEXT       -- Programming language

    Args:
        query: Natural language query to embed and search for
        limit: Maximum number of results (default: 10, max: 100)
        where: Optional SQL-like filter (e.g., "version = '0.7.3'")
        select: Optional list of columns to return (default: all except vector)
        component: Optional component to filter by (if not specified, searches all)

    Returns:
        List of matching code files with similarity scores (_distance field)
    """
    start_time = time.perf_counter()
    status = "success"
    try:
        validated_query = validate_vector_query(query)
        validated_where = validate_vector_where(where, CODE_VECTOR_COLUMNS)
        validated_select = validate_vector_select(select, CODE_VECTOR_COLUMNS)
        validated_component = validate_component(component)
        if isinstance(limit, bool):
            raise ValueError("limit must be an integer.")
        limit = min(max(1, int(limit)), MAX_VECTOR_LIMIT)
        table = get_code_lance_table()

        search = table.search(validated_query).limit(limit)

        # Build where clause, escaping single quotes in component and parenthesizing filters
        where_clauses = []
        if validated_component is not None:
            escaped_component = validated_component.replace("'", "''")
            where_clauses.append(f"(component = '{escaped_component}')")
        if validated_where is not None:
            where_clauses.append(f"({validated_where})")

        if where_clauses:
            search = search.where(" AND ".join(where_clauses))
        if validated_select:
            search = search.select(validated_select)

        return _format_vector_results(search.to_list())
    except Exception:
        status = "error"
        raise
    finally:
        record_request("query_code_vectors", time.perf_counter() - start_time, status)


@mcp.custom_route("/health", methods=["GET"])
async def health(_request) -> PlainTextResponse:
    """Liveness probe used by the container health check."""
    return PlainTextResponse("ok")


def create_app(
    allowed_origins: Optional[list[str] | tuple[str, ...]] = None,
    transport: str = "streamable-http",
):
    """Create the ASGI app with explicit non-credentialed CORS and Origin validation."""
    if allowed_origins is None:
        origins = tuple(CORS_ALLOWED_ORIGINS)
    else:
        normalized: list[str] = []
        seen: set[str] = set()
        for entry in allowed_origins:
            origin = _normalize_origin(entry)
            if origin not in seen:
                seen.add(origin)
                normalized.append(origin)
        origins = tuple(normalized)

    return mcp.http_app(
        transport=transport,
        middleware=[
            Middleware(_OriginValidationMiddleware, allowed_origins=origins),
            Middleware(
                CORSMiddleware,
                allow_origins=list(origins),
                allow_credentials=False,
                allow_methods=list(CORS_ALLOW_METHODS),
                allow_headers=list(CORS_ALLOW_HEADERS),
                expose_headers=list(CORS_EXPOSE_HEADERS),
            ),
        ],
    )


# Create the ASGI app
app = create_app()

if __name__ == "__main__":
    import uvicorn

    port = int(os.environ.get("PORT", "8000"))
    host = os.environ.get("HOST", "0.0.0.0")

    print(f"Starting MCP server on {host}:{port}")
    uvicorn.run(app, host=host, port=port)
