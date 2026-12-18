// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

mod common;

use common::{runtime, Fixture};
use serde_json::json;
use std::time::{Duration, Instant};

const DIALOG: &str = r#"
import gi, sys, time
from pathlib import Path
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk, GLib

mode, title, state = sys.argv[1:]
parent = Gtk.Window(title="Editor")
parent.add(Gtk.Button(label="Parent control"))
parent.show_all()
dialog = Gtk.Dialog(title=title, transient_for=parent)
dialog.add_button("Save", Gtk.ResponseType.OK)
dialog.show_all()
Path(state).write_text("{}")
def close_during_walk():
    if not Path(state + ".arm").exists():
        return True
    Path(state + ".blocked").touch()
    deadline = time.monotonic() + 5
    while not Path(state + ".release").exists() and time.monotonic() < deadline:
        time.sleep(0.005)
    getattr(dialog, mode)()
    parent.get_display().sync()
    return False
def minimize_editor():
    if not Path(state + ".minimize").exists():
        return True
    parent.iconify()
    return False
GLib.timeout_add(10, close_during_walk)
GLib.timeout_add(20, minimize_editor)
Gtk.main()
"#;

#[test]
#[ignore = "requires X11, a window manager, AT-SPI and Python GTK 3"]
fn a_dialog_closing_during_the_walk_never_returns_the_parent_controls() {
    let rt = runtime();
    let registry = platform_linux::tools::build_registry(false);
    for mode in ["destroy", "hide"] {
        let dir = tempfile::tempdir().unwrap();
        let dialog = Fixture::start(DIALOG, &[mode], dir.path(), "Save As");
        let read = |xid: u64| {
            rt.block_on(registry.invoke(
                "get_window_state",
                json!({"pid":dialog.pid(), "window_id":xid, "include_screenshot":false,
                       "tree_format":"both", "timeout_ms":2000}),
            ))
        };
        let open = read(dialog.window);
        let tree = open.structured_content.as_ref().unwrap();
        assert!(tree["snapshot_id"].is_string());
        assert!(tree["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["label"] == "Save"));
        let signal = |suffix: &str| dialog.state.with_extension(format!("json.{suffix}"));
        std::fs::write(signal("arm"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !signal("blocked").exists() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let release = signal("release");
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            std::fs::write(release, "").unwrap();
        });
        let result = read(dialog.window);
        closer.join().unwrap();
        assert_eq!(
            result.is_error,
            Some(true),
            "{mode}: {:?}",
            result
                .structured_content
                .as_ref()
                .map(|s| &s["observations"])
        );
        assert!(result.structured_content.is_none());
        let stale = format!(
            "Window target pid {}, window_id {} is stale",
            dialog.pid(),
            dialog.window
        );
        assert!(serde_json::to_string(&result.content)
            .unwrap()
            .contains(&format!("{stale} after accessibility walk")));
        let retry = read(dialog.window);
        assert_eq!(
            retry.is_error,
            Some(true),
            "retry after {mode}: {:?}",
            retry
                .structured_content
                .as_ref()
                .map(|s| &s["observations"])
        );
        assert!(retry.structured_content.is_none());
        assert!(serde_json::to_string(&retry.content)
            .unwrap()
            .contains(&stale));
        let parent = platform_linux::x11::list_windows(Some(dialog.pid()))
            .into_iter()
            .find(|w| w.title == "Editor")
            .unwrap();
        let editor = read(parent.xid).structured_content.unwrap();
        assert!(editor["snapshot_id"].is_string());
        assert!(editor["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["label"] == "Parent control"));
        std::fs::write(signal("minimize"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !platform_linux::x11::list_windows(Some(dialog.pid()))
            .iter()
            .any(|w| w.xid == parent.xid && !w.is_on_screen)
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let minimized = read(parent.xid);
        assert_ne!(minimized.is_error, Some(true), "{minimized:?}");
        assert!(minimized.structured_content.unwrap()["snapshot_id"].is_string());
    }
}
