// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The three native fixtures expose the same slider and a click counter.
//! Resolve controls through each harness's own accessibility geometry.
use cua_driver_testkit::{Driver, McpDriver, ToolResponse};
use serde_json::json;
use std::time::{Duration, Instant};

type Rect = (f64, f64, f64, f64);

fn wait(driver: &mut McpDriver, pid: u32, window_id: u64, done: impl Fn(&str) -> bool) {
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        let state = driver.call(
            "get_window_state",
            json!({"pid":pid,"window_id":window_id,"include_screenshot":false}),
        );
        let tree = state.tree_text();
        if done(tree) {
            return;
        }
        assert!(Instant::now() < end, "missing fixture effect: {tree}");
        std::thread::sleep(Duration::from_millis(80));
    }
}

pub fn stroke(
    driver: &mut McpDriver,
    pid: u32,
    window_id: u64,
    locate: impl FnOnce(&mut McpDriver, &ToolResponse) -> Rect,
) {
    let pre = driver.call("get_window_state", json!({"pid":pid,"window_id":window_id}));
    assert!(pre.tree_text().contains("slider_value=0"), "{}", pre.text());
    let (x, y, w, h) = locate(driver, &pre);
    let point = |at: f64| [x + w * at, y + h / 2.];
    let result = driver.call(
        "drag",
        json!({"pid":pid,"window_id":window_id,"delivery_mode":"foreground",
        "capture_id":pre.structured()["capture_id"],"path":[point(0.025),point(0.88),point(0.36)],
        "duration_ms":900,"steps":60}),
    );
    assert!(!result.is_error(), "drag(path): {}", result.text());
    wait(driver, pid, window_id, |tree| {
        let number = |key: &str| {
            tree.split_once(key)?
                .1
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse::<u32>()
                .ok()
        };
        number("peak=").is_some_and(|v| v >= 70)
            && number("slider_value=").is_some_and(|v| (20..=55).contains(&v))
            && number("starts=") == Some(1)
            && (!cfg!(target_os = "linux") || number("slider_releases=") == Some(1))
    });
}

pub fn crop_click(
    driver: &mut McpDriver,
    pid: u32,
    window_id: u64,
    locate: impl FnOnce(&mut McpDriver, &ToolResponse) -> Rect,
    marker: &str,
) {
    let pre = driver.call(
        "get_window_state",
        json!({"pid":pid,"window_id":window_id,"max_image_dimension":240}),
    );
    assert!(!pre.is_error(), "initial frame: {}", pre.text());
    let (x, y, w, h) = locate(driver, &pre);
    let zoom = driver.call(
        "get_window_state",
        json!({"pid":pid,"window_id":window_id,
        "region":{"x":x+w*0.25,"y":y+h*0.25,"width":w/2.,"height":h/2.},
        "capture_id":pre.structured()["capture_id"],"max_image_dimension":0}),
    );
    assert!(!zoom.is_error(), "native crop: {}", zoom.text());
    let fields = zoom.structured();
    let width = fields["screenshot_width"].as_f64().unwrap();
    let height = fields["screenshot_height"].as_f64().unwrap();
    assert!(
        width > w / 2. && height > h / 2.,
        "crop lost native detail: {fields}"
    );
    let result=driver.call("click",json!({"pid":pid,"window_id":window_id,"delivery_mode":"foreground",
        "capture_id":fields["capture_id"],"coordinate_space":fields["coordinate_space"],"x":width/2.,"y":height/2.}));
    assert!(!result.is_error(), "crop click: {}", result.text());
    wait(driver, pid, window_id, |tree| tree.contains(marker));
}
