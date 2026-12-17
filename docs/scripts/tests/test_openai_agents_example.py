from __future__ import annotations

import ast
import os
from pathlib import Path
import secrets
from unittest.mock import patch


DOCS_ROOT = Path(__file__).resolve().parents[2]
SCRIPT = (
    DOCS_ROOT
    / "public/scripts/openai-agents/run_openai_agents.py"
)


def test_disposable_sandbox_name_ignores_existing_sandbox() -> None:
    tree = ast.parse(SCRIPT.read_text())
    function = next(node for node in tree.body if isinstance(node, ast.FunctionDef)
                    and node.name == "sandbox_name")
    namespace = {"os": os, "secrets": secrets}
    exec(compile(ast.Module(body=[function], type_ignores=[]), str(SCRIPT), "exec"), namespace)
    with patch.dict(os.environ, {"CUA_SANDBOX_NAME": "existing-sandbox"}):
        first = namespace["sandbox_name"]()
        second = namespace["sandbox_name"]()
    assert first != second
    assert first.startswith("openai-agents-")
    assert len(first.removeprefix("openai-agents-")) == 12


def test_controller_is_valid_python() -> None:
    source = SCRIPT.read_text()
    compile(source, str(SCRIPT), "exec")
    ast.parse(source)


def test_controller_keeps_application_key_outside_the_sandbox() -> None:
    source = SCRIPT.read_text()
    assert 'f"OPENAI_API_KEY={shlex.quote(' not in source


