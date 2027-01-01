# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Solid GTK windows and a screensaver service on an isolated X11 bus."""

import json
from pathlib import Path
import sys

import dbus
import dbus.service
import gi
from dbus.mainloop.glib import DBusGMainLoop

gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import Gdk, GdkX11, GLib, Gtk  # noqa: E402


role = sys.argv[1]
root = Path(sys.argv[2])
windows = []
app = "VisibilityVault" if role == "private" else "VisibilityControl"
GLib.set_prgname(app)


class Saver(dbus.service.Object):
    @dbus.service.method("org.freedesktop.ScreenSaver", out_signature="b")
    def GetActive(self):
        return (root / "locked").exists()


def record(*_args):
    (root / "received-input").touch()
    return False


def show(title, x, color, *, backdrop=False):
    window = Gtk.Window(title=title)
    # Only one sibling identifies the app by this WM_CLASS instance.
    instance = "VaultCompanion" if title == "Green sibling" else app
    window.set_wmclass(instance, app)
    if backdrop:
        window.set_keep_below(True)
        window.set_default_size(520, 300)
        window.move(x, 140)
    else:
        window.set_default_size(260, 200)
        window.move(x, 180)
    window.add_events(Gdk.EventMask.BUTTON_PRESS_MASK | Gdk.EventMask.KEY_PRESS_MASK)
    window.connect("button-press-event", record)
    window.connect("key-press-event", record)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    surface = Gtk.EventBox()
    surface.connect("button-press-event", record)
    rgb = Gdk.RGBA()
    rgb.parse(color)
    surface.override_background_color(Gtk.StateFlags.NORMAL, rgb)
    box.pack_start(surface, True, True, 0)
    field = Gtk.Entry()
    field.set_text("Accessible fixture text")
    field.connect("changed", record)
    box.pack_start(field, False, False, 0)
    window.add(box)
    window.show_all()
    windows.append(window)
    return window


if role == "control":
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    name = dbus.service.BusName("org.freedesktop.ScreenSaver", bus=bus, do_not_queue=True)
    saver = Saver(name, "/org/freedesktop/ScreenSaver")
    show("Public control", 820, "#0000ff")
    show("Public backdrop", 30, "#0000ff", backdrop=True)
else:
    show("Green sibling", 240, "#00ff00")
    show("Private sentinel", 60, "#ff00ff").present()


def ready():
    print(json.dumps([GdkX11.X11Window.get_xid(w.get_window()) for w in windows]), flush=True)
    return False


GLib.timeout_add(250, ready)
GLib.timeout_add_seconds(120, Gtk.main_quit)
Gtk.main()
