"""Contract tests for libs/cua/scripts/uniffi-kotlin-postprocess.mjs."""

from __future__ import annotations

import ast
import json
import re
import subprocess
from pathlib import Path

CUA = Path(__file__).resolve().parents[2]
SCRIPT = CUA / "scripts" / "uniffi-kotlin-postprocess.mjs"
KOTLIN = CUA / "kotlin" / "src" / "main" / "kotlin" / "ai" / "cua" / "sdk" / "cua_sdk.kt"


def node(code: str, stdin: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["node", "--input-type=module", "-e", f"import * as post from {json.dumps(SCRIPT.as_uri())}\n{code}"],
        input=stdin,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )


def kotlin_fields() -> dict[str, list[str]]:
    result = node("console.log(JSON.stringify(post.SECRET_FIELDS))")
    assert result.returncode == 0, result.stderr
    return json.loads(result.stdout)


def test_kotlin_hides_the_fields_python_hides():
    tree = ast.parse((CUA / "python" / "src" / "cua" / "_redact.py").read_text(encoding="utf-8"))
    table = next(n.value for n in tree.body if isinstance(n, ast.AnnAssign) and n.target.id == "SECRET_FIELDS")
    camel = lambda name: re.sub(r"_(\w)", lambda m: m.group(1).upper(), name)  # noqa: E731
    python = {
        ".".join([cls.split(".")[0], *(v.capitalize() for v in cls.split(".")[1:])]): [camel(f) for f in fields]
        for cls, fields in ast.literal_eval(table).items()
    }
    assert kotlin_fields() == python


def test_the_committed_binding_masks_every_secret_field():
    source = KOTLIN.read_text(encoding="utf-8")
    for name, fields in kotlin_fields().items():
        shown = re.search(
            rf'override fun toString\(\): kotlin\.String =\n\s+"{name.split(".")[-1]}\(".*?\)"\n', source, re.S
        )
        assert shown, name
        for field in fields:
            assert re.search(rf'"{field}=\$\{{.*"\*\*\*"', shown.group(0)), f"{name}.{field}"


def test_a_renamed_record_or_field_fails_generation():
    run = "import fs from 'node:fs'\npost.postprocessKotlin(fs.readFileSync(0, 'utf8'))"
    generated = re.sub(
        r"    +// Masks secrets \(cua.*?\n.*?\)\"\n", "", KOTLIN.read_text(encoding="utf-8"), flags=re.S
    )
    assert "Masks secrets" not in generated
    assert node(run, generated).returncode == 0
    for old, new, message in (
        ("data class CloudTarget (", "data class CloudGoal (", "no data class CloudTarget"),
        ("var `installSh`", "var `installShell`", "PairingCode has no field installSh"),
    ):
        result = node(run, generated.replace(old, new))
        assert result.returncode != 0 and message in result.stderr
