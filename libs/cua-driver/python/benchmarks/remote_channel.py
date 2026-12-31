"""Time screenshots and actions through a remote driver channel.

The channel answers from memory, so the numbers are the SDK's own cost: Python
to Rust, Rust's JSON handling, and back. To compare two builds, run this once
with each package on PYTHONPATH:

    PYTHONPATH=libs/cua-driver/python/src python libs/cua-driver/python/benchmarks/remote_channel.py
"""

import argparse
import asyncio
import base64
import json
import random
import statistics
import struct
import time
import zlib

import cua_driver as sdk
from cua_driver import _native


def screenshot(width, height):
    """A deterministic PNG: flat rows, plus a quarter of rows that do not compress, like a photo."""
    noise = random.Random(0)
    row = width * 3
    rows = b"".join(
        b"\0" + (noise.randbytes(row) if y % 4 == 0 else bytes([y % 251]) * row)
        for y in range(height)
    )

    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows, 1))
        + chunk(b"IEND", b"")
    )


class Channel(sdk.ForeignDriverEnvelopeChannel):
    def __init__(self):
        self.result_json = ""

    def identity(self):
        return sdk.ForeignDriverChannelIdentity(
            authenticated_principal="benchmark", connection_generation="1"
        )

    async def negotiate(self):
        return sdk.ForeignDriverChannelCapabilities(
            minimum_envelope_version=1, maximum_envelope_version=1, supports_cancellation=True
        )

    async def exchange(self, request):
        return sdk.ForeignDriverResponseEnvelope(
            envelope_version=request.envelope_version,
            request_id=request.request_id,
            ok=True,
            result_json=self.result_json,
            error=None,
            error_code=None,
            completion_known=True,
        )

    async def bind_session(self, options):
        raise sdk.ForeignDriverChannelError.Failed("unused")

    async def cancel(self, request_id):
        pass

    async def close(self):
        pass


async def timed(call, repeats):
    await call()
    samples = []
    for _ in range(repeats):
        start = time.perf_counter()
        await call()
        samples.append((time.perf_counter() - start) * 1000)
    samples.sort()
    return {
        "p50_ms": round(statistics.median(samples), 4),
        "p95_ms": round(samples[int(len(samples) * 0.95)], 4),
    }


async def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--screenshots", type=int, default=20)
    parser.add_argument("--actions", type=int, default=1000)
    options = parser.parse_args()

    channel = Channel()
    driver = sdk.connect_remote_channel(channel)
    report = {}
    try:
        for name, width, height in (
            ("1080p", 1920, 1080),
            ("4k", 3840, 2160),
        ):
            png = screenshot(width, height)
            data = base64.b64encode(png).decode()
            channel.result_json = json.dumps(
                {
                    "content": [{"type": "image", "mimeType": "image/png", "data": data}],
                    "structuredContent": {"screenshot_width": width, "screenshot_height": height},
                    "isError": False,
                }
            )

            async def capture():
                result = await driver.get_desktop_state(
                    sdk.GetDesktopStateInput(
                        session="benchmark", screenshot_out_file=None, metadata_only=None
                    )
                )
                assert result.images[0].data_base64 == data

            async def lower():
                _native._UniffiFfiConverterString.lower(channel.result_json).free()

            report[f"screenshot_{name}"] = {
                "png_bytes": len(png),
                **await timed(capture, options.screenshots),
            }
            report[f"write_only_{name}"] = await timed(lower, options.screenshots)

        channel.result_json = json.dumps(
            {
                "content": [{"type": "text", "text": "ok"}],
                "structuredContent": {
                    "effect": "unverifiable",
                    "route": "global_input",
                    "delivery": {"mode": "not_applicable"},
                },
                "isError": False,
            }
        )

        async def click():
            await driver.click(
                sdk.ClickInput(
                    position=sdk.ClickPosition.COORDINATES(x=640.0, y=480.0),
                    target=sdk.ActionTarget.DESKTOP(display_id="primary"),
                    delivery_mode=sdk.InputDeliveryMode.FOREGROUND,
                    session="benchmark",
                    button=sdk.ClickButton.LEFT,
                    count=1,
                )
            )

        report["click"] = await timed(click, options.actions)
    finally:
        await driver.shutdown()
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    asyncio.run(main())
