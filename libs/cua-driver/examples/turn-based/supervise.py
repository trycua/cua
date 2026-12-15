#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""A local, stoppable MCP console. Only the application chosen by the host is observed."""

import argparse
import asyncio
import base64
import io
import os
import time
import tkinter as tk
from pathlib import Path

from mcp import ClientSession, StdioServerParameters, types
from mcp.client.stdio import stdio_client
from mcp.server import Server
from mcp.server.stdio import stdio_server
from mcp.shared.exceptions import McpError
from PIL import Image, ImageTk
from pydantic import AnyUrl

PREVIEW = AnyUrl("cua://live/preview")
OPERATIONS = {
    "set": "Filling a field",
    "type": "Typing",
    "click": "Clicking",
    "double_click": "Double-clicking",
    "right_click": "Opening a menu",
    "key": "Pressing a key",
    "hover": "Hovering",
    "drag": "Dragging",
    "scroll": "Scrolling",
    "expect": "Checking the result",
}


def describe(actions, completed):
    # Never echo typed values, key names or app-provided content in the UI.
    if completed >= len(actions):
        return "Observing"
    step = actions[completed]
    label = OPERATIONS.get(next(iter(step), None), "Acting") if isinstance(step, dict) else "Acting"
    return f"{label}   ·   {completed + 1} of {len(actions)}"


class Panel:
    """Tk runs on the main thread. Only one decoded preview is retained."""

    def __init__(self, pid, foreground):
        self.stopping = asyncio.Event()
        self.image = None
        self.started = None
        self.status = "Waiting for the model"
        self.source = ""
        self.frame = ""
        self.progress = (0, 0)
        root = self.root = tk.Tk()
        root.title("Cua Driver Live")
        root.configure(bg="#172128")
        root.geometry("540x400-24+48")
        root.minsize(406, 300)
        root.bind("<Escape>", self.stop)
        root.protocol("WM_DELETE_WINDOW", self.stop)
        bar = tk.Frame(root, bg="#172128")
        bar.pack(fill="x", padx=16, pady=13)
        button = tk.Button(
            bar,
            text="Stop    Esc",
            command=self.stop,
            font=("Helvetica", -13, "bold"),
            foreground="#ffffff",
            background="#b93648",
            activebackground="#942638",
            activeforeground="#ffffff",
            relief="flat",
            padx=16,
            pady=8,
            borderwidth=0,
            highlightthickness=0,
        )
        button.pack(side="right")
        self.heading = self.label(bar, "", "#92e5c6", 16, "bold")
        mode = "Foreground input" if foreground else "Background input"
        self.label(bar, f"Process {pid}   /   {mode}", "#c1c9d0", 12)
        footer = tk.Frame(root, bg="#172128")
        footer.pack(side="bottom", fill="x", padx=16, pady=12)
        self.detail = self.label(footer, "", "#c1c9d0", 12)
        self.track = tk.Canvas(footer, height=3, highlightthickness=0, bg="#34434c")
        self.track.pack(fill="x", pady=(7, 0))
        self.canvas = tk.Canvas(root, bg="#0b1115", highlightthickness=0)
        self.canvas.pack(fill="both", expand=True)
        self.canvas.bind("<Configure>", lambda _: self.draw())
        self.repaint()

    @staticmethod
    def label(parent, text, color, size, weight="normal"):
        label = tk.Label(
            parent,
            text=text,
            anchor="w",
            padx=0,
            pady=1,
            fg=color,
            bg="#172128",
            font=("Helvetica", -size, weight),
        )
        label.pack(fill="x")
        return label

    def stop(self, *_):
        self.stopping.set()
        self.clear()
        self.root.withdraw()

    def clear(self):
        self.frame = ""
        self.started = self.image = None
        self.draw()

    def show(self, resource):
        if self.stopping.is_set():
            return
        meta = resource.meta
        if resource.uri != PREVIEW or not meta["display_only"]:
            raise ValueError("expected a display-only preview")
        with Image.open(io.BytesIO(base64.b64decode(resource.blob, validate=True))) as image:
            self.image = image.convert("RGB")
        self.frame = f"Window {meta['window']}   /   Frame {meta['sequence']}"
        self.started = time.monotonic() - meta["age_ms"] / 1000
        self.draw()

    def draw(self):
        width, height = self.canvas.winfo_width(), self.canvas.winfo_height()
        self.canvas.delete("all")
        self.photo = None
        if self.image is None:
            self.canvas.create_text(
                width / 2,
                height / 2,
                text="No active preview",
                fill="#99a8b2",
                font=("Helvetica", -14),
            )
            return
        frame = self.image.copy()
        frame.thumbnail((max(1, width), max(1, height)), Image.Resampling.LANCZOS)
        self.photo = ImageTk.PhotoImage(frame)
        self.canvas.create_image(width / 2, height / 2, image=self.photo)

    def repaint(self):
        self.heading.configure(text=self.status)
        detail = "Only the selected process is in scope"
        if self.started is not None:
            age = time.monotonic() - self.started
            detail = f"{self.source}   /   {self.frame}   /   {age:.1f}s since change"
        self.detail.configure(text=detail)
        self.track.delete("all")
        step, total = self.progress
        if total:
            self.track.create_rectangle(
                0,
                0,
                self.track.winfo_width() * step / total,
                3,
                fill="#74d7b1",
                outline="",
            )

    async def pump(self):
        previous = None
        while not self.stopping.is_set():
            self.root.update()
            state = (
                self.status,
                self.progress,
                self.frame,
                self.track.winfo_width(),
                int(time.monotonic() * 10) if self.started else None,
            )
            if state != previous:
                self.repaint()
                previous = state
            await asyncio.sleep(0.03)


async def relay(panel, client, changes):
    # The upstream client only receives the computer tool. The monitor uses
    # the read-only resource itself. No second session, port or recording.
    init = await client.initialize()
    server = Server("cua-supervised", instructions=init.instructions)
    tools = (await client.list_tools()).tools
    if [tool.name for tool in tools] != ["computer"]:
        raise RuntimeError("expected the experimental live host")
    await client.subscribe_resource(PREVIEW)
    changes.set()
    busy = False
    stopped = asyncio.get_running_loop().create_future()

    async def observe():
        while not panel.stopping.is_set():
            await changes.wait()
            changes.clear()
            try:
                (frame,) = (await client.read_resource(PREVIEW)).contents
            except McpError as exc:
                if exc.error.code != -32002:
                    raise
                panel.clear()
                if panel.status == "Watching":
                    panel.status = "Preview ended"
            else:
                panel.show(frame)
            await asyncio.sleep(0.1)

    async def revoke():
        await panel.stopping.wait()
        observer.cancel()
        # Fail closed on a stalled child. Exiting the stdio context also
        # terminates the child if it cannot acknowledge the stop.
        async with asyncio.timeout(5):
            stopped.set_result(await client.call_tool("computer", {"stop": True}))

    @server.list_tools()
    async def inventory():
        return tools

    @server.call_tool(validate_input=False)
    async def act(name, args):
        nonlocal busy
        if name != "computer":
            raise ValueError("unknown tool")
        if args.get("stop") is True:
            panel.stop()
            return await asyncio.shield(stopped)
        if panel.stopping.is_set() or busy:
            raise ValueError("Session stopped or busy. No input queued.")
        actions = args.get("actions", [])
        if not isinstance(actions, list):
            raise ValueError("Expected an action list. No input queued.")
        total = len(actions)
        panel.progress = (0, total)
        panel.status = describe(actions, 0)
        context = server.request_context

        async def progress(step, count, message):
            panel.progress = (step, count)
            panel.status = (
                describe(actions, int(step)) if message == "Step returned OK" else "Step failed"
            )
            if context.meta and context.meta.progressToken is not None:
                await context.session.send_progress_notification(
                    context.meta.progressToken, step, count, message
                )

        busy = True
        try:
            result = await client.call_tool(name, args, progress_callback=progress)
            info = result.meta["ai.cua/live"]
            panel.source = info["source"] or ""
            panel.progress = (info["completed"], info["requested"])
            panel.status = "Watching" if info["source"] else "Waiting for a window"
            if result.isError:
                panel.status = "Check the last step"
            return result
        except McpError as exc:
            panel.status = "Check the last step"
            if exc.error.code == -32800 and exc.error.data:
                return types.CallToolResult.model_validate(exc.error.data)
            raise
        except asyncio.CancelledError:
            panel.stop()
            raise
        finally:
            busy = False

    async with asyncio.TaskGroup() as tasks:
        observer = tasks.create_task(observe())
        workers = [observer, tasks.create_task(panel.pump()), tasks.create_task(revoke())]
        try:
            async with stdio_server() as (rx, tx):
                await server.run(rx, tx, server.create_initialization_options())
        finally:
            for worker in workers:
                worker.cancel()


async def serve(binary, pid, foreground):
    panel = Panel(pid, foreground)
    changes = asyncio.Event()

    async def update(message):
        note = getattr(message, "root", None)
        if getattr(note, "method", "") == "notifications/resources/updated":
            changes.set()

    args = ["live", "--pid", str(pid)]
    if foreground:
        args.append("--foreground")
    params = StdioServerParameters(
        command=str(binary.resolve(strict=True)), args=args, env=dict(os.environ)
    )
    try:
        async with stdio_client(params) as pipes:
            async with ClientSession(*pipes, message_handler=update) as session:
                await relay(panel, session, changes)
    finally:
        panel.root.destroy()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pid", type=int, required=True)
    parser.add_argument("--foreground", action="store_true")
    asyncio.run(serve(**vars(parser.parse_args())))
