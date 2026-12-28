// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The three native fixtures expose the same slider and a click counter.
//! Resolve controls through each harness's own accessibility geometry.
use cua_driver_testkit::{Driver, McpDriver, ToolResponse};
use serde_json::json;
use std::time::{Duration, Instant};

use super::pixels::Rect;

pub fn snapshot(driver: &mut McpDriver, pid: u32, window_id: u64) -> ToolResponse {
    driver.call("get_window_state", json!({"pid":pid,"window_id":window_id}))
}

/// A peer can capture the same window at a different scale. It cannot use
/// this session's id, and a third client cannot inherit either transform.
/// Keep the peer alive while the original client acts.
pub fn check_peers(
    driver: &mut McpDriver,
    pid: u32,
    window_id: u64,
    mode: &str,
    locate: impl FnOnce(&mut McpDriver, &ToolResponse) -> Rect,
) -> McpDriver {
    let configure = |client: &mut McpDriver, cap: u32| {
        let reply = client.call("set_config", json!({"max_image_dimension":cap}));
        assert!(!reply.is_error(), "image cap {cap}: {}", reply.text());
    };
    configure(driver, 200);
    let small = snapshot(driver, pid, window_id);
    let (x, y, w, h) = locate(driver, &small);
    let mut peer = driver
        .spawn_peer_unrecorded()
        .expect("start another capture session");
    configure(&mut peer, 0);
    let full = snapshot(&mut peer, pid, window_id);
    let width = |shot: &ToolResponse| {
        shot.structured()["screenshot_width"]
            .as_u64()
            .expect("screenshot width")
    };
    assert!(width(&full) > width(&small));
    let id = small.structured()["capture_id"]
        .as_str()
        .expect("capture_id");
    let foreign = peer.call(
        "get_window_state",
        json!({
            "pid":pid,"window_id":window_id,"capture_id":id,
            "region":{"x":0,"y":0,"width":1,"height":1}
        }),
    );
    assert!(foreign.is_error(), "peer reused the owner's capture");
    assert_eq!(foreign.structured()["code"], "invalid_arguments");
    let mut stranger = driver
        .spawn_peer_unrecorded()
        .expect("start a client with no screenshot");
    let center = (x + w / 2., y + h / 2.);
    let (x, y) = if cfg!(windows) { center } else { (x, y) };
    let mut probe = |tool: &str, mut args: serde_json::Value, delivery: &str| {
        args["pid"] = json!(pid);
        args["window_id"] = json!(window_id);
        args["delivery_mode"] = json!(delivery);
        let stale = stranger.call(tool, args);
        assert_eq!(
            stale.structured()["code"],
            "screenshot_context_missing",
            "{tool} used a foreign screenshot: {}",
            stale.raw
        );
    };
    probe("click", json!({"x":x,"y":y,"count":2}), "foreground");
    probe("click", json!({"x":x,"y":y,"button":"right"}), "foreground");
    #[cfg(not(windows))]
    probe(
        "scroll",
        json!({"x":x,"y":y,"direction":"down","amount":1}),
        "foreground",
    );
    probe(
        "drag",
        json!({"from_x":x,"from_y":y,"to_x":x+1.0,"to_y":y+1.0,"duration_ms":0,"steps":1}),
        "foreground",
    );
    probe(
        "drag",
        json!({"path":[[x,y],[x+1.,y],[x,y+1.]],"duration_ms":0,"steps":2}),
        "foreground",
    );
    probe("click", json!({"x":center.0,"y":center.1}), mode);
    peer
}

pub fn wait(driver: &mut McpDriver, pid: u32, window_id: u64, done: impl Fn(&str) -> bool) {
    let end = Instant::now() + Duration::from_secs(4);
    loop {
        let state = driver.call(
            "get_window_state",
            json!({"pid":pid,"window_id":window_id,"include_screenshot":false}),
        );
        assert!(!state.is_error(), "fixture read failed: {}", state.text());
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
    let pre = snapshot(driver, pid, window_id);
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
    let result = driver.call(
        "click",
        json!({
            "pid":pid,"window_id":window_id,"delivery_mode":"foreground",
            "capture_id":fields["capture_id"],"coordinate_space":fields["coordinate_space"],
            "x":width/2.,"y":height/2.
        }),
    );
    assert!(!result.is_error(), "crop click: {}", result.text());
    wait(driver, pid, window_id, |tree| tree.contains(marker));
}
