// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background hover on X11 through a second XInput2 master pointer.
//!
//! X11 derives hover (enter/leave crossings, GTK and Qt tooltips, CSS `:hover`)
//! from real XI2 pointer events, and the user's pointer is the *core* master.
//! An extra master pointer is a second, independent pointer: warping it with
//! `XIWarpPointer` makes the server deliver real, non-synthetic XI2 Enter and
//! Motion events for that device to the window under it, while the user's core
//! pointer, its position, the keyboard focus and the stacking order stay as
//! they are. GTK3 answers with `query-tooltip`, so the tooltip appears.
//!
//! Unlike the click route this needs no uinput slave: a master pointer with no
//! slave is moved by the warp alone, so it also works on Xvfb and Xtigervnc,
//! which cannot hot-add uinput devices.
//!
//! One call is atomic: it moves the hover pointer, dwells, and reads what the
//! hover caused (tooltip windows, a crop of each, the changed pixels around
//! the point, whether focus held). It never depends on the pointer position of
//! an earlier call and the caller never has to rely on it afterwards: the
//! driver's pointer stays where it was put only so a hover-revealed control
//! remains revealed, and every later action carries its own target.

use super::*;

/// How long one hover waits for the app to react when the caller gives no
/// `dwell_ms`: GTK shows a tooltip after about 500 ms, Qt after about 700 ms.
pub const DEFAULT_HOVER_DWELL_MS: u64 = 900;
/// The longest dwell a caller may ask for.
pub const MAX_HOVER_DWELL_MS: u64 = 5_000;
/// After the first new popup is seen, wait this long for it to finish
/// painting before reading it.
const POPUP_PAINT_SETTLE: Duration = Duration::from_millis(150);
/// Largest tooltip crop returned, in pixels per side.
const MAX_CROP_SIDE: u32 = 640;
/// Suffix of the cursor key under which a session's hover master pair lives.
/// It is a separate pair from the click pair so a click never finds a master
/// without the uinput slave it needs.
const HOVER_KEY_SUFFIX: &str = ":hover";

/// Result `path` for hovers delivered by the session's XI2 hover master.
pub const MPX_HOVER_PATH: &str = "mpx_hover_pointer";
/// Result `path` for a foreground hover that warped the user's real pointer.
pub const REAL_HOVER_PATH: &str = "real_pointer_hover";

#[derive(Clone, Debug)]
pub struct VirtualPointerHover {
    pub target_window: u64,
    /// Screen coordinates.
    pub x: i32,
    pub y: i32,
    pub dwell_ms: u64,
}

/// A popup the hover opened, with a crop of its pixels.
#[derive(Clone, Debug)]
pub struct HoverPopup {
    pub popup: PopupWindow,
    pub png: Option<Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
pub struct HoverObservation {
    pub effect: PointerEffect,
    pub popups: Vec<HoverPopup>,
    /// Milliseconds spent between the move and the read.
    pub dwelled_ms: u64,
    /// The user's core pointer, read before the move and after the read.
    /// Informational: the driver sent the core pointer no input.
    pub core_pointer_before: Option<(i32, i32)>,
    pub core_pointer_after: Option<(i32, i32)>,
    /// Which pointer carried the hover: its XI2 device id, or None when the
    /// real pointer did.
    pub hover_device_id: Option<i32>,
    pub path: &'static str,
}

pub fn hover_key(cursor_id: &str) -> String {
    format!("{cursor_id}{HOVER_KEY_SUFFIX}")
}

pub fn clamp_dwell(dwell_ms: Option<u64>) -> u64 {
    dwell_ms
        .unwrap_or(DEFAULT_HOVER_DWELL_MS)
        .clamp(50, MAX_HOVER_DWELL_MS)
}

fn core_pointer_position(display: *mut x11::xlib::Display) -> Option<(i32, i32)> {
    let root = unsafe { x11::xlib::XDefaultRootWindow(display) };
    let (mut root_ret, mut child_ret) = (0, 0);
    let (mut rx, mut ry, mut wx, mut wy) = (0, 0, 0, 0);
    let mut mask = 0u32;
    let ok = unsafe {
        x11::xlib::XQueryPointer(
            display,
            root,
            &mut root_ret,
            &mut child_ret,
            &mut rx,
            &mut ry,
            &mut wx,
            &mut wy,
            &mut mask,
        )
    };
    (ok != 0).then_some((rx, ry))
}

/// Take (or reuse) the session's hover master pair. No uinput slave.
fn ensure_hover_master(key: &str) -> Result<MasterPointerIds> {
    ensure_hover_master_for_session(key, crate::desktop::kde_x11())
}

fn ensure_hover_master_for_session(
    key: &str,
    unsafe_hotplug_session: bool,
) -> Result<MasterPointerIds> {
    reject_unsafe_hotplug_session(unsafe_hotplug_session, "use scope='desktop' with dwell_ms")?;
    if let Some(ids) = mpx_pointers().lock().unwrap().get(key).copied() {
        return Ok(ids);
    }
    let display = open_display()?;
    let result = (|| {
        let mut major = 2;
        let mut minor = 3;
        let rc = unsafe { x11::xinput2::XIQueryVersion(display, &mut major, &mut minor) };
        if rc != 0 {
            bail!("XInput 2.3 is not available (XIQueryVersion status {rc})");
        }
        let base = master_pointer_name(key);
        let parked_masters = pooled_pointer_master_ids(display);
        let preference = if parked_masters.is_empty() {
            PairPreference::Any
        } else {
            PairPreference::Avoid(&parked_masters)
        };
        let pair = MasterEvents::Core.take(display, &base, preference)?;
        let ids = MasterPointerIds {
            pointer_id: pair.pointer_id,
            keyboard_id: pair.keyboard_id,
            _slave_pointer_id: 0,
        };
        mpx_pointers().lock().unwrap().insert(key.to_owned(), ids);
        mpx_pointer_names()
            .lock()
            .unwrap()
            .insert(key.to_owned(), pair.pointer_name);
        Ok(ids)
    })();
    unsafe { x11::xlib::XCloseDisplay(display) };
    result
}

/// Crop of `popup`'s screen rectangle, bounded.
fn crop_popup(popup: &PopupWindow) -> Option<Vec<u8>> {
    crate::capture::screenshot_root_region_png(
        popup.x,
        popup.y,
        popup.width.min(MAX_CROP_SIDE),
        popup.height.min(MAX_CROP_SIDE),
    )
    .ok()
}

/// New popups the hover may have caused: not the driver's own cursor overlay
/// (a full-screen override-redirect window titled `Cua.AgentCursorOverlay.*`).
fn hover_popups(before: &[PopupWindow], after: Vec<PopupWindow>) -> Vec<PopupWindow> {
    new_popups(before, after)
        .into_iter()
        .filter(|popup| !popup.title.starts_with("Cua."))
        .collect()
}

/// Wait up to `dwell` for the app to react to the hover, then read the effect.
/// Ends early once a popup has appeared and finished painting.
fn dwell_and_observe(
    display: *mut x11::xlib::Display,
    saved_focus: &SavedFocus,
    before_pixels: Option<(Vec<u8>, usize, usize)>,
    popups_before: &[PopupWindow],
    foreign_before: Option<(crate::x11::WindowInfo, Vec<u64>)>,
    (x, y): (i32, i32),
    dwell: Duration,
) -> (PointerEffect, Vec<HoverPopup>, u64) {
    use cua_driver_core::desktop_state::desktop;
    let started = Instant::now();
    let end = crate::interaction::operation_deadline(dwell);
    // A hover can reveal a popup before the first read. Subscribe before
    // checking and always inspect the final state if the WM was silent.
    let mut popup = None;
    desktop().confirm(end, || {
        popup = hover_popups(popups_before, mapped_popups(display))
            .first()
            .map(|p| p.window);
        popup.is_some()
    });
    if let Some(id) = popup {
        let since = desktop().snapshot().sequence;
        desktop().until(end.min(Instant::now() + POPUP_PAINT_SETTLE), |s| {
            s.paint.filter(|&(window, seq)| window == id && seq > since)
        });
    }
    let dwelled_ms = started.elapsed().as_millis() as u64;
    let effect = pointer_effect(
        display,
        saved_focus,
        before_pixels,
        popups_before,
        foreign_before,
        x,
        y,
    );
    let popups = effect
        .popups
        .iter()
        .filter(|popup| !popup.title.starts_with("Cua."))
        .cloned()
        .map(|popup| HoverPopup {
            png: crop_popup(&popup),
            popup,
        })
        .collect();
    (effect, popups, dwelled_ms)
}

/// Hover the target window at a screen point through the session's XI2 hover
/// master pointer. The user's pointer, focus and stacking are not touched.
/// Refuses (typed [`TargetOccluded`] / [`PointOutsideWindow`]) when another
/// toplevel covers the point or the point is outside the window.
pub fn send_virtual_pointer_hover(
    cursor_id: &str,
    hover: &VirtualPointerHover,
) -> Result<HoverObservation> {
    let key = hover_key(cursor_id);
    let _op = mpx_op_guard(&key);
    let display = open_display()?;
    let saved_focus = save_focus_state(display);
    let core_before = core_pointer_position(display);
    let result = (|| -> Result<HoverObservation> {
        check_point(
            &probe_after_sync(display)?,
            hover.target_window,
            hover.x,
            hover.y,
        )?;
        let ids = ensure_hover_master(&key)?;
        // Baselines come before ANY motion: the approach below can already
        // reveal a hover-only control.
        let popups_before = mapped_popups(display);
        let foreign_before = foreign_toplevel_under(
            crate::x11::window_pid(hover.target_window),
            hover.x,
            hover.y,
        );
        let before = root_region_pixels(hover.x, hover.y);
        // A crossing and a motion inside the widget are both needed: GTK arms
        // its tooltip timer on motion after the enter.
        let (nx, ny) = (
            hover.x + if hover.x > 3 { -3 } else { 3 },
            hover.y + if hover.y > 3 { -3 } else { 3 },
        );
        warp_master_pointer(display, ids, nx, ny)?;
        sleep(Duration::from_millis(50));
        warp_master_pointer(display, ids, hover.x, hover.y)?;
        let (effect, popups, dwelled_ms) = dwell_and_observe(
            display,
            &saved_focus,
            before,
            &popups_before,
            foreign_before,
            (hover.x, hover.y),
            Duration::from_millis(hover.dwell_ms),
        );
        Ok(HoverObservation {
            effect,
            popups,
            dwelled_ms,
            core_pointer_before: core_before,
            core_pointer_after: core_pointer_position(display),
            hover_device_id: Some(ids.pointer_id),
            path: MPX_HOVER_PATH,
        })
    })();
    restore_focus_state(display, &saved_focus);
    unsafe {
        x11::xlib::XCloseDisplay(display);
    }
    result
}

/// Move the real pointer to (`x`, `y`) with an XTest fake motion sent over the X protocol (x11rb), not through libXtst,
/// so the binary loads on a minimal image that has no `libXtst.so.6` (#9554). Waits for the server to apply it.
fn warp_real_pointer(
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
    x: i32,
    y: i32,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    admitted(|| {
        conn.xtest_fake_input(
            MOTION_NOTIFY_EVENT,
            0,
            0,
            root,
            x.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            y.clamp(i16::MIN.into(), i16::MAX.into()) as i16,
            0,
        )
    })?
    .check()?;
    Ok(())
}

/// Foreground hover: warp the user's REAL pointer (XTEST) to the point, then
/// dwell and observe. This moves the pointer the user is using; it is the
/// explicit `delivery_mode:"foreground"` escalation, never a fallback.
pub fn send_real_pointer_hover(hover: &VirtualPointerHover) -> Result<HoverObservation> {
    let display = open_display()?;
    let saved_focus = save_focus_state(display);
    let core_before = core_pointer_position(display);
    let result = (|| -> Result<HoverObservation> {
        let popups_before = mapped_popups(display);
        let foreign_before = foreign_toplevel_under(
            crate::x11::window_pid(hover.target_window),
            hover.x,
            hover.y,
        );
        let before = root_region_pixels(hover.x, hover.y);
        let (nx, ny) = (
            hover.x + if hover.x > 3 { -3 } else { 3 },
            hover.y + if hover.y > 3 { -3 } else { 3 },
        );
        let (conn, screen_num) = connect_x11_for_input()?;
        let root = conn.setup().roots[screen_num].root;
        for (px, py) in [(nx, ny), (hover.x, hover.y)] {
            warp_real_pointer(&conn, root, px, py)?;
            sleep(Duration::from_millis(50));
        }
        let (effect, popups, dwelled_ms) = dwell_and_observe(
            display,
            &saved_focus,
            before,
            &popups_before,
            foreign_before,
            (hover.x, hover.y),
            Duration::from_millis(hover.dwell_ms),
        );
        Ok(HoverObservation {
            effect,
            popups,
            dwelled_ms,
            core_pointer_before: core_before,
            core_pointer_after: core_pointer_position(display),
            hover_device_id: None,
            path: REAL_HOVER_PATH,
        })
    })();
    unsafe {
        x11::xlib::XCloseDisplay(display);
    }
    result
}

/// Release the session's hover master pair (idle reaper and `end_session`).
pub(super) fn release_hover_master_locked(cursor_id: &str) {
    forget_master_pointer_locked(&hover_key(cursor_id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwell_defaults_and_clamps() {
        assert_eq!(clamp_dwell(None), DEFAULT_HOVER_DWELL_MS);
        assert_eq!(clamp_dwell(Some(0)), 50);
        assert_eq!(clamp_dwell(Some(600_000)), MAX_HOVER_DWELL_MS);
        assert_eq!(clamp_dwell(Some(700)), 700);
    }

    fn popup(window: u64, title: &str) -> PopupWindow {
        PopupWindow {
            window,
            x: 0,
            y: 0,
            width: 10,
            height: 10,
            title: title.into(),
            pid: None,
        }
    }

    #[test]
    fn the_drivers_own_overlay_is_not_a_hover_popup() {
        let before = vec![popup(1, "menu")];
        let after = vec![
            popup(1, "menu"),
            popup(2, "Cua.AgentCursorOverlay.default"),
            popup(3, ""),
        ];
        let seen = hover_popups(&before, after);
        assert_eq!(seen.iter().map(|p| p.window).collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn hover_pair_has_its_own_key() {
        assert_ne!(hover_key("default"), "default");
        assert!(hover_key("default").starts_with("default"));
    }

    #[test]
    fn an_unsafe_hotplug_session_refuses_hover_master_creation() {
        let error = ensure_hover_master_for_session("regression-test:hover", true)
            .expect_err("hover master creation must refuse before opening X11");
        assert!(is_uinput_unavailable(&error));
        assert!(error.to_string().contains("scope='desktop'"));
    }
}

#[cfg(test)]
mod xtest_warp_tests {
    use super::*;
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::ConnectionExt as _;

    /// Needs an X server (run it under `xvfb-run`); moves that server's pointer.
    #[test]
    #[ignore = "needs an X server; moves its pointer"]
    fn a_real_pointer_warp_over_the_x_protocol_moves_the_pointer() {
        let (conn, screen_num) =
            x11rb::rust_connection::RustConnection::connect(None).expect("an X server on DISPLAY");
        let root = conn.setup().roots[screen_num].root;
        for (x, y) in [(120, 80), (300, 200), (10, 10)] {
            warp_real_pointer(&conn, root, x, y).expect("warp");
            let at = conn.query_pointer(root).unwrap().reply().unwrap();
            assert_eq!((at.root_x as i32, at.root_y as i32), (x, y));
        }
    }
}
