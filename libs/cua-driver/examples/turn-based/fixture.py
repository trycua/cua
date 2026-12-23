# SPDX-License-Identifier: MIT
# Copyright (c) 2026 Cua AI, Inc.

"""Private GTK target. The parent arms one delayed transition at a time."""

import sys

import gi

gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, GLib, Gtk

window = Gtk.Window(title="Turn fixture")
window.set_default_size(360, 160)
button = Gtk.Button(label="Waiting")
box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
window.add(box)
box.add(button)
for i in range(int(sys.argv[1])):
    box.add(Gtk.Button(label=f"Other {i}"))
notes = Gtk.Entry()
notes.get_accessible().set_name("Notes")
notes.set_placeholder_text("Notes")
box.add(notes)
clicks = []


def confirm():
    dialog = Gtk.Dialog(title="Confirm review", transient_for=window, modal=True)
    dialog.add_button("Dismiss", Gtk.ResponseType.CANCEL)
    dialog.connect("response", lambda child, _: child.destroy())
    dialog.show_all()
    return False


def edited(entry):
    if entry.get_text():
        GLib.timeout_add(200, confirm)


def clicked(widget):
    clicks.append(widget.get_label())
    if widget.get_label() == "Review":
        confirm()
        return
    widget.set_label(
        {"Continue": "Completed", "Completed": "Finished"}.get(widget.get_label(), "Unexpected")
    )


button.connect("clicked", clicked)
notes.connect("changed", edited)
window.show_all()
print(GdkX11.X11Window.get_xid(window.get_window()), flush=True)


pending = None


def reveal(name):
    global pending
    pending = None
    button.set_label(name)


def arm(*_):
    global pending
    line = sys.stdin.readline()
    if not line:
        Gtk.main_quit()
        return False
    if line.strip() == "log":
        print(" ".join(clicks), flush=True)
        return True
    delay, name = line.strip().split()
    if pending is not None:
        GLib.source_remove(pending)
        pending = None
    button.set_label("Waiting")
    if int(delay) > 0:
        pending = GLib.timeout_add(int(delay), reveal, name)
    elif int(delay) == 0:
        button.set_label(name)
    print("armed", flush=True)
    return True


GLib.io_add_watch(sys.stdin, GLib.IO_IN | GLib.IO_HUP, arm)
Gtk.main()
