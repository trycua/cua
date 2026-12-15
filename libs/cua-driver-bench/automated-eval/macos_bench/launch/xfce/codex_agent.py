#!/usr/bin/env python3
# SPDX-License-Identifier: FSL-1.1-MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Optional paired Codex runs on disposable Linux desktops, separate from the published arms."""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

BENCH = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(BENCH))
import arms  # noqa: E402
import codex_events  # noqa: E402


def config(servers, model, effort):
    # A new CODEX_HOME per trial. No additional plugins, shell, web or agent tools.
    text = arms.common_config(model, effort, sandbox="read-only")
    text += 'web_search = "disabled"\n'
    text += "[agents]\nenabled = false\n[features]\n"
    for tool in (
        "shell_tool",
        "unified_exec",
        "apps",
        "plugins",
        "computer_use",
        "browser_use",
        "image_generation",
    ):
        text += f"{tool} = false\n"
    text += "\n" + arms.provider_block()
    for name, spec in servers.items():
        section = f"mcp_servers.{json.dumps(name)}"
        text += f"\n[{section}]\n"
        text += f'command = {json.dumps(spec["command"])}\nargs = {json.dumps(spec["args"])}\n'
        text += (
            'startup_timeout_sec = 60\nrequired = true\ndefault_tools_approval_mode = "approve"\n'
        )
        text += f"[{section}.env]\n"
        for key in (
            "DISPLAY",
            "XAUTHORITY",
            "XDG_RUNTIME_DIR",
            "XDG_SESSION_TYPE",
            "GDK_BACKEND",
            "AT_SPI_BUS_ADDRESS",
            "DBUS_SESSION_BUS_ADDRESS",
            "NO_AT_BRIDGE",
            "HOME",
            "CUA_DRIVER_RS_TELEMETRY_ENABLED",
            "CUA_DRIVER_RS_HOME",
            "CUA_HOME",
            "DO_NOT_TRACK",
        ):
            if key in os.environ:
                text += f"{key} = {json.dumps(os.environ[key])}\n"
    return text


def guard_input(item, servers):
    """Feed Codex tool starts through the same GUI-only scanner as the Claude arm."""
    kind = item["type"]
    if kind == "mcp_tool_call" and item["server"] in servers:
        name = f'mcp__{item["server"]}__{item["tool"]}'
    elif kind in ("agent_message", "reasoning", "todo_list", "plan", "error"):
        return None
    else:
        name = {
            "command_execution": "Bash",
            "file_change": "Edit",
            "web_search": "WebSearch",
        }.get(kind, "Task")
    block = {"type": "tool_use", "name": name, "input": item.get("arguments", {})}
    return {"type": "assistant", "message": {"content": [block]}}


def main():
    cli = shutil.which("codex")
    if not cli:
        raise SystemExit("codex missing")
    model = os.environ.get("CDB_CODEX_MODEL", "gpt-6.1-terra")
    effort = os.environ.get("CDB_CODEX_EFFORT", "low")
    servers = json.loads(Path("mcp.json").read_text())["mcpServers"]
    checker = BENCH.parents[1] / "fairness/cdb_fairness.py"
    with Path("health.json").open("w") as health:
        subprocess.run(
            [sys.executable, str(checker), "mcp", "mcp.json", "--timeout", "40"],
            stdout=health,
            check=True,
        )
    brief = Path(os.environ["CDB_BRIEF_FILE"]).read_text()
    prompt = arms.PREAMBLE + "Use only the provided MCP tools to interact with the GUI.\n\n" + brief
    workspace = Path.cwd() / "cwd"
    workspace.mkdir(exist_ok=True)
    version = subprocess.check_output([cli, "--version"], text=True).strip()
    with tempfile.TemporaryDirectory(dir=os.getenv("CDB_CODEX_TMP") or Path.home()) as private:
        home = Path(private)
        (home / "config.toml").write_text(config(servers, model, effort))
        env = {
            "CODEX_HOME": private,
            "HOME": str(workspace),
            "PATH": os.environ["PATH"],
            "LANG": "C.UTF-8",
            "DO_NOT_TRACK": "1",
        }
        argv = arms.codex_argv(workspace, model, sandbox="read-only")
        argv[0] = cli
        argv.insert(2, "--ephemeral")
        arms.link_chatgpt_auth(home)
        try:
            with (
                Path("agent-stderr.log").open("w") as err,
                Path("agent-transcript.jsonl").open("w") as guard,
                Path("codex-events.jsonl").open("w") as trace,
                subprocess.Popen(argv, stdin=-1, stdout=-1, stderr=err, text=True, env=env) as p,
            ):
                p.stdin.write(prompt)
                p.stdin.close()
                seen = {}
                for line in p.stdout:
                    print(
                        time.time_ns() // 1000000, line.rstrip(), sep="\t", file=trace, flush=True
                    )
                    event = json.loads(line)
                    item = event.get("item", {})
                    if event["type"] in ("item.started", "item.completed"):
                        use = guard_input(item, servers)
                        if use and seen.get(item["id"]) != use:
                            print(json.dumps(use), file=guard, flush=True)
                            seen[item["id"]] = use
                code = p.wait()
        finally:
            arms.unlink_chatgpt_auth(home)
    metrics = codex_events.summarize(codex_events.read_events(Path("codex-events.jsonl")))
    metrics.pop("last_message", None)
    metrics.update(model=model, version=version, effort=effort, auth=arms.codex_auth())
    Path("codex-metrics.json").write_text(json.dumps(metrics))
    return code


if __name__ == "__main__":
    sys.exit(main())
