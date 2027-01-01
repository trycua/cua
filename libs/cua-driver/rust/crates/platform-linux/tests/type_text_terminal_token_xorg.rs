// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background `type_text` with the `element_token` of a terminal widget. VTE
//! exposes no EditableText, so the targeted AT-SPI write always fails; the
//! text must still reach that terminal through its pty. Runs on Xvfb + a
//! window manager:
//!
//! `DISPLAY=:0 cargo test -p platform-linux --test type_text_terminal_token_xorg -- --ignored --nocapture`
//!
//! Requires AT-SPI, xdotool and Python 3 with PyGObject and VTE 2.91.

#![cfg(target_os = "linux")]

mod common;

use common::*;
use serde_json::json;

const VTE_FIXTURE: &str = r#"
import json, os, sys
# The driver knows a terminal by its process name.
if sys.orig_argv[0] != "xfce4-terminal":
    os.execv(sys.executable, ["xfce4-terminal"] + sys.orig_argv[1:])
import gi
gi.require_version("Gtk", "3.0"); gi.require_version("Vte", "2.91")
from gi.repository import Gtk, GLib, Vte
TITLE, OUT = sys.argv[1], sys.argv[2]
win = Gtk.Window(title=TITLE); win.set_default_size(420, 300)
term = Vte.Terminal(); win.add(term)
term.spawn_async(Vte.PtyFlags.DEFAULT, None, ["/bin/sh", "-c", 'exec cat > "$0"', OUT + ".typed"],
                 None, GLib.SpawnFlags.DEFAULT, None, None, -1, None, None)
def dump():
    typed = open(OUT + ".typed").read() if os.path.exists(OUT + ".typed") else None
    with open(OUT + ".tmp", "w") as f: json.dump({"typed": typed}, f)
    os.replace(OUT + ".tmp", OUT); return True
GLib.timeout_add(50, dump)
win.show_all(); term.grab_focus(); Gtk.main()
"#;

#[test]
#[ignore = "needs an X11 session with a window manager, AT-SPI, xdotool and VTE 2.91"]
fn background_type_text_into_a_terminal_token_reaches_its_pty() {
    let dir = tempfile::tempdir().unwrap();
    let registry = platform_linux::registry::build_registry();
    let fixture = Fixture::start(VTE_FIXTURE, &[], dir.path(), "cua-vte-token");
    let state = runtime().block_on(registry.invoke(
        "get_window_state",
        json!({"pid": fixture.pid(), "window_id": fixture.window, "tree_format": "elements"}),
    ));
    let structured = state.structured_content.expect("get_window_state");
    let terminal = structured["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["role"] == "terminal")
        .unwrap_or_else(|| panic!("no terminal element: {structured}"));

    let result = runtime().block_on(registry.invoke(
        "type_text",
        json!({"pid": fixture.pid(), "window_id": fixture.window,
               "element_token": terminal["element_token"], "text": "hello\n",
               "delivery_mode": "background"}),
    ));
    let after = fixture.settled();
    eprintln!("{} state {after}", summary(&result));
    assert_ne!(result.is_error, Some(true), "{}", summary(&result));
    assert_eq!(after["typed"], "hello\n");
}
