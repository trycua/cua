// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in native proof on a temporary extended display. No desktop images are saved.

use super::*;
use crate::{capture, virtual_display};
use cua_driver_core::{desktop_state::Dispatch, image_utils::RgbaFrame, Restrictions};
use serde_json::json;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Display(u32);
impl Drop for Display {
    fn drop(&mut self) {
        virtual_display::remove(self.0).expect("remove test display");
    }
}

struct Fixture(Child);
impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn fixture(display: u32, role: &str, rendering: Option<&std::path::Path>) -> (Fixture, Vec<u64>) {
    let binary = std::env::var_os("CUA_VISIBILITY_FIXTURE")
        .expect("compile tests/fixtures/Visibility.swift first");
    let mut child = Fixture(
        Command::new(binary)
            .args([&display.to_string(), role])
            .args(rendering)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let windows: Vec<_> = line
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect();
    assert!(!windows.is_empty(), "no fixture on the temporary display");
    // Rendering the view can finish before WindowServer commits the window.
    // The mask's input must correspond to the actual visible inventory.
    let deadline = Instant::now() + Duration::from_secs(3);
    while !surfaces(&CaptureFilter::default()).is_ok_and(|visible| {
        windows.iter().all(|id| {
            visible
                .iter()
                .any(|w| w.id == *id && w.pid == Some(child.0.id()))
        })
    }) {
        assert!(
            Instant::now() < deadline,
            "fixture not visible in CGWindowList"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    (child, windows)
}

fn counts(name: &str, image: RgbaFrame) -> [usize; 3] {
    let mut result = [0; 3];
    for pixel in image.into_rgba_bytes().chunks_exact(4) {
        match pixel {
            [200..=255, 0..=55, 200..=255, _] => result[0] += 1,
            [0..=55, 200..=255, 0..=55, _] => result[1] += 1,
            [0..=55, 0..=55, 200..=255, _] => result[2] += 1,
            _ => {}
        }
    }
    println!("{name} magenta, green, blue = {result:?}");
    result
}

fn verify_pixels(
    backend: &str,
    pid: u32,
    target: u64,
    read: impl Fn(Option<&CaptureFilter>) -> anyhow::Result<RawCapture>,
) -> anyhow::Result<()> {
    let exclude = CaptureFilter {
        exclude_pids: vec![pid],
        ..Default::default()
    };
    let isolate = CaptureFilter {
        include_window_ids: vec![target],
        ..Default::default()
    };
    let baseline = counts(&format!("{backend} baseline"), read(None)?.image);
    assert!(
        baseline.iter().all(|&n| n > 4000),
        "fixture missing from {backend}"
    );
    let [pink, green, blue] = counts(&format!("{backend} excluded"), read(Some(&exclude))?.image);
    assert_eq!((pink, green), (0, 0));
    assert!(blue > 4000);
    let [pink, green, blue] = counts(&format!("{backend} included"), read(Some(&isolate))?.image);
    assert!(pink > 4000);
    assert_eq!((green, blue), (0, 0));
    Ok(())
}

/// Exercise the fallback mask with real WindowServer coordinates even on a
/// development Mac without Screen Recording. The only input is the fixture's
/// own rendered content. This does not test either desktop capture API.
#[test]
#[ignore = "requires a disposable macOS GUI session and the AppKit fixture"]
fn native_appkit_masking() -> anyhow::Result<()> {
    let display = Display(
        virtual_display::create(900, 660, "AppKit masking test")
            .map_err(anyhow::Error::msg)?
            .display_id,
    );
    let id = display.0;
    assert_ne!(id, capture::displays::main_id());
    let dir = tempfile::tempdir()?;
    let public = dir.path().join("public.png");
    let sensitive = dir.path().join("sensitive.png");
    let (_control, _) = fixture(id, "control", Some(&public));
    let (private, windows) = fixture(id, "private", Some(&sensitive));
    let mut frame = RgbaFrame::from_png(&std::fs::read(public)?)?;
    let overlay = RgbaFrame::from_png(&std::fs::read(sensitive)?)?;
    assert_eq!(frame.dimensions()?, overlay.dimensions()?);
    for (dst, src) in frame
        .pixels
        .chunks_exact_mut(4)
        .zip(overlay.pixels.chunks_exact(4))
    {
        if src[3] != 0 {
            dst.copy_from_slice(src);
        }
    }
    let read = || RawCapture::whole(frame.clone());
    verify_pixels(
        "AppKit + CGWindowList",
        private.0.id(),
        windows[1],
        |filter| match filter {
            Some(filter) => masked(id, filter, read),
            None => read(),
        },
    )
}

#[test]
#[ignore = "requires a disposable macOS GUI session, approved capture and the AppKit fixture"]
fn native_display_visibility() -> anyhow::Result<()> {
    anyhow::ensure!(
        crate::permissions::status::screen_recording_granted(),
        "Screen Recording is unavailable to the test driver"
    );
    capture::refuse_without_direct_capture_consent()?;
    anyhow::ensure!(
        !capture::tool::disabled(),
        "the system capture fallback must be enabled"
    );
    let display = Display(
        virtual_display::create(900, 660, "Capture visibility test")
            .map_err(anyhow::Error::msg)?
            .display_id,
    );
    let id = display.0;
    assert_ne!(id, capture::displays::main_id());
    let (_control, _) = fixture(id, "control", None);
    let (private, windows) = fixture(id, "private", None);
    let pid = private.0.id();
    let target = windows[1];
    std::thread::sleep(Duration::from_millis(500));
    for native in [true, false] {
        let backend = if native { "SCK" } else { "system tool" };
        let read = |filter: Option<&CaptureFilter>| {
            assert_ne!(id, capture::displays::main_id());
            if native {
                capture::display_native(id, vec![], 0, filter)
            } else if let Some(filter) = filter {
                masked(id, filter, || capture::display_tool(id))
            } else {
                capture::display_tool(id)
            }
        };
        verify_pixels(backend, pid, target, read)?;
    }

    verify_context(id, pid, target, true)
}

#[test]
#[ignore = "requires a disposable macOS GUI session and the AppKit fixture"]
fn native_ambient_context() -> anyhow::Result<()> {
    let display = Display(
        virtual_display::create(900, 660, "Ambient context test")
            .map_err(anyhow::Error::msg)?
            .display_id,
    );
    assert_ne!(display.0, capture::displays::main_id());
    let (private, windows) = fixture(display.0, "private", None);
    std::thread::sleep(Duration::from_millis(500));
    verify_context(display.0, private.0.id(), windows[1], false)
}

fn verify_context(id: u32, pid: u32, target: u64, pixels: bool) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async {
        let name = format!("display-{id}");
        let wire = crate::register_tools();
        let screen_granted = crate::permissions::status::screen_recording_granted();
        println!(
            "Screen Recording = {screen_granted}, AX = {}",
            crate::permissions::status::accessibility_granted()
        );
        let mut timings = vec![];
        for _ in 0..51 {
            let start = Instant::now();
            let context = wire.invoke("active_context", json!({})).await;
            timings.push(start.elapsed());
            let data = context.structured_content.unwrap();
            assert_eq!(data["frontmost_pid"], pid);
            assert_eq!(data["frontmost_window_id"], target);
            assert_eq!(data["display_id"], name);
            if screen_granted {
                assert!(data["window_title"]
                    .as_str()
                    .is_some_and(|title| title.contains("Private sentinel")));
            }
        }
        timings.sort();
        println!("active_context median of 51 = {:?}", timings[25]);
        if crate::permissions::status::accessibility_granted() {
            let mut times = vec![];
            for _ in 0..9 {
                let start = Instant::now();
                let read = wire
                    .invoke(
                        "get_window_state",
                        json!({"pid":pid,"window_id":target,
                    "include_screenshot":false,"full_output":true}),
                    )
                    .await;
                times.push(start.elapsed());
                assert_ne!(read.is_error, Some(true), "fixture AX read failed");
                assert!(read
                    .structured_content
                    .unwrap()
                    .to_string()
                    .contains("Private sentinel"));
            }
            times.sort();
            println!(
                "get_window_state without screenshot median of 9 = {:?}",
                times[4]
            );
        }
        let mut protected = crate::register_tools();
        protected.narrow(
            &Restrictions::parse(&format!("excluded_apps: {{exclude_pids: [{pid}]}}")).unwrap(),
        );
        let context = protected.invoke("active_context", json!({})).await;
        let data = context.structured_content.unwrap();
        assert_eq!(data["excluded"], true);
        assert!(data["window_title"].is_null() && data["url_or_document"].is_null());
        if !pixels {
            return;
        }
        let (result, frame) = Dispatch::with_desktop_frame(protected.invoke(
            "get_desktop_state",
            json!({"display_id": name, "display_only": true, "max_image_dimension": 0}),
        ))
        .await;
        assert_ne!(result.is_error, Some(true), "policy capture failed");
        let [pink, green, blue] = counts("policy", std::sync::Arc::unwrap_or_clone(frame.unwrap()));
        assert_eq!((pink, green), (0, 0));
        assert!(blue > 4000);
    });
    Ok(())
}
