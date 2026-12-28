// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! trycua/cua#10515: background `type_text` with the `element_token` of a
//! read-only GTK 4 entry wrote "hello" into the focused editable entry and
//! reported "confirmed". A targeted AT-SPI write that does not land must not
//! fall through to routes that type into whichever field holds focus. Runs on
//! Xvfb + a window manager:
//!
//! `DISPLAY=:0 cargo test -p platform-linux --test type_text_readonly_gtk_xorg -- --ignored --nocapture`
//!
//! Requires AT-SPI (`gsettings set org.gnome.desktop.interface
//! toolkit-accessibility true`), xdotool and Python 3 with PyGObject and
//! GTK 4.

#![cfg(target_os = "linux")]

mod common;

use common::*;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const GTK4_READONLY_FIXTURE: &str = r#"
import json, os, sys, gi
os.environ["GTK_A11Y"] = "atspi"
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, GLib

MODE, TITLE, OUT = sys.argv[1], sys.argv[2], sys.argv[3]

def activate(app):
    win = Gtk.ApplicationWindow(application=app)
    win.set_title(TITLE)
    win.set_default_size(420, 160)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=12)
    entry_a = Gtk.Entry()
    entry_b = Gtk.Entry()
    entry_b.set_editable(MODE != "readonly")
    box.append(entry_a)
    box.append(entry_b)
    def dump():
        if MODE == "toggle" and os.path.exists(OUT + ".readonly"):
            entry_b.set_editable(False)
        state = {"a": entry_a.get_text(), "b": entry_b.get_text(),
                 "b_editable": entry_b.get_editable(), "active": win.is_active()}
        with open(OUT + ".tmp", "w") as f:
            json.dump(state, f)
        os.replace(OUT + ".tmp", OUT)
        return True
    GLib.timeout_add(50, dump)
    win.set_child(box)
    win.present()
    entry_a.grab_focus()

app = Gtk.Application(application_id="ai.cua.test.gtk4-readonly")
app.connect("activate", activate)
raise SystemExit(app.run([]))
"#;

fn entry_tokens(
    registry: &cua_driver_core::tool::ToolRegistry,
    fixture: &Fixture,
) -> (Value, Value) {
    let state = runtime().block_on(registry.invoke(
        "get_window_state",
        json!({"pid": fixture.pid(), "window_id": fixture.window, "tree_format": "elements"}),
    ));
    let structured = state
        .structured_content
        .expect("get_window_state structured");
    let elements = structured["elements"].as_array().expect("elements");
    let entries: Vec<Value> = elements
        .iter()
        .filter(|element| {
            let role = element["role"].as_str().unwrap_or("").to_ascii_lowercase();
            matches!(role.as_str(), "entry" | "text" | "text box")
        })
        .cloned()
        .collect();
    assert_eq!(entries.len(), 2, "expected two entries: {structured}");
    (
        entries[0]["element_token"].clone(),
        entries[1]["element_token"].clone(),
    )
}

fn type_text(
    registry: &cua_driver_core::tool::ToolRegistry,
    fixture: &Fixture,
    token: &Value,
    text: &str,
) -> cua_driver_core::protocol::ToolResult {
    runtime().block_on(registry.invoke(
        "type_text",
        json!({"pid": fixture.pid(), "window_id": fixture.window,
               "element_token": token, "text": text, "delivery_mode": "background"}),
    ))
}

fn wait_until_b_is_read_only(fixture: &Fixture) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if fixture.read()["b_editable"] == json!(false) {
            return;
        }
        assert!(Instant::now() < deadline, "entry B stayed editable");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "needs an X11 session with a window manager, AT-SPI, xdotool and GTK 4"]
fn background_type_text_into_a_read_only_entry_refuses_without_touching_focus() {
    let dir = tempfile::tempdir().unwrap();
    let registry = platform_linux::registry::build_registry();

    for mode in ["readonly", "toggle"] {
        let fixture = Fixture::start(
            GTK4_READONLY_FIXTURE,
            &[mode],
            dir.path(),
            &format!("cua-gtk4-{mode}"),
        );
        fixture.activate();
        let (_, entry_b) = entry_tokens(&registry, &fixture);
        if mode == "toggle" {
            let control = format!("{}.readonly", fixture.state.display());
            std::fs::write(control, b"").unwrap();
            wait_until_b_is_read_only(&fixture);
        }

        let result = type_text(&registry, &fixture, &entry_b, "hello");
        let after = fixture.settled();
        eprintln!("{mode}: {} state {after}", summary(&result));
        assert!(is_refusal(&result), "{mode}: {}", summary(&result));
        let detail = result.structured_content.as_ref().unwrap()["detail"].to_string();
        assert!(detail.contains("globally focused widget"), "{detail}");
        assert_eq!(after["a"], "", "{mode}: the focused entry took the text");
        assert_eq!(after["b"], "", "{mode}: the read-only entry took the text");
    }
}

#[test]
#[ignore = "needs an X11 session with a window manager, AT-SPI, xdotool and GTK 4"]
fn background_type_text_into_an_editable_entry_writes_only_the_named_entry() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(
        GTK4_READONLY_FIXTURE,
        &["editable"],
        dir.path(),
        "cua-gtk4-editable",
    );
    let registry = platform_linux::registry::build_registry();
    fixture.activate();
    let (_, entry_b) = entry_tokens(&registry, &fixture);

    let result = type_text(&registry, &fixture, &entry_b, "hello");
    let after = fixture.settled();
    eprintln!("editable: {} state {after}", summary(&result));
    assert_ne!(result.is_error, Some(true), "{}", summary(&result));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["effect"],
        "confirmed"
    );
    assert_eq!(after["a"], "", "the focused entry took the text");
    assert_eq!(
        after["b"], "hello",
        "the named editable entry missed the text"
    );
}
