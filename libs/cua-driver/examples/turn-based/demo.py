# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Opt-in live MCP exercise. Run only on an isolated X11 desktop."""

import argparse
import asyncio
import os
import re
import sys
import tempfile
from pathlib import Path

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client
from mcp.shared.exceptions import McpError
from pydantic import AnyUrl

PREVIEW = AnyUrl("cua://live/preview")


async def exercise(client, fixture, updates):
    latest = {}

    async def command(line):
        fixture.stdin.write(f"{line}\n".encode())
        return (await fixture.stdout.readline()).decode().strip()

    async def turn(error=None, completed=None, **args):
        reply = await client.call_tool("computer", args)
        message = "\n".join(item.text for item in reply.content if item.type == "text")
        if bool(reply.isError) != bool(error) or (error and error not in message):
            raise RuntimeError(message)
        latest.update(reply.meta["ai.cua/live"])
        if completed is not None:
            assert latest["completed"] == completed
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
    (computer,) = (await client.list_tools()).tools
    assert computer.name == "computer" and "Background delivery" in computer.description
    assert [r.uri for r in (await client.list_resources()).resources] == [PREVIEW]
    await client.subscribe_resource(PREVIEW)
    await no_preview()
    assert await command("0 Continue") == "armed"
    initial = await turn()
    assert "Current view 1" in initial and "Background delivery" in initial
    parent = latest["window"]
    first = await preview()
    # Simulate inference while the app changes independently of the client.
    assert await command("50 Cancel") == "armed"
    assert await preview() != first
    report = await turn("pixels changed", completed=0, view=1, actions=[{"click": [100, 15]}])
    assert 'button "Cancel"' in report and await command("log") == ""
    refusal = latest["timeline"]
    assert refusal["steps"] == [] and refusal["history"]["window"] == parent
    assert any(frame["read_ms"] < 0 for frame in refusal["history"]["frames"])
    assert await command("0 Continue") == "armed"
    assert "Current view 3" in await turn()
    await asyncio.sleep(0.45)
    report = await turn(
        view=3,
        actions=[
            # A lookup must not retire the numbered row from this view.
            {"expect": "Continue"},
            {"click": 0},
            {"expect": "Completed"},
            {"click": "Completed"},
            {"expect": "Finished"},
        ],
        completed=5,
        replay=True,
    )
    assert 'button "Finished"' in report and "Historical preview" in report
    timeline = latest["timeline"]
    steps = timeline["steps"]
    assert [step["action"] for step in steps] == ["expect", "click"] * 2 + ["expect"]
    previous = 0
    for step in steps:
        assert step["ok"] and previous <= step["start_ms"] <= step["end_ms"]
        previous = step["end_ms"]
    assert previous <= timeline["duration_ms"]
    frames = timeline["history"]["frames"]
    assert [f["sequence"] for f in frames] == [
        int(n) for n in re.findall(r"Historical preview #(\d+)", report)
    ]
    print(re.search(r"Live: .*", report).group())
    await turn("stale or missing view", view=3, actions=[{"click": 0}])
    assert latest["view"] == 5 and latest["window"] == parent
    await turn(
        "Ambiguous numeric control",
        view=latest["view"],
        actions=[{"click": "Finished"}, {"click": "0"}],
    )
    assert latest["attempted"] == 0 and latest["view"] == 6
    await turn(
        "select a window in a separate observation",
        view=latest["view"],
        window=0,
        actions=[{"click": 0}],
    )
    assert latest["attempted"] == 0 and latest["window"] == parent
    assert await command("log") == "Continue Completed"
    assert await command("0 Review") == "armed"
    # Capture-only reads can keep an SDK snapshot alive. That snapshot
    # cannot be addressed by the new live view.
    screen = await turn(image_only=True)
    assert "Image only." in screen and 'button "Review"' not in screen
    await turn("no current tree", view=latest["view"], actions=[{"click": 0}], completed=0)
    assert latest["attempted"] == 0 and await command("log") == "Continue Completed"
    assert 'button "Review"' in await turn(query="Review")
    report = await turn(
        "Stopped before action 2",
        completed=1,
        view=latest["view"],
        actions=[{"click": "Review"}, {"click": 0}],
    )
    assert "Confirm review" in report and "Dismiss" in report
    timeline = latest["timeline"]
    (step,) = timeline["steps"]
    assert step["end_ms"] <= timeline["window_change_ms"] <= timeline["duration_ms"]
    assert timeline["history"]["window"] == parent
    assert await command("log") == "Continue Completed Review"
    # Selecting the parent explicitly must not let an accessibility action
    # press a button that the dialog blocks for an ordinary user.
    dialog = latest["window"]
    assert dialog != parent
    await turn(window=parent)
    await turn(
        "No click sent: a modal dialog blocks the live input window",
        completed=0,
        view=latest["view"],
        actions=[{"click": "Review"}],
    )
    assert await command("log") == "Continue Completed Review"
    await turn(window=dialog)
    report = await turn(view=latest["view"], actions=[{"click": "Dismiss"}], wait_for="window")
    assert latest["window"] == parent and "Turn fixture" in report
    # A field edit returns before the app presents a delayed confirmation.
    # The next click must never enter the SDK, even on a fast desktop.
    await turn(
        "Stopped before action 2: window changed after editing.",
        completed=1,
        view=latest["view"],
        actions=[{"set": {"name": "Notes", "value": "draft"}}, {"click": "Review"}],
    )
    assert latest["attempted"] == 1 and latest["unattempted"] == 1
    assert latest["window"] != parent and await command("log") == "Continue Completed Review"
    await turn(view=latest["view"], actions=[{"click": "Dismiss"}], wait_for="window")
    assert latest["window"] == parent
    # A local viewer can read during a pending turn. A second actor cannot queue input.
    watching = asyncio.create_task(turn(wait_for="window", wait_ms=1800))
    await asyncio.sleep(0.15)
    updates.clear()
    assert await command("0 Changed") == "armed"
    assert await preview() != first and not watching.done()
    try:
        await turn(view=latest["view"], actions=[{"click": 0}])
    except McpError as err:
        assert err.error.code == -32000
    else:
        raise AssertionError("second plan accepted during an active turn")
    assert 'button "Changed"' in await watching
    assert await command("log") == "Continue Completed Review"
    await client.unsubscribe_resource(PREVIEW)
    await turn(stop=True)
    await no_preview()
    await turn("session ended")
    print("Stale input refused, transitions verified, dialog interrupted plan, stop held.")


async def interrupt(client, fixture, supervised):
    """Interrupt on a receipt, without guessing the time needed for the first click."""
    await client.initialize()
    if supervised:
        assert [t.name for t in (await client.list_tools()).tools] == ["computer"]
        invalid = await client.call_tool("computer", {"actions": 2})
        assert invalid.isError and "Expected an action list" in invalid.content[0].text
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
        receipt = await running
    except McpError as err:
        assert not supervised and err.error.code == -32800
        data = err.error.data
    else:
        # The MCP SDK server relays the interrupted call as a tool error.
        assert supervised and receipt.isError
        data = receipt.model_dump(by_alias=True)
        denied = await client.call_tool("computer", plan)
        assert denied.isError and "No input queued" in denied.content[0].text
    counts = data["_meta"]["ai.cua/live"]
    assert counts["completed"] == 1 and counts["attempted"] in (1, 2)
    assert counts["unattempted"] == 3 - counts["attempted"]
    assert counts["view"] is None and all(c["type"] == "text" for c in data["content"])
    messages = [c["text"] for c in data["content"]]
    assert messages[-1] == "Stopped. Check earlier actions before retrying."
    # Stop can race the failed expectation's receipt, including during capture.
    steps = [message for message in messages if message.startswith("Action ")]
    assert 1 <= len(steps) <= counts["attempted"]
    assert all(line.startswith(f"Action {i}: ") for i, line in enumerate(steps, 1))
    assert counts["missing_receipt"] == (len(steps) < counts["attempted"])
    trace = counts["timeline"]["steps"]
    assert len(trace) == counts["attempted"] and trace[0]["ok"]
    assert (trace[-1]["end_ms"] is None) == counts["missing_receipt"]
    assert (trace[-1]["ok"] is None) == counts["missing_receipt"]
    fixture.stdin.write(b"log\n")
    assert (await fixture.stdout.readline()).decode().strip() == "Continue Completed Review Changed"
    print("Stopped a running plan after the first receipt. No later click reached the app.")


async def main(driver, supervised):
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
                command=str(driver.resolve()),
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
            if supervised:
                server.args = [
                    str(Path(__file__).with_name("supervise.py")),
                    server.command,
                    "--pid",
                    str(fixture.pid),
                ]
                server.command = sys.executable
            async with stdio_client(server) as streams, ClientSession(*streams) as client:
                await interrupt(client, fixture, supervised)
    finally:
        fixture.terminate()
        await fixture.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("driver", type=Path)
    parser.add_argument(
        "--supervised", action="store_true", help="exercise stop through the Tk console"
    )
    asyncio.run(main(**vars(parser.parse_args())))
