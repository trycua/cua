// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use std::cell::RefCell;

fn rect(x: f64, y: f64, width: f64, height: f64) -> WindowBounds {
    WindowBounds {
        x,
        y,
        width,
        height,
    }
}

/// A Retina main display with a 1x display to its right.
fn two_displays() -> Vec<Display> {
    let display = |id, frame, scale| Display {
        id,
        frame,
        scale: Some(scale),
        is_main: id == 1,
        is_mirror: false,
    };
    vec![
        display(2, rect(1000.0, 0.0, 1000.0, 800.0), 1.0),
        display(1, rect(0.0, 0.0, 1000.0, 800.0), 2.0),
    ]
}

fn window(bounds: WindowBounds) -> WindowDescription {
    WindowDescription {
        window_id: 7,
        pid: 10,
        app_name: "App".into(),
        title: "Main".into(),
        bounds,
        layer: 0,
        is_on_screen: true,
        alpha: 1.0,
    }
}

fn picture(rgba: Vec<u8>) -> CapturedImage {
    CapturedImage::Rgba(RgbaFrame {
        width: 1,
        height: (rgba.len() / 4) as u32,
        rgba,
    })
}

fn shot(backend: Backend) -> CapturedWindow {
    CapturedWindow {
        image: picture(vec![255; 4]),
        native_size: (1, 1),
        window: window(rect(0.0, 0.0, 1.0, 1.0)),
        backend,
    }
}

fn later() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

// ── Displays ─────────────────────────────────────────────────────────────────

#[test]
fn a_window_is_scaled_by_the_display_that_holds_it() {
    let displays = two_displays();
    let scale = |bounds| scale_at(&displays, &bounds);
    assert_eq!(scale(rect(10.0, 10.0, 100.0, 100.0)), Some(2.0));
    assert_eq!(scale(rect(1010.0, 10.0, 100.0, 100.0)), Some(1.0));
    let across = rect(950.0, 10.0, 100.0, 100.0);
    assert_eq!(scale(across), Some(2.0), "sharpest it touches");
    assert_eq!(scale(rect(-900.0, 0.0, 10.0, 10.0)), Some(2.0), "main");
    assert_eq!(scale_at(&[], &rect(0.0, 0.0, 1.0, 1.0)), None);
}

#[test]
fn mirrors_give_way_to_the_original_and_to_the_main_display() {
    let mut displays = two_displays();
    displays[0].frame = displays[1].frame.clone();
    displays[1].is_main = false;
    displays[1].is_mirror = true;
    let inside = rect(10.0, 10.0, 100.0, 100.0);
    assert_eq!(holding_display(&displays, &inside).unwrap().0.id, 2);
    displays[1].is_main = true;
    assert_eq!(holding_display(&displays, &inside).unwrap().0.id, 1);
}

#[test]
fn only_a_window_wholly_on_a_display_is_cropped_out_of_it() {
    let display = rect(1000.0, 0.0, 1000.0, 800.0);
    let local = local_to(&display, &rect(1010.0, 20.0, 100.0, 50.0));
    assert_eq!(local, Some(rect(10.0, 20.0, 100.0, 50.0)));
    assert!(local_to(&display, &display).is_some());
    for outside in [
        rect(990.0, 20.0, 100.0, 50.0),
        rect(1950.0, 20.0, 100.0, 50.0),
        rect(1010.0, 20.0, 0.0, 50.0),
        rect(f64::NAN, 20.0, 100.0, 50.0),
        rect(1010.0, 20.0, f64::INFINITY, 50.0),
    ] {
        assert_eq!(local_to(&display, &outside), None, "{outside:?}");
    }
}

#[test]
fn a_capture_size_is_computed_only_when_it_is_certain() {
    let displays = two_displays();
    let size = |window: &WindowDescription| computed_window_size_on(&displays, window);
    let plain = window(rect(10.0, 10.0, 100.5, 50.0));
    assert_eq!(size(&plain), Some(((201, 100), 2.0)));
    let uncertain = |change: fn(&mut WindowDescription)| {
        let mut window = plain.clone();
        change(&mut window);
        assert_eq!(size(&window), None, "{window:?}");
    };
    uncertain(|w| w.layer = 8);
    uncertain(|w| w.alpha = 0.0);
    uncertain(|w| w.is_on_screen = false);
    uncertain(|w| w.bounds.x = 950.0);
    uncertain(|w| w.bounds.width = 0.0);

    let mut odd = displays.clone();
    odd[1].scale = Some(1.5);
    assert_eq!(computed_window_size_on(&odd, &plain), None);
    odd[1].scale = None;
    assert_eq!(computed_window_size_on(&odd, &plain), None);
    let huge = rect(0.0, 0.0, f64::from(MAX_CAPTURE_DIM), 10.0);
    assert!(pixel_size(&huge, 1.0).is_ok() && pixel_size(&huge, 2.0).is_err());
}

// ── Bounded system calls ─────────────────────────────────────────────────────

#[test]
fn a_blocked_system_call_costs_one_thread_and_later_captures_fail_at_once() {
    let gate = gate();
    let (release, blocked) = std::sync::mpsc::channel::<()>();
    let blocked = Arc::new(std::sync::Mutex::new(blocked));
    let soon = Instant::now() + Duration::from_millis(50);
    let stuck = bounded(&gate, "Test", soon, move |_| {
        let _ = blocked.lock().unwrap().recv();
        Ok(())
    })
    .unwrap_err();
    assert!(stuck.blocked && stuck.error.to_string().contains("timed out"));

    let started = Instant::now();
    let next = bounded(&gate, "Test", later(), |_| -> anyhow::Result<()> {
        panic!("no second worker")
    })
    .unwrap_err();
    assert!(next.blocked && next.error.to_string().contains("still blocked"));
    assert!(started.elapsed() < Duration::from_secs(5));

    release.send(()).unwrap();
    let freed = Instant::now() + Duration::from_secs(10);
    while bounded(&gate, "Test", later(), |_| Ok(())).is_err() {
        assert!(Instant::now() < freed, "the gate opens with its worker");
        std::thread::yield_now();
    }
}

#[test]
fn a_healthy_capture_ahead_is_waited_for() {
    let gate = gate();
    let (started, running) = std::sync::mpsc::channel();
    let first = {
        let gate = gate.clone();
        std::thread::spawn(move || {
            bounded(&gate, "Test", later(), move |_| {
                started.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                Ok(1)
            })
        })
    };
    running.recv().unwrap();
    let second = bounded(&gate, "Test", later(), |_| Ok(2));
    assert!(matches!(second, Ok(2)));
    assert!(matches!(first.join().unwrap(), Ok(1)));

    let failed = bounded(&gate, "Test", later(), |_| -> anyhow::Result<()> {
        anyhow::bail!("refused")
    });
    assert!(!failed.unwrap_err().blocked);
    let expired = bounded(&gate, "Test", Instant::now(), |_| -> anyhow::Result<()> {
        panic!("no time left")
    });
    assert!(expired.unwrap_err().blocked);
}

// ── Backends ─────────────────────────────────────────────────────────────────

type Reply = Result<CapturedWindow, Failed>;

/// Run the three backends with these replies and record which were asked.
fn capture_with(
    off_space: bool,
    deadline: Instant,
    reply: impl Fn(Backend) -> Reply,
) -> (Result<CapturedWindow, CaptureFailure>, Vec<Backend>) {
    let asked = RefCell::new(Vec::new());
    let ask = |backend| {
        let (asked, reply) = (&asked, &reply);
        move |until: Instant| {
            assert!(until <= deadline, "no backend may outlast the caller");
            asked.borrow_mut().push(backend);
            reply(backend)
        }
    };
    let taken = first_capture(
        7,
        off_space,
        deadline,
        ask(Backend::ScreenCaptureKit),
        ask(Backend::Screencapture),
        ask(Backend::SkyLight),
    );
    (taken, asked.into_inner())
}

fn refused(_: Backend) -> Reply {
    Err(anyhow::anyhow!("refused").into())
}

#[test]
fn screencapturekit_goes_first_except_for_a_window_on_another_space() {
    use Backend::{ScreenCaptureKit, Screencapture, SkyLight};
    for (off_space, first) in [(false, ScreenCaptureKit), (true, SkyLight)] {
        let (taken, asked) = capture_with(off_space, later(), |backend| Ok(shot(backend)));
        assert_eq!(taken.unwrap().backend, first);
        assert_eq!(asked, [first]);
    }
    let (failed, asked) = capture_with(false, later(), refused);
    assert_eq!(asked, [ScreenCaptureKit, Screencapture, SkyLight]);
    let failed = failed.unwrap_err();
    assert!(!failed.timed_out);
    for name in ["screencapturekit", "screencapture", "skylight"] {
        assert!(failed.reason.contains(&format!("{name}: refused")));
    }
    let (failed, asked) = capture_with(true, later(), refused);
    assert_eq!(asked, [SkyLight, ScreenCaptureKit, Screencapture]);
    assert!(failed.unwrap_err().reason.contains("on another Space"));
}

#[test]
fn an_empty_picture_is_never_returned() {
    let empty = |_| {
        Ok(CapturedWindow {
            image: CapturedImage::Png(Vec::new()),
            ..shot(Backend::Screencapture)
        })
    };
    let (taken, asked) = capture_with(false, later(), empty);
    assert_eq!(asked.len(), 3);
    assert!(taken.unwrap_err().reason.contains("empty picture"));
}

#[test]
fn a_blocked_screencapturekit_or_a_spent_deadline_ends_the_capture() {
    let block = |_| Err(Failed::blocked("stuck".into()));
    let (failed, asked) = capture_with(false, later(), block);
    assert_eq!(asked, [Backend::ScreenCaptureKit]);
    assert!(failed.unwrap_err().timed_out);

    // SkyLight blocking leaves ScreenCaptureKit its share of the time.
    let (taken, asked) = capture_with(true, later(), |backend| match backend {
        Backend::SkyLight => block(backend),
        _ => Ok(shot(backend)),
    });
    assert_eq!(asked, [Backend::SkyLight, Backend::ScreenCaptureKit]);
    assert!(taken.is_ok());

    let (failed, asked) = capture_with(false, Instant::now(), refused);
    assert!(asked.is_empty());
    let failed = failed.unwrap_err();
    assert!(failed.timed_out && failed.reason.contains("deadline expired"));
}

#[test]
fn a_picture_counts_only_while_the_window_is_still_the_same() {
    let before = window(rect(0.0, 0.0, 100.0, 100.0));
    let retitled = WindowDescription {
        title: "Main (edited)".into(),
        ..before.clone()
    };
    assert!(same_surface(&before, &retitled));
    let changed = |change: fn(&mut WindowDescription)| {
        let mut now = before.clone();
        change(&mut now);
        assert!(!same_surface(&before, &now), "{now:?}");
    };
    changed(|w| w.pid = 11);
    changed(|w| w.layer = 3);
    changed(|w| w.is_on_screen = false);
    changed(|w| w.bounds.x = 1.0);
    changed(|w| w.bounds.height = 101.0);
}

/// #9254: a filter for a sheet can cover its parent instead.
#[test]
fn a_filter_of_another_size_than_the_window_is_refused() {
    let own = rect(5.0, 5.0, 300.0, 200.0);
    let area = |w, h| own_filter_area(&own, CGRect::new(0.0, 0.0, w, h));
    assert_eq!(area(300.4, 200.0).unwrap(), rect(0.0, 0.0, 300.4, 200.0));
    assert_eq!(area(0.0, 0.0).unwrap(), own, "no answer from the system");
    assert!(area(900.0, 700.0).is_err());
    assert!(area(300.0, 150.0).is_err());
}

#[test]
fn pictures_leave_the_pointer_out_and_shrink_only_out_of_a_source_rect() {
    let edges = |config: &SCStreamConfiguration| (config.width(), config.height());
    let crop = CGRect::new(10.0, 20.0, 1000.0, 500.0);
    let cropped = window_output((2000, 1000), Some(crop), 500);
    assert_eq!(edges(&cropped), (500, 250));
    assert!(!cropped.shows_cursor());
    let whole = window_output((2000, 1000), None, 500);
    assert_eq!(edges(&whole), (2000, 1000));
    assert!(!whole.shows_cursor());
    assert_eq!(
        edges(&window_output((2000, 1000), Some(crop), 0)),
        (2000, 1000)
    );
}

// ── Pixels ───────────────────────────────────────────────────────────────────

fn image_of(pixels: &'static [u8], width: usize) -> core_graphics::image::CGImage {
    use core_graphics::{
        base::{kCGImageAlphaPremultipliedLast, kCGRenderingIntentDefault},
        color_space::CGColorSpace,
        data_provider::CGDataProvider,
        image::CGImage,
    };
    CGImage::new(
        width,
        pixels.len() / 4 / width,
        8,
        32,
        width * 4,
        &CGColorSpace::create_device_rgb(),
        kCGImageAlphaPremultipliedLast,
        &unsafe { CGDataProvider::from_slice(pixels) },
        false,
        kCGRenderingIntentDefault,
    )
}

#[test]
fn window_pixels_become_straight_alpha_and_a_fully_transparent_window_fails() {
    static HALF_RED: [u8; 8] = [128, 0, 0, 128, 0, 0, 255, 255];
    let frame = straight_rgba(&image_of(&HALF_RED, 2)).unwrap();
    assert_eq!((frame.width, frame.height), (2, 1));
    assert_eq!(frame.rgba, [255, 0, 0, 128, 0, 0, 255, 255]);
    static NOTHING: [u8; 8] = [0; 8];
    let error = straight_rgba(&image_of(&NOTHING, 2)).unwrap_err();
    assert!(error.to_string().contains("fully transparent"));

    assert!(checked_dimensions(0, 5).is_err());
    assert!(checked_dimensions(5, MAX_CAPTURE_DIM as usize + 1).is_err());
}

// ── screencapture ────────────────────────────────────────────────────────────

#[test]
fn an_embedded_driver_runs_screencapture_only_when_the_host_says_so() {
    let disabled = |value: Option<&str>, embedded| {
        screencapture_disabled_by(value.map(std::ffi::OsStr::new), embedded)
    };
    assert!(disabled(None, true) && !disabled(None, false));
    assert!(disabled(Some("1"), false) && !disabled(Some("0"), true));
    assert!(disabled(Some("yes"), true) && !disabled(Some(""), false));
}

#[test]
fn the_capture_tool_writes_to_a_private_folder_that_is_gone_afterwards() {
    let run = |script: &str, deadline| {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "sh"]);
        run_capture_tool(command, deadline)
    };
    let script = r#"stat -f %Lp "$(dirname "$1")" > "$1"; dirname "$1" >> "$1""#;
    let output = String::from_utf8(run(script, later()).unwrap()).unwrap();
    let (mode, folder) = output.trim().split_once('\n').unwrap();
    assert_eq!(mode, "700");
    assert!(!std::path::Path::new(folder).exists());

    let failed = run("echo no access >&2; exit 3", later()).unwrap_err();
    assert!(!failed.blocked && failed.error.to_string().contains("no access"));
    let started = Instant::now();
    let soon = Instant::now() + Duration::from_millis(50);
    assert!(run("exec sleep 30", soon).unwrap_err().blocked);
    assert!(started.elapsed() < Duration::from_secs(10));
}

// ── Display capture ──────────────────────────────────────────────────────────

struct Overlay(Option<u32>);

impl cursor_overlay::capture_exclusion::OverlayCaptureExcluder for Overlay {
    type Hidden = u32;
    fn exclude(&self) -> cursor_overlay::capture_exclusion::ExclusionStart<u32> {
        use cursor_overlay::capture_exclusion::ExclusionStart;
        match self.0 {
            Some(hidden) => ExclusionStart::Excluded {
                method: OVERLAY_EXCLUSION_METHOD,
                hidden,
            },
            None => ExclusionStart::NotPresent { hold: None },
        }
    }
    fn restore(&self, _: u32) {}
}

#[test]
fn a_display_capture_says_whether_the_agent_cursor_is_in_the_picture() {
    let display = |width| CapturedDisplay {
        image: picture(vec![255; 4]),
        native_size: (width, 1),
    };
    let take = |overlay, same, sck_works: bool| {
        capture_display_excluding(
            &Overlay(overlay),
            same,
            |excluded| {
                assert_eq!(excluded, overlay);
                sck_works
                    .then(|| display(1))
                    .ok_or_else(|| anyhow::anyhow!("no stream"))
            },
            || Ok(display(2)),
        )
        .map(|(display, report)| (display.native_size.0, serde_json::to_value(report).unwrap()))
    };
    let (source, clean) = take(Some(5), false, true).unwrap();
    assert_eq!((source, &clean["status"]), (1, &"excluded".into()));
    assert_eq!(clean["method"], OVERLAY_EXCLUSION_METHOD);
    let (source, absent) = take(None, false, false).unwrap();
    assert_eq!((source, &absent["status"]), (2, &"not_present".into()));
    let (source, residual) = take(Some(5), true, false).unwrap();
    assert_eq!(source, 2);
    assert_ne!(residual["status"], "excluded");
    assert!(residual.to_string().contains("no stream"));
    assert!(take(None, true, false).is_err(), "nothing else to try");
}

#[test]
fn a_display_change_is_noticed() {
    let before = display_reconfig_generation();
    trigger_display_reconfiguration_for_test();
    assert!(display_reconfig_generation() > before);
}
