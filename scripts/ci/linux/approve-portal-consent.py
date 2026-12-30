#!/usr/bin/env python3
"""Answer one of the desktop portal's consent dialogs as this session's user.

For disposable E2E sessions only. A user consents once and the portal keeps the
grant; a headless session has nobody to press the button, so this presses it,
through the accessibility tree of the real dialog. Nothing is stubbed: a dialog
that changes or never opens fails the run.
"""

import argparse
import sys
import time

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi, GLib  # noqa: E402

# (portal backend, request) -> (switch that must be on, button that grants).
# KDE grants a screen cast by picking the screen; KWin names its headless one.
DIALOGS = {
    ("xdg-desktop-portal-gnome", "input"): ("Allow Remote Interaction", "Share"),
    ("xdg-desktop-portal-kde", "input"): ("Allow restoring on future sessions", "Approve"),
    ("xdg-desktop-portal-kde", "screen-cast"): ("Allow restoring on future sessions", "Virtual-0"),
}
MAX_DEPTH = 40


def descendants(node, depth=0):
    yield node
    if depth >= MAX_DEPTH:
        return
    try:
        count = node.get_child_count()
    except GLib.Error:
        return
    for index in range(count):
        try:
            child = node.get_child_at_index(index)
        except GLib.Error:
            continue
        if child is not None:
            yield from descendants(child, depth + 1)


def describe(node):
    """Role, name and states, or None for a node that closed meanwhile."""
    try:
        node.clear_cache_single()
        return node.get_role_name(), node.get_name() or "", node.get_state_set()
    except GLib.Error:
        return None


def try_approve(backend, switch, button):
    """Take the next step in the dialog. True once consent was given."""
    desktop = Atspi.get_desktop(0)
    for index in range(desktop.get_child_count()):
        app = desktop.get_child_at_index(index)
        if app is None or app.get_name() != backend:
            continue
        switched_on, grant = False, None
        for node in descendants(app):
            described = describe(node)
            if described is None:
                continue
            role, name, states = described
            if role == "check box" and name == switch:
                if not states.contains(Atspi.StateType.CHECKED):
                    node.do_action(0)
                    return False
                switched_on = True
            elif role in ("push button", "button") and name == button:
                if states.contains(Atspi.StateType.SENSITIVE):
                    grant = node
        if switched_on and grant is not None:
            return grant.do_action(0)
    return False


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend")
    parser.add_argument("request")
    parser.add_argument("--timeout", type=float, default=20.0)
    args = parser.parse_args()
    if (args.backend, args.request) not in DIALOGS:
        parser.error(f"no known {args.request} dialog for {args.backend}")
    switch, button = DIALOGS[args.backend, args.request]
    deadline = time.monotonic() + args.timeout
    while time.monotonic() < deadline:
        try:
            if try_approve(args.backend, switch, button):
                print(f"approved the {args.request} dialog of {args.backend}")
                return 0
        except GLib.Error as error:
            print(f"retrying: {error.message}", file=sys.stderr)
        time.sleep(0.2)
    print(f"no {args.request} dialog of {args.backend} could be approved", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
