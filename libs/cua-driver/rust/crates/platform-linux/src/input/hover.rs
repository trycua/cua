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
/// After the first new popup is seen, the longest wait for it to paint before
/// reading it.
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
fn ensure_hover_master_for_session(
    display: *mut x11::xlib::Display,
    pool: &mut Mpx,
    key: &str,
    unsafe_hotplug_session: bool,
) -> Result<MasterPointerIds> {
    reject_unsafe_hotplug_session(unsafe_hotplug_session, "use scope='desktop' with dwell_ms")?;
    if let Some(pair) = pool.masters.get(key) {
        return Ok(pair.ids);
    }
    require_xi2(display)?;
    let base = pool.master_pointer_name(key);
    let parked_masters = pool.pooled_pointer_master_ids(display);
    let preference = if parked_masters.is_empty() {
        PairPreference::Any
    } else {
        PairPreference::Avoid(&parked_masters)
    };
    let pair = MasterEvents::Core.take(pool.mode, display, &base, preference)?;
    Ok(pool.attach(key, pair, None))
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

/// Wait until `popup` paints, or `until` when it does not or the server has
/// no XDamage. The direct route has no desktop watcher to report paints.
pub(super) fn await_paint(conn: &RustConnection, popup: Window, until: Instant) {
    use x11rb::protocol::{
        damage::{ConnectionExt as _, ReportLevel},
        Event,
    };
    let subscribe = || -> Result<u32> {
        conn.damage_query_version(1, 1)?.reply()?;
        let damage = conn.generate_id()?;
        conn.damage_create(damage, popup, ReportLevel::NON_EMPTY)?
            .check()?;
        // The first report covers the pixels already there. The next one
        // comes only after the region has been emptied.
        while conn.poll_for_event()?.is_some() {}
        conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE)?
            .check()?;
        Ok(damage)
    };
    let Ok(damage) = subscribe() else {
        sleep(until.saturating_duration_since(Instant::now()));
        return;
    };
    while let Some(event) = event_before(conn, until) {
        if matches!(event, Event::DamageNotify(paint) if paint.damage == damage) {
            break;
        }
    }
    let _ = conn.damage_destroy(damage);
}

/// Wait up to `dwell` for the app to react to the hover, then read the effect.
/// Ends early once a popup has appeared and finished painting.
fn dwell_and_observe(
    display: *mut x11::xlib::Display,
    before: PointerObservation<'_>,
    end: Instant,
) -> (PointerEffect, Vec<HoverPopup>, u64) {
    use cua_driver_core::desktop_state::{desktop, DesktopMode};
    let started = Instant::now();
    let popup = || {
        hover_popups(&before.popups, before.probe.popup_windows())
            .first()
            .map(|p| p.window)
    };
    if DesktopMode::foreground() {
        let probe = before.probe;
        if let Some(id) =
            foreground::read_on_change(&probe.conn, probe.root, probe.root, end, popup)
        {
            await_paint(
                &probe.conn,
                id as Window,
                end.min(Instant::now() + POPUP_PAINT_SETTLE),
            );
        }
    } else {
        let mut found = None;
        desktop().confirm(end, || {
            found = popup();
            found.is_some()
        });
        if let Some(id) = found {
            let since = desktop().snapshot().sequence;
            desktop().until(end.min(Instant::now() + POPUP_PAINT_SETTLE), |s| {
                s.paint.filter(|&(window, seq)| window == id && seq > since)
            });
        }
    }
    let dwelled_ms = started.elapsed().as_millis() as u64;
    let effect = before.finish(display);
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
    req: Request<'_>,
    cursor_id: &str,
    hover: &VirtualPointerHover,
) -> Result<HoverObservation> {
    let key = hover_key(cursor_id);
    let mut pool = mpx_op_guard(&key);
    with_display(|display| {
        let probe = probe_after_sync(display)?;
        check_point(&probe, hover.target_window, hover.x, hover.y)?;
        let saved = probe.focus_pair();
        let ids =
            ensure_hover_master_for_session(display, &mut pool, &key, crate::desktop::kde_x11())?;
        observe_hover(
            req,
            display,
            &probe,
            saved,
            hover,
            Some(ids.pointer_id),
            |x, y| warp_master_pointer(req, display, ids, x, y),
        )
    })
}

/// Move the real pointer to (`x`, `y`) with an XTest fake motion sent over the X protocol (x11rb), not through libXtst,
/// so the binary loads on a minimal image that has no `libXtst.so.6` (#9554). Waits for the server to apply it.
fn warp_real_pointer(
    req: Request<'_>,
    conn: &x11rb::rust_connection::RustConnection,
    root: u32,
    x: i32,
    y: i32,
) -> Result<()> {
    use x11rb::protocol::xtest::ConnectionExt as _;
    req.send(|| {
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
pub fn send_real_pointer_hover(
    req: Request<'_>,
    hover: &VirtualPointerHover,
) -> Result<HoverObservation> {
    with_display(|display| {
        let probe = focus_guard::X::on(connect_x11_for_input(req)?)?;
        observe_hover(
            req,
            display,
            &probe,
            probe.focus_pair(),
            hover,
            None,
            |x, y| warp_real_pointer(req, &probe.conn, probe.root, x, y),
        )
    })
}

fn observe_hover(
    req: Request<'_>,
    display: *mut x11::xlib::Display,
    probe: &focus_guard::X,
    saved: (Option<Window>, Window),
    hover: &VirtualPointerHover,
    hover_device_id: Option<i32>,
    warp: impl Fn(i32, i32) -> Result<()>,
) -> Result<HoverObservation> {
    // The approach can already reveal a hover-only control.
    let core_before = core_pointer_position(display);
    let before = PointerObservation::read(
        display,
        probe,
        saved,
        Some(hover.target_window),
        (hover.x, hover.y),
    );
    let (nx, ny) = (
        hover.x + if hover.x > 3 { -3 } else { 3 },
        hover.y + if hover.y > 3 { -3 } else { 3 },
    );
    // GTK arms the tooltip timer on motion after the enter.
    warp(nx, ny)?;
    sleep(Duration::from_millis(50));
    warp(hover.x, hover.y)?;
    if hover_device_id.is_none() {
        sleep(Duration::from_millis(50));
    }
    let (effect, popups, dwelled_ms) = dwell_and_observe(
        display,
        before,
        req.deadline(Duration::from_millis(hover.dwell_ms)),
    );
    Ok(HoverObservation {
        effect,
        popups,
        dwelled_ms,
        core_pointer_before: core_before,
        core_pointer_after: core_pointer_position(display),
        hover_device_id,
        path: if hover_device_id.is_some() {
            MPX_HOVER_PATH
        } else {
            REAL_HOVER_PATH
        },
    })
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
        let error = ensure_hover_master_for_session(
            std::ptr::null_mut(),
            &mut Mpx::default(),
            "regression-test:hover",
            true,
        )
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
            warp_real_pointer(Request::default(), &conn, root, x, y).expect("warp");
            let at = conn.query_pointer(root).unwrap().reply().unwrap();
            assert_eq!((at.root_x as i32, at.root_y as i32), (x, y));
        }
    }
}
