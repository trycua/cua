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
from mcp.shared.exceptions import McpError
from pydantic import AnyUrl

PREVIEW = AnyUrl("cua://live/preview")


async def exercise(client, fixture, updates):
    async def command(line):
        fixture.stdin.write(f"{line}\n".encode())
        return (await fixture.stdout.readline()).decode().strip()

    async def turn(error=None, completed=None, **args):
        reply = await client.call_tool("computer", args)
        message = "\n".join(item.text for item in reply.content if item.type == "text")
        if bool(reply.isError) != bool(error) or (error and error not in message):
            raise RuntimeError(message)
        if completed is not None:
            assert reply.meta["ai.cua/live"]["completed"] == completed
        return message

    async def no_preview():
        try:
            await client.read_resource(PREVIEW)
        except McpError as err:
            assert err.error.code == -32002
        else:
            raise AssertionError("inactive camera published a frame")

    async def preview():
        await asyncio.wait_for(updates.wait(), timeout=4)
        updates.clear()
        (image,) = (await client.read_resource(PREVIEW)).contents
        assert image.mimeType.startswith("image/") and image.meta["display_only"]
        return image.blob

    await client.initialize()
    assert [tool.name for tool in (await client.list_tools()).tools] == ["computer"]
    assert [r.uri for r in (await client.list_resources()).resources] == [PREVIEW]
    await client.subscribe_resource(PREVIEW)
    await no_preview()
    assert await command("0 Continue") == "armed"
    assert "Current view 1" in await turn()
    first = await preview()
    # Simulate inference while the app changes independently of the client.
    assert await command("50 Cancel") == "armed"
    assert await preview() != first
    report = await turn("pixels changed", completed=0, view=1, actions=[{"click": [100, 15]}])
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
        completed=4,
        replay=True,
    )
    assert 'button "Finished"' in report and "Historical preview" in report
    print(re.search(r"Live: .*", report).group())
    await turn("stale or missing view", view=3, actions=[{"click": 0}])
    assert await command("log") == "Continue Completed"
    assert await command("0 Review") == "armed"
    assert "Current view 5" in await turn()
    report = await turn(
        "Stopped before action 2", completed=1, view=5, actions=[{"click": "Review"}, {"click": 0}]
    )
    assert "Confirm review" in report and "Dismiss" in report
    assert await command("log") == "Continue Completed Review"
    report = await turn(view=6, actions=[{"click": "Dismiss"}], wait_for="window")
    assert "Current view 7" in report and "Turn fixture" in report
    # A local viewer can read during a pending turn. A second actor cannot queue input.
    watching = asyncio.create_task(turn(wait_for="window", wait_ms=1800))
    await asyncio.sleep(0.15)
    updates.clear()
    assert await command("0 Changed") == "armed"
    assert await preview() != first and not watching.done()
    try:
        await turn(view=7, actions=[{"click": 0}])
    except McpError as err:
        assert err.error.code == -32000
    else:
        raise AssertionError("second plan accepted during an active turn")
    assert "Current view 8" in await watching
    assert await command("log") == "Continue Completed Review"
    await client.unsubscribe_resource(PREVIEW)
    await turn(stop=True)
    await no_preview()
    await turn("session ended")
    print("Stale input refused, transitions verified, dialog interrupted plan, stop held.")


async def interrupt(client, fixture):
    """Interrupt on a receipt, without guessing the time needed for the first click."""
    await client.initialize()
    view = await client.call_tool("computer", {})
    assert not view.isError
    first = asyncio.Event()

    async def progress(step, total, message):
        if step == 1 and total == 3 and message == "Step returned OK":
            first.set()

    plan = {
        "view": view.meta["ai.cua/live"]["view"],
        "actions": [{"click": "Changed"}, {"expect": "Pending approval"}, {"click": 0}],
    }
    running = asyncio.create_task(client.call_tool("computer", plan, progress_callback=progress))
    await asyncio.wait_for(first.wait(), 5)
    assert not (await client.call_tool("computer", {"stop": True})).isError
    try:
        await running
    except McpError as err:
        assert err.error.code == -32800
        data = err.error.data
        counts = data["_meta"]["ai.cua/live"]
        assert counts["completed"] == 1 and counts["unattempted"] >= 1
        assert counts["missing_receipt"] == (counts["attempted"] == 2)
        assert counts["view"] is None and all(c["type"] == "text" for c in data["content"])
    else:
        raise AssertionError("running plan ignored stop")
    fixture.stdin.write(b"log\n")
    assert (await fixture.stdout.readline()).decode().strip() == "Continue Completed Review Changed"
    print("Stopped a running plan after the first receipt. No later click reached the app.")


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
            updates = asyncio.Event()

            async def on_message(message):
                notice = getattr(message, "root", None)
                if getattr(notice, "method", None) == "notifications/resources/updated":
                    assert notice.params.uri == PREVIEW
                    updates.set()

            async with (
                stdio_client(server) as streams,
                ClientSession(*streams, message_handler=on_message) as client,
            ):
                await exercise(client, fixture, updates)
            async with stdio_client(server) as streams, ClientSession(*streams) as client:
                await interrupt(client, fixture)
    finally:
        fixture.terminate()
        await fixture.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("driver", type=Path)
    asyncio.run(main(parser.parse_args().driver))
