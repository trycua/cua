// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Run with a private Xvfb, window manager and D-Bus session. The fixture
//! and driver are separate processes so input admission checks real owners.

#![cfg(target_os = "linux")]

use cua_driver_core::desktop_state::{CaptureCheck, Dispatch};
use cua_driver_core::image_utils::RgbaFrame;
use cua_driver_live::{CaptureFilter, ScreenLockState, SdkAdapter};
use cua_driver_sdk::CuaDriver;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn fixture(role: &str, root: &Path) -> (Fixture, Vec<u64>) {
    let mut child = Fixture(
        Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/visibility.py"
            ))
            .arg(role)
            .arg(root)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    (child, serde_json::from_str(&line).unwrap())
}

fn counts(name: &str, image: &RgbaFrame) -> [usize; 3] {
    let mut result = [0; 3];
    for pixel in image.pixels.as_chunks::<4>().0 {
        match image.format.rgba(*pixel) {
            [255, 0, 255, _] => result[0] += 1,
            [0, 255, 0, _] => result[1] += 1,
            [0, 0, 255, _] => result[2] += 1,
            _ => {}
        }
    }
    println!("{name} magenta, green, blue = {result:?}");
    result
}

async fn retain_preview(
    driver: &CuaDriver,
    pid: u32,
    window_id: u64,
) -> anyhow::Result<CaptureCheck> {
    let args = json!({"pid":pid, "window_id":window_id, "include_screenshot":true});
    let (read, check) =
        Dispatch::with_capture_check(driver.call_window_state_with_frame(args, None)).await;
    let (result, frame) = read?;
    assert!(
        !result.is_error && frame.is_some(),
        "preview failed: {result:?}"
    );
    assert!(check.allows_replay().await);
    Ok(check)
}

async fn denied(driver: &CuaDriver, name: &str, args: Value, code: &str) {
    let read = driver
        .call_tool(name.into(), args.to_string())
        .await
        .unwrap();
    assert!(read.is_error, "unexpected success for {name}");
    assert!(read.images.is_empty());
    let data: Value = serde_json::from_str(&read.structured_json.unwrap()).unwrap();
    assert!(
        data["code"] == code || data["refusal"]["code"] == code,
        "{name} {data}"
    );
    assert!(data.get("capture_id").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "private Xvfb, Openbox, D-Bus and GTK 3 required"]
async fn x11_visibility() -> anyhow::Result<()> {
    assert_eq!(std::env::var("CUA_TEST_PRIVATE_X11").as_deref(), Ok("1"));
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let (control, control_windows) = fixture("control", root);
    let (private, windows) = fixture("private", root);
    let pid = private.0.id();
    let target = windows[1];
    let adapter = SdkAdapter::load(CuaDriver::create(None)?).await?;
    let read = |filter| adapter.capture_frame(None, filter);
    let frame = read(CaptureFilter::default()).await?;
    let baseline = counts("baseline", &frame);
    assert!(baseline.iter().all(|n| *n > 5000));
    let filter = CaptureFilter {
        exclude_pids: vec![pid],
        ..Default::default()
    };
    let frame = read(filter.clone()).await?;
    let [pink, green, blue] = counts("excluded PID", &frame);
    assert_eq!((pink, green), (0, 0));
    assert!(blue > 5000);
    let include = CaptureFilter {
        include_window_ids: vec![target],
        ..Default::default()
    };
    let frame = read(include.clone()).await?;
    let [pink, green, blue] = counts("included window", &frame);
    assert_eq!(pink, baseline[0]);
    assert_eq!((green, blue), (0, 0));

    // The blue backdrop covers both windows. Green is above it and partly
    // behind pink. The selected pixels should match the original composite.
    let frame = read(CaptureFilter {
        include_window_ids: vec![windows[0]],
        ..Default::default()
    })
    .await?;
    assert_eq!(counts("occluded sibling", &frame), [0, baseline[1], 0]);
    let frame = read(CaptureFilter {
        include_window_ids: vec![control_windows[1], target],
        ..Default::default()
    })
    .await?;
    let [pink, green, blue] = counts("interleaved windows", &frame);
    assert_eq!((pink, green), (baseline[0], 0));
    assert!(blue > 5000);
    let frame = read(CaptureFilter {
        exclude_pids: vec![control.0.id()],
        ..include.clone()
    })
    .await?;
    assert_eq!(counts("excluded backdrop", &frame), [0; 3]);
    assert!(frame.pixels.chunks_exact(4).all(|p| p == [0, 0, 0, 255]));

    let mut probes = Vec::new();
    for _ in 0..21 {
        let at = Instant::now();
        assert_eq!(
            adapter.screen_lock().await?.state,
            ScreenLockState::Unlocked
        );
        probes.push(at.elapsed());
    }
    probes.sort();
    println!("screen_lock median of 21 = {:?}", probes[10]);
    let mut times = Vec::new();
    for _ in 0..51 {
        let at = Instant::now();
        let ctx = adapter.active_context().await?;
        times.push(at.elapsed());
        assert_eq!(ctx.frontmost_pid, Some(pid));
        assert_eq!(ctx.frontmost_window_id, Some(target));
        assert_eq!(ctx.window_title.as_deref(), Some("Private sentinel"));
        assert_eq!(ctx.bundle_id.as_deref(), Some("VisibilityVault"));
        assert!(ctx.display_id.is_some());
        assert!(!ctx.screen_locked && !ctx.excluded);
    }
    times.sort();
    println!("active_context median of 51 = {:?}", times[25]);
    let monitor = adapter.active_context().await?.display_id.unwrap();
    let selected = adapter.capture_frame(Some(monitor), filter.clone()).await?;
    let [pink, green, blue] = counts("named display", &selected);
    assert_eq!((pink, green), (0, 0));
    assert!(blue > 5000);
    let mut walks = Vec::new();
    for _ in 0..9 {
        let at = Instant::now();
        let result = adapter
            .invoke_raw(
                "get_window_state",
                json!({"pid":pid,"window_id":target,
            "include_screenshot":false,"full_output":true}),
            )
            .await
            .unwrap();
        walks.push(at.elapsed());
        assert!(
            result.to_string().contains("Accessible fixture text"),
            "missing AT-SPI tree"
        );
    }
    walks.sort();
    println!(
        "get_window_state without screenshot median of 9 = {:?}",
        walks[4]
    );

    let protected = CuaDriver::create(None)?;
    protected.set_policy(json!({"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"exclude_bundle_ids":["vaultcompanion"]}}).to_string()).await?;
    let protected = SdkAdapter::load(protected).await?;
    let frame = protected.capture_frame(None, Default::default()).await?;
    let [pink, green, blue] = counts("policy WM_CLASS", &frame);
    assert_eq!((pink, green), (0, 0));
    assert!(blue > 5000);
    let frame = protected.capture_frame(None, include).await?;
    assert_eq!(counts("excluded wins", &frame), [0; 3]);

    // Exercise the ordinary JSON and PNG publication path too. The requested
    // allowlist must never override the exclusions attached to the session.
    let png = root.join("visible.png");
    let published = protected
        .invoke_raw(
            "get_desktop_state",
            json!({
                "display_only": true, "max_image_dimension": 0, "screenshot_out_file": png,
                "capture_filter": {"include_window_ids":[target,control_windows[0]]}
            }),
        )
        .await
        .unwrap();
    assert_ne!(published["isError"], true, "{published}");
    let encoded = RgbaFrame::from_png(&std::fs::read(&png)?)?;
    let [pink, green, blue] = counts("policy + wire inclusion PNG", &encoded);
    assert_eq!((pink, green), (0, 0));
    assert!(blue > 5000);
    std::fs::remove_file(&png)?;
    for name in ["list_windows", "list_apps"] {
        let inventory = protected.invoke_raw(name, json!({})).await.unwrap();
        assert_ne!(inventory["isError"], true, "{name} failed");
        let visible = inventory.to_string();
        assert!(!visible.contains("Private sentinel") && !visible.contains("Green sibling"));
    }
    let context = protected.active_context().await?;
    assert!(context.excluded);
    assert_eq!(
        (context.window_title, context.url_or_document),
        (None, None)
    );

    let inputs = [
        (
            "click",
            json!({"target":{"kind":"window","pid":pid,"window_id":target},"x":40,"y":50,"delivery_mode":"foreground"}),
        ),
        (
            "type_text",
            json!({"pid":pid,"window_id":target,"text":"not delivered"}),
        ),
        ("get_window_state", json!({"pid":pid,"window_id":target})),
    ];
    for (name, args) in &inputs {
        denied(&protected.driver(), name, args.clone(), "permission_denied").await;
    }
    let file = root.join("policy.json");
    std::fs::write(
        &file,
        r#"{"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"password_managers":true}}"#,
    )?;
    let guarded = CuaDriver::try_create_for_host(cua_driver_sdk::DriverHostOptions {
        managed_floor: Some(cua_driver_core::Policy::from_file(&file).map_err(anyhow::Error::msg)?),
        ..cua_driver_sdk::DriverHostOptions::embedded()
    })?;
    let saved = retain_preview(&guarded, pid, target).await?;
    for damaged in [Some("excluded_apps: ["), None] {
        if let Some(bytes) = damaged {
            std::fs::write(&file, bytes)?;
        } else {
            std::fs::remove_file(&file)?;
        }
        assert!(
            !saved.allows_replay().await,
            "damaged policy allowed replay"
        );
        assert!(guarded
            .capture_frame(None, Default::default())
            .await
            .is_err());
        denied(
            &guarded,
            "get_desktop_state",
            json!({}),
            "permission_denied",
        )
        .await;
        for (name, args) in &inputs {
            denied(&guarded, name, args.clone(), "permission_denied").await;
        }
    }

    assert_eq!(
        adapter.screen_lock().await?.state,
        ScreenLockState::Unlocked
    );
    let saved = retain_preview(&adapter.driver(), pid, target).await?;
    let lock = root.join("locked");
    let wait = adapter.wait_for_screen_lock_change(ScreenLockState::Unlocked, 2500);
    let engage = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(&lock, []).unwrap();
    };
    let (status, _) = tokio::join!(wait, engage);
    assert!(status?.screen_locked);
    assert!(!saved.allows_replay().await, "lock allowed replay");
    let context = adapter.active_context().await?;
    assert!(context.screen_locked && context.window_title.is_none());
    assert!(adapter.capture_frame(None, filter).await.is_err());
    denied(
        &adapter.driver(),
        "get_desktop_state",
        json!({}),
        "screen_locked",
    )
    .await;
    for (name, args) in &inputs {
        denied(&adapter.driver(), name, args.clone(), "screen_locked").await;
    }
    std::fs::remove_file(&lock)?;
    assert_eq!(
        adapter.screen_lock().await?.state,
        ScreenLockState::Unlocked
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let marker = root.join("received-input");
    assert!(!marker.exists());
    // Prove the input oracle is live on this same isolated desktop.
    let accepted = adapter
        .invoke_raw("click", inputs[0].1.clone())
        .await
        .unwrap();
    assert_ne!(accepted["isError"], true, "{accepted}");
    for _ in 0..50 {
        if marker.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        marker.exists(),
        "allowed click never reached the GTK fixture"
    );
    println!("blocked capture, replay and input verified; allowed click delivered");
    guarded.shutdown().await?;
    protected.driver().shutdown().await?;
    adapter.driver().shutdown().await?;
    Ok(())
}
