// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicks and scrolls by position in a live System Settings pane.
//!
//! An app extension draws the pane and System Settings presents it as its own, so a mouse event
//! posted to System Settings' pid is accepted and lands nowhere. These rows hold the driver to what
//! a fresh snapshot shows:
//!
//! * foreground input changes the pane;
//! * background input changes it, or is refused with `helper_process_surface` and changes nothing.
//!
//! The pane is Desktop & Dock. Its one touched setting is put back through the pane, and its stored
//! preference is put back when a row fails halfway.
//!
//! Run with:
//! `cargo test -p cua-driver-e2e --test installed_app_system_settings_macos_test -- --ignored --nocapture --test-threads=1`
//! against a running installed daemon (`CUA_E2E_MACOS_DAEMON_SOCKET`).

#![cfg(target_os = "macos")]

use std::process::Command;
use std::thread::sleep;
use std::time::{Duration, Instant};

use cua_driver_testkit::{Driver, McpDriver, ToolResponse};
use serde_json::{json, Value};

const SETTINGS_BUNDLE: &str = "com.apple.systempreferences";
const PANE_URL: &str = "x-apple.systempreferences:com.apple.Desktop-Settings.extension";
const SWITCH: &str = "Minimize windows into application icon";
const DOCK: &str = "com.apple.dock";
const SWITCH_KEY: &str = "minimize-to-application";

/// How far a switch may move between two reads of a pane that did not scroll.
const STILL: f64 = 2.0;
/// The least that five scrolled lines move the pane.
const SCROLLED: f64 = 15.0;

fn output(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    output.status.success().then_some(text)
}

/// Puts the stored preference back, and quits System Settings unless it was running before.
struct Restore {
    stored: Option<String>,
    was_running: bool,
}

impl Restore {
    fn arm() -> Self {
        Self {
            stored: output("defaults", &["read", DOCK, SWITCH_KEY]),
            was_running: output("pgrep", &["-x", "System Settings"]).is_some(),
        }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        if !self.was_running {
            let quit = format!(r#"tell application id "{SETTINGS_BUNDLE}" to quit"#);
            let _ = output("osascript", &["-e", &quit]);
        }
        let _ = match self.stored.as_deref() {
            Some(stored) => {
                let on = if stored == "1" { "true" } else { "false" };
                output("defaults", &["write", DOCK, SWITCH_KEY, "-bool", on])
            }
            None => output("defaults", &["delete", DOCK, SWITCH_KEY]),
        };
    }
}

/// The switch as one fresh snapshot shows it.
#[derive(Clone, Copy, Debug)]
struct Switch {
    on: bool,
    /// Its centre in pixels of the snapshot's screenshot.
    at: (f64, f64),
}

struct Pane {
    driver: McpDriver,
    session: String,
    pid: i64,
    window_id: u64,
    _restore: Restore,
}

impl Pane {
    /// Open the pane behind Finder.
    fn open(label: &str) -> Self {
        let restore = Restore::arm();
        let mut driver =
            McpDriver::spawn_macos_daemon_proxy_named(label).expect("connect to the macOS daemon");
        let session = format!("{label}-session");
        let started = driver.call("start_session", json!({ "session": session }));
        assert!(!started.is_error(), "start_session: {}", started.text());
        let launch = driver.call("launch_app", json!({ "bundle_id": SETTINGS_BUNDLE }));
        assert!(!launch.is_error(), "launch_app: {}", launch.text());
        let pid = launch.structured()["pid"].as_i64().expect("Settings pid");
        output("open", &["-g", PANE_URL]).expect("open the Desktop & Dock pane");

        let mut pane = Self {
            driver,
            session,
            pid,
            window_id: 0,
            _restore: restore,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            for window_id in pane.windows() {
                pane.window_id = window_id;
                if pane.switch().is_some() {
                    pane.put_behind();
                    return pane;
                }
            }
            if Instant::now() >= deadline {
                let shown = pane.state().structured()["elements"].to_string();
                panic!("the pane never showed the switch {SWITCH:?}: {shown}");
            }
            sleep(Duration::from_millis(300));
        }
    }

    fn windows(&mut self) -> Vec<u64> {
        let listed = self.driver.call("list_windows", json!({ "pid": self.pid }));
        listed.structured()["windows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|window| window["is_on_screen"] == true)
            .filter_map(|window| window["window_id"].as_u64())
            .collect()
    }

    /// Background rows need another app in front.
    fn put_behind(&mut self) {
        let activate = r#"tell application "Finder" to activate"#;
        let frontmost = r#"tell application "System Events" to bundle identifier of first application process whose frontmost is true"#;
        let deadline = Instant::now() + Duration::from_secs(10);
        while output("osascript", &["-e", frontmost]).as_deref() != Some("com.apple.finder") {
            assert!(Instant::now() < deadline, "Finder never came to the front");
            let _ = output("osascript", &["-e", activate]);
            sleep(Duration::from_millis(300));
        }
    }

    fn state(&mut self) -> ToolResponse {
        self.driver.call(
            "get_window_state",
            json!({
                "session": self.session,
                "pid": self.pid,
                "window_id": self.window_id,
            }),
        )
    }

    fn switch(&mut self) -> Option<Switch> {
        find_switch(self.state().structured())
    }

    fn shown_switch(&mut self) -> Switch {
        self.switch().expect("the pane shows the switch")
    }

    /// Poll fresh snapshots until the switch passes `accept`.
    fn await_switch(&mut self, what: &str, accept: impl Fn(&Switch) -> bool) -> Switch {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let switch = self.switch();
            if let Some(switch) = switch.filter(&accept) {
                return switch;
            }
            assert!(Instant::now() < deadline, "{what}: {switch:?}");
            sleep(Duration::from_millis(200));
        }
    }

    fn act(&mut self, tool: &str, at: (f64, f64), mode: &str, more: Value) -> ToolResponse {
        let mut args = json!({
            "session": self.session,
            "pid": self.pid,
            "window_id": self.window_id,
            "x": at.0,
            "y": at.1,
            "delivery_mode": mode,
        });
        for (key, value) in more.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        self.driver.call(tool, args)
    }

    fn click(&mut self, at: (f64, f64), mode: &str) -> ToolResponse {
        self.act("click", at, mode, json!({}))
    }

    fn scroll(&mut self, at: (f64, f64), mode: &str, direction: &str) -> ToolResponse {
        let lines = json!({ "direction": direction, "by": "line", "amount": 5 });
        self.act("scroll", at, mode, lines)
    }

    /// A refused action left the switch as it was, where it was.
    fn assert_refused_untouched(&mut self, response: &ToolResponse, before: Switch) {
        let refusal = response.structured();
        assert!(response.is_error(), "{}", response.raw);
        assert_eq!(refusal["code"], "background_unavailable", "{refusal}");
        assert_eq!(refusal["reason"], "helper_process_surface", "{refusal}");
        assert_eq!(
            refusal["escalation"]["recommended"], "foreground",
            "{refusal}"
        );
        sleep(Duration::from_secs(1));
        let after = self.shown_switch();
        assert_eq!(after.on, before.on, "a refused action changed the setting");
        assert!(
            (after.at.1 - before.at.1).abs() <= STILL,
            "a refused action moved the pane: {before:?} -> {after:?}"
        );
    }
}

/// The centre of a row's `frame` (on the screen) or `screenshot_frame`.
fn centre(row: &Value, space: &str) -> Option<(f64, f64)> {
    let frame = &row[space];
    let side = |key: &str| frame[key].as_f64();
    Some((side("x")? + side("w")? / 2.0, side("y")? + side("h")? / 2.0))
}

fn names_switch(row: &Value) -> bool {
    ["label", "title", "description", "value"]
        .iter()
        .any(|key| row[*key].as_str().is_some_and(|text| text.contains(SWITCH)))
}

/// The switch by its own label, or the one in line with the text that names it: SwiftUI does not
/// always label the control itself.
fn find_switch(state: &Value) -> Option<Switch> {
    let rows = |key: &str| state[key].as_array().into_iter().flatten();
    let read = |row: &Value| {
        Some(Switch {
            on: row["selected"].as_bool()?,
            at: centre(row, "screenshot_frame")?,
        })
    };
    let is_switch = |row: &&Value| row["role"] == "AXCheckBox" || row["role"] == "AXSwitch";
    let labelled = rows("elements")
        .filter(is_switch)
        .find(|row| names_switch(row));
    if let Some(row) = labelled {
        return read(row);
    }
    // A text row is an observation, which has a screen frame only.
    let (_, line) = rows("elements")
        .chain(rows("observations"))
        .filter(|row| names_switch(row))
        .find_map(|row| centre(row, "frame"))?;
    let (_, row) = rows("elements")
        .filter(is_switch)
        .filter_map(|row| Some(((centre(row, "frame")?.1 - line).abs(), row)))
        .filter(|(off_line, _)| *off_line <= 15.0)
        .min_by(|(a, _), (b, _)| a.total_cmp(b))?;
    read(row)
}

#[test]
#[ignore = "needs a logged-in macOS desktop with System Settings"]
fn background_input_to_a_settings_pane_lands_or_is_refused() {
    let mut pane = Pane::open("system-settings-background");
    let before = pane.shown_switch();

    let click = pane.click(before.at, "background");
    if click.is_error() {
        pane.assert_refused_untouched(&click, before);
    } else {
        let clicked = pane.await_switch("a click reported as sent did nothing", |switch| {
            switch.on != before.on
        });
        let back = pane.click(clicked.at, "background");
        assert!(!back.is_error(), "second click: {}", back.raw);
        pane.await_switch("the setting was not put back", |switch| {
            switch.on == before.on
        });
    }

    let before = pane.shown_switch();
    let scroll = pane.scroll(before.at, "background", "down");
    pane.assert_refused_untouched(&scroll, before);
}

#[test]
#[ignore = "needs a logged-in macOS desktop with System Settings"]
fn foreground_input_by_position_lands_in_a_settings_pane() {
    let mut pane = Pane::open("system-settings-foreground");
    let before = pane.shown_switch();

    let click = pane.click(before.at, "foreground");
    assert!(!click.is_error(), "click: {}", click.raw);
    let clicked = pane.await_switch("the click did not change the setting", |switch| {
        switch.on != before.on
    });
    let back = pane.click(clicked.at, "foreground");
    assert!(!back.is_error(), "second click: {}", back.raw);
    let top = pane.await_switch("the setting was not put back", |switch| {
        switch.on == before.on
    });

    let down = pane.scroll(top.at, "foreground", "down");
    assert!(!down.is_error(), "scroll down: {}", down.raw);
    assert_eq!(down.action_route(), Some("global_input"), "{}", down.raw);
    let scrolled = pane.await_switch("the pane did not scroll down", |switch| {
        top.at.1 - switch.at.1 >= SCROLLED
    });
    let up = pane.scroll(top.at, "foreground", "up");
    assert!(!up.is_error(), "scroll up: {}", up.raw);
    let end = pane.await_switch("the pane did not scroll back up", |switch| {
        switch.at.1 - scrolled.at.1 >= SCROLLED
    });
    assert_eq!(end.on, before.on, "scrolling changed the setting");
}

#[test]
fn the_switch_is_found_by_its_label_or_by_the_text_in_line_with_it() {
    let switch = |y: f64, on: bool, label: Option<&str>| {
        json!({
            "role": "AXCheckBox",
            "selected": on,
            "label": label,
            "frame": { "x": 900.0, "y": y, "w": 40.0, "h": 20.0 },
            "screenshot_frame": { "x": 600, "y": y - 200.0, "w": 40, "h": 20 },
        })
    };
    let labelled = json!({
        "elements": [switch(300.0, false, None), switch(340.0, true, Some(SWITCH))],
    });
    let found = find_switch(&labelled).unwrap();
    assert_eq!((found.on, found.at), (true, (620.0, 150.0)));

    let text = json!({
        "role": "AXStaticText",
        "value": SWITCH,
        "frame": { "x": 500.0, "y": 342.0, "w": 200.0, "h": 16.0 },
    });
    let in_line = json!({
        "elements": [switch(300.0, false, None), switch(340.0, true, None)],
        "observations": [text],
    });
    let found = find_switch(&in_line).unwrap();
    assert_eq!((found.on, found.at), (true, (620.0, 150.0)));
    assert!(find_switch(&json!({ "elements": [switch(300.0, true, None)] })).is_none());
}
