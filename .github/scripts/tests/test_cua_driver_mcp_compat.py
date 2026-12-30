"""Regression tests for .github/scripts/cua-driver-mcp-compat/verify.mjs."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tomllib
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
COMPAT_DIR = REPO_ROOT / ".github/scripts/cua-driver-mcp-compat"
VERIFY_MJS = COMPAT_DIR / "verify.mjs"
VERIFY_TEST_MJS = COMPAT_DIR / "verify.test.mjs"


@pytest.mark.skipif(not shutil.which("node"), reason="needs node")
def test_verify_mjs_syntax_and_node_unit_tests() -> None:
    subprocess.run(["node", "--check", str(VERIFY_MJS)], check=True)
    subprocess.run(["node", "--check", str(VERIFY_TEST_MJS)], check=True)
    subprocess.run(
        ["node", "--test", str(VERIFY_TEST_MJS)],
        cwd=COMPAT_DIR,
        check=True,
    )


@pytest.mark.skipif(not shutil.which("node"), reason="needs node")
def test_render_codex_config_toml_round_trips_through_tomllib() -> None:
    payload = {
        "command": 'C:\\runner\\work\\a "b"\\cua-driver.exe',
        "args": ["mcp", "--direct", "--legacy-mcp", "line1\nline2\ttab\x00\x7f"],
        "env": {
            "CUA_DRIVER_PERMISSION_MODE": "unrestricted",
            "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS": "1",
            "CUA_DRIVER_RS_TELEMETRY_ENABLED": "false",
            "CUA_DRIVER_RS_UPDATE_CHECK": "false",
            "CUA_TELEMETRY": "0",
            "DO_NOT_TRACK": "1",
            "CI": "true",
            "NO_COLOR": "1",
            "UNRELATED_ENV": "must-not-be-forwarded",
        },
    }
    clean_env = {
        k: v
        for k, v in os.environ.items()
        if k not in {"CUA_DRIVER_BINARY", "CUA_DRIVER_EXPECTED_VERSION"}
    }
    script = (
        "import { readFileSync } from 'node:fs';"
        "import { pathToFileURL } from 'node:url';"
        "const { modulePath, input } = JSON.parse(readFileSync(0, 'utf8'));"
        "const mod = await import(pathToFileURL(modulePath).href);"
        "process.stdout.write(mod.renderCodexConfigToml(input));"
    )
    proc = subprocess.run(
        ["node", "--input-type=module", "-e", script],
        input=json.dumps({"modulePath": str(VERIFY_MJS), "input": payload}),
        env=clean_env,
        capture_output=True,
        text=True,
        check=True,
    )
    parsed = tomllib.loads(proc.stdout)
    server = parsed["mcp_servers"]["cua_driver"]
    assert server["command"] == payload["command"]
    assert server["args"] == payload["args"]
    assert server["startup_timeout_sec"] == 45
    expected_env = {k: v for k, v in payload["env"].items() if k != "UNRELATED_ENV"}
    assert server["env"] == expected_env
