"""Reusable KiCad netlist comparison for tasks that generate .net files.

Parse KiCad s-expression netlists and compare candidate output to a reference
by component set (ref, value, lib/part) and net connectivity. Use from
evaluate by passing task metadata with ``reference_netlist`` (path to the
reference .net file, relative to the task directory).

The candidate comes from the agent, so any text has to end in a score: an
error here would drop the task from the average instead of scoring it 0.
"""

from __future__ import annotations

import re
from decimal import Decimal, DecimalException
from pathlib import Path
from typing import Any, Iterator

_VALUE_RE = re.compile(
    r"""
    ^\s*
    (?P<number>[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?)
    \s*
    (?P<prefix>[pnumkKMGgµμ]|[mM][eE][gG])?
    \s*
    (?P<unit>
        Ω
        |[oO][hH][mM][sS]?
        |[fF](?:[aA][rR][aA][dD][sS]?)?
        |[vV](?:[oO][lL][tT][sS]?)?
        |[hH](?:[eE][nN][rR][yY][sS]?)?
        |[rR]
    )?
    \s*$
    """,
    re.VERBOSE,
)

_SI_MULTIPLIERS = {
    "": Decimal("1"),
    "p": Decimal("1e-12"),
    "n": Decimal("1e-9"),
    "u": Decimal("1e-6"),
    "µ": Decimal("1e-6"),
    "μ": Decimal("1e-6"),
    "m": Decimal("1e-3"),
    "k": Decimal("1e3"),
    "K": Decimal("1e3"),
    "M": Decimal("1e6"),
    "g": Decimal("1e9"),
    "G": Decimal("1e9"),
}


def _tokenize_sexpr(text: str) -> list[str]:
    """Tokenize s-expression: '(', ')', quoted strings, symbols."""
    tokens: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        if text[i].isspace():
            i += 1
            continue
        if text[i] == "(":
            tokens.append("(")
            i += 1
            continue
        if text[i] == ")":
            tokens.append(")")
            i += 1
            continue
        if text[i] == '"':
            j = i + 1
            while j < n and text[j] != '"':
                if text[j] == "\\":
                    j += 2
                    continue
                j += 1
            tokens.append(text[i : j + 1])
            i = j + 1
            continue
        # symbol
        j = i
        while j < n and not text[j].isspace() and text[j] not in "()":
            j += 1
        tokens.append(text[i:j])
        i = j
    return tokens


def _parse_sexpr(text: str) -> list[Any]:
    """The first list in ``text`` as nested lists; [] when it does not start with one.

    Without recursion, so the nesting depth of a file cannot raise RecursionError.
    """
    tokens = _tokenize_sexpr(text)
    if not tokens or tokens[0] != "(":
        return []
    root: list[Any] = []
    stack = [root]
    for token in tokens[1:]:
        if token == "(":
            child: list[Any] = []
            stack[-1].append(child)
            stack.append(child)
        elif token == ")":
            stack.pop()
            if not stack:
                break
        else:
            stack[-1].append(token)
    return root


def _find_all(tree: list[Any], name: str) -> Iterator[list[Any]]:
    """Every (name ...) in ``tree``, in file order; not those inside another one."""
    stack = [tree]
    while stack:
        node = stack.pop()
        if node and node[0] == name:
            yield node
        else:
            stack.extend(child for child in reversed(node) if isinstance(child, list))


def _text(value: Any) -> str | None:
    """A symbol or string without its quotes; None for a list."""
    if not isinstance(value, str):
        return None
    if value.startswith('"') and value.endswith('"'):
        return value[1:-1].replace('\\"', '"')
    return value


def _get_field(node: list[Any], key: str) -> str | None:
    """From (comp (ref "X") (value "Y") ...) get value for key (ref, value, etc.)."""
    for item in node[1:]:
        if isinstance(item, list) and len(item) >= 2 and item[0] == key:
            return _text(item[1])
    return None


def _get_libsource(node: list[Any]) -> tuple[str | None, str | None]:
    """From (comp ... (libsource (lib "L") (part "P")) ...) return (lib, part)."""
    for item in node[1:]:
        if isinstance(item, list) and item and item[0] == "libsource":
            lib = _get_field(item, "lib")
            part = _get_field(item, "part")
            return (lib, part)
    return (None, None)


def _components(section: list[Any]) -> list[dict[str, Any]]:
    """The (comp ...) entries of ``section`` as {ref, value, lib, part}."""
    out = []
    for node in _find_all(section, "comp"):
        ref = _get_field(node, "ref")
        value = _get_field(node, "value")
        lib, part = _get_libsource(node)
        if ref is not None:
            out.append({"ref": ref, "value": value or "", "lib": lib or "", "part": part or ""})
    return out


def parse_kicad_netlist(content: str) -> dict[str, Any]:
    """Parse KiCad .net (s-expression) content into components and nets.

    Returns:
        {
            "components": [{"ref": "R1", "value": "100", "lib": "Device", "part": "R_US"}, ...],
            "nets": [((ref, pin), (ref, pin), ...), ...],  # each net is sorted tuple of (ref, pin)
            "net_names": ["GND", ...],
            "valid": whether this is a KiCad netlist at all (it may be an empty one)
        }
    """
    tree = _parse_sexpr(content)
    comps_section = next(_find_all(tree, "components"), None)
    nets_section = next(_find_all(tree, "nets"), None)
    components = _components(comps_section) if comps_section is not None else []

    nets: list[tuple[tuple[str, str], ...]] = []
    net_names: list[str] = []
    if nets_section is not None:
        for child in nets_section[1:]:
            if isinstance(child, list) and child and child[0] == "net":
                name = _get_field(child, "name")
                if name:
                    net_names.append(name)
                nodes: list[tuple[str, str]] = []
                for sub in child[1:]:
                    if isinstance(sub, list) and sub and sub[0] == "node":
                        r = _get_field(sub, "ref")
                        p = _get_field(sub, "pin")
                        if r is not None and p is not None:
                            nodes.append((r, p))
                if nodes:
                    nets.append(tuple(sorted(nodes)))

    valid = tree[:1] == ["export"] and comps_section is not None and nets_section is not None
    return {"components": components, "nets": nets, "net_names": net_names, "valid": valid}


def _normalize_value(value: str) -> str:
    """Normalize component value for comparison (e.g. '2.80kOhm' vs '2800')."""
    if not value:
        return ""
    v = value.strip()
    match = _VALUE_RE.match(v)
    if not match:
        return v

    prefix = match.group("prefix") or ""
    multiplier = Decimal("1e6") if prefix.lower() == "meg" else _SI_MULTIPLIERS[prefix]
    try:
        normalized = (Decimal(match.group("number")) * multiplier).normalize()
    except DecimalException:  # such as an exponent no component has
        return v
    result = format(normalized, "f")
    if "." in result:
        result = result.rstrip("0").rstrip(".")
    return result or "0"


def _component_key(c: dict[str, Any]) -> tuple[str, str, str]:
    """Sort key for components: ref prefix (R, D, BT, etc.), normalized value, part."""
    ref = c.get("ref", "")
    prefix = ref.rstrip("0123456789") or ref
    value = _normalize_value(c.get("value", ""))
    part = (c.get("part") or c.get("value") or "").strip()
    return (prefix.upper(), value, part)


def _nets_match(ref_nets: list, cand_nets: list) -> bool:
    """True if both have the same set of nets (same (ref, pin) sets)."""
    ref_set = set(ref_nets)
    cand_set = set(cand_nets)
    return ref_set == cand_set


def compare_kicad_netlists(
    candidate_content: str,
    reference_content: str,
    *,
    require_same_components: bool = True,
    require_same_nets: bool = True,
    require_same_net_names: bool = True,
    _override_candidate: dict[str, Any] | None = None,
    verbose: bool = True,
) -> float:
    """Compare candidate KiCad netlist to reference. Returns score in [0.0, 1.0].

    - A reference that is not a netlist matches nothing: 0.0.
    - A reference without components and nets (a task that asks for an empty
      netlist) is matched only by another empty netlist, not by a missing or
      unreadable file.
    - Components are compared by set of (ref_prefix, normalized value, part).
      Order and ref numbers (R1 vs R2) can differ; count and types must match.
    - Nets are compared by set of connections: each net is a set of (ref, pin).
      Net names/codes are ignored; topology must match.

    Args:
        candidate_content: Raw content of the candidate .net file.
        reference_content: Raw content of the reference .net file.
        require_same_components: If True, component set must match for full score.
        require_same_nets: If True, net set must match for full score.

    Returns:
        Score 0.0 (no match) to 1.0 (exact match). If both components and nets
        are required, returns 1.0 only when both match; otherwise returns
        weighted average (0.5 each when both required).
    """
    ref = parse_kicad_netlist(reference_content)
    cand = (
        _override_candidate
        if _override_candidate is not None
        else parse_kicad_netlist(candidate_content)
    )

    # A reference that is not a netlist matches nothing, even when the parser
    # could pick components or nets out of it: one section on its own is not a
    # netlist, and grading against it would give partial credit to a candidate
    # that happened to line up with the fragment. A candidate that is not a
    # netlist (wrong root, or missing (components)/(nets)) is not a match
    # either: the structural checks below only read out nodes the parser
    # pulled from whatever shape the file has, and would pass any file that
    # happened to hold the reference's components or nets inside a different
    # s-expression.
    if not ref["valid"] or not cand["valid"]:
        return 0.0

    if not ref["components"] and not ref["nets"]:
        # The checks below would pass for any file without components.
        empty = not cand["components"] and not cand["nets"]
        return 1.0 if empty else 0.0

    scores: list[float] = []
    checks: dict[str, bool] = {}

    if require_same_components:
        ref_keys = sorted(_component_key(c) for c in ref["components"])
        cand_keys = sorted(_component_key(c) for c in cand["components"])
        comp_ok = ref_keys == cand_keys
        scores.append(1.0 if comp_ok else 0.0)
        checks["components"] = comp_ok

    if require_same_nets:
        nets_ok = _nets_match(ref["nets"], cand["nets"])
        scores.append(1.0 if nets_ok else 0.0)
        checks["nets"] = nets_ok

    if require_same_net_names:
        ref_names = set(ref.get("net_names", []))
        cand_names = set(cand.get("net_names", []))
        # Only compare if reference has net names to compare against
        names_ok = (not ref_names) or (ref_names == cand_names)
        scores.append(1.0 if names_ok else 0.0)
        checks["net_names"] = names_ok

    if not scores:
        return 1.0

    score = sum(scores) / len(scores)

    if verbose:
        parts = ", ".join(f"{k}={'PASS' if v else 'FAIL'}" for k, v in checks.items())
        print(f"Netlist comparison: {parts} → {score:.3f}")

    return score


def parse_kicad_schematic(content: str) -> dict[str, Any]:
    """Parse a KiCad .kicad_sch file and extract placed component instances.

    Returns the same shape as parse_kicad_netlist (components list, empty nets)
    so it can be compared against a reference netlist using compare_kicad_netlists.

    Components are extracted from top-level ``(symbol (lib_id "Lib:Part") ...)``
    nodes (placed instances), not from ``lib_symbols`` definitions. A part with
    several units (a dual op-amp) is placed once per unit under one reference,
    and is one component, as in a netlist.
    """
    tree = _parse_sexpr(content)

    # tree is ["kicad_sch", ...]
    components: list[dict[str, Any]] = []
    net_names: list[str] = []
    placed_units: set[tuple[str, str | None, str]] = set()
    placed_parts: set[tuple[str, str | None]] = set()

    for child in tree[1:]:
        if not isinstance(child, list) or not child:
            continue
        if child[0] != "symbol":
            continue
        # Instance: first element after "symbol" is a list starting with "lib_id"
        # Definition (inside lib_symbols): first element is a quoted string
        if len(child) < 2 or not isinstance(child[1], list):
            continue
        if not child[1] or child[1][0] != "lib_id":
            continue

        # Extract lib_id value e.g. "Device:R"
        lib_id = _text(child[1][1]) if len(child[1]) > 1 else None
        lib, _, part = (lib_id or "").partition(":")

        # Extract Reference and Value from properties
        ref = None
        value = None
        for item in child[1:]:
            if not isinstance(item, list) or len(item) < 3:
                continue
            if item[0] != "property":
                continue
            prop_name, prop_val = _text(item[1]), _text(item[2])
            if prop_name == "Reference":
                ref = prop_val
            elif prop_name == "Value":
                value = prop_val

        # Another unit of a part already counted; the same unit twice is a second
        # part, and "U?" does not say which part a unit belongs to.
        unit = _get_field(child, "unit") or "1"
        other_unit = (
            ref is not None
            and not ref.endswith("?")
            and (ref, lib_id) in placed_parts
            and (ref, lib_id, unit) not in placed_units
        )
        if ref is not None:
            placed_parts.add((ref, lib_id))
            placed_units.add((ref, lib_id, unit))

        if ref is not None and not ref.startswith("#") and not other_unit:
            components.append(
                {
                    "ref": ref,
                    "value": value or "",
                    "lib": lib,
                    "part": part or value or "",
                }
            )
        # Power symbols define net names (e.g. lib_id "power:+5V" → net "+5V")
        if lib == "power" and value and not value.startswith("PWR_FLAG"):
            net_names.append(value)

    valid = tree[:1] == ["kicad_sch"]
    return {"components": components, "nets": [], "net_names": net_names, "valid": valid}


def compare_schematic_to_netlist(
    schematic_content: str,
    reference_content: str,
) -> float:
    """Compare a candidate .kicad_sch against a reference .net by component set.

    Nets cannot be extracted from a schematic without running KiCad, so only
    components are compared. Returns 1.0 if component sets match, 0.0 otherwise.
    """
    cand = parse_kicad_schematic(schematic_content)
    return compare_kicad_netlists(
        # Build a minimal .net string isn't needed — pass parsed data via a shim
        # Instead reuse compare_kicad_netlists with require_same_nets=False
        "",
        reference_content,
        require_same_components=True,
        require_same_nets=False,
        require_same_net_names=False,
        _override_candidate=cand,
    )


def load_reference_netlist(reference_path: str | Path, task_dir: Path) -> str:
    """Load reference netlist file. Path can be absolute or relative to task_dir."""
    p = Path(reference_path)
    if not p.is_absolute():
        p = task_dir / p
    return p.read_text(encoding="utf-8", errors="replace")
