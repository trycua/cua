// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicks, drags and scrolls: the `zwlr_virtual_pointer_v1` session, and the
//! route each pointer call takes.

#[cfg(feature = "portal-input")]
use super::activation::activate_window_for_input;
use super::compositor_peer::session;
use super::connection::State;
use super::cua_compositor::{
    inject_drag_desktop, inject_scroll_desktop, inject_send, is_inject_mode,
};
use super::foreign_toplevel::matching_handle;
use super::layout::{desktop_layout, DesktopInputSpace};
#[cfg(feature = "portal-input")]
use super::libei;
#[cfg(feature = "portal-input")]
use super::libei_input::{
    libei_click, libei_click_point, libei_drag, libei_move_absolute, libei_scroll,
};
use super::PORTAL_INPUT_ENABLED;
use crate::input::Request;
use crate::routes::{CursorReadout, CursorReadoutRoute, DesktopDrag, DesktopPointerRoute, Outcome};
use cua_driver_core::action_record::ActionTransport;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::{Connection, Proxy as _};
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Linux evdev BTN_LEFT — the button code the virtual-pointer protocol expects.
const BTN_LEFT: u32 = 0x110;

// ── Input session helper ─────────────────────────────────────────────────────

/// Sentinel substring carried by the `open_vptr_session` error when the
/// compositor exposes no `zwlr_virtual_pointer_manager_v1` (KWin/Plasma,
/// Mutter/GNOME). The input dispatch matches on this to decide whether the
/// libei/portal fallback ([`libei`]) can recover the call. Kept as a string
/// marker (rather than a typed error) so the existing `anyhow::Result`
/// signatures of every input fn are unchanged. See #1982.
const NO_VPTR_MARKER: &str = "no-zwlr-virtual-pointer";

#[cfg(feature = "portal-input")]
/// True when `err` is the "compositor has no wlroots virtual-pointer" failure
/// from [`open_vptr_session`] — i.e. the point where a non-wlroots compositor
/// needs the libei fallback rather than a hard error.
fn is_no_vptr(err: &anyhow::Error) -> bool {
    err.to_string().contains(NO_VPTR_MARKER)
}

/// Run the wlroots virtual-pointer closure `f`; if it fails specifically
/// because the compositor exposes no `zwlr_virtual_pointer_manager_v1` and this
/// binary carries the `portal-input` feature, run the libei `fallback` instead.
/// Any other wlroots error (and the no-vptr error in a build without the
/// feature) propagates unchanged. This is the single seam through which #1982's
/// KDE/GNOME input recovery flows.
fn with_libei_fallback<T>(
    f: impl FnOnce() -> anyhow::Result<T>,
    #[cfg(feature = "portal-input")] fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match virtual_pointer_outcome(f()) {
        Outcome::Done(value) => Ok(value),
        Outcome::Refused(error) => Err(error),
        #[cfg(feature = "portal-input")]
        Outcome::NotApplicable => fallback(),
        #[cfg(not(feature = "portal-input"))]
        Outcome::NotApplicable => unreachable!("no virtual-pointer fallback compiled in"),
    }
}

/// A virtual-pointer result as a route outcome: a compositor without the
/// virtual pointer passes on to libei in a `portal-input` build, and is
/// refused without the feature.
fn virtual_pointer_outcome<T>(result: anyhow::Result<T>) -> Outcome<T> {
    match result {
        #[cfg(feature = "portal-input")]
        Err(e) if is_no_vptr(&e) => {
            tracing::info!(
                "wlroots virtual-pointer unavailable ({e}); falling back to libei/portal"
            );
            Outcome::NotApplicable
        }
        result => result.into(),
    }
}

/// Live virtual-pointer session: connection + queue + the bound objects every
/// pointer op (click, scroll, drag) needs. Returned by [`open_vptr_session`].
struct VptrSession {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    vptr: ZwlrVirtualPointerV1,
    /// `motion_absolute` extent: the logical size of the first output, which
    /// is the one capture shows.
    output_w: u32,
    output_h: u32,
    /// Buttons pressed and not released yet: dropping the session releases
    /// them, whatever stopped the action.
    held: Vec<u32>,
    /// Destroyed by [`VptrSession::finish`].
    done: bool,
}

impl VptrSession {
    /// Wait until the compositor has handled every request sent so far.
    fn sync(&mut self) -> anyhow::Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    /// Send pointer events, unless the tool call this action serves is over
    /// (see [`crate::input::action`]), then wait for the compositor.
    fn send(
        &mut self,
        req: Request<'_>,
        events: impl FnOnce(&ZwlrVirtualPointerV1),
    ) -> anyhow::Result<()> {
        let (conn, vptr) = (&self.conn, &self.vptr);
        req.admit(|| {
            events(vptr);
            vptr.frame();
            conn.flush()
        })??;
        self.sync()
    }

    fn motion(&mut self, req: Request<'_>, px: u32, py: u32) -> anyhow::Result<()> {
        let (w, h) = (self.output_w, self.output_h);
        self.send(req, |vptr| {
            vptr.motion_absolute(event_time_ms(), px, py, w, h)
        })
    }

    fn press(&mut self, req: Request<'_>, button: u32) -> anyhow::Result<()> {
        let (conn, vptr) = (&self.conn, &self.vptr);
        req.admit(|| {
            vptr.button(event_time_ms(), button, ButtonState::Pressed);
            vptr.frame();
            conn.flush()
        })??;
        self.held.push(button);
        self.sync()
    }

    /// Release `button`. Cleanup: it goes out even once the call is over.
    fn release(&mut self, button: u32) -> anyhow::Result<()> {
        self.held.retain(|held| *held != button);
        self.vptr
            .button(event_time_ms(), button, ButtonState::Released);
        self.vptr.frame();
        self.sync()
    }

    /// Destroy the virtual pointer once the action is complete.
    fn finish(mut self) -> anyhow::Result<()> {
        self.done = true;
        self.vptr.destroy();
        self.sync()
    }

    /// Output point -> clamped `motion_absolute` coordinates.
    fn abs(&self, x: i32, y: i32) -> (u32, u32) {
        pointer_abs(self.output_w, self.output_h, x, y)
    }
}

fn pointer_abs(w: u32, h: u32, x: i32, y: i32) -> (u32, u32) {
    let clamp = |v: i32, extent: u32| v.clamp(0, (extent as i32).saturating_sub(1)) as u32;
    (clamp(x, w), clamp(y, h))
}

impl VptrSession {
    /// Puts the pointer at output pixel `(px, py)` so the compositor picks
    /// the surface under it. A `motion_absolute` to where the pointer already
    /// is carries no motion, and Hyprland re-picks pointer focus only on
    /// motion: a window mapped under a stationary pointer (a terminal opened
    /// from the keyboard) never got the wheel or the button that followed.
    /// Approaching from the next pixel always moves the pointer.
    fn point_at(&mut self, req: Request<'_>, px: u32, py: u32) -> anyhow::Result<()> {
        self.motion(req, approach_pixel(px, self.output_w), py)?;
        self.motion(req, px, py)
    }
}

impl Drop for VptrSession {
    /// An action that stopped early still releases what it pressed.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        for button in std::mem::take(&mut self.held) {
            self.vptr
                .button(event_time_ms(), button, ButtonState::Released);
            self.vptr.frame();
        }
        self.vptr.destroy();
        let _ = self.conn.flush();
    }
}

/// A pixel next to `px` on an output `extent` pixels wide.
fn approach_pixel(px: u32, extent: u32) -> u32 {
    if px > 0 {
        px - 1
    } else {
        (px + 1).min(extent.saturating_sub(1))
    }
}

/// Open a virtual-pointer session, on a window when `activate_window_id` names
/// one.
fn open_vptr_session(activate_window_id: Option<u64>) -> anyhow::Result<VptrSession> {
    open_vptr_session_on(Connection::connect_to_env()?, activate_window_id)
}

fn open_vptr_session_on(
    conn: Connection,
    activate_window_id: Option<u64>,
) -> anyhow::Result<VptrSession> {
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    for _ in 0..5 {
        queue.roundtrip(&mut state)?;
    }

    // Evaluate the virtual-pointer / NO_VPTR_MARKER path FIRST: on compositors
    // that expose neither zwlr_virtual_pointer nor zwlr_foreign_toplevel
    // (KWin/Plasma, Mutter/GNOME) we must surface the marker so
    // `with_libei_fallback` re-routes through libei/portal. Requiring
    // foreign-toplevel up front would mask the marker and leave the libei
    // fallback dead. See #1982.
    let mgr = state.vptr_manager.clone().ok_or_else(|| {
        if PORTAL_INPUT_ENABLED {
            // The caller (via `with_libei_fallback`) recognises NO_VPTR_MARKER
            // and re-routes the op through the libei/portal backend, which DOES
            // reach KWin/Plasma and Mutter/GNOME. Keep the marker in the text.
            anyhow::anyhow!(
                "compositor does not expose zwlr_virtual_pointer_manager_v1 \
                 ({NO_VPTR_MARKER})"
            )
        } else {
            // KWin/Plasma and Mutter/GNOME don't implement zwlr_virtual_pointer,
            // and this build has no libei/portal fallback — so input has no
            // backend at all rather than silently no-op'ing. The marker still
            // lets the dispatch layer classify the failure uniformly. See #1982.
            anyhow::anyhow!(
                "no input backend for this compositor ({NO_VPTR_MARKER}): it \
                 exposes no zwlr_virtual_pointer_manager_v1 and this build was \
                 compiled without libei/portal support (#1982). Use the \
                 portal-enabled Linux build for input on KDE Plasma / GNOME, or \
                 a wlroots compositor (sway, labwc, hyprland)."
            )
        }
    })?;

    // foreign-toplevel is only needed to activate a specific window before
    // synthesising input; require it only when a caller actually asks for that.
    if activate_window_id.is_some() && state.manager.is_none() {
        anyhow::bail!("compositor does not expose zwlr_foreign_toplevel_manager_v1");
    }

    let seat = state.seats.selected().ok_or_else(|| {
        anyhow::anyhow!("compositor exposed no wl_seat for virtual-pointer input")
    })?;

    if let Some(id) = activate_window_id {
        let handle = matching_handle(&state, id)
            .ok_or_else(|| anyhow::anyhow!("no native Wayland toplevel for window_id {id}"))?;
        handle.activate(&seat);
        queue.roundtrip(&mut state)?;
    }

    // Unmapped, absolute motion spans every output, while capture shows the
    // first one: map the pointer to the output its coordinates are read from.
    let vptr = match &state.output {
        Some(output) if mgr.version() >= 2 => {
            mgr.create_virtual_pointer_with_output(Some(&seat), Some(output), &qh, ())
        }
        _ => mgr.create_virtual_pointer(Some(&seat), &qh, ()),
    };
    let (output_w, output_h) = (state.output_w.max(1), state.output_h.max(1));
    Ok(VptrSession {
        conn,
        queue,
        state,
        vptr,
        output_w,
        output_h,
        held: Vec::new(),
        done: false,
    })
}

/// Linux evdev codes used by the virtual pointer, nested compositor and EIS.
#[derive(Debug, Clone, Copy)]
#[repr(u32)]
pub enum PointerButton {
    Left = BTN_LEFT,
    Right = 0x111,
    Middle = 0x112,
}

impl From<u8> for PointerButton {
    fn from(button: u8) -> Self {
        match button {
            2 => Self::Middle,
            3 => Self::Right,
            _ => Self::Left,
        }
    }
}

pub fn evdev_pointer_button(button: u8) -> u32 {
    PointerButton::from(button) as u32
}

pub(super) fn monotonic_us() -> u64 {
    let mut value = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut value) } != 0 {
        return 0;
    }
    (value.tv_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(value.tv_nsec as u64 / 1000)
}

/// Wayland uses a wrapping 32-bit millisecond clock.
pub(super) fn event_time_ms() -> u32 {
    ((monotonic_us() / 1000) as u32).max(1)
}

/// Click through a foreground target already guarded by
/// [`crate::interaction::with_target_foreground`]. wlroots keeps its native
/// virtual-pointer path.
/// If that path is unavailable and libei needs a potentially blocking portal
/// readiness wait, re-enter the exact foreground guard *after* readiness so
/// ownership and focus are freshly verified immediately before the actual libei
/// dispatch.
#[cfg(feature = "portal-input")]
pub fn click_focused(
    req: Request<'_>,
    (x, y): (i32, i32),
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    with_libei_fallback(
        || click_vptr(req, (x, y), count, button, true),
        || {
            libei::wait_pointer_ready()?;
            if let Some(target) = req.target {
                return crate::interaction::with_target_foreground(
                    req,
                    target.pid,
                    target.id,
                    crate::interaction::RestoreMode::RestorePrevious,
                    |req| libei_click(req, x, y, count, button),
                );
            }
            libei_click(req, x, y, count, button)
        },
    )
}

#[cfg(not(feature = "portal-input"))]
pub fn click_focused(
    req: Request<'_>,
    at: (i32, i32),
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    click_vptr(req, at, count, button, true)
}

/// wlroots virtual-pointer implementation of a click at an output point. A
/// window click at `(0, 0)` means the output centre; a desktop click there is
/// a real pixel of the screenshot, so it does not set `centre_origin`.
fn click_vptr(
    req: Request<'_>,
    (x, y): (i32, i32),
    count: u32,
    button: u8,
    centre_origin: bool,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session(None)?;
    req.pause(std::time::Duration::from_millis(40));
    let (px, py) = if centre_origin && (x, y) == (0, 0) {
        (sess.output_w / 2, sess.output_h / 2)
    } else {
        sess.abs(x, y)
    };
    let btn = evdev_pointer_button(button);
    sess.point_at(req, px, py)?;
    req.pause(std::time::Duration::from_millis(15));
    for i in 0..count.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(80));
            sess.motion(req, px, py)?;
            req.pause(std::time::Duration::from_millis(15));
        }
        sess.press(req, btn)?;
        req.pause(std::time::Duration::from_millis(20));
        sess.release(btn)?;
    }
    // Keep the synthetic-cursor registry in sync with the warp we just
    // performed so a subsequent pointer metadata read reflects reality.
    record_synth_cursor(px as i32, py as i32);
    sess.finish()
}

/// Synthesize a vertical or horizontal scroll on the activated toplevel. Each
/// tick emits an `axis_source(wheel)` + `axis_discrete(1)` pair through the
/// virtual-pointer protocol, mirroring how a real wheel notch decomposes. The
/// magnitude follows wl_pointer convention: ±10 (in wl_fixed = ×256) per tick.
pub fn scroll(
    req: Request<'_>,
    window_id: u64,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    scroll_at(req, window_id, None, direction, amount)
}

/// Scroll after positioning the synthetic pointer over an output-relative
/// target. Wayland routes wheel events to the surface beneath the pointer, so
/// pixel-addressed scrolls must not inherit an unrelated cursor position.
pub fn scroll_at(
    req: Request<'_>,
    window_id: u64,
    point: Option<(i32, i32)>,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    with_libei_fallback(
        || scroll_vptr(req, Some(window_id), point, direction, amount),
        #[cfg(feature = "portal-input")]
        || {
            libei::wait_scroll_ready()?;
            activate_window_for_input(req, window_id)?;
            if let Some((x, y)) = point {
                libei_move_absolute(req, x, y)?;
            }
            libei_scroll(req, direction, amount)
        },
    )
}

/// The `wl_pointer` axis and the sign of one wheel detent in `direction`.
pub(super) fn wheel(direction: &str) -> anyhow::Result<(Axis, i32)> {
    Ok(match direction.to_ascii_lowercase().as_str() {
        "up" => (Axis::VerticalScroll, -1),
        "down" => (Axis::VerticalScroll, 1),
        "left" => (Axis::HorizontalScroll, -1),
        "right" => (Axis::HorizontalScroll, 1),
        other => anyhow::bail!("unknown scroll direction: {other}"),
    })
}

/// wlroots virtual-pointer implementation of [`scroll`].
fn scroll_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    point: Option<(i32, i32)>,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session(window_id)?;
    if let Some((x, y)) = point {
        let (px, py) = sess.abs(x, y);
        sess.point_at(req, px, py)?;
        record_synth_cursor(px as i32, py as i32);
        req.pause(std::time::Duration::from_millis(15));
    }
    let (axis, sign) = wheel(direction)?;
    // axis_discrete: `value` is logical units (the wayland-rs wrapper
    // converts to wl_fixed internally); `discrete` is the tick count.
    let value: f64 = (sign as f64) * 10.0;
    for i in 0..amount.max(1) {
        if i > 0 {
            req.pause(std::time::Duration::from_millis(25));
        }
        sess.send(req, |vptr| {
            vptr.axis_source(AxisSource::Wheel);
            vptr.axis_discrete(event_time_ms(), axis, value, sign);
        })?;
    }
    sess.finish()
}

pub(super) fn record_synth_cursor(x: i32, y: i32) {
    session().last_motion = Some((x, y));
}

/// The last position sent by this process, independent of physical motion.
pub fn last_synth_cursor_pos() -> Option<(i32, i32)> {
    session().last_motion
}

impl CursorReadoutRoute {
    /// Read the pointer on this route. An error carries the whole message.
    pub(crate) fn read(self) -> anyhow::Result<CursorReadout> {
        match self {
            // Native Wayland has no protocol for clients to query the real
            // global cursor position, so report the synthetic registry that
            // records every `motion_absolute` this process emits.
            CursorReadoutRoute::LastSynthetic => {
                // The registry holds layout coordinates; a KWin or Mutter
                // desktop frame can start elsewhere, and agents read this in
                // that frame.
                let frame = desktop_layout()
                    .map_err(|e| anyhow::anyhow!("Could not read the desktop layout: {e:#}"))?
                    .map(|l| l.frame);
                let in_frame =
                    |(x, y): (i32, i32)| frame.as_ref().map_or((x, y), |f| f.to_local(x, y));
                Ok(CursorReadout::Unsupported {
                    last_synthetic: last_synth_cursor_pos().map(in_frame),
                })
            }
            CursorReadoutRoute::X11 => {
                x11_pointer_position().map(|(x, y)| CursorReadout::X11(x, y))
            }
        }
    }
}

/// The real pointer position on the X11 root window.
fn x11_pointer_position() -> anyhow::Result<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let reply = conn.query_pointer(root)?.reply()?;
    Ok((reply.root_x as i32, reply.root_y as i32))
}

fn move_cursor_absolute_vptr(req: Request<'_>, x: i32, y: i32) -> anyhow::Result<()> {
    let mut sess = open_vptr_session(None)?;
    let (px, py) = sess.abs(x, y);
    sess.motion(req, px, py)?;
    record_synth_cursor(px as i32, py as i32);
    sess.finish()
}

/// Press-drag-release on a native Wayland toplevel. Emits one button press at
/// `(from_x, from_y)`, then `steps` interpolated motion events along the
/// straight segment to `(to_x, to_y)`, then a release. Coordinates are
/// output-relative; window-local coords need the nested cua-compositor
/// injection socket (`CUA_INJECT_SOCKET`).
pub fn drag(
    req: Request<'_>,
    window_id: u64,
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "portal-input"))]
    let _ = duration_ms;
    with_libei_fallback(
        || drag_vptr(req, Some(window_id), from, to, steps, button),
        #[cfg(feature = "portal-input")]
        || {
            libei::wait_pointer_ready()?;
            activate_window_for_input(req, window_id)?;
            libei_drag(req, from, to, steps, duration_ms, button)
        },
    )
}

/// The most intermediate motions a drag sends: the `steps` maximum the drag
/// tools advertise.
pub(super) const MAX_DRAG_STEPS: u32 = 200;

/// A drag's motions after its press: `steps` points from `from` toward `to`,
/// each aimed through `aim`, then `end`. `steps` is clamped to
/// `1..=MAX_DRAG_STEPS`, and each point is computed only when it is sent.
fn drag_path(
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    end: (u32, u32),
    mut aim: impl FnMut(i32, i32) -> (u32, u32),
) -> impl ExactSizeIterator<Item = (u32, u32)> {
    let n = steps.clamp(1, MAX_DRAG_STEPS) as usize;
    (1..n + 2).map(move |s| {
        if s > n {
            return end;
        }
        let t = s as f64 / n as f64;
        // In i64, the distance between any two i32 points cannot overflow.
        let x = (f64::from(from.0) + (i64::from(to.0) - i64::from(from.0)) as f64 * t).round();
        let y = (f64::from(from.1) + (i64::from(to.1) - i64::from(from.1)) as f64 * t).round();
        aim(x as i32, y as i32)
    })
}

/// wlroots virtual-pointer implementation of [`drag`].
fn drag_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    from: (i32, i32),
    to: (i32, i32),
    steps: u32,
    button: u8,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session(window_id)?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let btn = evdev_pointer_button(button);
    let clamp_xy = |x: i32, y: i32| pointer_abs(w, h, x, y);
    let (fx, fy) = clamp_xy(from.0, from.1);
    let (tx, ty) = clamp_xy(to.0, to.1);
    sess.motion(req, fx, fy)?;
    req.pause(std::time::Duration::from_millis(15));
    sess.press(req, btn)?;
    for (x, y) in drag_path(from, to, steps, (tx, ty), clamp_xy) {
        sess.motion(req, x, y)?;
        req.pause(std::time::Duration::from_millis(8));
    }
    // Sync the synthetic-cursor registry with the drag endpoint so a
    // subsequent pointer metadata read reports where we left the pointer.
    record_synth_cursor(tx as i32, ty as i32);
    sess.release(btn)?;
    sess.finish()
}

impl DesktopPointerRoute {
    /// Click a desktop-frame point without selecting or activating a
    /// toplevel: the Wayland peer of an XTest root-window click.
    pub(crate) fn click(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
        count: usize,
        button: u8,
        modifiers: &[&str],
    ) -> Outcome<()> {
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                let btn = evdev_pointer_button(button);
                inject_send(req, &[format!("d {x} {y} {} {btn}", (count as u32).max(1))]).into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                virtual_pointer_outcome(click_vptr(req, (x, y), count as u32, button, false))
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| libei_click_point(req, x, y, count as u32, button))
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_click_xtest_desktop_with_modifiers(
                req, x, y, button, count, modifiers,
            )
            .into(),
        }
    }

    /// Scroll at a desktop-frame point without activating a named toplevel.
    pub(crate) fn scroll(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
        direction: &str,
        ticks: u32,
        amount: usize,
    ) -> Outcome<()> {
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                inject_scroll_desktop(req, x, y, direction, ticks).into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                virtual_pointer_outcome(scroll_vptr(req, None, Some((x, y)), direction, ticks))
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| {
                    libei::wait_scroll_ready()?;
                    libei_move_absolute(req, x, y)?;
                    libei_scroll(req, direction, ticks)
                })
                .into(),
            DesktopPointerRoute::X11 => {
                crate::input::send_scroll_xtest_desktop(req, x, y, direction, amount).into()
            }
        }
    }

    /// Drag through desktop-frame points without activating a named toplevel.
    pub(crate) fn drag(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        drag: DesktopDrag<'_>,
    ) -> Outcome<()> {
        let DesktopDrag {
            from,
            to,
            steps,
            duration_ms,
            button,
            modifiers,
        } = drag;
        let layout = || -> anyhow::Result<_> {
            Ok((
                space.input_layout(from.0, from.1)?,
                space.input_layout(to.0, to.1)?,
            ))
        };
        match self {
            DesktopPointerRoute::Injected => {
                if !is_inject_mode() {
                    return Outcome::NotApplicable;
                }
                inject_drag_desktop(
                    req,
                    from,
                    to,
                    steps as u32,
                    duration_ms,
                    evdev_pointer_button(button),
                )
                .into()
            }
            DesktopPointerRoute::VirtualPointer => {
                let (from, to) = match layout() {
                    Ok(points) => points,
                    Err(error) => return Outcome::Refused(error),
                };
                virtual_pointer_outcome(drag_vptr(req, None, from, to, steps as u32, button))
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => layout()
                .and_then(|(from, to)| {
                    libei::wait_pointer_ready()?;
                    libei_drag(req, from, to, steps as u32, duration_ms, button)
                })
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_drag_xtest_desktop_with_modifiers(
                req,
                from.0,
                from.1,
                to.0,
                to.1,
                button,
                duration_ms,
                steps,
                modifiers,
            )
            .into(),
        }
    }

    /// Warp the cursor to a desktop-frame point (the `get_desktop_state`
    /// frame), returning the transport that moved it.
    pub(crate) fn move_cursor(
        self,
        req: Request<'_>,
        space: &DesktopInputSpace,
        (x, y): (i32, i32),
    ) -> Outcome<ActionTransport> {
        match self {
            DesktopPointerRoute::Injected => Outcome::NotApplicable,
            DesktopPointerRoute::VirtualPointer => {
                let (x, y) = match space.input_layout(x, y) {
                    Ok(point) => point,
                    Err(error) => return Outcome::Refused(error),
                };
                virtual_pointer_outcome(
                    move_cursor_absolute_vptr(req, x, y)
                        .map(|()| ActionTransport::LinuxWaylandVirtualPointer),
                )
            }
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => space
                .input_layout(x, y)
                .and_then(|(x, y)| libei_move_absolute(req, x, y))
                .map(|()| ActionTransport::LinuxLibei)
                .into(),
            DesktopPointerRoute::X11 => crate::input::send_move_xtest_desktop(req, x, y)
                .map(|()| ActionTransport::LinuxXTest)
                .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_sends_at_most_the_advertised_steps_and_ends_on_its_endpoint() {
        // `steps` comes from the caller, after the button is already down.
        let path = drag_path((0, 0), (100, 50), u32::MAX, (100, 50), |x, y| {
            (x as u32, y as u32)
        });
        assert_eq!(path.len(), 201);
        let points: Vec<_> = path.collect();
        assert_eq!(points[99], (50, 25));
        assert_eq!(points.last(), Some(&(100, 50)));
        let path = drag_path((0, 0), (10, 0), 0, (10, 0), |x, y| (x as u32, y as u32));
        assert_eq!(path.collect::<Vec<_>>(), [(10, 0), (10, 0)]);
    }

    #[test]
    fn a_drag_between_opposite_coordinate_extremes_aims_every_point() {
        // The path is interpolated after the press, so its arithmetic must
        // not overflow for any pair of points the caller can pass.
        let (min, max) = (i32::MIN, i32::MAX);
        let mut aimed = Vec::new();
        let path = drag_path((min, max), (max, min), 2, (0, 0), |x, y| {
            aimed.push((x, y));
            (0, 0)
        });
        assert_eq!(path.count(), 3);
        assert_eq!(aimed, [(-1, -1), (max, min)]);
    }

    /// The pointer always moves before a desktop click or scroll, even when
    /// it already sits on the target pixel (corners and 1-pixel outputs too).
    #[test]
    fn approach_pixel_is_a_different_pixel_on_the_output() {
        assert_eq!(approach_pixel(640, 1280), 639);
        assert_eq!(approach_pixel(0, 1280), 1);
        assert_eq!(approach_pixel(1279, 1280), 1278);
        assert_eq!(approach_pixel(0, 1), 0, "a 1-pixel output has nowhere else");
    }

    mod vptr_output_mode_tests {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        use super::super::super::connection::is_current_output_mode;
        use super::super::*;
        use wayland_client::protocol::wl_output;
        use wayland_client::WEnum;

        const MODE_CURRENT: u32 = 0x1;
        const MODE_PREFERRED: u32 = 0x2;

        #[derive(Clone, Debug)]
        struct OutputSpec {
            name: &'static str,
            transform: i32,
            modes: Vec<(u32, i32, i32)>,
        }

        #[derive(Debug, PartialEq, Eq)]
        enum VptrReq {
            CreatedOnPrimaryOutput(bool),
            MotionAbsolute {
                x: u32,
                y: u32,
                x_extent: u32,
                y_extent: u32,
            },
            Button {
                button: u32,
                state: u32,
            },
            Frame,
            Destroy,
        }

        fn push_string(out: &mut Vec<u8>, s: &str) {
            let bytes = s.as_bytes();
            let padded = (bytes.len() + 4) & !3;
            out.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
            out.extend_from_slice(bytes);
            out.resize(out.len() + padded - bytes.len(), 0);
        }

        fn message(object: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
            let size = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(size as usize);
            out.extend_from_slice(&object.to_ne_bytes());
            out.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
            out.extend_from_slice(payload);
            out
        }

        fn global_event(registry: u32, name: u32, interface: &str, version: u32) -> Vec<u8> {
            let mut payload = Vec::new();
            payload.extend_from_slice(&name.to_ne_bytes());
            push_string(&mut payload, interface);
            payload.extend_from_slice(&version.to_ne_bytes());
            message(registry, 0, &payload)
        }

        fn output_geometry_event(output: u32, transform: i32) -> Vec<u8> {
            let mut payload = Vec::new();
            for v in [0i32, 0, 309, 174, 0] {
                payload.extend_from_slice(&v.to_ne_bytes());
            }
            push_string(&mut payload, "Test");
            push_string(&mut payload, "Panel");
            payload.extend_from_slice(&transform.to_ne_bytes());
            message(output, 0, &payload)
        }

        fn output_mode_event(output: u32, flags: u32, width: i32, height: i32) -> Vec<u8> {
            let mut payload = Vec::with_capacity(16);
            payload.extend_from_slice(&flags.to_ne_bytes());
            payload.extend_from_slice(&width.to_ne_bytes());
            payload.extend_from_slice(&height.to_ne_bytes());
            payload.extend_from_slice(&60_000i32.to_ne_bytes());
            message(output, 1, &payload)
        }

        fn output_name_event(output: u32, name: &str) -> Vec<u8> {
            let mut payload = Vec::new();
            push_string(&mut payload, name);
            message(output, 4, &payload)
        }

        fn word(bytes: &[u8], index: usize) -> u32 {
            let start = index * 4;
            u32::from_ne_bytes(bytes[start..start + 4].try_into().unwrap())
        }

        fn serve(
            mut stream: UnixStream,
            outputs: Vec<OutputSpec>,
            late_modes: Vec<(u32, i32, i32)>,
        ) -> Vec<VptrReq> {
            let mut globals: Vec<(&str, u32)> =
                vec![("wl_seat", 7), ("zwlr_virtual_pointer_manager_v1", 2)];
            for _ in &outputs {
                globals.push(("wl_output", 4));
            }
            let mut registry = 0u32;
            let mut vptr_mgr = 0u32;
            let mut vptr = 0u32;
            let mut primary_output = 0u32;
            let mut next_output = outputs.into_iter();
            let mut pending = Vec::new();
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut recorded = Vec::new();
            let mut syncs = 0usize;
            loop {
                while buffer.len() < 8 || buffer.len() < (word(&buffer, 1) >> 16) as usize {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return recorded,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                let size = (word(&buffer, 1) >> 16) as usize;
                let req: Vec<u8> = buffer.drain(..size).collect();
                let (object, opcode) = (word(&req, 0), word(&req, 1) & 0xffff);
                match (object, opcode) {
                    (1, 0) => {
                        syncs += 1;
                        if syncs == 6 && primary_output != 0 {
                            for &(flags, width, height) in &late_modes {
                                pending.extend(output_mode_event(
                                    primary_output,
                                    flags,
                                    width,
                                    height,
                                ));
                            }
                            if !late_modes.is_empty() {
                                pending.extend(message(primary_output, 2, &[]));
                            }
                        }
                        let cb = word(&req, 2);
                        pending.extend(message(cb, 0, &0u32.to_ne_bytes()));
                        pending.extend(message(1, 1, &cb.to_ne_bytes()));
                        if stream.write_all(&pending).is_err() {
                            return recorded;
                        }
                        pending.clear();
                    }
                    (1, 1) => {
                        registry = word(&req, 2);
                        for (idx, (iface, version)) in globals.iter().enumerate() {
                            pending.extend(global_event(registry, idx as u32 + 1, iface, *version));
                        }
                    }
                    (obj, 0) if obj == registry => {
                        let name = word(&req, 2) as usize - 1;
                        let new_id = word(&req, req.len() / 4 - 1);
                        match globals[name].0 {
                            "zwlr_virtual_pointer_manager_v1" => vptr_mgr = new_id,
                            "wl_output" => {
                                if let Some(spec) = next_output.next() {
                                    if primary_output == 0 {
                                        primary_output = new_id;
                                    }
                                    pending.extend(output_name_event(new_id, spec.name));
                                    pending.extend(output_geometry_event(new_id, spec.transform));
                                    for (flags, width, height) in spec.modes {
                                        pending.extend(output_mode_event(
                                            new_id, flags, width, height,
                                        ));
                                    }
                                    pending.extend(message(new_id, 3, &1i32.to_ne_bytes()));
                                    pending.extend(message(new_id, 2, &[]));
                                }
                            }
                            _ => {}
                        }
                    }
                    (obj, 2) if obj == vptr_mgr => {
                        recorded.push(VptrReq::CreatedOnPrimaryOutput(
                            word(&req, 3) == primary_output,
                        ));
                        vptr = word(&req, 4);
                    }
                    (obj, 1) if obj == vptr => {
                        recorded.push(VptrReq::MotionAbsolute {
                            x: word(&req, 3),
                            y: word(&req, 4),
                            x_extent: word(&req, 5),
                            y_extent: word(&req, 6),
                        });
                    }
                    (obj, 2) if obj == vptr => {
                        recorded.push(VptrReq::Button {
                            button: word(&req, 3),
                            state: word(&req, 4),
                        });
                    }
                    (obj, 4) if obj == vptr => recorded.push(VptrReq::Frame),
                    (obj, 8) if obj == vptr => recorded.push(VptrReq::Destroy),
                    _ => {}
                }
            }
        }

        #[test]
        fn virtual_pointer_keeps_current_mode_when_trailing_non_current_modes_arrive() {
            // Mir emits every connector mode in order, marking only the active
            // mode with `current` (e.g. 1366x768 followed by smaller modes down
            // to 640x480). Ignoring the flag would shrink the extent to 640x480
            // and clamp clicks in a right-hand window onto the screen edge.
            let outputs = vec![OutputSpec {
                name: "eDP-1",
                transform: 0,
                modes: vec![
                    (MODE_CURRENT | MODE_PREFERRED, 1366, 768),
                    (0, 1280, 720),
                    (0, 1024, 768),
                    (0, 800, 600),
                    (0, 640, 480),
                ],
            }];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, Vec::new()));
            let conn = Connection::from_socket(client).unwrap();
            let mut sess = open_vptr_session_on(conn, None).unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            assert_eq!(sess.abs(1078, 252), (1078, 252));
            assert_eq!(sess.abs(1208, 452), (1208, 452));
            assert_eq!(sess.abs(1008, 392), (1008, 392));

            let (px, py) = sess.abs(1078, 252);
            sess.point_at(crate::input::Request::default(), px, py)
                .unwrap();
            sess.press(crate::input::Request::default(), BTN_LEFT)
                .unwrap();
            sess.release(BTN_LEFT).unwrap();
            sess.finish().unwrap();

            let recorded = compositor.join().unwrap();
            assert_eq!(
                recorded,
                vec![
                    VptrReq::CreatedOnPrimaryOutput(true),
                    VptrReq::MotionAbsolute {
                        x: 1077,
                        y: 252,
                        x_extent: 1366,
                        y_extent: 768,
                    },
                    VptrReq::Frame,
                    VptrReq::MotionAbsolute {
                        x: 1078,
                        y: 252,
                        x_extent: 1366,
                        y_extent: 768,
                    },
                    VptrReq::Frame,
                    VptrReq::Button {
                        button: BTN_LEFT,
                        state: 1,
                    },
                    VptrReq::Frame,
                    VptrReq::Button {
                        button: BTN_LEFT,
                        state: 0,
                    },
                    VptrReq::Frame,
                    VptrReq::Destroy,
                ]
            );
        }

        #[test]
        fn virtual_pointer_ignores_non_current_and_empty_modes_and_applies_mode_switches() {
            let outputs = vec![OutputSpec {
                name: "eDP-1",
                transform: 1,
                modes: vec![
                    (MODE_PREFERRED, 1920, 1080),
                    (MODE_CURRENT, 1366, 768),
                    (MODE_CURRENT, 0, 768),
                    (0, 640, 480),
                ],
            }];
            let late_modes = vec![(0, 800, 600), (MODE_CURRENT, 1280, 720), (0, 640, 480)];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, late_modes));
            let conn = Connection::from_socket(client).unwrap();
            let mut sess = open_vptr_session_on(conn, None).unwrap();
            assert_eq!((sess.output_w, sess.output_h), (768, 1366));

            sess.sync().unwrap();
            assert_eq!((sess.state.output_w, sess.state.output_h), (720, 1280));
            sess.finish().unwrap();
            compositor.join().unwrap();
        }

        #[test]
        fn secondary_output_mode_and_transform_do_not_clobber_primary_output() {
            let outputs = vec![
                OutputSpec {
                    name: "eDP-1",
                    transform: 0,
                    modes: vec![(MODE_CURRENT | MODE_PREFERRED, 1366, 768)],
                },
                OutputSpec {
                    name: "HDMI-1",
                    transform: 1,
                    modes: vec![(MODE_CURRENT, 640, 480)],
                },
            ];
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, outputs, Vec::new()));
            let conn = Connection::from_socket(client).unwrap();
            let sess = open_vptr_session_on(conn, None).unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            assert_eq!(sess.state.output_transform, 0);
            assert_eq!(sess.state.output_name.as_deref(), Some("eDP-1"));
            sess.finish().unwrap();
            let recorded = compositor.join().unwrap();
            assert_eq!(recorded[0], VptrReq::CreatedOnPrimaryOutput(true));
        }

        #[test]
        fn current_output_mode_flag_check_handles_known_and_unknown_bits() {
            assert!(is_current_output_mode(WEnum::Value(
                wl_output::Mode::Current
            )));
            assert!(is_current_output_mode(WEnum::Value(
                wl_output::Mode::Current | wl_output::Mode::Preferred
            )));
            assert!(!is_current_output_mode(WEnum::Value(
                wl_output::Mode::Preferred
            )));
            assert!(!is_current_output_mode(WEnum::Value(
                wl_output::Mode::empty()
            )));
            assert!(is_current_output_mode(WEnum::Unknown(0b101)));
            assert!(!is_current_output_mode(WEnum::Unknown(0b100)));
        }
    }
}
