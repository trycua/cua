"""Contract tests for libs/cua/scripts/uniffi-typescript-postprocess.mjs, and
that the Python, Swift and TypeScript SDKs hide the same secrets."""

from __future__ import annotations

import ast
import json
import re
import subprocess
from pathlib import Path

CUA = Path(__file__).resolve().parents[2]
SCRIPTS = CUA / "scripts"
TYPESCRIPT = CUA / "typescript" / "src" / "native" / "cua_sdk.ts"
SWIFT = CUA / "swift" / "Sources"

Fields = set[tuple[str, str]]

# Swift prints an array through its elements, and masks each header itself.
SWIFT_MASKS_THE_ELEMENTS: Fields = {
    ("HttpResponse", "headers"),
    ("McpConfig", "headers"),
    ("ServiceEndpoint", "headers"),
    ("SpacesdHttpRequest", "headers"),
    ("SpacesdHttpResponse", "headers"),
}
# Missing from Swift's Redaction.swift. Nothing may be added; fields drop out
# as Swift hides them.
SWIFT_DOES_NOT_HIDE_YET: Fields = {
    ("BuildOptions", "buildArgs"),
    ("DeviceEnrollment", "code"),
    ("PairingCode", "code"),
    ("PairingCode", "url"),
    ("PairingCode", "installSh"),
    ("PairingCode", "installPowershell"),
    ("PublicUrl", "url"),
    ("ViewerLink", "url"),
}


def node(code: str, stdin: str = "") -> subprocess.CompletedProcess[str]:
    script = json.dumps((SCRIPTS / "uniffi-typescript-postprocess.mjs").as_uri())
    return subprocess.run(
        ["node", "--input-type=module", "-e", f"import * as post from {script}\n{code}"],
        input=stdin,
        capture_output=True,
        text=True,
        encoding="utf-8",
    )


def camel(name: str) -> str:
    return re.sub(r"_(\w)", lambda m: m.group(1).upper(), name)


def python_fields() -> Fields:
    tree = ast.parse((CUA / "python" / "src" / "cua" / "_redact.py").read_text(encoding="utf-8"))
    table = next(n.value for n in tree.body if isinstance(n, ast.AnnAssign) and n.target.id == "SECRET_FIELDS")
    return {
        (".".join([cls.split(".")[0], *(v.capitalize() for v in cls.split(".")[1:])]), camel(field))
        for cls, fields in ast.literal_eval(table).items()
        for field in fields
    }


def typescript_fields() -> Fields:
    """The table of the committed binding, for the records that use it."""
    source = TYPESCRIPT.read_text(encoding="utf-8")
    table = re.search(r"^const uniffiSecretFields = \{\n(.*?)^\};", source, re.S | re.M)
    assert table, "the committed TypeScript binding hides nothing"
    found = set()
    for name, fields in re.findall(r'^    "([\w.]+)": (\[.*\]),$', table.group(1), re.M):
        # A record is built by its factory or read from the SDK; a variant has one constructor.
        assert source.count(f'uniffiHideSecrets("{name}", ') == (1 if "." in name else 2), name
        found |= {(name, field) for field in json.loads(fields)}
    return found


def swift_fields() -> Fields:
    source = (SWIFT / "Cua" / "Redaction.swift").read_text(encoding="utf-8")
    return {
        (name, field)
        for name, fields in re.findall(
            r"^extension (\w+): CustomStringConvertible, CustomDebugStringConvertible \{\n"
            r"    public var description: String \{ redacted\(self, (\[.*?\])\) \}",
            source,
            re.M,
        )
        for field in json.loads(fields)
    }


def test_typescript_hides_the_fields_python_hides():
    assert typescript_fields() == python_fields()


def test_swift_hides_the_fields_typescript_hides():
    # Swift hides the fields of a whole enum, not of one variant.
    whole = {(name.split(".")[0], field) for name, field in typescript_fields()}
    hidden = swift_fields()
    assert hidden, "Redaction.swift changed shape"
    assert hidden <= whole
    assert (whole - hidden) <= (SWIFT_MASKS_THE_ELEMENTS | SWIFT_DOES_NOT_HIDE_YET)


def test_swift_masks_the_elements_of_the_header_lists():
    source = (SWIFT / "CuaSDK" / "CuaSDK.swift").read_text(encoding="utf-8")
    for name, field in SWIFT_MASKS_THE_ELEMENTS:
        record = re.search(rf"^public struct {name}\b.*?^\}}", source, re.S | re.M)
        assert record, name
        element = re.search(rf"^    public var {field}: \[(\w+)\]$", record.group(0), re.M)
        assert element and (element.group(1), "value") in swift_fields(), name


# A binding of the generator's shape, with one record and one variant.
RECORD = """
export type {name} = {{
{types}
}}

export const {name} = (() => {{
    const create = (() => {{
        return uniffiCreateRecord<{name}, ReturnType<typeof defaults>>(defaults);
    }})();
}})();

const FfiConverterType{name} = (() => {{
        read(from: RustBuffer): TypeName {{
            return {{
{types}
            }};
        }}
}})();
"""
VARIANT = """
export const {outer} = (() => {{

    class {variant}_ extends UniffiEnum implements {variant}__interface {{
        readonly inner:
Readonly<{{{types}}}>;
        constructor(inner) {{
            this.inner = Object.freeze(inner);
        }}
    }}
}})();
"""


def generated() -> str:
    result = node(f"""
        const {{ SECRET_FIELDS }} = await import({json.dumps((SCRIPTS / "uniffi-secret-fields.mjs").as_uri())})
        console.log(JSON.stringify(SECRET_FIELDS))""")
    assert result.returncode == 0, result.stderr
    source = "// Public interface members begin here.\n"
    for name, fields in json.loads(result.stdout).items():
        if "." in name:
            outer, variant = name.split(".")
            source += VARIANT.format(
                outer=outer, variant=variant, types="; ".join(["other: string", *(f"{f}?: string" for f in fields)])
            )
        else:
            source += RECORD.format(name=name, types=",\n".join(f"    {f}: string" for f in ["other", *fields]))
    return source


def test_a_renamed_record_or_field_fails_generation():
    run = "import fs from 'node:fs'\npost.postprocessTypeScript(fs.readFileSync(0, 'utf8'))"
    source = generated()
    result = node(run, source)
    assert result.returncode == 0, result.stderr
    for old, new, message in (
        ("export type CloudTarget = ", "export type CloudGoal = ", "no record CloudTarget"),
        ("    installSh: string", "    installShell: string", "PairingCode has no field installSh"),
        ("password?: string", "secret?: string", "RegistrySecret.Basic has no field password"),
        ("uniffiCreateRecord<ViewerLink,", "makeRecord<ViewerLink,", "0 of the factory call of ViewerLink"),
    ):
        assert old in source
        result = node(run, source.replace(old, new))
        assert result.returncode != 0 and message in result.stderr, message
