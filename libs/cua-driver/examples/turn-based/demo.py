# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Run a bounded visual-first loop against an owned X11 fixture."""

import argparse
import asyncio
import json
import statistics
import tempfile
import time
from contextlib import AsyncExitStack
from pathlib import Path

from bench import connect
from live import observe


async def main(binary):
    fixture = await asyncio.create_subprocess_exec(
        "/usr/bin/python3",
        str(Path(__file__).with_name("fixture.py")),
        "6",
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
    )
    try:
        target = dict(pid=fixture.pid, window_id=int(await fixture.stdout.readline()))
        async with AsyncExitStack() as stack:
            reader, actor = [
                await connect(stack, binary, stack.enter_context(tempfile.TemporaryDirectory()))
                for _ in range(2)
            ]
            timing = {"combined": [], "visual": []}
            for i in range(11):
                for key in ["combined", "visual"] if i % 2 else ["visual", "combined"]:
                    start = time.monotonic()
                    result = await reader.call_tool(
                        "get_window_state",
                        dict(
                            **target,
                            session="preview",
                            include_screenshot=True,
                            include_accessibility_tree=key == "combined",
                            display_only=key == "visual",
                            max_image_dimension=960,
                        ),
                    )
                    if result.isError or not any(item.type == "image" for item in result.content):
                        raise RuntimeError(str(result.content)[:200])
                    if key == "combined" and "Waiting" not in str(result.structuredContent):
                        raise RuntimeError("missing context")
                    if i:
                        timing[key].append((time.monotonic() - start) * 1000)
            print(json.dumps({key: statistics.median(values) for key, values in timing.items()}))
            async with observe(reader, actor, **target) as window:
                first = await window.after()
                fixture.stdin.write(b"15 Continue\n")
                if await fixture.stdout.readline() != b"armed\n":
                    raise RuntimeError("fixture failed")
                changed = await window.after(first.sequence)

                async def plan():
                    yield "Continue", "Completed", time.monotonic() + 2
                    yield "Completed", "Finished", time.monotonic() + 2

                async def approved(button, expected):
                    return (button, expected) in {
                        ("Continue", "Completed"),
                        ("Completed", "Finished"),
                    }

                receipts = [r async for r in window.execute(plan(), approved)]
                if len(receipts) != 2 or any(r.isError for r in receipts):
                    raise RuntimeError(str(receipts)[:1200])
                final = await window.context()
                if final.isError or "Finished" not in str(final.structuredContent):
                    raise RuntimeError("missing final state")
                fixture.stdin.write(b"log\n")
                if await fixture.stdout.readline() != b"Continue Completed\n":
                    raise RuntimeError("unexpected native input")
                print(
                    "Two verified clicks, visual transition",
                    changed.sequence,
                    "retained frames",
                    len(window.history),
                )
    finally:
        if fixture.returncode is None:
            fixture.terminate()
        await fixture.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    asyncio.run(asyncio.wait_for(main(parser.parse_args().binary), 60))
