# SPDX-License-Identifier: MIT
# The real cua-driver (MCP over stdio) against headless KWin with the helper loaded.
# Windows A and B (Wayland) and X (Xwayland) log every key and click they
# receive to argv[2].
import base64
import dbus
import gi
import json
import struct
import subprocess
import sys
import tempfile
import threading
import time

gi.require_version("GdkPixbuf", "2.0")
from gi.repository import GdkPixbuf, GLib  # noqa: E402 (after gi.require_version)

BIN, LOG = sys.argv[1], sys.argv[2]
bus = dbus.SessionBus()
helper = lambda: dbus.Interface(
    bus.get_object("org.cua.KWinTarget", "/org/cua/KWinTarget"), "org.cua.KWinTarget"
)


def kwin_script(source):
    js = tempfile.NamedTemporaryFile("w", suffix=".js", delete=False)
    js.write(source)
    js.close()
    s = dbus.Interface(bus.get_object("org.kde.KWin", "/Scripting"), "org.kde.kwin.Scripting")
    name = "cuatest-%d" % time.monotonic_ns()
    sid = s.loadScript(js.name, name, signature="ss")
    dbus.Interface(
        bus.get_object("org.kde.KWin", f"/Scripting/Script{sid}"), "org.kde.kwin.Script"
    ).run()
    s.unloadScript(name)


def activate(title):
    kwin_script(
        "for (const w of workspace.windowList()) if (w.caption === %s) workspace.activeWindow = w;"
        % json.dumps(title)
    )
    time.sleep(0.3)


def active_title():
    return next((w["title"] for w in json.loads(str(helper().GetWindows())) if w["active"]), None)


class Mcp:
    def __init__(self):
        self.p = subprocess.Popen(
            [BIN, "mcp", "--legacy-mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
        )
        self.n = 0
        self.rpc(
            "initialize",
            {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "kwin-gate-test", "version": "1"},
            },
        )
        self.p.stdin.write(
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"
        )
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.n += 1
        self.p.stdin.write(
            json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params}) + "\n"
        )
        self.p.stdin.flush()
        while True:
            msg = json.loads(self.p.stdout.readline())
            if msg.get("id") == self.n:
                return msg

    def call(self, tool, args):
        r = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        text = " ".join(c.get("text", "") for c in r.get("content", []) if c.get("type") == "text")
        return bool(r.get("isError")), text


def log():
    time.sleep(0.5)
    return open(LOG).read().split("\n")[:-1]


def fresh():
    open(LOG, "w").close()


def complete_png(png, width, height):
    # A truncated PNG can still yield a correctly sized pixbuf, even with no pixels.
    header = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR" + struct.pack(">II", width, height)
    if not png.startswith(header) or not png.endswith(b"\x00\x00\x00\x00IEND\xaeB\x60\x82"):
        return None
    # The driver emits non-interlaced PNGs. An Adam7 preview can fill the whole canvas.
    if len(png) < 33 or png[28] != 0:
        return None
    rows = set()

    def updated(loader, x, y, w, h):
        if x == 0 and w == width:
            rows.update(range(y, y + h))

    loader = GdkPixbuf.PixbufLoader.new_with_type("png")
    loader.connect("area-updated", updated)
    try:
        written = loader.write(png)
    finally:
        closed = loader.close()
    if written and closed and len(rows) == height:
        return loader.get_pixbuf()
    return None


def click_with_capture(window):
    # A click test only exercises screenshot coordinates after a valid capture.
    reply = d.rpc(
        "tools/call",
        {
            "name": "get_window_state",
            "arguments": {
                "pid": window["pid"],
                "window_id": window["window_id"],
                "include_accessibility_tree": False,
                "max_image_dimension": 0,
            },
        },
    )
    capture = reply.get("result") if "error" not in reply else None
    if not isinstance(capture, dict) or capture.get("isError", False) is not False:
        return True, "get_window_state failed", []
    state = capture.get("structuredContent")
    if not isinstance(state, dict) or state.get("screenshot_frame_valid") is not True:
        return True, "get_window_state: invalid screenshot frame", []
    for field in ("pid", "window_id"):
        if type(state.get(field)) is not int or state[field] != window[field]:
            return True, f"get_window_state: unexpected {field}", []
    content = capture.get("content")
    if not isinstance(content, list):
        return True, "get_window_state: missing PNG", []
    image = next(
        (item for item in content if isinstance(item, dict) and item.get("type") == "image"), {}
    )
    data = image.get("data")
    if image.get("mimeType") != "image/png" or not isinstance(data, str) or not data:
        return True, "get_window_state: missing PNG", []
    try:
        png = base64.b64decode(data, validate=True)
        pixbuf = complete_png(png, window["width"], window["height"])
    except (ValueError, GLib.Error):
        return True, "get_window_state: invalid PNG", []
    if pixbuf is None:
        return True, "get_window_state: incomplete, interlaced or wrong-sized PNG", []
    activate("B")
    fresh()
    err, text = d.call(
        "click",
        {
            "pid": window["pid"],
            "window_id": window["window_id"],
            "x": window["width"] // 2,
            "y": window["height"] // 2,
            **fg,
        },
    )
    return err, text, log()


results = []


def check(name, ok, detail):
    results.append(ok)
    print(("PASS" if ok else "FAIL"), name, "|", detail, flush=True)


d = Mcp()
for _ in range(30):
    r = d.rpc("tools/call", {"name": "list_windows", "arguments": {}})["result"]
    by = {w.get("title"): w for w in r.get("structuredContent", {}).get("windows", [])}
    if "A" in by and "B" in by and "X" in by:
        break
    time.sleep(0.5)
A, B, X = by["A"], by["B"], by["X"]
fg = {"delivery_mode": "foreground"}

# 1. Typing into A while B is active: A gets the text, B nothing, B active again after.
activate("B")
fresh()
err, text = d.call("type_text", {"pid": A["pid"], "window_id": A["window_id"], "text": "hi", **fg})
got = log()
check(
    "1 type_text into A while B active",
    not err
    and [x for x in got if x.startswith("A key") and x != "A key Shift_L"] == ["A key h", "A key i"]
    and not any(x.startswith("B") for x in got)
    and active_title() == "B",
    (err, text[:200], got, active_title()),
)

# 2. Pixel click on A while B is active.
# The driver takes pixel coordinates only from a screenshot it has read.
err, text, got = click_with_capture(A)
check(
    "2 click on A while B active",
    not err and "A click 1" in got and not any(x.startswith("B") for x in got),
    (err, text[:200], got),
)

# 3. Focus stolen mid-typing: the call fails, nothing reaches B.
activate("B")
fresh()
stop = threading.Event()


def thief():
    time.sleep(0.5)
    while not stop.is_set():
        activate("B")


t = threading.Thread(target=thief)
t.start()
err, text = d.call(
    "type_text",
    {
        "pid": A["pid"],
        "window_id": A["window_id"],
        "text": "abcdefghijklmnopqrst",
        "delay_ms": 120,
        **fg,
    },
)
stop.set()
t.join()
got = log()
check(
    "3 focus stolen mid-typing: refused, B gets nothing",
    err and "input_interrupted" in text and not any(x.startswith("B key") for x in got),
    (err, text[:300], got),
)

# 4. Hotkey into A while B is active.
activate("B")
fresh()
err, text = d.call(
    "press_key", {"pid": A["pid"], "window_id": A["window_id"], "key": "Return", **fg}
)
got = log()
check(
    "4 press_key into A while B active",
    not err and "A key Return" in got and not any(x.startswith("B") for x in got),
    (err, text[:200], got),
)

# 5. Background stays refused on a KWin window.
activate("B")
fresh()
err, text = d.call(
    "click",
    {"pid": A["pid"], "window_id": A["window_id"], "x": A["width"] // 2, "y": A["height"] // 2},
)
got = log()
check("5 background click is refused", err and got == [], (err, text[:200], got))

# 6. Typing into the Xwayland window X while B is active, as for Java apps.
activate("B")
fresh()
err, text = d.call("type_text", {"pid": X["pid"], "window_id": X["window_id"], "text": "hi", **fg})
got = log()
check(
    "6 type_text into Xwayland X while B active",
    not err
    and [x for x in got if x.startswith("X key") and x != "X key Shift_L"] == ["X key h", "X key i"]
    and not any(x.startswith("B") for x in got)
    and active_title() == "B",
    (err, text[:300], got, active_title()),
)

# 7. Pixel click on the Xwayland window X while B is active.
err, text, got = click_with_capture(X)
check(
    "7 click on Xwayland X while B active",
    not err and "X click 1" in got and not any(x.startswith("B") for x in got),
    (err, text[:300], got),
)

# 8. Without the helper's gate, foreground input is refused and nothing is sent.
dbus.Interface(bus.get_object("org.kde.KWin", "/Effects"), "org.kde.kwin.Effects").unloadEffect(
    "cua_kwin_target_helper"
)
time.sleep(0.5)
activate("B")
fresh()
err, text = d.call("type_text", {"pid": A["pid"], "window_id": A["window_id"], "text": "x", **fg})
got = log()
check(
    "8 no gate: refused, nothing sent",
    err and "foreground_unavailable" in text and got == [],
    (err, text[:300], got),
)

print("driver suite", sum(results), "/", len(results), flush=True)
d.p.terminate()
if not all(results):
    sys.exit(1)
