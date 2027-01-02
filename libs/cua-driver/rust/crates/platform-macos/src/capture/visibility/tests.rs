// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stacking tests and opt-in native checks on a temporary extended display.
//! No desktop images are saved.

use super::*;
use crate::{
    capture,
    events::{AxSignal, AxWait},
    virtual_display,
};
use core_graphics::display::CGDisplay;
use cua_driver_core::{desktop_state::Dispatch, image_utils::RgbaFrame, HostPolicy};
use serde_json::json;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[test]
fn window_server_order_controls_occlusion_but_never_overrides_exclusions() {
    use crate::windows::fixture;
    let stack = front_to_back(
        vec![
            fixture(40, 4, 3, [4., 0., 4., 1.]),
            fixture(90, 9, 0, [3., 0., 3., 1.]),
            fixture(20, 2, 0, [1., 0., 6., 1.]),
            fixture(60, 6, 0, [0., 0., 8., 1.]),
        ],
        &CaptureFilter::default(),
    );
    let extent = Frame::Points([0., 0., 8., 1.]);
    for (include_window_ids, exclude_pids, expected) in [
        (vec![40], vec![], vec![4, 5, 6, 7]),
        (vec![20], vec![], vec![1, 2]),
        (vec![20, 40], vec![], vec![1, 2, 4, 5, 6, 7]),
        // The middle window is behind 40 and in front of 20.
        (vec![20, 40], vec![9], vec![1, 2, 6, 7]),
        (vec![40], vec![6], vec![]),
    ] {
        let policy = CaptureFilter {
            include_window_ids,
            exclude_pids,
            ..Default::default()
        };
        let mut image = RgbaFrame::from_bgra(vec![255; 32], 8, 1).unwrap();
        policy
            .mask_stable(&mut image, extent, &stack, &stack)
            .unwrap();
        let visible: Vec<_> = (0..8)
            .filter(|&x| image.rgba_at(x, 0) == [255; 4])
            .collect();
        assert_eq!(visible, expected, "{policy:?}");
    }
}

/// The whole inventory reaches the desktop hit test, whatever the layer.
#[test]
fn input_surfaces_keep_every_layer_and_only_proven_windows_absorb() {
    use crate::windows::fixture;
    let screen = [0., 0., 800., 600.];
    let mut glass = fixture(50, 5, 0, screen);
    glass.alpha = 0.5;
    let stack = || {
        vec![
            fixture(10, 1, 101, screen),
            fixture(20, 2, 25, [700., 0., 30., 24.]),
            fixture(30, 3, 3, screen),
            fixture(40, 4, 0, screen),
            glass.clone(),
            fixture(60, 6, 0, screen),
            fixture(70, 7, -2147483623, screen),
        ]
    };
    let asked = std::cell::RefCell::new(Vec::new());
    // 40 ignores the mouse, so the hit test goes on to the next window.
    let found = receivers(stack(), &CaptureFilter::default(), |x, y, below| {
        asked.borrow_mut().push((x, y, below));
        Some(60)
    });
    let rows: Vec<_> = found
        .iter()
        .map(|s| (s.window.id, s.depth.unwrap(), s.absorbs))
        .collect();
    assert_eq!(
        rows,
        [
            (10, 0, false),
            (20, 1, false),
            (30, 2, false),
            (40, 3, false),
            (50, 4, false),
            (60, 5, true),
            (70, 6, false)
        ]
    );
    // Each window is looked for right behind the one in front of it.
    assert_eq!(*asked.borrow(), [(400., 300., 30), (400., 300., 50)]);
    // Without the hit test nothing is proven.
    let found = receivers(stack(), &CaptureFilter::default(), |_, _, _| None);
    assert!(found.iter().all(|surface| !surface.absorbs));
}

#[test]
fn the_fallback_refuses_a_menu_bar_it_cannot_verify() {
    let policy = CaptureFilter {
        exclude_pids: vec![9],
        include_menu_bar: true,
        ..Default::default()
    };
    let error = masked(0, &policy, || panic!("captured an unverified menu bar"))
        .err()
        .unwrap();
    assert!(error.to_string().contains("menu bar"), "{error}");
}

struct Display(u32);

impl Display {
    fn create(name: &str) -> anyhow::Result<Self> {
        let info = virtual_display::create_fixture(900, 660, name).map_err(anyhow::Error::msg)?;
        let id = info.display_id;
        let display = Self(id);
        // The mode can have bounds before the extended display is active.
        // Check the uncached online and active lists before launching AppKit.
        AxWait::for_displays()
            .until(Duration::from_secs(5), |_| {
                (id != capture::displays::main_id()
                    && virtual_display::list().contains(&info)
                    && CGDisplay::active_displays().ok()?.contains(&id)
                    && !CGDisplay::new(id).is_in_mirror_set())
                .then_some(())
            })
            .ok_or_else(|| {
                anyhow::anyhow!("test display {id} did not become active and extended")
            })?;
        capture::invalidate_active_display_cache();
        Ok(display)
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        virtual_display::remove(self.0).expect("remove test display");
        // The next test must not save this disappearing display in its layout.
        assert!(
            virtual_display::wait_for_offline(self.0),
            "display {} stayed online",
            self.0
        );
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
    assert_eq!(
        windows.len(),
        2,
        "missing {role} fixture on display {display}"
    );
    // Rendering the view can finish before WindowServer commits the window.
    // The mask's input must correspond to the actual visible inventory.
    let pid = child.0.id();
    let wait = AxWait::arm(pid as i32, &[AxSignal::Activated, AxSignal::KeyWindow]);
    assert!(
        wait.until_held(Duration::from_secs(5), Duration::from_millis(40), || {
            let Ok(visible) = surfaces(&CaptureFilter::default()) else {
                return false;
            };
            let owned = visible
                .iter()
                .filter(|w| w.pid == Some(pid) && windows.contains(&w.id))
                .map(|w| w.id);
            if role == "private" {
                crate::apps::frontmost_pid_fresh() == Some(pid as i32)
                    && owned.eq(windows.iter().rev().copied())
            } else {
                owned.count() == windows.len()
            }
        }),
        "{role} fixture did not settle on display {display}"
    );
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
) -> anyhow::Result<(usize, usize)> {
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
    Ok((baseline[0], pink))
}

/// Exercise the fallback mask with real WindowServer coordinates even on a
/// development Mac without Screen Recording. The only input is the fixture's
/// own rendered content. This does not test either desktop capture API.
#[test]
#[ignore = "requires a disposable macOS GUI session and the AppKit fixture"]
fn native_appkit_masking() -> anyhow::Result<()> {
    let display = Display::create("AppKit masking test")?;
    let id = display.0;
    assert_ne!(id, capture::displays::main_id());
    let dir = tempfile::tempdir()?;
    let public = dir.path().join("public.png");
    let sensitive = dir.path().join("sensitive.png");
    let (control, _) = fixture(id, "control", Some(&public));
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
    let (baseline, included) = verify_pixels(
        "AppKit + CGWindowList",
        private.0.id(),
        windows[1],
        |filter| match filter {
            Some(filter) => masked(id, filter, read),
            None => read(),
        },
    )?;
    assert_eq!(included, baseline, "the backdrop erased target pixels");
    // Prove the background covers the target. Once its owner is excluded,
    // even the selected foreground rectangle must be completely black.
    let policy = CaptureFilter {
        exclude_pids: vec![control.0.id()],
        include_window_ids: vec![windows[1]],
        ..Default::default()
    };
    let image = masked(id, &policy, read)?.image;
    assert!(image.pixels.chunks_exact(4).all(|p| p == [0, 0, 0, 255]));
    Ok(())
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
    let display = Display::create("Capture visibility test")?;
    let id = display.0;
    assert_ne!(id, capture::displays::main_id());
    let (_control, _) = fixture(id, "control", None);
    let (private, windows) = fixture(id, "private", None);
    let pid = private.0.id();
    let target = windows[1];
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
    let display = Display::create("Ambient context test")?;
    assert_ne!(display.0, capture::displays::main_id());
    let (private, windows) = fixture(display.0, "private", None);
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
            &HostPolicy::parse(&format!("excluded_apps: {{exclude_pids: [{pid}]}}")).unwrap(),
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
