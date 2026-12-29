#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Live preflight for the two arms' computer-use servers.

`codex-native-cu`: start the node_repl MCP server exactly as the isolated Codex home
configures it, then call `sky.list_apps()` once. Success means Codex Computer Use answered.
`cua-driver-mcp`: call `cua-driver status` (the permissioned daemon must be running).

Exit status 0 when the selected arm is usable. Output is a single JSON object.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import arms  # noqa: E402
from recorder import McpStdioClient  # noqa: E402


def _node_repl_env() -> dict[str, str]:
    node_dir = arms.CODEX_APP_RESOURCES / "cua_node"
    return {
        **{k: os.environ[k] for k in ("HOME", "USER", "TMPDIR") if k in os.environ},
        "PATH": arms.CLOSED_PATH,
        "NODE_REPL_NATIVE_PIPE_CONNECT_TIMEOUT_MS": "1000",
        "NODE_REPL_NODE_MODULE_DIRS": str(node_dir / "lib/node_modules"),
        "NODE_REPL_NODE_PATH": str(node_dir / "bin/node"),
        "NODE_REPL_TRUSTED_CODE_PATHS": str(node_dir / "lib/node_modules"),
        "NODE_REPL_TRUSTED_SERVICES": json.dumps({"sky": "@oai/sky/service"}),
        "SKY_CUA_SERVICE_PATH": str(arms.CODEX_CU_APP),
    }


def codex_cu_live_check(timeout: float = 40.0) -> tuple[bool, str]:
    node_repl = arms.CODEX_APP_RESOURCES / "cua_node/bin/node_repl"
    if not node_repl.exists():
        return False, f"node_repl missing: {node_repl}"
    code = (
        'globalThis.sky = (await import("@oai/sky")).sky;'
        "const apps = await sky.list_apps();"
        "nodeRepl.write(String(apps.length));"
    )
    client = None
    try:
        client = McpStdioClient([str(node_repl)], _node_repl_env())
        reply = client.request(
            "tools/call", {"name": "js", "arguments": {"code": code}}, timeout=timeout
        )
    except (OSError, RuntimeError, TimeoutError) as error:
        step = "initialize" if client is None else "sky.list_apps()"
        return False, f"node_repl did not answer {step}: {error}"
    finally:
        if client is not None:
            client.close()
    if "error" in reply:
        return False, str(reply["error"])[:300]
    result = reply.get("result") or {}
    text = " ".join(c.get("text", "") for c in result.get("content", []))
    return not result.get("isError"), text[:300]


def cua_driver_live_check() -> tuple[bool, str]:
    command = [str(arms.CUA_DRIVER_BIN), "status"]
    if arms.CUA_DRIVER_SOCKET:
        command += ["--socket", arms.CUA_DRIVER_SOCKET]
    done = subprocess.run(command, capture_output=True, text=True, timeout=20)
    ok = done.returncode == 0 and "daemon is running" in done.stdout
    return ok, done.stdout.strip().splitlines()[0] if done.stdout.strip() else done.stderr[:200]


def live_check(arm: str) -> tuple[bool, str]:
    return codex_cu_live_check() if arm == "codex-native-cu" else cua_driver_live_check()


if __name__ == "__main__":
    selected = sys.argv[1] if len(sys.argv) > 1 else "codex-native-cu"
    ok, detail = live_check(selected)
    print(json.dumps({"arm": selected, "ok": ok, "detail": detail}))
    raise SystemExit(0 if ok else 1)
