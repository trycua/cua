"""The Swift package hides the same secrets as this one (`cua/_redact.py`).

Reads the sources, so it needs neither the native library nor Swift.
"""

from __future__ import annotations

import ast
import re
from pathlib import Path

CUA_ROOT = Path(__file__).resolve().parents[2]
SWIFT = CUA_ROOT / "swift" / "Sources"

# These print masked wherever they appear, so a list of them needs no mask of its own.
MASKED_ITEMS = {"[HttpHeader]", "[SpacesdHttpHeader]"}


def python_secrets() -> dict[str, set[str]]:
    tree = ast.parse((CUA_ROOT / "python/src/cua/_redact.py").read_text(encoding="utf-8"))
    table = next(
        ast.literal_eval(node.value)
        for node in tree.body
        if isinstance(node, ast.AnnAssign) and getattr(node.target, "id", "") == "SECRET_FIELDS"
    )
    # An enum variant (`RegistrySecret.BASIC`) is masked on its enum in Swift.
    return {
        name.split(".")[0]: {re.sub(r"_(\w)", lambda m: m[1].upper(), f) for f in fields}
        for name, fields in table.items()
    }


def swift_secrets() -> dict[str, set[str]]:
    source = (SWIFT / "Cua/Redaction.swift").read_text(encoding="utf-8")
    found = re.findall(
        r"^extension (\w+): CustomStringConvertible, CustomDebugStringConvertible \{\n"
        r" +public var description: String \{ redacted\(self, \[(.*?)\]\) \}",
        source,
        re.MULTILINE,
    )
    return {name: set(re.findall(r'"(\w+)"', fields)) for name, fields in found}


def test_swift_masks_the_same_fields():
    binding = (SWIFT / "CuaSDK/CuaSDK.swift").read_text(encoding="utf-8")
    expected = {}
    for name, fields in python_secrets().items():
        struct = re.search(rf"^public struct {name}\b.*?^\}}", binding, re.MULTILINE | re.DOTALL)
        types = dict(re.findall(r"^    public var (\w+): (.+)$", struct[0], re.MULTILINE)) if struct else {}
        own = {f for f in fields if types.get(f) not in MASKED_ITEMS}
        if own:
            expected[name] = own
    assert "SandboxCreateOptions" in expected and "HttpResponse" not in expected
    assert swift_secrets() == expected
