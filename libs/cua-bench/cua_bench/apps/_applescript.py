"""AppleScript for the macOS app getters: quoting, running and reading results."""

from __future__ import annotations

import re
import shlex
from typing import Any

_TOKEN = re.compile(r'\s*([{},]|"(?:[^"\\]|\\.)*"|[^{},"]+)', re.DOTALL)
_WORDS = {"true": True, "false": False, "missing value": None}
_ESCAPES = {"n": "\n", "r": "\r", "t": "\t"}


def text(value: str) -> str:
    """``value`` as an AppleScript string literal."""
    if "\x00" in value:
        raise ValueError(f"not usable as an AppleScript string: {value!r}")
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\r", "\\r")
        .replace("\n", "\\n")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


async def run(session: Any, script: str) -> dict:
    """Run ``script``. ``-ss`` prints the result as source, so it can be parsed."""
    return await session.run_command(f"osascript -ss -e {shlex.quote(script)}", check=False)


async def succeeds(session: Any, script: str) -> bool:
    """Whether ``script`` ran without an error."""
    result = await run(session, script)
    # ``return_code`` is always 0 in non-strict sessions; ``exit_code`` is real.
    return result.get("exit_code", result.get("return_code", 1)) == 0


async def fetch(session: Any, script: str) -> Any:
    """The value ``script`` returns, or None if it failed or returned nothing."""
    return parse((await run(session, script)).get("stdout", ""))


async def fetch_records(session: Any, script: str, keys: tuple[str, ...]) -> list[dict]:
    """The list of rows ``script`` returns, as dicts with ``keys``.

    Scripts return lists, not records: osascript prints the property names of an
    app as raw codes outside that app's ``tell`` block.
    """
    return [dict(zip(keys, row, strict=True)) for row in await fetch(session, script) or []]


def parse(output: str) -> Any:
    """Parse ``osascript -ss`` output: lists, strings, booleans, other words."""
    tokens = [match.group(1) for match in _TOKEN.finditer(output.strip())]
    if not tokens:
        return None
    value, end = _value(tokens, 0)
    if end != len(tokens):
        raise ValueError(f"unexpected osascript output: {output[:200]!r}")
    return value


def _value(tokens: list[str], i: int) -> tuple[Any, int]:
    if i >= len(tokens) or tokens[i] in ("}", ","):
        raise ValueError("unexpected osascript output: value missing")
    token = tokens[i]
    if token.startswith('"'):
        return re.sub(r"\\(.)", lambda m: _ESCAPES.get(m[1], m[1]), token[1:-1], flags=re.S), i + 1
    if token != "{":
        word = token.strip()
        return _WORDS.get(word, word), i + 1
    items: list[Any] = []
    i += 1
    while i < len(tokens) and tokens[i] != "}":
        item, i = _value(tokens, i)
        items.append(item)
        if i < len(tokens) and tokens[i] == ",":
            i += 1
    if i >= len(tokens):
        raise ValueError("unexpected osascript output: unclosed list")
    return items, i + 1
