#!/usr/bin/env python3
"""Exercise the installed, signed live host against the repository AppKit fixture.

Run in an authorized GUI session. This client never changes privacy settings.
Only the fixture's state file is used to verify the effect. No image is saved.
"""

import contextlib
import hashlib
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import tempfile
import time

from smoke import computer


class Client:
    """LaunchServices connects the signed app to private named pipes."""

    def __init__(self, writer, reader):
        self.writer = writer
        self.reader = reader
        self.number = 0

    def request(self, method, params):
        self.number += 1
        request = {"jsonrpc": "2.0", "id": self.number, "method": method, "params": params}
        self.writer.write(json.dumps(request) + "\n")
        self.writer.flush()
        deadline = time.monotonic() + 45
        line = bytearray()
        while time.monotonic() < deadline:
            if select.select([self.reader], [], [], 1)[0]:
                # The LaunchServices FIFO is an unbuffered binary FileIO.
                # One read may return just part of the screenshot.
                chunk = self.reader.read(65536)
                if not chunk:
                    raise EOFError(f"driver closed stdout during {method}")
                line.extend(chunk)
                if line.endswith(b"\n"):
                    message = json.loads(line)
                    if message.get("id") != self.number:
                        raise RuntimeError(f"unexpected message during {method}")
                    return message
        raise TimeoutError(f"no response to {method}")


@contextlib.contextmanager
def launch(app, pid, work):
    requests, replies = work / "requests", work / "replies"
    stderr = work / "driver.log"
    stderr.touch(mode=0o600)
    os.mkfifo(requests, 0o600)
    os.mkfifo(replies, 0o600)
    # Open both ends before asking LaunchServices to open the app. This
    # avoids a deadlock regardless of the order it connects its streams.
    with (
        os.fdopen(os.open(requests, os.O_RDWR), "w", encoding="utf-8") as writer,
        os.fdopen(os.open(replies, os.O_RDWR), "rb", buffering=0) as reader,
    ):
        launcher = subprocess.Popen([
            "/usr/bin/open", "-n", "-g", "-W", "--stdin", requests, "--stdout", replies,
            "--stderr", stderr, app, "--args", "live", "--pid", str(pid),
        ])
        try:
            yield Client(writer, reader)
        finally:
            writer.close()  # EOF terminates the live host, even after a failed check.
            try:
                launcher.wait(timeout=20)
            except subprocess.TimeoutExpired:
                launcher.kill()
                launcher.wait()
                raise
            finally:
                for line in stderr.read_text(errors="replace").splitlines():
                    if line.startswith("cua-driver live: ScreenCaptureKit "):
                        print(line[:300], file=sys.stderr)


def preview(client, view, after=(0, 0, None)):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        message = client.request("resources/read", {"uri": "cua://live/preview"})
        if "result" in message:
            frame, = message["result"]["contents"]
            meta = frame["_meta"]
            if not frame["blob"] or not meta["display_only"] or meta["window"] != view["window"]:
                raise RuntimeError("invalid preview")
            sequence, repaints = meta["sequence"], meta["repaints"]
            if sequence > after[0] and repaints > after[1]:
                digest = hashlib.sha256(frame["blob"].encode()).digest()
                if digest != after[2]:
                    return sequence, repaints, digest
        elif message["error"]["code"] != -32002:
            raise RuntimeError("preview read failed")
        time.sleep(0.1)
    raise TimeoutError("no new preview")


def presented_window(pid):
    # The fixture writes its initial state *before* showing its window.
    # Match the native harness's application_presented boundary. A live
    # session revokes its grant when the app has no windows, so a first
    # computer call cannot double as a readiness probe.
    probe = """
import AppKit
let pid = Int32(CommandLine.arguments.last!)!
let deadline = Date(timeIntervalSinceNow: 30)
while Date() < deadline {
    guard let app = NSRunningApplication(processIdentifier: pid) else { exit(2) }
    if app.isFinishedLaunching,
       let rows = CGWindowListCopyWindowInfo(
           [.optionOnScreenOnly, .excludeDesktopElements], kCGNullWindowID
       ) as? [[String: Any]],
       let window = rows.first(where: {
           ($0[kCGWindowOwnerPID as String] as? Int32) == pid &&
           ($0[kCGWindowLayer as String] as? Int) == 0
       }), let id = window[kCGWindowNumber as String] as? UInt32 {
        print(id)
        exit(0)
    }
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.1))
}
exit(3)
"""
    return int(subprocess.check_output(
        ["xcrun", "swift", "-", str(pid)], input=probe, text=True, timeout=90
    ))


def run(app, fixture, work):
    state = work / "appkit.json"
    proc = subprocess.Popen([fixture], env={**os.environ, "CUA_APPKIT_TASK_STATE": str(state)})
    try:
        deadline = time.monotonic() + 30
        while not state.exists() and time.monotonic() < deadline and proc.poll() is None:
            time.sleep(0.1)
        first = json.loads(state.read_text())
        if first["pid"] != proc.pid or first["counter"] != 0:
            raise RuntimeError("incorrect fixture state")
        window = presented_window(proc.pid)
        print(f"AppKit presented window {window} for PID {proc.pid}", flush=True)
        with launch(app, proc.pid, work) as client:
            client.request("initialize", {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "appkit-smoke", "version": "1"},
            })
            view = computer(client, {"window": window})
            if view["window"] != window:
                raise RuntimeError("wrong AppKit window")
            if view["source"] != "ScreenCaptureKit":
                raise RuntimeError("native ScreenCaptureKit stream unavailable")
            preview(client, view)
            # Leave the client idle across a permission heartbeat, as it
            # would be while a turn-based model reads the first image.
            time.sleep(1.2)
            ready = computer(client, {"window": window})
            history = ready["timeline"]["history"]
            print(f"Second view after idle, window change at {ready['timeline']['window_change_ms']} ms",
                  flush=True)
            if (ready["source"] != view["source"] or ready["view"] != view["view"] + 1
                    or ready["window"] != window or history["window"] != window or history["ended"]):
                raise RuntimeError("stream failed to survive between turns")
            initial = preview(client, ready)
            result = computer(client, {
                "view": ready["view"],
                "actions": [{"click": "Increment"}, {"expect": "counter=1"}],
            })
            next_frame = preview(client, result, initial)
            computer(client, {"stop": True})
            final = json.loads(state.read_text())
            if result["completed"] != 2 or final["pid"] != proc.pid or final["counter"] != 1:
                raise RuntimeError("missing receipt or incorrect independent counter")
            print(f"{view['source']} previews {initial[0]} -> {next_frame[0]}, "
                  f"native repaints {initial[1]} -> {next_frame[1]}, AppKit counter 0 -> 1")
            if result["source"] != "ScreenCaptureKit" or result["window"] != window:
                raise RuntimeError("native ScreenCaptureKit stream unavailable")
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as temp:
        run(Path(sys.argv[1]).resolve(strict=True), Path(sys.argv[2]).resolve(strict=True), Path(temp))
