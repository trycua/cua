#!/usr/bin/env python3
"""What the SwiftUI app's compiled Rust slice is a function of.

`.github/actions/spaces-rust-slice` keys the compiled library (libcua_spaces_ffi
and the cua-spaces-cli binary) by a hash of its inputs. A restored library is
only correct if that hash covers every file the compiler and the build scripts
read. `libs/cua` is hashed whole, so the question is which files *outside* it
(or inside it, but left out of the hash on purpose) the build reads. This
script answers it from the code instead of from a list someone has to keep:

  closure   the workspace crates `cua-spaces-ffi` and `cua-spaces-cli` depend on
            (normal and build dependencies, read from the Cargo.toml files;
            dev-dependencies are not built)
  reads     in those crates' `src/` and `build.rs`: `include_str!`,
            `include_bytes!`, `include!` and `include_dir!` with a literal or
            `concat!(env!("CARGO_MANIFEST_DIR"), ...)` path, `#[path = "..."]`,
            and every `"../..."` literal in a build script (they copy files
            from elsewhere in the repository into OUT_DIR). Code under
            `#[cfg(test)]`, `#[cfg(all(test, ...))]` (any `cfg` predicate that
            is guaranteed false without `test`), `#[test]`, and out-of-line
            modules declared only under such `cfg` attributes are not part of
            the library and are skipped. Anything it cannot classify counts as
            a read.
  key       sha256 of the `git ls-files -s` listing of libs/cua (minus the
            language packages, integration tests and Markdown)
            plus the reads that fall outside that, plus the cargo configuration
            files Cargo merges into a build under libs/cua.

Usage:
  spaces_rust_slice_inputs.py key              print the hash (the action's key)
  spaces_rust_slice_inputs.py inputs           print the extra input paths
  spaces_rust_slice_inputs.py closure          print the crates in the closure
  spaces_rust_slice_inputs.py verify DIR       DIR is a finished build's target
                                               directory (target/<triple>): fail
                                               if the compiler or a build script
                                               read a tracked file the key misses

`verify` is the ground truth: it reads the dep-info files rustc wrote and the
`rerun-if-changed` lines of the build scripts, so a read this scanner cannot
see (a new macro, a proc macro that opens a file) still fails the producer.
"""

from __future__ import annotations

import hashlib
import os
import re
import subprocess
import sys
from pathlib import Path

try:  # Python 3.11+
    import tomllib as _toml

    def _load_toml(path: Path) -> dict:
        with open(path, "rb") as handle:
            return _toml.load(handle)

except ModuleNotFoundError:  # pragma: no cover - depends on the interpreter
    try:
        import toml as _toml_pkg

        def _load_toml(path: Path) -> dict:
            return _toml_pkg.load(str(path))

    except ModuleNotFoundError:
        _load_toml = None  # type: ignore[assignment]

ROOTS = ("cua-spaces-ffi", "cua-spaces-cli")
WORKSPACE = "libs/cua"
# What the hash leaves out of libs/cua: the Kotlin, Python and TypeScript
# packages and Markdown (see `_covered_by_base`). Anything the build reads from
# there is added back through `extra_inputs` (libs/cua/skills is, by the
# cua-agent-setup build script, which embeds its Markdown).
HASHED_OUT = ("kotlin", "python", "typescript")
# Cargo reads `.cargo/config.toml` from the working directory (libs/cua) up to
# the root: rustflags and [env] of the build. The one inside libs/cua is
# already hashed with the tree.
CARGO_CONFIG_DIRS = (".cargo", "libs/.cargo")
KEY_VERSION = "v1"


# ----------------------------------------------------------------------------
# Repository helpers


def repo_root() -> Path:
    out = subprocess.run(
        ["git", "rev-parse", "--show-toplevel"], capture_output=True, text=True, check=True
    )
    return Path(out.stdout.strip()).resolve()


def _rel(root: Path, path: Path) -> str:
    return os.path.relpath(os.path.normpath(path), root).replace(os.sep, "/")


# ----------------------------------------------------------------------------
# The workspace closure


def _workspace_members(root: Path) -> dict[str, Path]:
    """Crate name -> directory, for every Cargo.toml under libs/cua."""
    found: dict[str, Path] = {}
    base = root / WORKSPACE
    for dirpath, dirnames, filenames in os.walk(base):
        dirnames[:] = [d for d in dirnames if d not in ("target", "node_modules", ".git")]
        if "Cargo.toml" in filenames and Path(dirpath) != base:
            manifest = Path(dirpath) / "Cargo.toml"
            if _load_toml is None:
                match = re.search(r'(?m)^name\s*=\s*"([^"]+)"', manifest.read_text())
                name = match.group(1) if match else Path(dirpath).name
            else:
                name = _load_toml(manifest).get("package", {}).get("name", Path(dirpath).name)
            found[name] = Path(dirpath)
    return found


def _dependency_names(manifest: dict) -> list[tuple[str, dict]]:
    """(key, spec) of every normal and build dependency, target tables included."""
    tables = []
    for kind in ("dependencies", "build-dependencies"):
        tables.append(manifest.get(kind, {}))
        for target in manifest.get("target", {}).values():
            tables.append(target.get(kind, {}))
    out = []
    for table in tables:
        for key, spec in table.items():
            out.append((key, spec if isinstance(spec, dict) else {}))
    return out


def closure(root: Path) -> dict[str, Path]:
    """The workspace crates the slice's two packages build (name -> directory).

    Without a TOML parser (an old interpreter) every crate counts: a larger
    closure only makes the key stricter."""
    members = _workspace_members(root)
    if _load_toml is None:
        return members
    workspace = _load_toml(root / WORKSPACE / "Cargo.toml")
    shared = workspace.get("workspace", {}).get("dependencies", {})
    by_dir = {path.resolve(): name for name, path in members.items()}
    seen: dict[str, Path] = {}
    stack = [name for name in ROOTS if name in members]
    while stack:
        name = stack.pop()
        if name in seen:
            continue
        crate_dir = members[name]
        seen[name] = crate_dir
        manifest = _load_toml(crate_dir / "Cargo.toml")
        for key, spec in _dependency_names(manifest):
            real = spec.get("package", key)
            path = spec.get("path")
            if spec.get("workspace"):
                shared_spec = shared.get(key, {})
                shared_spec = shared_spec if isinstance(shared_spec, dict) else {}
                real = shared_spec.get("package", real)
                path = shared_spec.get("path")
                base = root / WORKSPACE
            else:
                base = crate_dir
            if path:
                target = (base / path).resolve()
                real = by_dir.get(target, real)
            if real in members:
                stack.append(real)
    return seen


# ----------------------------------------------------------------------------
# Rust source scanning


def _mask(src: str) -> str:
    """`src` with comments and the inside of string and char literals blanked
    (same length, newlines kept), so braces and attributes can be found safely."""
    out = list(src)
    n = len(src)
    i = 0

    def blank(a: int, b: int) -> None:
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        two = src[i : i + 2]
        c = src[i]
        if two == "//":
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif two == "/*":
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth += 1
                    j += 2
                elif src.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif c in "rb" and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")) and re.match(
            r'(?:br|r)(#*)"', src[i : i + 40]
        ):
            m = re.match(r'(?:br|r)(#*)"', src[i : i + 40])
            assert m
            end = '"' + m.group(1)
            start = i + m.end()
            j = src.find(end, start)
            j = n if j < 0 else j + len(end)
            blank(start, j - len(end))
            i = j
        elif c == '"':
            j = i + 1
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i + 1, j)
            i = j + 1
        elif c == "'":
            m = re.match(r"'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'", src[i : i + 14])
            if m:
                blank(i + 1, i + m.end() - 1)
                i += m.end()
            else:
                i += 1  # a lifetime
        else:
            i += 1
    return "".join(out)


_IDENT = re.compile(r"(?:r#)?[A-Za-z_][A-Za-z0-9_]*")
_TOKIO_TEST = re.compile(r"tokio\s*::\s*test\b.*", re.S)
_CFG_CALL = re.compile(r"cfg\s*\((.*)\)", re.S)
_CFG_ATTR_CALL = re.compile(r"cfg_attr\s*\((.*)\)", re.S)
_PATH_EQ = re.compile(r"path\s*=\s*(?=\")")
_CFG_ATTR_PATH_EQ = re.compile(r"(?:^|[,(])\s*path\s*=\s*(?=\")")
_MOD_HEAD = re.compile(
    r"(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+(r#[A-Za-z_][A-Za-z0-9_]*|[A-Za-z_][A-Za-z0-9_]*)\s*([;{])"
)
_STRUCT_TOK = re.compile(r"#|\{|\}|(?<![A-Za-z0-9_])(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+")
_MAY_SCAN = re.compile(
    r"\bmod(?:\s+|/\*[^*]*\*+(?:[^/*][^*]*\*+)*/)+(?:r#)?[A-Za-z_]\w*(?:\s+|/\*[^*]*\*+(?:[^/*][^*]*\*+)*/)*;|#\s*!\s*\[\s*cfg\b"
)


def _cfg_is_false_without_test(expr: str) -> bool:
    """True only when a masked `cfg(...)` predicate must be false when `test` is unset."""
    n = len(expr)
    pos = 0
    valid = True

    def skip_ws() -> None:
        nonlocal pos
        while pos < n and expr[pos].isspace():
            pos += 1

    def skip_literal() -> None:
        nonlocal pos, valid
        skip_ws()
        raw = re.match(r'(?:br|cr|r)(#*)"', expr[pos:])
        if raw:
            pos += raw.end()
            end = '"' + raw.group(1)
            j = expr.find(end, pos)
            if j < 0:
                valid = False
                pos = n
            else:
                pos = j + len(end)
            return
        if pos + 1 < n and expr[pos] in "bc" and expr[pos + 1] == '"':
            pos += 1
        if pos < n and expr[pos] == '"':
            j = expr.find('"', pos + 1)
            if j < 0:
                valid = False
                pos = n
            else:
                pos = j + 1
            return
        ident = _IDENT.match(expr, pos)
        if ident:
            pos = ident.end()
            return
        valid = False

    def skip_parens() -> None:
        nonlocal pos, valid
        depth = 0
        while pos < n:
            ch = expr[pos]
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                pos += 1
                if depth == 0:
                    return
                continue
            pos += 1
        valid = False

    def parse() -> bool | None:
        nonlocal pos, valid
        skip_ws()
        m = _IDENT.match(expr, pos)
        if not m:
            valid = False
            return None
        ident = m.group(0)
        pos = m.end()
        skip_ws()
        if pos < n and expr[pos] == "=":
            pos += 1
            skip_literal()
            return None
        if pos < n and expr[pos] == "(":
            if ident not in ("all", "any", "not"):
                skip_parens()
                return None
            pos += 1
            args: list[bool | None] = []
            while True:
                skip_ws()
                if pos >= n:
                    valid = False
                    return None
                if expr[pos] == ")":
                    pos += 1
                    break
                args.append(parse())
                if not valid:
                    return None
                skip_ws()
                if pos < n and expr[pos] == ",":
                    pos += 1
                    continue
                if pos < n and expr[pos] == ")":
                    pos += 1
                    break
                valid = False
                return None
            if ident == "not":
                if len(args) != 1:
                    valid = False
                    return None
                return None if args[0] is None else not args[0]
            if ident == "all":
                if any(a is False for a in args):
                    return False
                if all(a is True for a in args):
                    return True
                return None
            # Empty `any()` is conservatively treated as unknown rather than test-only.
            if not args:
                return None
            if any(a is True for a in args):
                return True
            if all(a is False for a in args):
                return False
            return None
        return False if ident == "test" else None

    result = parse()
    skip_ws()
    return valid and pos == n and result is False


def _is_inner_test_attr(body: str) -> bool:
    m = _CFG_CALL.fullmatch(body.strip())
    return bool(m and _cfg_is_false_without_test(m.group(1)))


def _is_test_attr(body: str) -> bool:
    stripped = body.strip()
    if stripped == "test" or _TOKIO_TEST.fullmatch(stripped):
        return True
    m = _CFG_CALL.fullmatch(stripped)
    return bool(m and _cfg_is_false_without_test(m.group(1)))


def _parse_attr(masked: str, start: int) -> tuple[bool, int, int, int] | None:
    """Parse `#` [ `!` ] `[` ... `]` at `start` into `(is_inner, body_start, body_end, end)`."""
    if start > 0 and masked[start - 1] in '"#':
        return None
    n = len(masked)
    i = start + 1
    while i < n and masked[i].isspace():
        i += 1
    is_inner = False
    if i < n and masked[i] == "!":
        is_inner = True
        i += 1
        while i < n and masked[i].isspace():
            i += 1
    if i >= n or masked[i] != "[":
        return None
    body_start = i + 1
    depth = 0
    while i < n:
        ch = masked[i]
        if ch == "[":
            depth += 1
        elif ch == "]":
            depth -= 1
            if depth == 0:
                return (is_inner, body_start, i, i + 1)
        i += 1
    return None


def _find_item_end(masked: str, start: int) -> int | None:
    """End offset of the Rust item starting at `start` (at `;` or matching `{...}`)."""
    n = len(masked)
    paren = 0
    j = start
    while j < n:
        ch = masked[j]
        if ch in "([":
            paren += 1
        elif ch in ")]":
            paren -= 1
            if paren < 0:
                return None
        elif ch == "}" and paren == 0:
            return None
        elif ch == ";" and paren == 0:
            return j + 1
        elif ch == "{" and paren == 0:
            depth = 0
            while j < n:
                depth += masked[j] == "{"
                depth -= masked[j] == "}"
                j += 1
                if depth == 0:
                    return j
            return None
        j += 1
    return None


def _quote_at(src: str, masked: str, pos: int) -> str | None:
    """Unmasked contents of the string literal whose opening quote is at `pos`."""
    if pos >= len(masked) or masked[pos] != '"':
        return None
    end = masked.find('"', pos + 1)
    return None if end < 0 else src[pos + 1 : end]


def _scan_file(
    src: str, masked: str
) -> tuple[
    list[tuple[int, int]],
    bool,
    list[tuple[tuple[tuple[str, str | None], ...] | None, str, str | None, list[str], bool]],
]:
    """Return `(test_spans, file_is_test_only, mod_decls)` for one masked Rust file.

    Each `mod_decls` entry is `(inline_chain, mod_name, path_attr, cfg_attr_paths, is_test_gated)`
    for an out-of-line `mod <name>;`. `inline_chain` is `None` inside non-module blocks.
    """
    n = len(masked)
    spans: list[tuple[int, int]] = []
    scope_stack: list[tuple[str, str | None] | None] = []
    mod_decls: list[
        tuple[tuple[tuple[str, str | None], ...] | None, str, str | None, list[str], bool]
    ] = []
    i = 0
    while i < n:
        m = _STRUCT_TOK.search(masked, i)
        if not m:
            break
        tok = m.group(0)
        if tok == "{":
            scope_stack.append(None)
            i = m.end()
            continue
        if tok == "}":
            if scope_stack:
                scope_stack.pop()
            i = m.end()
            continue
        if tok == "#":
            parsed = _parse_attr(masked, m.start())
            if parsed is None:
                i = m.end()
                continue
            is_inner, b_start, b_end, a_end = parsed
            if is_inner:
                if not scope_stack and _is_inner_test_attr(masked[b_start:b_end]):
                    return ([(0, len(src))], True, [])
                i = a_end
                continue
            group_start = m.start()
            attrs = [(b_start, b_end)]
            cur = a_end
            while True:
                while cur < n and masked[cur].isspace():
                    cur += 1
                if cur < n and masked[cur] == "#":
                    nxt = _parse_attr(masked, cur)
                    if nxt is not None and not nxt[0]:
                        attrs.append((nxt[1], nxt[2]))
                        cur = nxt[3]
                        continue
                break
            group_is_test = any(_is_test_attr(masked[bs:be]) for bs, be in attrs)
            if group_is_test:
                item_end = _find_item_end(masked, cur)
                if item_end is not None:
                    spans.append((group_start, item_end))
            mm = _MOD_HEAD.match(masked, cur)
            if mm:
                path_vals: list[str] = []
                cfg_attr_paths: list[str] = []
                for bs, be in attrs:
                    body = masked[bs:be]
                    stripped = body.lstrip()
                    lead = len(body) - len(stripped)
                    pm = _PATH_EQ.match(stripped)
                    if pm:
                        lit = _quote_at(src, masked, bs + lead + pm.end())
                        if lit is not None:
                            path_vals.append(lit)
                    if _CFG_ATTR_CALL.fullmatch(body.strip()):
                        inner_off = body.index("(") + 1
                        inner_end = body.rindex(")")
                        inner = body[inner_off:inner_end]
                        for cp in _CFG_ATTR_PATH_EQ.finditer(inner):
                            lit = _quote_at(src, masked, bs + inner_off + cp.end())
                            if lit is not None:
                                cfg_attr_paths.append(lit)
                path_attr = path_vals[0] if len(path_vals) == 1 and not cfg_attr_paths else None
                if len(path_vals) > 1 or cfg_attr_paths:
                    cfg_attr_paths = path_vals + cfg_attr_paths
                raw_name = mm.group(1)
                mod_name = raw_name[2:] if raw_name.startswith("r#") else raw_name
                gated = group_is_test or _in_spans(group_start, spans)
                in_non_mod = any(s is None for s in scope_stack)
                if mm.group(2) == ";":
                    chain: tuple[tuple[str, str | None], ...] | None = (
                        None if in_non_mod else tuple(s for s in scope_stack if s is not None)
                    )
                    mod_decls.append((chain, mod_name, path_attr, cfg_attr_paths, gated))
                elif in_non_mod or len(path_vals) > 1 or cfg_attr_paths:
                    scope_stack.append(None)
                else:
                    scope_stack.append((mod_name, path_attr))
                i = mm.end()
                continue
            i = cur
            continue
        # Bare `mod` / `pub mod` without preceding outer attributes.
        if m.start() >= 2 and masked[m.start() - 2 : m.start()] == "r#":
            i = m.end()
            continue
        mm = _MOD_HEAD.match(masked, m.start())
        if not mm:
            i = m.end()
            continue
        raw_name = mm.group(1)
        mod_name = raw_name[2:] if raw_name.startswith("r#") else raw_name
        gated = _in_spans(m.start(), spans)
        in_non_mod = any(s is None for s in scope_stack)
        if mm.group(2) == ";":
            chain = None if in_non_mod else tuple(s for s in scope_stack if s is not None)
            mod_decls.append((chain, mod_name, None, [], gated))
        else:
            scope_stack.append(None if in_non_mod else (mod_name, None))
        i = mm.end()
    return (spans, False, mod_decls)


def test_spans(src: str, masked: str | None = None) -> list[tuple[int, int]]:
    """Character ranges of items that only exist under `cfg(test)`."""
    masked = _mask(src) if masked is None else masked
    return _scan_file(src, masked)[0]


_MAY_READ = re.compile(r"\binclude(?:_str|_bytes|_dir)?!|#\s*\[\s*path\b")
_INCLUDE_CALL = re.compile(r"\b(?:include_str|include_bytes|include|include_dir)!\s*\(")
_INCLUDE_ARG = re.compile(
    r"\s*(concat!\s*\([^()]*(?:\([^()]*\)[^()]*)*\)|\"[^\"]*\")\s*\)",
    re.S,
)
_PATH_ATTR = re.compile(r"#\s*\[\s*path\s*=\s*(?=\")")


def _string_literals(src: str, masked: str) -> list[tuple[int, str]]:
    """(offset of the opening quote, text) of every string literal. The mask
    keeps the quote characters, so they pair up in order."""
    quotes = [i for i, ch in enumerate(masked) if ch == '"']
    return [(a, src[a + 1 : b]) for a, b in zip(quotes[::2], quotes[1::2])]


def _in_spans(pos: int, spans: list[tuple[int, int]]) -> bool:
    return any(a <= pos < b for a, b in spans)


def _resolve_concat(arg: str, crate_dir: Path, file_dir: Path) -> str | None:
    """The path a `concat!` names. A macro metavariable (`$p`) in it makes the
    literal before it a prefix, so the read is that whole directory."""
    parts = []
    for literal, env, var in re.findall(
        r'"([^"]*)"|(env!\s*\(\s*"[A-Z_]+"\s*\))|(\$[A-Za-z_]\w*)', arg
    ):
        if var:
            prefix = "".join(parts)
            parts = [prefix if prefix.endswith("/") else os.path.dirname(prefix) or "."]
            break
        if env:
            if "CARGO_MANIFEST_DIR" not in env:
                return None  # OUT_DIR and the like: not a source file
            parts.append(str(crate_dir))
        else:
            parts.append(literal)
    # Without CARGO_MANIFEST_DIR the path is relative to the including file.
    return os.path.join(file_dir, "".join(parts))


def _crate_roots(crate_dir: Path) -> set[Path]:
    """Files Cargo treats as library or binary crate roots (never test-only modules)."""
    roots = {
        Path(os.path.normpath(crate_dir / "src/lib.rs")),
        Path(os.path.normpath(crate_dir / "src/main.rs")),
    }
    bin_dir = crate_dir / "src/bin"
    if bin_dir.is_dir():
        for entry in bin_dir.iterdir():
            if entry.is_file() and entry.suffix == ".rs":
                roots.add(Path(os.path.normpath(entry)))
            elif entry.is_dir() and (entry / "main.rs").is_file():
                roots.add(Path(os.path.normpath(entry / "main.rs")))
    manifest_path = crate_dir / "Cargo.toml"
    if manifest_path.is_file():
        if _load_toml is not None:
            manifest = _load_toml(manifest_path)
            lib = manifest.get("lib")
            if isinstance(lib, dict) and isinstance(lib.get("path"), str):
                roots.add(Path(os.path.normpath(crate_dir / lib["path"])))
            for entry in manifest.get("bin", []):
                if isinstance(entry, dict) and isinstance(entry.get("path"), str):
                    roots.add(Path(os.path.normpath(crate_dir / entry["path"])))
        else:
            in_target = False
            for line in manifest_path.read_text(errors="replace").splitlines():
                stripped = line.strip()
                if stripped.startswith("["):
                    in_target = stripped in ("[lib]", "[[bin]]")
                elif in_target:
                    m = re.match(r'^path\s*=\s*"([^"]+)"', stripped)
                    if m:
                        roots.add(Path(os.path.normpath(crate_dir / m.group(1))))
    return roots


def _resolve_mod_targets(
    path: Path,
    is_root: bool,
    loaded_via_path: bool,
    chain: tuple[tuple[str, str | None], ...],
    mod_name: str,
    path_attr: str | None,
    src_file_set: set[Path],
    *,
    strict: bool,
) -> list[tuple[Path, bool]]:
    """Existing `.rs` files under `src/` that an out-of-line `mod` declaration can name."""
    file_dir = path.parent
    top_sub_base = file_dir if (is_root or path.name == "mod.rs" or loaded_via_path) else file_dir / path.stem
    if not chain:
        path_base = file_dir
        sub_base = top_sub_base
    else:
        cur_path_base = file_dir
        cur_sub_base = top_sub_base
        for inline_name, inline_path in chain:
            nxt = cur_path_base / inline_path if inline_path is not None else cur_sub_base / inline_name
            cur_path_base = nxt
            cur_sub_base = nxt
        path_base = cur_path_base
        sub_base = cur_sub_base
    if path_attr is not None:
        cands = [(Path(os.path.normpath(path_base / path_attr)), True)]
    else:
        cands = [
            (Path(os.path.normpath(sub_base / f"{mod_name}.rs")), False),
            (Path(os.path.normpath(sub_base / mod_name / "mod.rs")), False),
        ]
        if not strict and sub_base != file_dir:
            cands.extend(
                [
                    (Path(os.path.normpath(file_dir / f"{mod_name}.rs")), False),
                    (Path(os.path.normpath(file_dir / mod_name / "mod.rs")), False),
                ]
            )
    return [(p, via) for p, via in cands if p in src_file_set]


def _extract_file_reads(
    crate_dir: Path, path: Path, src: str, masked: str, spans: list[tuple[int, int]], is_build_rs: bool
) -> tuple[set[Path], set[Path]]:
    """Return `(reads, include_targets)` outside `spans` for one Rust source file."""
    reads: set[Path] = set()
    include_targets: set[Path] = set()
    for call in _INCLUDE_CALL.finditer(masked):
        if _in_spans(call.start(), spans):
            continue
        arg = _INCLUDE_ARG.match(src, call.end())
        if not arg:
            continue
        text = arg.group(1)
        if text.startswith("concat"):
            resolved = _resolve_concat(text, crate_dir, path.parent)
            if resolved is None:
                continue
            target = Path(os.path.normpath(resolved))
        else:
            target = Path(os.path.normpath(path.parent / text.strip('"')))
        reads.add(target)
        if masked[call.start() : call.end()].startswith("include!"):
            include_targets.add(target)
    for attr in _PATH_ATTR.finditer(masked):
        if _in_spans(attr.start(), spans):
            continue
        literal = _quote_at(src, masked, attr.end())
        if literal:
            reads.add(Path(os.path.normpath(path.parent / literal)))
    if is_build_rs:
        # A build script runs with the crate directory as its working
        # directory and joins "../..." literals onto CARGO_MANIFEST_DIR.
        for offset, literal in _string_literals(src, masked):
            if literal.startswith("../") and not _in_spans(offset, spans):
                reads.add(Path(os.path.normpath(crate_dir / literal)))
    return reads, include_targets


def _test_only_modules(
    crate_dir: Path,
    src_file_set: set[Path],
    scanned: dict[
        Path,
        tuple[
            bool,
            list[tuple[tuple[tuple[str, str | None], ...] | None, str, str | None, list[str], bool]],
            set[Path],
        ],
    ],
    roots: set[Path] | None = None,
) -> set[Path]:
    """`src/` files declared strictly under test-only `cfg` attributes (and never live).

    Unreferenced files (for example macro-generated modules) and crate roots stay live.
    """
    roots = _crate_roots(crate_dir) if roots is None else roots
    inner_test = {p for p, (file_test, _, _) in scanned.items() if file_test}
    test_only = set(inner_test - roots)
    via_path: set[Path] = set()
    for _ in range(len(src_file_set) + 2):
        declared_test: set[Path] = set()
        declared_live: set[Path] = set()
        next_via_path: set[Path] = set()
        for path, (file_test, mod_decls, include_targets) in scanned.items():
            file_is_test = file_test or path in test_only
            if not file_is_test:
                declared_live.update(t for t in include_targets if t in src_file_set)
            is_root = path in roots
            loaded_via_path = path in via_path
            for chain, mod_name, path_attr, cfg_attr_paths, gated in mod_decls:
                edge_is_test = file_is_test or gated
                if chain is None:
                    # Inside a function, impl or macro: never exclude; keep plausible live refs.
                    if not edge_is_test:
                        for base in (path.parent, path.parent / path.stem):
                            names = list(cfg_attr_paths)
                            if path_attr is not None:
                                names.append(path_attr)
                            else:
                                names.extend((f"{mod_name}.rs", f"{mod_name}/mod.rs"))
                            for name in names:
                                cand = Path(os.path.normpath(base / name))
                                if cand in src_file_set:
                                    declared_live.add(cand)
                    continue
                if not edge_is_test:
                    for rel in cfg_attr_paths:
                        for cand, _ in _resolve_mod_targets(
                            path, is_root, loaded_via_path, chain, mod_name, rel, src_file_set, strict=False
                        ):
                            declared_live.add(cand)
                targets = _resolve_mod_targets(
                    path,
                    is_root,
                    loaded_via_path,
                    chain,
                    mod_name,
                    path_attr,
                    src_file_set,
                    strict=edge_is_test,
                )
                for cand, used_path in targets:
                    if used_path:
                        next_via_path.add(cand)
                    if edge_is_test:
                        # Ambiguous `cfg_attr(..., path = ...)` edges are never used to exclude.
                        if not cfg_attr_paths:
                            declared_test.add(cand)
                    else:
                        declared_live.add(cand)
        next_test_only = (inner_test | declared_test) - declared_live - roots
        if next_test_only == test_only and next_via_path == via_path:
            return test_only
        test_only = next_test_only
        via_path = next_via_path
    # Conservative fallback if cyclic `#[path]` declarations prevent convergence.
    return inner_test - roots


def source_reads(crate_dir: Path) -> set[Path]:
    """Every file or directory the crate's non-test code reads at build time."""
    reads: set[Path] = set()
    src_files: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(crate_dir / "src"):
        dirnames[:] = [d for d in dirnames if d != "target"]
        src_files += [Path(os.path.normpath(Path(dirpath) / f)) for f in filenames if f.endswith(".rs")]
    src_file_set = set(src_files)

    texts: dict[Path, str] = {}
    may_read_files: list[Path] = []
    other_scan_files: list[Path] = []
    for path in src_files:
        src = path.read_text(errors="replace")
        # The lexer is slow in Python: only files that can read something or declare a submodule.
        if _MAY_READ.search(src):
            may_read_files.append(path)
            texts[path] = src
        elif _MAY_SCAN.search(src):
            other_scan_files.append(path)
            texts[path] = src

    if may_read_files:
        per_file_reads: dict[Path, set[Path]] = {}
        scanned: dict[
            Path,
            tuple[
                bool,
                list[tuple[tuple[tuple[str, str | None], ...] | None, str, str | None, list[str], bool]],
                set[Path],
            ],
        ] = {}
        for path in may_read_files:
            src = texts[path]
            masked = _mask(src)
            spans, file_test, mod_decls = _scan_file(src, masked)
            file_reads, include_targets = _extract_file_reads(crate_dir, path, src, masked, spans, False)
            per_file_reads[path] = file_reads
            if file_test or mod_decls or include_targets:
                scanned[path] = (file_test, mod_decls, include_targets)
        roots = _crate_roots(crate_dir)
        test_only: set[Path] = set()
        if any(file_reads and path not in roots for path, file_reads in per_file_reads.items()):
            for path in other_scan_files:
                src = texts[path]
                masked = _mask(src)
                _, file_test, mod_decls = _scan_file(src, masked)
                if file_test or mod_decls:
                    scanned[path] = (file_test, mod_decls, set())
            test_only = _test_only_modules(crate_dir, src_file_set, scanned, roots)
        for path, file_reads in per_file_reads.items():
            if path not in test_only:
                reads.update(file_reads)

    build_rs = crate_dir / "build.rs"
    if build_rs.exists():
        src = build_rs.read_text(errors="replace")
        masked = _mask(src)
        spans = _scan_file(src, masked)[0]
        reads.update(_extract_file_reads(crate_dir, build_rs, src, masked, spans, True)[0])
    return reads


# ----------------------------------------------------------------------------
# The key


def _git_ls_files(root: Path, specs: list[str], stage: bool = True) -> list[str]:
    out = subprocess.run(
        ["git", "-c", "core.quotepath=off", "ls-files", *(["-s"] if stage else []), "-z", "--", *specs],
        cwd=root,
        capture_output=True,
        text=True,
        check=True,
    )
    return [e for e in out.stdout.split("\0") if e]


def _is_git_internal(rel: str) -> bool:
    return rel == ".git" or rel.startswith(".git/") or "/.git/" in rel


def _covered_by_base(rel: str) -> bool:
    """Is a tracked path inside the hashed part of libs/cua?

    Decided here, not with `:(exclude)` pathspecs: git's `:(exclude,glob)**/*.md`
    did not exclude libs/cua's Markdown, so the earlier key rebuilt on every
    README edit."""
    if not rel.startswith(WORKSPACE + "/"):
        return False
    for excluded in HASHED_OUT:
        if rel == f"{WORKSPACE}/{excluded}" or rel.startswith(f"{WORKSPACE}/{excluded}/"):
            return False
    # Cargo builds integration tests as separate targets. Keep src/tests.rs
    # and every runtime module. As for Markdown, extra_inputs adds back any
    # fixture the library embeds and verify checks the compiler's dep-info.
    if re.match(rf"{WORKSPACE}/crates/[^/]+/tests/", rel):
        return False
    return not rel.endswith(".md")


def extra_inputs(root: Path) -> list[str]:
    """Repository paths the build reads that the hashed part of libs/cua lacks.

    Files and directories, sorted, relative to the repository root. A directory
    is listed once; `git ls-files` expands it."""
    extra: set[str] = set()
    for crate_dir in closure(root).values():
        for read in source_reads(crate_dir):
            try:
                rel = _rel(root, read)
            except ValueError:
                continue
            if rel.startswith("../") or _is_git_internal(rel):
                continue
            if (root / rel).is_dir():
                files = _git_ls_files(root, [f":(literal){rel}"], stage=False)
                if files and all(_covered_by_base(f) for f in files):
                    continue
            elif _covered_by_base(rel):
                continue
            extra.add(rel)
    for config_dir in CARGO_CONFIG_DIRS:
        if (root / config_dir).is_dir():
            extra.add(config_dir)
    return sorted(extra)


def listing(root: Path) -> list[str]:
    """The sorted, de-duplicated `git ls-files -s` lines the key hashes."""
    lines = {
        line
        for line in _git_ls_files(root, [WORKSPACE])
        if _covered_by_base(line.split("\t", 1)[1])
    }
    extra = extra_inputs(root)
    if extra:
        lines |= set(_git_ls_files(root, [f":(literal){p}" for p in extra]))
    return sorted(lines, key=lambda line: line.split("\t", 1)[1])


def hash_listing(lines: list[str]) -> str:
    payload = "\n".join(sorted(set(lines), key=lambda line: line.split("\t", 1)[1])) + "\n"
    return hashlib.sha256((KEY_VERSION + "\n" + payload).encode()).hexdigest()


def key(root: Path) -> str:
    return hash_listing(listing(root))


# ----------------------------------------------------------------------------
# Ground truth from a finished build


def _depinfo_paths(text: str) -> set[str]:
    paths: set[str] = set()
    for line in text.splitlines():
        line = line.rstrip("\\ ").strip()
        if not line:
            continue
        # `target/.../name.d` lists `output: input input ...`; later lines are
        # `input:` entries or empty rules.
        if ": " in line and not line.startswith(" "):
            line = line.split(": ", 1)[1]
        line = line.rstrip(":")
        token = ""
        escaped = False
        for ch in line:
            if escaped:
                token += ch
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == " ":
                if token:
                    paths.add(token)
                token = ""
            else:
                token += ch
        if token:
            paths.add(token)
    return {p.rstrip(":") for p in paths}


def build_reads(root: Path, target_dir: Path) -> set[str]:
    """Repository-relative files a finished build read (rustc dep-info and build
    script `rerun-if-changed` lines), outside target/ and the registry."""
    found: set[str] = set()
    for d_file in (target_dir / "deps").glob("*.d"):
        for p in _depinfo_paths(d_file.read_text(errors="replace")):
            found.add(p)
    members = _workspace_members(root)
    for output in (target_dir / "build").glob("*/output"):
        crate_name = output.parent.name.rsplit("-", 1)[0]
        crate_dir = members.get(crate_name)
        for line in output.read_text(errors="replace").splitlines():
            m = re.match(r"cargo:rerun-if-changed=(.*)", line)
            if not m:
                continue
            p = m.group(1)
            if not os.path.isabs(p) and crate_dir is not None:
                p = str(crate_dir / p)
            found.add(p)
    repo: set[str] = set()
    for p in found:
        path = Path(p)
        if not path.is_absolute():
            path = root / WORKSPACE / path  # rustc runs from the workspace root
        try:
            rel = _rel(root, Path(os.path.normpath(path)))
        except ValueError:
            continue
        if rel.startswith("../") or "/target/" in f"/{rel}" or _is_git_internal(rel):
            continue
        repo.add(rel)
    return repo


def verify(root: Path, target_dir: Path) -> list[str]:
    """Tracked files the build read that the key does not hash."""
    hashed = {line.split("\t", 1)[1] for line in listing(root)}
    tracked = set(
        subprocess.run(
            ["git", "-c", "core.quotepath=off", "ls-files", "-z"],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.split("\0")
    )
    missing: set[str] = set()
    for rel in sorted(build_reads(root, target_dir)):
        if (root / rel).is_dir():
            # `rerun-if-changed` on a directory: every file in it is read.
            candidates = [t for t in tracked if t.startswith(rel + "/")]
        else:
            candidates = [rel] if rel in tracked else []
        missing.update(c for c in candidates if c not in hashed)
    return sorted(missing)


def main(argv: list[str]) -> int:
    if len(argv) < 2 or argv[1] not in {"key", "inputs", "closure", "verify"}:
        print(__doc__)
        return 2
    root = repo_root()
    command = argv[1]
    if command == "key":
        print(key(root))
    elif command == "inputs":
        print("\n".join(extra_inputs(root)))
    elif command == "closure":
        print("\n".join(sorted(closure(root))))
    else:
        if len(argv) != 3:
            print("usage: verify <target dir>", file=sys.stderr)
            return 2
        missing = verify(root, Path(argv[2]).resolve())
        if missing:
            for rel in missing:
                print(f"::error::the build read {rel}, which the slice cache key does not cover")
            print(
                "Add it to extra_inputs() in .github/scripts/spaces_rust_slice_inputs.py "
                "(or fix the scanner) and to the paths of ci-cua-spaces-rust-slice.yml.",
                file=sys.stderr,
            )
            return 1
        print("The slice cache key covers every tracked file the build read.")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
