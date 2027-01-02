// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The window session locates controls and observes fixture state. The
//! desktop session gets pixels and never receives a pid or window id.
use cua_driver_testkit::{spawn_in_job, DaemonDriver, Driver, ToolResponse};
use serde_json::json;
use std::{
    process::{Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

pub fn launch(driver: &mut DaemonDriver) -> (u32, u64) {
    let exe = super::harness_exe();
    let child = spawn_in_job(
        Command::new(&exe)
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
    .unwrap_or_else(|e| panic!("cannot launch desktop fixture {exe:?}: {e}"));
    let pid = child.id();
    driver.reaper().push(child);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let list = driver.call("list_windows", json!({}));
        for window in list.structured()["windows"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if window["pid"] == pid
                && window["title"]
                    .as_str()
                    .is_some_and(|t| t.contains(super::TITLE))
            {
                if let Some(id) = window["window_id"].as_u64().filter(|id| *id != 0) {
                    return (pid, id);
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "no window for {exe:?} (pid {pid})"
        );
        sleep(Duration::from_millis(400));
    }
}

pub fn start_session(driver: &mut DaemonDriver, session: &str) {
    let r = driver.call("start_session", json!({ "session": session }));
    assert!(
        !r.is_error(),
        "start_session {session} failed: {}",
        r.text()
    );
}

pub fn snapshot(driver: &mut DaemonDriver, session: &str, pid: u32, wid: u64) -> ToolResponse {
    driver.call(
        "get_window_state",
        json!({"session": session, "pid": pid, "window_id": wid}),
    )
}

pub fn marker_value(state: &ToolResponse, marker: &str) -> Option<u64> {
    let (_, rest) = state.tree_text().split_once(marker)?;
    let digits = rest.split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// The fixture exposes its counter in tree text even when an AXStaticText
/// label doesn't propagate to the structured element.
pub fn counter(state: &ToolResponse) -> Option<u64> {
    let marker = if cfg!(windows) { "clicks=" } else { "counter=" };
    marker_value(state, marker)
}

#[cfg(not(windows))]
pub fn center(
    state: &ToolResponse,
    matches: impl Fn(&serde_json::Value) -> bool,
) -> Option<(i64, i64)> {
    state.structured()["elements"]
        .as_array()?
        .iter()
        .filter(|e| matches(e))
        .find_map(|e| {
            let f = &e["frame"];
            Some((
                (f["x"].as_f64()? + f["w"].as_f64()? / 2.) as i64,
                (f["y"].as_f64()? + f["h"].as_f64()? / 2.) as i64,
            ))
        })
}

/// Locate the fixture control and read its counter in the same snapshot.
pub fn increment(driver: &mut DaemonDriver, session: &str, pid: u32, wid: u64) -> (i64, i64, u64) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let state = snapshot(driver, session, pid, wid);
        #[cfg(target_os = "macos")]
        let point = center(&state, |e| {
            e["role"] == "AXButton"
                && e["label"]
                    .as_str()
                    .is_some_and(|s| s.trim().eq_ignore_ascii_case("increment"))
        });
        #[cfg(target_os = "linux")]
        let point = super::element_center_containing(&state, "btn-increment");
        // WPF's increment button is below the viewport on a 1024×768 desktop.
        #[cfg(windows)]
        let point = Some(super::element_center(&state, "border-click-target"));
        if let (Some((x, y)), Some(n)) = (point, counter(&state)) {
            return (x, y, n);
        }
        assert!(
            Instant::now() < deadline,
            "no click target or counter: {}",
            state.tree_text()
        );
        sleep(Duration::from_millis(400));
    }
}

/// Use desktop action units as the reference grid, including on Retina.
/// A full capture scaled to 240 px cannot supply the detail of this tile.
pub fn click_crop(driver: &mut DaemonDriver, window: &str, desktop: &str, pid: u32, wid: u64) {
    let (x, y, before) = increment(driver, window, pid, wid);
    let full = driver.call(
        "get_desktop_state",
        json!({"session":desktop, "max_image_dimension":240}),
    );
    assert!(!full.is_error(), "desktop image: {}", full.text());
    let frame = full.structured();
    let tile = driver.call(
        "get_desktop_state",
        json!({
            "session":desktop, "capture_id":frame["capture_id"],
            "coordinate_space":{"width":frame["screen_width"], "height":frame["screen_height"]},
            "region":{"x":x-6,"y":y-6,"width":12,"height":12}, "max_image_dimension":0
        }),
    );
    assert!(!tile.is_error(), "desktop zoom: {}", tile.text());
    let crop = tile.structured();
    let w = crop["screenshot_width"].as_f64().unwrap();
    let h = crop["screenshot_height"].as_f64().unwrap();
    assert!(w >= 12. && h >= 12., "low-resolution desktop crop: {w}x{h}");
    let clicked = driver.call(
        "click",
        json!({
            "session":desktop, "scope":"desktop","capture_id":crop["capture_id"].as_str().unwrap(),
            "x":w/2., "y":h/2.
        }),
    );
    assert!(
        !clicked.is_error(),
        "desktop crop click: {}",
        clicked.text()
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let state = snapshot(driver, window, pid, wid);
        if counter(&state).is_some_and(|n| n > before) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "crop click missed ({x},{y}): {}",
            state.tree_text()
        );
        sleep(Duration::from_millis(200));
    }
}
