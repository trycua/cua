// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The overlay on a live X server. Each test starts on a bare one: run them
//! with `xvfb-run`, `--ignored` and `--test-threads=1`.

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cursor_overlay::capture_exclusion::{
    AgentOverlayCapture, AgentOverlayCaptureStatus, ResidualCheck,
};
use cursor_overlay::{CursorConfig, OverlayCommand, OVERLAY};
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use OverlayCommand::{ClickPulse, MoveTo, PinAbove, SetEnabled, SnapTo};

const PAGE: u32 = 0x00c8_c8c8;

/// Another client of the server, with one window below the cursors.
struct Desk {
    conn: RustConnection,
    screen: usize,
    root: Window,
    page: Window,
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Desk {
    fn open(origin: (i16, i16)) -> Self {
        let (conn, screen) = x11rb::connect(None).expect("a live X server");
        let look = conn.setup().roots[screen].clone();
        let page = conn.generate_id().unwrap();
        let attributes = CreateWindowAux::new()
            .background_pixel(PAGE)
            .event_mask(EventMask::BUTTON_PRESS)
            .override_redirect(1);
        conn.create_window(
            look.root_depth,
            page,
            look.root,
            origin.0,
            origin.1,
            480,
            360,
            0,
            WindowClass::INPUT_OUTPUT,
            look.root_visual,
            &attributes,
        )
        .unwrap();
        conn.map_window(page).unwrap().check().unwrap();
        conn.set_input_focus(InputFocus::NONE, page, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        let desk = Self {
            conn,
            screen,
            root: look.root,
            page,
        };
        eventually("the page is on screen", || desk.artwork(origin, 300) == 0);
        desk
    }

    /// How many pixels of the `side` wide square at `at` are not the page's.
    fn artwork(&self, at: (i16, i16), side: u16) -> usize {
        self.pixels(at, side).filter(|pixel| *pixel != PAGE).count()
    }

    fn pixels(&self, at: (i16, i16), side: u16) -> impl Iterator<Item = u32> {
        let format = ImageFormat::Z_PIXMAP;
        let image = self
            .conn
            .get_image(format, self.root, at.0, at.1, side, side, !0)
            .unwrap()
            .reply()
            .unwrap();
        let pixel = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().unwrap()) & 0xff_ffff;
        image
            .data
            .chunks_exact(4)
            .map(pixel)
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Whether a cursor shows with its hotspot at `at`.
    fn cursor_at(&self, at: (i16, i16)) -> bool {
        self.artwork((at.0 - 4, at.1 - 4), 32) > 100
    }

    /// The depth of the cursor's window, 0 while there is none.
    fn cursor_depth(&self) -> u8 {
        let window = OVERLAY.excluded_window_ids().first().copied();
        window
            .and_then(|id| self.conn.get_geometry(id as Window).ok()?.reply().ok())
            .map_or(0, |geometry| geometry.depth)
    }

    /// No cursor window takes a click, the focus, or a place in the window list.
    fn assert_untouched(&self, at: (i16, i16), phase: &str) {
        let windows = OVERLAY.excluded_window_ids();
        assert!(!windows.is_empty(), "{phase}: no cursor window");
        for id in &windows {
            let window = *id as Window;
            assert!(super::owns(window), "{phase}");
            let attributes = self.conn.get_window_attributes(window).unwrap();
            assert!(attributes.reply().unwrap().override_redirect, "{phase}");
            let input = self.conn.shape_get_rectangles(window, SK::INPUT).unwrap();
            assert!(input.reply().unwrap().rectangles.is_empty(), "{phase}");
        }
        let listed = crate::x11::list_windows_checked(None).unwrap();
        assert!(
            listed.iter().all(|window| !windows.contains(&window.xid)),
            "{phase}: {listed:?}"
        );

        while self.conn.poll_for_event().unwrap().is_some() {}
        for (kind, detail, x, y) in [
            (MOTION_NOTIFY_EVENT, 0, at.0, at.1),
            (BUTTON_PRESS_EVENT, 1, 0, 0),
            (BUTTON_RELEASE_EVENT, 1, 0, 0),
        ] {
            self.conn
                .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)
                .unwrap()
                .check()
                .unwrap();
        }
        eventually(&format!("{phase}: the page gets the click"), || {
            let event = self.conn.poll_for_event().unwrap();
            matches!(event, Some(Event::ButtonPress(press)) if press.event == self.page)
        });
        let focus = self.conn.get_input_focus().unwrap().reply().unwrap().focus;
        assert_eq!(focus, self.page, "{phase}: the focus moved");
    }
}

impl Drop for Desk {
    /// Leave the shared overlay without cursors for the next test.
    fn drop(&mut self) {
        for session in ["one", "two"] {
            OVERLAY.remove(session);
        }
    }
}

struct Picom(Child);

impl Picom {
    fn start(desk: &Desk) -> Self {
        let child = Command::new("picom")
            .args(["--backend", "xrender"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("picom on PATH");
        let picom = Self(child);
        eventually("picom manages the screen", || {
            super::composited(&desk.conn, desk.screen).unwrap()
        });
        picom
    }
}

impl Drop for Picom {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start() {
    crate::overlay::init(CursorConfig::default());
}

#[test]
#[ignore = "needs a bare live X server"]
fn cursors_never_take_input_or_look_like_windows() {
    let desk = Desk::open((0, 0));
    start();
    OVERLAY.send("one", PinAbove(desk.page.into()));
    OVERLAY.send("one", SnapTo { x: 60.0, y: 60.0 });
    eventually("shown", || desk.cursor_at((60, 60)));
    desk.assert_untouched((64, 68), "shown");

    OVERLAY.send("two", SnapTo { x: 200.0, y: 60.0 });
    OVERLAY.send("one", MoveTo { x: 60.0, y: 200.0 });
    OVERLAY.send("one", ClickPulse { x: 60.0, y: 200.0 });
    eventually("moved", || {
        desk.cursor_at((60, 200)) && desk.cursor_at((200, 60)) && !desk.cursor_at((60, 60))
    });
    desk.assert_untouched((64, 208), "moved");

    OVERLAY.send("one", SetEnabled(false));
    eventually("turned off", || !desk.cursor_at((60, 200)));
    assert!(desk.cursor_at((200, 60)), "the other session keeps its own");
    desk.assert_untouched((64, 208), "turned off");

    OVERLAY.remove("two");
    eventually("ended", || desk.artwork((0, 0), 300) == 0);
    desk.assert_untouched((204, 68), "ended");
}

type Capture = fn(&Desk) -> anyhow::Result<(Vec<u8>, AgentOverlayCapture)>;

#[test]
#[ignore = "needs a bare live X server"]
fn captures_leave_the_cursors_out_and_bring_them_back() {
    const CAPTURES: [(&str, (i16, i16), Capture); 3] = [
        ("desktop", (0, 0), |_| {
            let (image, report) = cursor_overlay::capture_exclusion::capture_excluding_overlays(
                &crate::overlay_capture::OverlayExcluder,
                |_| {
                    let (image, _) = crate::desktop::desktop().capture_display()?;
                    Ok::<_, anyhow::Error>((image, ResidualCheck::Clean))
                },
            )?;
            Ok((image.into_png()?, report))
        }),
        ("window", (40, 30), |desk| {
            let (image, report) =
                crate::capture::screenshot_window_image_with_overlay_report(desk.page.into())?;
            Ok((image.into_png()?, report))
        }),
        ("region", (40, 30), |_| {
            let (image, report) =
                crate::capture::screenshot_root_region_image_with_overlay_report(40, 30, 480, 360)?;
            Ok((image.into_png()?, report))
        }),
    ];
    let desk = Desk::open((40, 30));
    start();
    OVERLAY.send("one", SnapTo { x: 200.0, y: 160.0 });
    for (name, (left, top), capture) in CAPTURES {
        eventually(name, || desk.cursor_at((200, 160)));
        let (png, report) = capture(&desk).unwrap();
        assert_eq!(
            report.status,
            AgentOverlayCaptureStatus::Excluded,
            "{name}: {report:?}"
        );
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        for (x, y) in (160..300).flat_map(|x| (120..260).map(move |y| (x, y))) {
            let pixel = image.get_pixel(x - left as u32, y - top as u32).0;
            assert_eq!(pixel[..3], [0xc8; 3], "{name}: a cursor pixel at {x},{y}");
        }
    }
    eventually("shown again", || desk.cursor_at((200, 160)));
}

/// What another client reads off the screen, a recording for one, shows a
/// moving cursor once and whole.
fn assert_moves_are_whole(desk: &Desk) {
    OVERLAY.send("one", SnapTo { x: 60.0, y: 60.0 });
    eventually("shown", || desk.cursor_at((60, 60)));
    std::thread::sleep(Duration::from_millis(300));
    let whole = desk.artwork((0, 0), 300);
    let (stop, moved) = (Arc::new(AtomicBool::new(false)), AtomicUsize::new(0));
    let mover = std::thread::spawn({
        let stop = stop.clone();
        move || {
            for step in 0.. {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let along = f64::from(step % 16) * 10.0;
                let (x, y) = (60.0 + along, 60.0 + along / 2.0);
                OVERLAY.send("one", SnapTo { x, y });
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    });
    let mut last = Vec::new();
    let until = Instant::now() + Duration::from_secs(2);
    let mut torn = Vec::new();
    while Instant::now() < until {
        let screen: Vec<u32> = desk.pixels((0, 0), 300).collect();
        let shown = screen.iter().filter(|pixel| **pixel != PAGE).count();
        // The arrow's edge can cover a pixel more or less, never half of it.
        if shown.abs_diff(whole) > whole / 20 {
            torn.push(shown);
        }
        if screen != last {
            moved.fetch_add(1, Ordering::Relaxed);
            last = screen;
        }
    }
    stop.store(true, Ordering::Release);
    mover.join().unwrap();
    assert!(moved.into_inner() > 20, "the reader saw too few moves");
    assert!(
        torn.is_empty(),
        "a whole cursor has {whole} pixels: {torn:?}"
    );
}

#[test]
#[ignore = "needs a bare live X server and picom"]
fn a_moving_cursor_is_whole_with_and_without_a_compositor() {
    let desk = Desk::open((0, 0));
    start();
    assert_moves_are_whole(&desk);
    assert_eq!(desk.cursor_depth(), 24);
    let _picom = Picom::start(&desk);
    eventually("the overlay blends", || desk.cursor_depth() == 32);
    assert_moves_are_whole(&desk);
}

#[test]
#[ignore = "needs a bare live X server and picom"]
fn a_resting_cursor_changes_with_the_compositor() {
    let desk = Desk::open((0, 0));
    start();
    OVERLAY.send("one", SnapTo { x: 60.0, y: 60.0 });
    eventually("shown", || desk.cursor_at((60, 60)));
    let solid: Vec<u32> = desk.pixels((0, 0), 300).collect();
    for _ in 0..2 {
        // No command from here on: only the compositor changes.
        let picom = Picom::start(&desk);
        eventually("blended", || {
            desk.cursor_depth() == 32 && desk.cursor_at((60, 60))
        });
        drop(picom);
        eventually("solid again", || {
            desk.cursor_depth() == 24 && desk.pixels((0, 0), 300).eq(solid.iter().copied())
        });
    }
}

#[test]
#[ignore = "needs a bare live X server"]
fn a_window_that_opens_right_after_a_move_does_not_cover_the_cursor() {
    let first = Desk::open((0, 0));
    start();
    OVERLAY.send("one", SnapTo { x: 60.0, y: 60.0 });
    eventually("shown", || first.cursor_at((60, 60)));
    // The overlay restacked just now, so it skips that for the next command.
    let second = Desk::open((0, 0));
    OVERLAY.send("one", SnapTo { x: 200.0, y: 160.0 });
    eventually("above the new window", || second.cursor_at((200, 160)));
}
