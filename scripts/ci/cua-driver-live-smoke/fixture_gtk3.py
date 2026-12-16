#!/usr/bin/env python3
"""GTK3 window for the cua-driver live smoke: a text entry, two buttons, a
dropdown combo box, an editable combo box and an empty dropdown combo box,
each with a label that echoes its state so a fresh snapshot can verify every
action."""

import sys

import gi

gi.require_version("Gtk", "3.0")
from gi.repository import Gtk  # noqa: E402


def named(widget, name):
    widget.get_accessible().set_name(name)
    return widget


def main():
    win = Gtk.Window(title="Cua Live Smoke")
    win.set_default_size(420, 760)
    win.connect("destroy", Gtk.main_quit)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4)
    box.set_border_width(8)
    win.add(box)

    entry = named(Gtk.Entry(), "Name field")
    status = Gtk.Label(label="Status: idle")
    apply_button = Gtk.Button(label="Apply")
    apply_button.connect(
        "clicked", lambda _b: status.set_text("Applied: " + entry.get_text())
    )

    count = Gtk.Label(label="Count: 0")
    clicks = {"n": 0}

    def increment(_button):
        clicks["n"] += 1
        count.set_text(f"Count: {clicks['n']}")

    increment_button = Gtk.Button(label="Increment")
    increment_button.connect("clicked", increment)
    bar = Gtk.MenuBar()
    counter = Gtk.MenuItem(label="Counter")
    options = Gtk.Menu()
    add = Gtk.MenuItem(label="Add one")
    add.connect("activate", increment)
    options.append(add)
    counter.set_submenu(options)
    bar.append(counter)

    color = Gtk.Label(label="Color: Red")
    color_combo = named(Gtk.ComboBoxText(), "Color")
    for item in ("Red", "Green", "Blue"):
        color_combo.append_text(item)
    color_combo.set_active(0)
    color_combo.connect(
        "changed", lambda c: color.set_text("Color: " + (c.get_active_text() or ""))
    )

    size = Gtk.Label(label="Size: Small")
    size_combo = named(Gtk.ComboBoxText.new_with_entry(), "Size")
    for item in ("Small", "Medium", "Large"):
        size_combo.append_text(item)
    size_combo.set_active(0)
    size_combo.get_child().get_accessible().set_name("Size entry")
    size_combo.connect(
        "changed", lambda c: size.set_text("Size: " + (c.get_active_text() or ""))
    )

    # No options at all: set_value must refuse, never fail or leave a popup.
    empty = Gtk.Label(label="Empty: none")
    empty_combo = named(Gtk.ComboBoxText(), "Empty")
    empty_combo.connect(
        "changed", lambda c: empty.set_text("Empty: " + (c.get_active_text() or ""))
    )

    for widget in (
        bar, entry, apply_button, status, increment_button, count,
        color_combo, color, size_combo, size, empty_combo, empty,
    ):
        box.pack_start(widget, False, False, 0)
    # Padding rows keep a one-row change small next to the whole tree, as in a
    # real window, so `since` answers with a diff rather than a full read.
    for row in range(1, 16):
        box.pack_start(Gtk.Label(label=f"Row {row}"), False, False, 0)

    win.show_all()
    Gtk.main()


def drag_fixture(log):
    """Two real drag targets. A second window covers only the middle of one path."""
    from gi.repository import Gdk, GLib

    def window(title, x, y, width, height):
        win = Gtk.Window(title=title)
        win.set_decorated(False)
        win.set_default_size(width, height)
        win.move(x, y)
        return win

    target = window("Cua Live Smoke", 80, 80, 460, 280)
    style = Gtk.CssProvider()
    style.load_from_data(b"window { background-color: #345678; }")
    target.get_style_context().add_provider(style, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION)
    blocker = window("Busy window", 320, 180, 200, 80)
    pointer = target.get_display().get_default_seat().get_pointer()
    origin = pointer.get_position()[1:]

    def record(event):
        if not blocker.is_active() or pointer.get_position()[1:] != origin:
            event = "focus or pointer changed"
        print(event, file=log, flush=True)

    def drop(widget, context, x, y, data, info, timestamp, name):
        record(f"{data.get_text()} to {name}")
        Gtk.drag_finish(context, True, False, timestamp)

    rows = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, homogeneous=True)
    overlay = Gtk.Overlay()
    target.add(overlay)
    overlay.add(rows)
    formats = [Gtk.TargetEntry.new("text/plain", Gtk.TargetFlags.SAME_APP, 0)]
    for name in ("Top", "Bottom"):
        row = Gtk.EventBox()
        row.add(Gtk.Label(label=name))
        row.drag_source_set(Gdk.ModifierType.BUTTON1_MASK, formats, Gdk.DragAction.COPY)
        row.drag_dest_set(Gtk.DestDefaults.ALL, formats, Gdk.DragAction.COPY)
        row.connect("drag-begin", lambda *_: record("start"))
        row.connect("drag-data-get", lambda w, ctx, data, *_, item=name: data.set_text(item, -1))
        row.connect("drag-data-received", drop, name)
        rows.pack_start(row, True, True, 0)
    field = named(Gtk.Entry(), "Draft")
    field.set_text("Old")
    field.set_halign(Gtk.Align.CENTER)
    field.set_valign(Gtk.Align.START)
    field.set_margin_top(4)
    def submit(widget):
        if widget.get_text() == "Present":
            # Reproduce a toolkit activating itself just after commit.
            print("present requested", file=log, flush=True)
            GLib.timeout_add(45, target.present)
        else:
            record(f"submitted {widget.get_text()}")

    field.connect("activate", submit)
    field.connect("button-press-event", lambda *_: record("field press"))
    field.connect("key-press-event", lambda _, e: record("partial write") if e.keyval == Gdk.KEY_b else False)
    overlay.add_overlay(field)
    groups = Gtk.TreeStore(str)
    parent = groups.append(None, ["Projects"])
    groups.append(parent, ["Demo"])
    tree = Gtk.TreeView(model=groups)
    tree.append_column(Gtk.TreeViewColumn("Group", Gtk.CellRendererText(), text=0))
    tree.set_headers_visible(False)
    tree.set_halign(Gtk.Align.END)
    tree.set_valign(Gtk.Align.END)
    tree.set_size_request(126, 66)
    tree.connect("row-expanded", lambda *_: record("expanded"))
    tree.connect("row-collapsed", lambda *_: record("collapsed"))
    tree.connect("row-activated", lambda _, path, _col: record(f"opened {groups[path][0]}"))
    overlay.add_overlay(tree)

    def review(_button):
        # Keep the button's handler on the stack until a second action.
        # Synchronously activating it through AT-SPI can strand that bus.
        dialog = Gtk.Dialog(title="Review", transient_for=target, modal=True)
        dialog.set_focus_on_map(False)
        dialog.set_accept_focus(False)
        dialog.add_button("Dismiss", Gtk.ResponseType.CANCEL)
        if dialog.run() == Gtk.ResponseType.CANCEL:
            record("dismissed")
        dialog.destroy()

    button = Gtk.Button(label="Review")
    button.set_halign(Gtk.Align.CENTER)
    button.set_valign(Gtk.Align.END)
    button.connect("button-press-event", lambda *_: record("review press"))
    button.connect("clicked", review)
    overlay.add_overlay(button)

    def request_focus(_button):
        print("activation click", file=log, flush=True)
        GLib.timeout_add(45, target.present)

    activate = Gtk.Button(label="Show window")
    activate.set_halign(Gtk.Align.END)
    activate.set_valign(Gtk.Align.END)
    activate.connect("clicked", request_focus)
    overlay.add_overlay(activate)
    target.show_all()
    busy = Gtk.Entry()
    busy.connect("key-press-event", lambda *_: record("key leaked"))
    busy.connect("changed", lambda *_: record("text leaked"))
    blocker.add(busy)
    blocker.show_all()
    blocker.present()
    # Keep an override-redirect popup over part of the entry. Without it
    # the regular screenshot path only composites intermittently at startup.
    popup = Gtk.Window(type=Gtk.WindowType.POPUP)
    popup.set_accept_focus(False)
    popup.set_default_size(64, 32)
    popup.move(388, 202)
    popup.add(Gtk.Label(label="Menu"))
    popup.show_all()
    Gtk.main()


def check_frame(image):
    """Check an uncovered point, one behind the entry and one behind the popup."""
    from gi.repository import GdkPixbuf

    loader = GdkPixbuf.PixbufLoader()
    loader.write(image)
    loader.close()
    pixels = loader.get_pixbuf()
    for x in (90, 270, 340):
        offset = 138 * pixels.get_rowstride() + x * pixels.get_n_channels()
        if pixels.get_pixels()[offset:offset + 3] != bytes.fromhex("345678"):
            raise RuntimeError(f"incorrect target pixels at ({x}, 138)")


if __name__ == "__main__" and sys.argv[1:2] == ["--check-frame"]:
    check_frame(sys.stdin.buffer.read())
elif __name__ == "__main__" and sys.argv[1:2] == ["--drag"]:
    with open(sys.argv[2], "w", encoding="utf-8") as log:
        drag_fixture(log)
elif __name__ == "__main__":
    main()
