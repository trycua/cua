"""Browse the web from an agent with Cua: a fresh-agent session, scripted.

Drives ONLY the host `cua mcp` server, as any MCP client would (the official
MCP Python SDK over stdio), following the cua-sandboxes skill's "Browse the
web" recipe:

  images_list -> sandbox_create {browser: true} -> call_tool (the in-sandbox
  cua-driver browser tools) -> read / fill / submit / screenshot ->
  sandbox_delete

Deterministic and LLM-free. It starts a sandbox, so it is opt-in:

  CUA_E2E_BROWSE=1 python tests/e2e/browse/e2e_browse.py

Environment:
  CUA_BIN            the cua binary (default: `cua` on PATH)
  CUA_IMAGE_LINUX    image override for the `linux` alias (a locally built
                     linux, for example)
  CUA_E2E_EXTERNAL   0 skips the public page (https://example.com)
  CUA_E2E_OUT        directory for transcript.json and the screenshot

Exit code 0 means every step passed. The sandbox is always deleted.
"""

from __future__ import annotations

import argparse
import asyncio
import base64
import json
import os
import pathlib
import sys
import time
import uuid

from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

HERE = pathlib.Path(__file__).resolve().parent
FORM_SERVER = HERE / "form_server.py"
FORM_PORT = 18088
MAX_READS = 20  # bounded polling everywhere


class Step(Exception):
    pass


class Agent:
    """A minimal MCP client that records every tool call it makes."""

    def __init__(self, session: ClientSession):
        self.s = session
        self.transcript: list[dict] = []

    async def call(self, tool: str, args: dict) -> tuple[dict | None, list, bool]:
        t0 = time.monotonic()
        r = await self.s.call_tool(tool, args)
        dt = time.monotonic() - t0
        is_error = bool(getattr(r, "is_error", getattr(r, "isError", False)))
        structured = getattr(r, "structured_content", None) or getattr(r, "structuredContent", None)
        texts = [c.text for c in r.content if c.type == "text"]
        images = [c for c in r.content if c.type == "image"]
        if structured is None and texts:
            try:
                structured = json.loads(texts[0])
            except ValueError:
                structured = None
        self.transcript.append(
            {
                "tool": tool,
                "inner_tool": args.get("tool"),
                "seconds": round(dt, 3),
                "is_error": is_error,
                "summary": (texts[0][:160] if texts else f"{len(images)} image(s)"),
            }
        )
        return structured, r.content, is_error

    async def ok(self, tool: str, args: dict) -> dict:
        structured, content, is_error = await self.call(tool, args)
        if is_error:
            text = " ".join(c.text for c in content if c.type == "text")
            raise Step(f"{tool} {args.get('tool', '')} failed: {text[:600]}")
        return structured or {}


async def run(out: pathlib.Path, result: dict) -> dict:
    cua = os.environ.get("CUA_BIN", "cua")
    params = StdioServerParameters(command=cua, args=["mcp"], env=dict(os.environ))
    name = f"cua-e2e-browse-{uuid.uuid4().hex[:6]}"
    started = time.monotonic()
    result.update({"sandbox": name, "location": "local"})
    async with stdio_client(params) as (r, w):
        async with ClientSession(r, w) as s:
            await s.initialize()
            agent = Agent(s)
            tools = {t.name for t in (await s.list_tools()).tools}
            for needed in ("images_list", "sandbox_create", "call_tool", "sandbox_delete"):
                if needed not in tools:
                    raise Step(f"cua mcp does not serve {needed}")
            space = None
            try:
                # 1. Discover an image that ships a browser the tools drive.
                # region docs:discover
                cat = await agent.ok("images_list", {"browser": True})
                images = [i for i in cat["images"] if i["browser_tools"]]
                # endregion docs:discover
                if not any(i["ref"] == "ghcr.io/trycua/linux:24.04" for i in images):
                    raise Step(f"the canonical Linux image is not a browser image: {images}")

                # 2. One step: sandbox + browser, optionally opening a page.
                external = os.environ.get("CUA_E2E_EXTERNAL", "1") != "0"
                create = {"browser": True, "name": name}
                if external:
                    create["url"] = "https://example.com"
                # region docs:create
                sb = await agent.ok("sandbox_create", create)
                space = sb["id"]
                ids = {
                    "session": sb["session"],
                    "target_id": sb["browser"]["target_id"],
                    "tab_id": sb["browser"]["tab_id"],
                }
                # endregion docs:create
                result["create_seconds"] = agent.transcript[-1]["seconds"]

                # region docs:helpers
                async def cdp(method: str, **params) -> dict:
                    args = {**ids, "method": method, "params": params}
                    if method.startswith("Input."):
                        args["delivery_mode"] = "foreground"
                    reply = await agent.ok(
                        "call_tool", {"space": space, "tool": "browser_cdp", "arguments": args}
                    )
                    if reply.get("status") != "ok":
                        raise Step(f"{method} refused: {reply.get('refusal')}")
                    return reply.get("result", {})

                async def evaluate(expression: str):
                    reply = await cdp("Runtime.evaluate", expression=expression, returnByValue=True)
                    return reply.get("result", {}).get("value")

                async def wait_for(expression: str):
                    for _ in range(MAX_READS):
                        if await evaluate(expression):
                            return
                        await asyncio.sleep(0.25)
                    raise Step(f"timed out waiting for {expression}")

                # endregion docs:helpers

                # 3. Read a public page.
                if external:
                    await wait_for("document.querySelector('h1')?.innerText === 'Example Domain'")
                    result["external_page"] = await evaluate("location.href")

                # 4. Serve a small form inside the sandbox and fill it.
                await agent.ok(
                    "space_write",
                    {
                        "space": space,
                        "path": "/tmp/form_server.py",
                        "content": FORM_SERVER.read_text(),
                    },
                )
                await agent.ok(
                    "space_bash",
                    {
                        "space": space,
                        "command": f"nohup python3 /tmp/form_server.py {FORM_PORT} >/tmp/form.log 2>&1 &"
                        f" for i in $(seq 1 50); do curl -sf 127.0.0.1:{FORM_PORT}/ >/dev/null && break; sleep 0.2; done",
                    },
                )
                # region docs:fill
                await cdp("Page.navigate", url=f"http://127.0.0.1:{FORM_PORT}/")
                await wait_for("document.querySelector('#name') !== null")
                await evaluate("document.querySelector('#name').focus()")
                await cdp("Input.insertText", text="Ada Lovelace")
                await evaluate("document.querySelector('#agree').click()")
                await evaluate("document.querySelector('#go').click()")
                # endregion docs:fill

                # 5. Verify both values in the page returned by the server.
                await wait_for("document.body?.innerText.includes('Thanks, Ada Lovelace')")
                if not await evaluate("document.body.innerText.includes('agree=yes')"):
                    raise Step("the checkbox value did not submit")
                result["submitted"] = await evaluate("location.href")

                # 6. Screenshot of the tab.
                shot = await cdp("Page.captureScreenshot", format="png")
                data = base64.b64decode(shot["data"], validate=True)
                if not data.startswith(b"\x89PNG\r\n\x1a\n"):
                    raise Step("the screenshot was not a PNG")
                out.mkdir(parents=True, exist_ok=True)
                png = out / "browse-result.png"
                png.write_bytes(data)
                result["screenshot"] = str(png)
            finally:
                # 7. Clean up, always.
                if space:
                    # region docs:cleanup
                    await agent.call("sandbox_delete", {"name": space})
                    # endregion docs:cleanup
                result["transcript"] = agent.transcript
                result["tool_calls"] = len(agent.transcript)
                result["wall_seconds"] = round(time.monotonic() - started, 2)
    return result


def main() -> int:
    p = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    p.parse_args()
    if os.environ.get("CUA_E2E_BROWSE") != "1":
        print("skipped: set CUA_E2E_BROWSE=1 (starts a sandbox)")
        return 0
    out = pathlib.Path(os.environ.get("CUA_E2E_OUT", "."))
    result: dict = {}
    try:
        asyncio.run(run(out, result))
    except BaseException as e:  # Step, or an ExceptionGroup around one
        leaves = [e]
        while leaves and isinstance(leaves[0], BaseExceptionGroup):
            leaves = list(leaves[0].exceptions)
        print(f"FAILED: {leaves[0] if leaves else e}", file=sys.stderr)
        out.mkdir(parents=True, exist_ok=True)
        (out / "transcript.json").write_text(json.dumps(result, indent=2))
        return 1
    out.mkdir(parents=True, exist_ok=True)
    (out / "transcript.json").write_text(json.dumps(result, indent=2))
    print(json.dumps({k: v for k, v in result.items() if k != "transcript"}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
