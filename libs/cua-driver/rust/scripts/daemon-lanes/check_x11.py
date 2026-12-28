#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.
"""Opt-in, read-only check of a private GTK window. Run under agent-test gui."""

import base64
import contextlib
import json
import os
import socket
import subprocess
import sys
import time

from run import checked, daemon_session, line, start, uds


def fixture():
    import gi

    gi.require_version("Gtk", "3.0")
    gi.require_version("GdkX11", "3.0")
    from gi.repository import GdkX11, GLib, Gtk

    ui = Gtk.Window(title="Cua capture test")
    ui.set_default_size(600, 400)
    label = Gtk.Label(label="Private test frame")
    ui.add(label)
    ui.show_all()
    dialog = Gtk.Dialog(title="Test modal", transient_for=ui, modal=True)

    def change(*_):
        change = sys.stdin.readline().strip()
        if change == "repaint":
            label.set_label("Updated test frame")
        elif change == "dialog":
            dialog.show_all()
        else:
            Gtk.main_quit()
            return False
        return True

    GLib.io_add_watch(sys.stdin, GLib.IO_IN, change)
    print(GdkX11.X11Window.get_xid(ui.get_window()), flush=True)
    Gtk.main()


def rpc(key, method, params=None):
    return line(dict(jsonrpc="2.0", id=key, method=method, params=params or {}))


@contextlib.contextmanager
def native(path, surface):
    with uds(path) as sock, sock.makefile("rb") as reader:
        sock.settimeout(30)
        sock.sendall(line(dict(method="session_begin", args=dict(version=1, surface=surface))))
        first, fds, _, _ = socket.recv_fds(sock, 1, 1)
        assert first == b" " and len(fds) == 1
        with os.fdopen(fds[0], "rb") as fd:
            assert checked(json.loads(reader.readline()))["version"] == 1
            sock.sendall(rpc(1, "initialize"))
            expected = 0

            def receive():
                nonlocal expected
                raw = reader.readline()
                assert raw, "unexpected EOF"
                record = json.loads(raw)
                expected += 1
                assert record["q"] == expected
                return record

            checked(receive()["reply"])
            yield sock.sendall, receive, fd.fileno()


def screenshot(path, tool):
    # This connection makes exactly one observation, with no subscription
    # and no overwrites. Concurrent consumers must use FrameReader::copy_into.
    with native(path, dict(kind="tools", text_only=False)) as (send, receive, fd):
        send(rpc(2, "tools/call", tool))
        reply = receive()["reply"]
        blocks = checked(reply)["content"]
        frame = next(b["data"] for b in blocks if b["type"] == "image")
        assert frame["s"] == 1 and frame["i"] == 0 and frame["o"] == 64
        assert (frame["w"], frame["h"]) == (600, 400)
        data = os.pread(fd, frame["n"], frame["o"])
        assert len(data) == frame["n"] and data.startswith((b"\xff\xd8", b"\x89PNG"))
        assert base64.b64encode(data) not in line(reply), "duplicate pixels in control JSON"
        return data


def check(binary):
    pipes = dict(stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    with (
        daemon_session(binary, private_x11=True) as (_, path, _, env),
        start(sys.executable, "-B", __file__, "fixture", env=env, **pipes) as window,
    ):
        xid = int(window.stdout.readline())
        time.sleep(0.5)
        args = dict(
            window_id=xid,
            pid=window.pid,
            include_screenshot=True,
            include_accessibility_tree=False,
            max_image_dimension=1024,
        )
        tool = dict(name="get_window_state", arguments=args)
        original = screenshot(path, tool)
        for flags in ([], ["--text-only"]):
            with start(
                binary, "mcp", "--legacy-mcp", "--socket", path, *flags, env=env, **pipes
            ) as proxy:

                def request(command):
                    proxy.stdin.write(command)
                    proxy.stdin.flush()
                    return checked(json.loads(proxy.stdout.readline()))

                request(rpc(1, "initialize"))
                if flags:
                    # Explicitly ask for pixels as well as the tree. The
                    # text-only session must still suppress every image.
                    args["include_accessibility_tree"] = True
                blocks = request(rpc(2, "tools/call", tool))["content"]
                if flags:
                    assert blocks and all(b["type"] == "text" for b in blocks)
                    print("Text-only MCP suppressed the requested screenshot")
                else:
                    encoded = next(b["data"] for b in blocks if b["type"] == "image")
                    assert original == base64.b64decode(encoded, validate=True)
                    print(f"Matched {len(original)} image bytes across the ring and MCP")

        with native(path, dict(kind="live", pid=window.pid, foreground=False)) as (
            send,
            receive,
            _,
        ):
            send(rpc(2, "desktop/watch"))
            assert checked(receive()["reply"])["watching"]
            send(rpc(3, "tools/call", dict(name="computer", arguments={})))
            seen = set()
            for _ in range(128):
                try:
                    event = receive()
                except TimeoutError as error:
                    raise AssertionError(f"watch stalled after {sorted(seen)}") from error
                seen.update(event)
                if "reply" in event:
                    checked(event["reply"])
                    window.stdin.write(b"repaint\n")
                    window.stdin.flush()
                if "focus" in event:
                    assert event["focus"]["window"] in (None, xid)
                if "frame" in event:
                    assert event["frame"]["w_id"] == xid
                    if event["frame"]["e"] and "dialog" not in seen:
                        seen.add("dialog")
                        window.stdin.write(b"dialog\n")
                        window.stdin.flush()
                if "interrupted" in event and "dialog" in seen:
                    assert event["interrupted"]["reason"] in ("modal", "structure")
                    break
            assert {"focus", "windows", "frame", "reply", "dialog", "interrupted"} <= seen, seen
            send(rpc(4, "stop"))
            for _ in range(32):
                event = receive()
                if "reply" in event:
                    assert event["reply"]["id"] == 4 and checked(event["reply"])["stopped"]
                    print("Observed focus, window map, frame, modal interruption and Stop")
                    return
            raise AssertionError("missing Stop")


if __name__ == "__main__":
    if not __debug__ or "xvfb-run." not in os.environ.get("XAUTHORITY", ""):
        raise SystemExit("Requires assertions and a private xvfb-run display")
    if sys.argv[1] == "fixture":
        fixture()
    else:
        check(sys.argv[1])
