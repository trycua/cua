# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Opt-in live MCP exercise. Run only on an isolated X11 desktop."""

import argparse
import asyncio
import os
import re
import tempfile
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client


async def exercise(client, fixture):
    async def command(line):
        fixture.stdin.write(f"{line}\n".encode())
        return (await fixture.stdout.readline()).decode().strip()

    async def turn(error=None, **args):
        reply = await client.call_tool("computer", args)
        message = "\n".join(item.text for item in reply.content if item.type == "text")
        if bool(reply.isError) != bool(error) or (error and error not in message):
            raise RuntimeError(message)
        return message

    await client.initialize()
    assert [tool.name for tool in (await client.list_tools()).tools] == ["computer"]
    assert await command("0 Continue") == "armed"
    assert "Current view 1" in await turn()
    # Simulate inference while the app changes independently of the client.
    assert await command("50 Cancel") == "armed"
    await asyncio.sleep(0.5)
    report = await turn("pixels changed", view=1, actions=[{"click": [100, 15]}])
    assert 'button "Cancel"' in report and await command("log") == ""
    assert await command("0 Continue") == "armed"
    assert "Current view 3" in await turn()
    await asyncio.sleep(0.45)
    report = await turn(
        view=3,
        actions=[
            {"click": "Continue"},
            {"expect": "Completed"},
            {"click": "Completed"},
            {"expect": "Finished"},
        ],
        replay=True,
    )
    assert 'button "Finished"' in report and "Historical preview" in report
    print(re.search(r"Live: .*", report).group())
    await turn("stale or missing view", view=3, actions=[{"click": 0}])
    assert await command("log") == "Continue Completed"
    assert await command("0 Review") == "armed"
    assert "Current view 5" in await turn()
    report = await turn(
        "Stopped before action 2", view=5, actions=[{"click": "Review"}, {"click": 0}]
    )
    assert "Confirm review" in report and "Dismiss" in report
    assert await command("log") == "Continue Completed Review"
    await turn(stop=True)
    await turn("session ended")
    print("Stale input refused, transitions verified, dialog interrupted plan, stop held.")


async def main(binary):
    fixture = await asyncio.create_subprocess_exec(
        "/usr/bin/python3",
        str(Path(__file__).with_name("fixture.py")),
        "6",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        await fixture.stdout.readline()
        with tempfile.TemporaryDirectory() as home:
            server = StdioServerParameters(
                command=str(binary.resolve()),
                args=["live", "--pid", str(fixture.pid)],
                env=dict(
                    os.environ,
                    HOME=home,
                    CUA_HOME=home,
                    CUA_DRIVER_RS_HOME=home,
                    DO_NOT_TRACK="1",
                ),
            )
            async with stdio_client(server) as streams, ClientSession(*streams) as client:
                await exercise(client, fixture)
    finally:
        fixture.terminate()
        await fixture.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("driver", type=Path)
    asyncio.run(main(parser.parse_args().driver))
