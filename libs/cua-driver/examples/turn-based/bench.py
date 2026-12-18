# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Paired public MCP benchmark. Run only on a private X11 desktop."""

import argparse
import asyncio
import json
import os
import statistics
import tempfile
import time
from contextlib import AsyncExitStack
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


async def connect(stack, binary, home):
    env = dict(os.environ, HOME=home, CUA_HOME=home, DO_NOT_TRACK="1")
    # The benchmark calls the registry's tools by name.
    server = StdioServerParameters(
        command=binary, args=["mcp", "--direct", "--legacy-mcp"], env=env
    )
    channels = await stack.enter_async_context(stdio_client(server))
    client = await stack.enter_async_context(ClientSession(*channels))
    await client.initialize()
    return client


async def main(args):
    fixture = await asyncio.create_subprocess_exec(
        "/usr/bin/python3",
        str(Path(__file__).with_name("fixture.py")),
        str(args.extra),
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        target = dict(pid=fixture.pid, window_id=int(await fixture.stdout.readline()))
        async with AsyncExitStack() as stack:
            clients = [
                await connect(stack, binary, stack.enter_context(tempfile.TemporaryDirectory()))
                for binary in (args.baseline, args.candidate)
            ]
            for client in clients:
                for attempt in range(30):
                    state = await client.call_tool(
                        "get_window_state",
                        dict(**target, full_output=True, include_screenshot=False),
                    )
                    if "Waiting" in str(state.structuredContent):
                        break
                    await asyncio.sleep(0.1)
                else:
                    raise RuntimeError(str(state)[:1200])
            seq = 0
            for delay, budget in [
                (0, 900),
                (15, 900),
                (40, 900),
                (90, 900),
                (220, 900),
                (25, 85),
                (-1, 350),
            ]:
                rows = [[], []]
                for pair in range(args.pairs):
                    for i in [pair % 2, 1 - pair % 2]:
                        seq += 1
                        name = f"Ready{seq:05d}"
                        fixture.stdin.write(f"{delay} {name}\n".encode())
                        if await fixture.stdout.readline() != b"armed\n":
                            raise RuntimeError("fixture failed")
                        check = dict(**target, role="button", name=name, timeout_ms=budget)
                        start = time.monotonic()
                        reply = await clients[i].call_tool(
                            "run_steps",
                            {
                                "steps": [{"wait_for": check}],
                            },
                        )
                        ms = round((time.monotonic() - start) * 1000, 2)
                        result = reply.structuredContent or {}
                        step = result.get("steps", [{}])[0]
                        ok = not reply.isError and step.get("wait_for", {}).get("ok") is True
                        if not ok and step.get("code") != "not_found":
                            raise RuntimeError(str(reply)[:1400])
                        if (ok and delay < 0) or (not ok and delay >= 0 and budget == 900):
                            raise RuntimeError(str(reply)[:1400])
                        rows[i].append([ms, ok])
                print(
                    json.dumps(
                        dict(
                            delay_ms=delay,
                            timeout_ms=budget,
                            samples=rows,
                            median_ms=[statistics.median(t for t, _ in group) for group in rows],
                            successful_waits=[sum(ok for _, ok in group) for group in rows],
                        )
                    ),
                    flush=True,
                )
    finally:
        if fixture.returncode is None:
            fixture.terminate()
        await fixture.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline")
    parser.add_argument("candidate")
    parser.add_argument("--pairs", type=int, default=12)
    parser.add_argument("--extra", type=int, default=0)
    asyncio.run(asyncio.wait_for(main(parser.parse_args()), 180))
