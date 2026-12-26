// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Hosted native-Wayland lifecycle and CPU certification for the layer-shell
//! cursor overlay. Run inside the repository's isolated Sway session.

#![cfg(target_os = "linux")]

use std::fs;
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use cua_driver_testkit::{Driver, McpDriver, RawDriver};

const OVERLAY_THREAD: &str = "cua-overlay-wl";
// Hosted Sway can account one extra scheduler tick while the overlay is
// quiescent; keep the bound strict enough to catch a busy render loop without
// treating that normal accounting jitter as a regression.
const IDLE_TICK_BOUND: u64 = 2;

fn call(driver: &mut RawDriver, id: u64, name: &str, arguments: serde_json::Value) {
    driver.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    }));
    let response = driver.recv();
    assert_eq!(response["id"], id, "unexpected response: {response:?}");
    assert!(
        !response["result"]["isError"].as_bool().unwrap_or(false),
        "{name} failed: {response:?}"
    );
}

fn initialize(driver: &mut RawDriver) {
    driver.send(&serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
    }));
    let response = driver.recv();
    assert_eq!(response["id"], 1, "initialize failed: {response:?}");
}

fn overlay_tid(pid: u32) -> Option<u32> {
    let tasks = fs::read_dir(format!("/proc/{pid}/task")).ok()?;
    tasks.filter_map(Result::ok).find_map(|task| {
        let comm = fs::read_to_string(task.path().join("comm")).ok()?;
        (comm.trim() == OVERLAY_THREAD).then(|| {
            task.file_name()
                .to_string_lossy()
                .parse::<u32>()
                .expect("numeric Linux task id")
        })
    })
}

fn wait_for_overlay_tid(pid: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(tid) = overlay_tid(pid) {
            return tid;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("{OVERLAY_THREAD} did not start in daemon {pid}");
}

fn cpu_ticks(pid: u32, tid: u32) -> u64 {
    let stat =
        fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).expect("read overlay task stat");
    let suffix = stat.rsplit_once(") ").expect("parse task comm").1;
    let fields: Vec<&str> = suffix.split_whitespace().collect();
    let utime = fields[11].parse::<u64>().expect("parse task utime");
    let stime = fields[12].parse::<u64>().expect("parse task stime");
    utime + stime
}

/// The thread's exact time on a CPU, which [`cpu_ticks`] rounds down.
fn cpu_time(pid: u32, tid: u32) -> Duration {
    let stat = fs::read_to_string(format!("/proc/{pid}/task/{tid}/schedstat"))
        .expect("read overlay task schedstat");
    let nanos = stat.split_whitespace().next().expect("parse task run time");
    Duration::from_nanos(nanos.parse().expect("parse task run time"))
}

fn assert_idle_tick_bound(pid: u32, tid: u32, window: Duration, bound: u64) {
    let before = cpu_ticks(pid, tid);
    thread::sleep(window);
    let after = cpu_ticks(pid, tid);
    let delta = after.saturating_sub(before);
    eprintln!(
        "wayland overlay idle evidence: pid={pid} tid={tid} window_ms={} tick_delta={delta} bound={bound}",
        window.as_millis()
    );
    assert!(
        delta <= bound,
        "idle overlay used {delta} ticks (bound {bound})"
    );
}

/// What the screen shows, read by another driver than the one under test: KWin
/// leaves the windows of the process that asks out of its captures, and grants
/// them to no other program.
fn capture_display(screen: &mut McpDriver) -> image::RgbaImage {
    let response = screen.call("get_desktop_state", serde_json::json!({}));
    assert!(
        !response.is_error(),
        "capture the native Wayland display: {}",
        response.text()
    );
    let png = response.raw["result"]["content"]
        .as_array()
        .and_then(|content| content.iter().find_map(|item| item["data"].as_str()))
        .expect("the desktop state has an image");
    let png = base64::engine::general_purpose::STANDARD
        .decode(png)
        .expect("decode the display capture's base64");
    image::load_from_memory(&png)
        .expect("decode the display capture")
        .to_rgba8()
}

/// Whether two captures show something else where a cursor pointing at
/// `(x, y)` is drawn.
fn differs_at(before: &image::RgbaImage, after: &image::RgbaImage, (x, y): (u32, u32)) -> bool {
    assert_eq!(before.dimensions(), after.dimensions());
    let (width, height) = after.dimensions();
    assert!(x < width && y < height, "({x}, {y}) is not on the display");
    let changed = (y.saturating_sub(40)..(y + 40).min(height))
        .flat_map(|y| (x.saturating_sub(40)..(x + 40).min(width)).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let (before, after) = (before.get_pixel(x, y), after.get_pixel(x, y));
            (0..3).any(|channel| before[channel].abs_diff(after[channel]) > 24)
        })
        .count();
    changed >= 20
}

#[test]
#[ignore]
fn no_overlay_flag_never_starts_wayland_overlay_thread() {
    // Outside native Wayland the thread can never start, so its absence would
    // pass for an unrelated reason. The Linux runner records an X11 limitation.
    assert!(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        "this negative control needs a native Wayland session"
    );
    let Some(mut driver) = RawDriver::spawn_with_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
        ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
    ]) else {
        panic!("source-built driver is required");
    };
    let pid = driver.daemon_pid().expect("daemon-backed driver pid");
    initialize(&mut driver);
    call(
        &mut driver,
        2,
        "click",
        serde_json::json!({"button":"none", "x": 300.0, "y": 240.0}),
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        overlay_tid(pid),
        None,
        "--no-overlay daemon unexpectedly started {OVERLAY_THREAD}"
    );
}

#[test]
#[ignore]
fn wayland_overlay_quiesces_and_recovers_after_capture_and_cursor_activity() {
    let Some(mut driver) = RawDriver::spawn_with_overlay_and_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
        ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
    ]) else {
        panic!("source-built driver is required");
    };
    let pid = driver.daemon_pid().expect("daemon-backed driver pid");
    initialize(&mut driver);
    let mut screen = McpDriver::spawn_unrecorded().expect("start the driver that reads the screen");

    // Exercise the reported trigger class: native compositor capture followed
    // by daemon-owned cursor motion.
    capture_display(&mut screen);
    call(
        &mut driver,
        3,
        "set_agent_cursor",
        serde_json::json!({"motion": {"glide_duration_ms": 700, "idle_hide_ms": 0}}),
    );
    call(
        &mut driver,
        4,
        "click",
        serde_json::json!({"button":"none", "x": 500.0, "y": 360.0}),
    );
    let tid = wait_for_overlay_tid(pid);
    thread::sleep(Duration::from_secs(2));
    assert_idle_tick_bound(pid, tid, Duration::from_secs(2), IDLE_TICK_BOUND);
    let shown = capture_display(&mut screen);

    call(
        &mut driver,
        5,
        "set_agent_cursor",
        serde_json::json!({"enabled": false}),
    );
    thread::sleep(Duration::from_millis(250));
    assert_idle_tick_bound(pid, tid, Duration::from_secs(1), IDLE_TICK_BOUND);
    let hidden = capture_display(&mut screen);
    assert!(
        differs_at(&shown, &hidden, (500, 360)),
        "the disabled overlay still shows its cursor, or never showed it"
    );

    call(
        &mut driver,
        6,
        "set_agent_cursor",
        serde_json::json!({"enabled": true}),
    );
    let before = (cpu_ticks(pid, tid), cpu_time(pid, tid));
    call(
        &mut driver,
        7,
        "click",
        serde_json::json!({"button":"none", "x": 900.0, "y": 600.0}),
    );
    thread::sleep(Duration::from_millis(500));
    eprintln!(
        "wayland overlay recovery evidence: window_ms=500 tick_delta={} cpu_us={}",
        cpu_ticks(pid, tid).saturating_sub(before.0),
        cpu_time(pid, tid).saturating_sub(before.1).as_micros()
    );
    // CPU time cannot tell a stalled overlay from a cheap one: half a second
    // of small frames can cost less than one tick. The display can.
    let arrival = Instant::now();
    while !differs_at(&hidden, &capture_display(&mut screen), (900, 600)) {
        assert!(
            arrival.elapsed() < Duration::from_secs(5),
            "re-enabled overlay did not resume rendering"
        );
        thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "wayland overlay recovery evidence: cursor visible at its target within {} ms",
        500 + arrival.elapsed().as_millis()
    );

    thread::sleep(Duration::from_secs(2));
    assert_idle_tick_bound(pid, tid, Duration::from_secs(2), IDLE_TICK_BOUND);
}
