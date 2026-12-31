// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value` on Linux X11 clicks a field that has no accessibility write
//! route. The click must go where the field is when the call runs, never into
//! another window: a field that left its window since the snapshot is refused
//! before any input (#7945).
//!
//! The fixture's custom field follows the one in #8596 by only21mil.
//!
//! `#[ignore]`: needs an X11 display with a window manager, AT-SPI and GTK 3.
//! Run on a throwaway display, because it sends real clicks and keys:
//!   cargo test -p cua-driver-e2e --test x11_set_value_off_window_linux_test \
//!     -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use cua_driver_testkit::{ax, spawn_in_job, Driver, McpDriver, ToolResponse};
use serde_json::{json, Value};
use tempfile::TempDir;

/// A large text window behind the target that records what reaches it.
const BYSTANDER_PY: &str = r#"
import json, os, sys
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import GLib, Gtk

state_path = sys.argv[1]
win = Gtk.Window(title="CuaOffWindowBystander")
win.set_default_size(1200, 700)
win.move(20, 20)
view = Gtk.TextView()
win.add(view)
clicks = [0]

def on_click(*_):
    clicks[0] += 1
    return False

view.connect("button-press-event", on_click)
win.show_all()

def report():
    buf = view.get_buffer()
    with open(state_path + ".tmp", "w") as f:
        json.dump({"text": buf.get_text(*buf.get_bounds(), True), "clicks": clicks[0]}, f)
    os.replace(state_path + ".tmp", state_path)
    return True

GLib.timeout_add(60, report)
GLib.timeout_add_seconds(120, Gtk.main_quit)
Gtk.main()
"#;

/// A form with one control that can only be filled by clicking it.
/// argv: state file, control file, `field` or `combo`, `scroll` or `canvas`,
/// the control's distance from the top of the content.
const TARGET_PY: &str = r#"
import json, os, sys
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("Gdk", "3.0")
gi.require_version("Atk", "1.0")
from gi.repository import Atk, Gdk, GLib, Gtk

state_path, ctrl_path, kind, layout = sys.argv[1:5]
top = int(sys.argv[5])
win = Gtk.Window(title="CuaOffWindowTarget")
win.set_default_size(420, 300)
win.move(100, 100)
typed = [""]
clicks = [0]

if kind == "combo":
    control = Gtk.Button(label="Current")
    control.get_accessible().set_role(Atk.Role.COMBO_BOX)
    control.connect("clicked", lambda _: clicks.__setitem__(0, clicks[0] + 1))
else:
    control = Gtk.Label(label="")
    control.set_can_focus(True)
    control.set_selectable(True)
    control.get_accessible().set_role(Atk.Role.PUSH_BUTTON)

    def on_key(_widget, event):
        if event.state & Gdk.ModifierType.CONTROL_MASK:
            typed[0] = ""
            return True
        code = Gdk.keyval_to_unicode(event.keyval)
        if code and chr(code).isprintable():
            typed[0] += chr(code)
            control.set_text(typed[0])
            return True
        return False

    control.connect("key-press-event", on_key)
control.get_accessible().set_name("BlockerControl")
control.set_size_request(340, 36)

def spacer(height):
    area = Gtk.DrawingArea()
    area.set_size_request(380, height)
    return area

if layout == "canvas":
    # Positions the control itself, so like web content it reports a real
    # position even when that position is outside the window.
    canvas = Gtk.Layout()
    canvas.put(control, 0, top)
    win.add(canvas)
else:
    scroller = Gtk.ScrolledWindow()
    # An explicit viewport: focus does not scroll the control into view.
    viewport = Gtk.Viewport()
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
    for child in (spacer(top), control, spacer(900)):
        box.pack_start(child, False, False, 0)
    viewport.add(box)
    scroller.add(viewport)
    win.add(scroller)
win.show_all()
win.present()

def tick():
    if os.path.exists(ctrl_path):
        with open(ctrl_path) as f:
            command = f.read().strip()
        os.unlink(ctrl_path)
        if command == "scroll":
            scroller.get_vadjustment().set_value(600)
        elif command == "move":
            win.move(700, 450)
        elif command == "shrink":
            win.resize(420, 80)
    with open(state_path + ".tmp", "w") as f:
        json.dump({"text": typed[0], "clicks": clicks[0]}, f)
    os.replace(state_path + ".tmp", state_path)
    return True

GLib.timeout_add(60, tick)
GLib.timeout_add_seconds(120, Gtk.main_quit)
Gtk.main()
"#;

struct PyApp {
    child: Child,
    state: PathBuf,
    ctrl: PathBuf,
}

impl PyApp {
    fn spawn(dir: &TempDir, name: &str, code: &str, args: &[&str]) -> Self {
        let state = dir.path().join(format!("{name}.state"));
        let ctrl = dir.path().join(format!("{name}.ctrl"));
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.arg("-c").arg(code).arg(&state);
        if !args.is_empty() {
            cmd.arg(&ctrl).args(args);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let child = spawn_in_job(&mut cmd).unwrap_or_else(|e| panic!("spawn {name}: {e}"));
        let app = Self { child, state, ctrl };
        app.state();
        app
    }

    fn state(&self) -> Value {
        wait_for("fixture state", || {
            serde_json::from_str(&fs::read_to_string(&self.state).ok()?).ok()
        })
    }

    fn command(&self, command: &str) {
        fs::write(&self.ctrl, command).expect("write fixture command");
        wait_for("fixture command", || (!self.ctrl.exists()).then_some(()));
        thread::sleep(Duration::from_millis(400));
    }
}

impl Drop for PyApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = ready() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

struct Outcome {
    response: ToolResponse,
    target: Value,
    bystander: Value,
}

/// Snapshot the control, change the window as `command` says, then `set_value`.
fn run(driver: &mut McpDriver, fixture: [&str; 3], command: Option<&str>) -> Outcome {
    let dir = TempDir::new().expect("create fixture dir");
    let bystander = PyApp::spawn(&dir, "bystander", BYSTANDER_PY, &[]);
    let target = PyApp::spawn(&dir, "target", TARGET_PY, &fixture);
    let pid = target.child.id();
    let window_id = wait_for("target window", || {
        driver.call("list_windows", json!({})).structured()["windows"]
            .as_array()?
            .iter()
            .find(|window| window["pid"].as_u64() == Some(pid.into()))?["window_id"]
            .as_u64()
    });
    thread::sleep(Duration::from_millis(500));
    let state = driver.call(
        "get_window_state",
        json!({ "pid": pid, "window_id": window_id, "include_screenshot": false }),
    );
    let index = ax::element_index_containing(state.tree_text(), "BlockerControl")
        .unwrap_or_else(|| panic!("BlockerControl not in tree:\n{}", state.tree_text()));
    let token = format!("{}:{index}", state.snapshot_id());
    if let Some(command) = command {
        target.command(command);
    }
    let response = driver.call(
        "set_value",
        json!({ "pid": pid, "element_token": token, "value": "SECRET-42",
                "delivery_mode": "foreground" }),
    );
    thread::sleep(Duration::from_millis(400));
    Outcome {
        response,
        target: target.state(),
        bystander: bystander.state(),
    }
}

#[test]
#[ignore = "requires a throwaway X11 display with a window manager, AT-SPI and GTK 3"]
fn x11_set_value_never_clicks_outside_the_target_window() {
    if std::env::var_os("DISPLAY").is_none() || std::env::var_os("WAYLAND_DISPLAY").is_some() {
        assert!(
            std::env::var_os("CUA_TEST_REQUIRE_FIXTURES").is_none(),
            "this test requires a native X11 session"
        );
        return;
    }
    let mut driver = McpDriver::spawn_unrecorded().expect("start source-built driver");
    let mut failures = Vec::new();
    let mut check = |case: &str, ok: bool, outcome: &Outcome| {
        let line = format!(
            "{case}: set_value={} target={} bystander={}",
            outcome.response.structured(),
            outcome.target,
            outcome.bystander
        );
        println!("{} {line}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            failures.push(line);
        }
    };
    let untouched =
        |outcome: &Outcome| outcome.bystander["clicks"] == 0 && outcome.bystander["text"] == "";
    let refused = |outcome: &Outcome| {
        let body = outcome.response.structured();
        outcome.response.is_error()
            && body["reason"] == "element_bounds_unavailable"
            && body["effect"] == "refused"
            && outcome.target["text"] == ""
            && outcome.target["clicks"] == 0
            && untouched(outcome)
    };
    let written = |outcome: &Outcome| {
        !outcome.response.is_error() && outcome.target["text"] == "SECRET-42" && untouched(outcome)
    };

    let visible = run(&mut driver, ["field", "scroll", "40"], None);
    check("visible field is written", written(&visible), &visible);
    let moved = run(&mut driver, ["field", "scroll", "40"], Some("move"));
    check(
        "moved window is written where it is now",
        written(&moved),
        &moved,
    );
    for (case, fixture, command) in [
        (
            "field scrolled out",
            ["field", "scroll", "40"],
            Some("scroll"),
        ),
        ("window shrunk", ["field", "canvas", "200"], Some("shrink")),
        (
            "field outside at snapshot",
            ["field", "canvas", "600"],
            None,
        ),
        (
            "combo box, window shrunk",
            ["combo", "canvas", "200"],
            Some("shrink"),
        ),
    ] {
        let outcome = run(&mut driver, fixture, command);
        check(case, refused(&outcome), &outcome);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
