// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicks, drags and scrolls: the `zwlr_virtual_pointer_v1` session, and the
//! route each pointer call takes.

#[cfg(feature = "portal-input")]
use super::activation::activate_window_for_input;
use super::compositor::{owner, WaylandCompositor};
use super::compositor_peer::session;
use super::connection::{
    attested, exposed, wayland_connection, Client, State, ATTESTED_POINTER_TIMEOUT,
};
use super::cua_compositor::{
    inject_drag_desktop, inject_scroll_desktop, inject_send, is_inject_mode,
};
use super::foreign_toplevel::matching_handle;
use super::frame::DesktopSnapshot;
use super::gate::{self, AimedPoint, InputGate, PointerTarget};
use super::layout::{
    logical_desktop_layout, select_virtual_pointer_space, virtual_pointer_space, DesktopInputSpace,
};
#[cfg(feature = "portal-input")]
use super::libei;
#[cfg(feature = "portal-input")]
use super::libei_input::{
    libei_click, libei_click_point, libei_drag, libei_move_absolute, libei_scroll,
};
use super::PORTAL_INPUT_ENABLED;
use crate::input::Request;
use crate::routes::{CursorReadoutRoute, DesktopDrag, DesktopPointerRoute, Outcome};
use cua_driver_core::action_record::ActionTransport;
use cua_driver_core::drag_path::DragPath;
use cua_driver_core::os::{Pointer, PointerSource};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::Connection;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;

/// Linux evdev BTN_LEFT — the button code the virtual-pointer protocol expects.
const BTN_LEFT: u32 = 0x110;

// ── Input session helper ─────────────────────────────────────────────────────

/// Sentinel substring carried by the `open_vptr_session_in` error when the
/// compositor exposes no `zwlr_virtual_pointer_manager_v1` (KWin/Plasma,
/// Mutter/GNOME). The input dispatch matches on this to decide whether the
/// libei/portal fallback ([`libei`]) can recover the call. Kept as a string
/// marker (rather than a typed error) so the existing `anyhow::Result`
/// signatures of every input fn are unchanged. See #1982.
pub const NO_VPTR_MARKER: &str = "no-zwlr-virtual-pointer";

/// True when `err` is the "compositor has no wlroots virtual-pointer" failure
/// from [`open_vptr_session_in`] — i.e. the point where a non-wlroots compositor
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
    libei_recovery(
        attested_name(),
        f,
        #[cfg(feature = "portal-input")]
        fallback,
    )
}

/// The compositor every connection of this session is proven to reach.
fn attested_name() -> Option<&'static str> {
    owner()?.attests_connections()
}

/// [`with_libei_fallback`] for a session whose connections are (or are not)
/// `attested`. libei finds its own EIS socket or portal, which nothing ties to
/// the attested compositor, so there the failure is refused instead.
fn libei_recovery<T>(
    attested: Option<&str>,
    f: impl FnOnce() -> anyhow::Result<T>,
    #[cfg(feature = "portal-input")] fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match virtual_pointer_outcome(attested, f()) {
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
/// refused under an attested one or without the feature.
fn virtual_pointer_outcome<T>(attested: Option<&str>, result: anyhow::Result<T>) -> Outcome<T> {
    match (attested, result) {
        (Some(name), Err(e)) if is_no_vptr(&e) => {
            Outcome::Refused(refuse_libei(name, &e.to_string()))
        }
        #[cfg(feature = "portal-input")]
        (None, Err(e)) if is_no_vptr(&e) => {
            tracing::info!(
                "wlroots virtual-pointer unavailable ({e}); falling back to libei/portal"
            );
            Outcome::NotApplicable
        }
        (_, result) => result.into(),
    }
}

/// Live virtual-pointer session: the client and pointer every pointer op
/// (click, scroll, drag) needs. Returned by [`open_vptr_session_in`].
pub struct VptrSession {
    client: Client<State>,
    vptr: ZwlrVirtualPointerV1,
    /// `motion_absolute` extent, in the same frame as caller coordinates.
    /// See [`virtual_pointer_space`].
    pub output_w: u32,
    pub output_h: u32,
    /// Layout position of pointer-space (0, 0). Callers pass layout
    /// coordinates; [`VptrSession::abs`] converts them for `motion_absolute`.
    pub origin_x: i32,
    pub origin_y: i32,
    /// On an attested connection, the deadline every round trip is bounded by.
    deadline: Option<std::time::Instant>,
    /// Buttons pressed and not released yet: dropping the session releases
    /// them, whatever stopped the action.
    held: Vec<u32>,
    /// Destroyed by [`VptrSession::finish`], or handed on by
    /// [`VptrSession::keep`].
    done: bool,
}

impl VptrSession {
    /// Wait until the compositor has handled every request sent so far.
    fn sync(&mut self) -> anyhow::Result<()> {
        self.client.roundtrip(self.deadline)
    }

    /// Send pointer events, unless the tool call this action serves is over
    /// (see [`crate::input::action`]).
    fn emit(
        &self,
        req: Request<'_>,
        events: impl FnOnce(&ZwlrVirtualPointerV1),
    ) -> anyhow::Result<()> {
        req.admit(|| {
            events(&self.vptr);
            self.vptr.frame();
            self.client.connection.flush()
        })??;
        Ok(())
    }

    /// Send pointer events, then wait for the compositor.
    fn send(
        &mut self,
        req: Request<'_>,
        events: impl FnOnce(&ZwlrVirtualPointerV1),
    ) -> anyhow::Result<()> {
        self.emit(req, events)?;
        self.sync()
    }

    fn motion(&mut self, req: Request<'_>, px: u32, py: u32) -> anyhow::Result<()> {
        let (w, h) = (self.output_w, self.output_h);
        self.send(req, |vptr| {
            vptr.motion_absolute(event_time_ms(), px, py, w, h)
        })
    }

    fn press(&mut self, req: Request<'_>, button: u32) -> anyhow::Result<()> {
        self.emit(req, |vptr| {
            vptr.button(event_time_ms(), button, ButtonState::Pressed);
        })?;
        self.held.push(button);
        self.sync()
    }

    /// Release `button`. Cleanup: it goes out even once the call is over.
    fn release(&mut self, button: u32) -> anyhow::Result<()> {
        self.held.retain(|held| *held != button);
        self.send_release(button);
        self.sync()
    }

    fn send_release(&self, button: u32) {
        self.vptr
            .button(event_time_ms(), button, ButtonState::Released);
        self.vptr.frame();
    }

    /// Destroy the virtual pointer once the action is complete.
    fn finish(mut self) -> anyhow::Result<()> {
        self.done = true;
        self.vptr.destroy();
        self.sync()
    }

    /// Layout point -> clamped `motion_absolute` coordinates.
    pub fn abs(&self, x: i32, y: i32) -> (u32, u32) {
        pointer_abs(
            self.origin_x,
            self.origin_y,
            self.output_w,
            self.output_h,
            x,
            y,
        )
    }
}

pub(crate) fn pointer_abs(
    origin_x: i32,
    origin_y: i32,
    w: u32,
    h: u32,
    x: i32,
    y: i32,
) -> (u32, u32) {
    (
        x.saturating_sub(origin_x)
            .clamp(0, (w as i32).saturating_sub(1)) as u32,
        y.saturating_sub(origin_y)
            .clamp(0, (h as i32).saturating_sub(1)) as u32,
    )
}

/// Whether `motion_absolute` reaches layout point `(x, y)` itself rather
/// than a point [`pointer_abs`] clamped it to.
pub(super) fn pointer_reaches(
    origin_x: i32,
    origin_y: i32,
    w: u32,
    h: u32,
    x: i32,
    y: i32,
) -> bool {
    let (px, py) = pointer_abs(origin_x, origin_y, w, h, x, y);
    (origin_x + px as i32, origin_y + py as i32) == (x, y)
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
    /// An action that stopped early still releases what it pressed, on a
    /// short deadline of its own on an attested connection.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        for button in std::mem::take(&mut self.held) {
            self.send_release(button);
        }
        self.vptr.destroy();
        let _ = match self.deadline {
            Some(_) => self.client.roundtrip(Some(
                std::time::Instant::now() + cua_driver_core::desktop_state::foreground::CLEANUP_CAP,
            )),
            None => self.client.connection.flush().map_err(Into::into),
        };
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

/// Open a virtual-pointer session, sized from the snapshot a `desktop` action
/// was addressed in.
fn open_vptr_session_in(
    req: Request<'_>,
    activate_window_id: Option<u64>,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<VptrSession> {
    let conn = wayland_connection(attested())?;
    let snapshot = desktop.and_then(|desktop| desktop.snapshot.as_ref());
    open_vptr_session_on(req, conn, owner(), activate_window_id, snapshot)
}

fn open_vptr_session_on(
    req: Request<'_>,
    conn: Connection,
    owner: Option<&'static dyn WaylandCompositor>,
    activate_window_id: Option<u64>,
    snapshot: Option<&DesktopSnapshot>,
) -> anyhow::Result<VptrSession> {
    let deadline = owner
        .and_then(WaylandCompositor::attests_connections)
        .map(|_| {
            req.action.map_or_else(
                || std::time::Instant::now() + ATTESTED_POINTER_TIMEOUT,
                |action| action.deadline(),
            )
        });
    let mut client = Client::open(conn, State::default(), deadline)?;
    client.roundtrips(4, deadline)?;

    // Evaluate the virtual-pointer / NO_VPTR_MARKER path FIRST: on compositors
    // that expose neither zwlr_virtual_pointer nor zwlr_foreign_toplevel
    // (KWin/Plasma, Mutter/GNOME) we must surface the marker so
    // `with_libei_fallback` re-routes through libei/portal. Requiring
    // foreign-toplevel up front would mask the marker and leave the libei
    // fallback dead. See #1982.
    // An armed input gate sees only libei input, so the virtual pointer
    // stands down while there is one.
    let vptr_manager = client
        .state
        .vptr_manager
        .clone()
        .filter(|_| req.gate.is_none());
    let mgr = vptr_manager.ok_or_else(|| {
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

    let owned = owner.is_some_and(WaylandCompositor::raises_for_pointer);
    // foreign-toplevel is only needed to activate a specific window before
    // synthesising input; require it only when a caller actually asks for that.
    if activate_window_id.is_some() && !owned {
        exposed(&client.state.manager)?;
    }

    let seat = client.state.seats.selected().ok_or_else(|| {
        anyhow::anyhow!("compositor exposed no wl_seat for virtual-pointer input")
    })?;

    if let Some(id) = activate_window_id {
        if let Some(owner) = owner.filter(|_| owned) {
            owner.raise_for_pointer(id)?;
        } else {
            let handle = matching_handle(&client.state, id)
                .ok_or_else(|| anyhow::anyhow!("no native Wayland toplevel for window_id {id}"))?;
            handle.activate(&seat);
            client.roundtrip(deadline)?;
        }
    }

    let vptr = mgr.create_virtual_pointer(Some(&seat), &client.qh(), ());
    let output = client
        .state
        .outputs
        .all
        .first()
        .map_or((0, 0), |o| o.rect.oriented_mode());
    let (origin_x, origin_y, output_w, output_h) = match snapshot {
        Some(snapshot) => select_virtual_pointer_space(output, snapshot.pointer),
        None => virtual_pointer_space(output)?,
    };
    Ok(VptrSession {
        client,
        vptr,
        output_w,
        output_h,
        origin_x,
        origin_y,
        deadline,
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

/// Click in the window a [`crate::interaction::ForegroundGuard`] holds in front. wlroots keeps its
/// native virtual-pointer path.
/// When libei runs instead and no input gate is armed, re-acquire the guard
/// after the potentially blocking portal readiness wait so GNOME/Sway ownership
/// and focus are freshly verified immediately before dispatch. When the caller
/// already holds an input gate for the target window (KWin), dispatch directly
/// inside it rather than re-arming a second gate.
pub(crate) fn click_focused(
    req: Request<'_>,
    at: AimedPoint,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    with_libei_fallback(
        || click_vptr(req, None, at, count, button, None),
        #[cfg(feature = "portal-input")]
        || {
            let (x, y) = at.point;
            libei::wait_pointer_ready()?;
            click_focused_libei(req, x, y, count, button)
        },
    )
}

#[cfg(feature = "portal-input")]
fn click_focused_libei(
    req: Request<'_>,
    x: i32,
    y: i32,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    if let Some(target) = req.target {
        if let Some(gate) = req.gate {
            if gate.window() != Some(target.id) {
                match gate.window() {
                    Some(armed) => anyhow::bail!(
                        "foreground_unavailable: input is already bound to window {armed}; \
                         refusing input to window {}",
                        target.id
                    ),
                    None => anyhow::bail!(
                        "foreground_unavailable: input is already bound to desktop scope; \
                         refusing input to window {}",
                        target.id
                    ),
                }
            }
            return libei_click(req, x, y, count, button);
        }
        let mode = crate::interaction::session_policy().click_of(button);
        let options = crate::input::ForegroundOptions::pointer();
        return crate::interaction::ForegroundGuard::acquire(req, target, options, mode)?
            .run(|req| libei_click(req, x, y, count, button));
    }
    libei_click(req, x, y, count, button)
}

/// Why no pointer route may click an element of `window_id`, asked before the
/// focus moves. A window whose compositor gates its input takes only points
/// the caller verified, not one derived from an element's frame.
pub(crate) fn element_pointer_gap(window_id: u64) -> Option<&'static str> {
    pointer_gap(super::gate::required(window_id), || {
        super::probe_managers().is_ok_and(|managers| managers.virtual_pointer)
            || (PORTAL_INPUT_ENABLED && attested_name().is_none())
    })
}

fn pointer_gap(gated: bool, routed: impl FnOnce() -> bool) -> Option<&'static str> {
    if gated {
        Some("its compositor accepts only a verified point")
    } else if !routed() {
        Some("this session has no virtual pointer or portal input")
    } else {
        None
    }
}

/// Deliver the `count` events of one gesture, the presses of a click train
/// or the ticks of a scroll, rechecking right before each one. `between`
/// separates two events (a pause, and any motion that re-aims the pointer)
/// and runs before the recheck, so nothing waits between the check and the
/// event. A first press can close its target or open another window over
/// the point, so the next press would reach whatever is there now: it stops
/// instead. A refusal after an event landed says how many did, without the
/// `foreground_unavailable` prefix that would report no effect.
fn gated_events<S>(
    sess: &mut S,
    count: u32,
    (gesture, events): (&str, &str),
    mut between: impl FnMut(&mut S) -> anyhow::Result<()>,
    mut recheck: impl FnMut(&S) -> anyhow::Result<()>,
    mut deliver: impl FnMut(&mut S, u32) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let count = count.max(1);
    for i in 0..count {
        if i > 0 {
            between(sess)?;
        }
        if let Err(refusal) = recheck(sess) {
            if i == 0 {
                return Err(refusal);
            }
            anyhow::bail!("{gesture} stopped after {i} of {count} {events}: {refusal}");
        }
        deliver(sess, i)?;
    }
    Ok(())
}

/// Move a pressed button through `path`, rechecking right before each motion.
/// The layout or the pointer space can change while the button is held (an
/// output rescaled by the press), and the rest of the path would then land
/// elsewhere: a refusal releases the button where the pointer is and says how
/// far the drag got. The press went out, so it never reads as no effect.
fn held_motions<S>(
    sess: &mut S,
    path: impl ExactSizeIterator<Item = (u32, u32)>,
    mut recheck: impl FnMut(&S) -> anyhow::Result<()>,
    mut motion: impl FnMut(&mut S, (u32, u32)) -> anyhow::Result<()>,
    release: impl FnOnce(&mut S) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let total = path.len();
    for (i, point) in path.enumerate() {
        if let Err(refusal) = recheck(sess) {
            match release(sess) {
                Ok(()) => anyhow::bail!(
                    "drag stopped after {i} of {total} motions, and the button was released: {refusal}"
                ),
                Err(error) => anyhow::bail!(
                    "drag stopped after {i} of {total} motions, and releasing the button failed ({error:#}): {refusal}"
                ),
            }
        }
        motion(sess, point)?;
    }
    Ok(())
}

/// The legacy wlroots route sends a click at `(0, 0)` to the output centre.
/// On a compositor whose IPC reports its layout, callers address that layout,
/// where `(0, 0)` is a real point (a window or bar at the top-left corner).
fn centres_origin_click(x: i32, y: i32, layout_addressed: bool) -> bool {
    x == 0 && y == 0 && !layout_addressed
}

/// Admit the action's pointer input on a compositor that can check it: input
/// addressed to a window, by id or by an outer foreground target, proves each
/// layout point lands on that window and then activates it. Desktop-scope
/// input names no window. Recheck with [`gate::holds`] before each event.
fn pointer_gate(
    req: Request<'_>,
    window_id: Option<u64>,
    desktop: Option<&DesktopInputSpace>,
    sess: &VptrSession,
    points: &[AimedPoint],
) -> anyhow::Result<Option<Box<dyn InputGate>>> {
    let Some(owner) = owner() else {
        return Ok(None);
    };
    let window_id = window_id.or_else(|| {
        req.target
            .filter(|_| desktop.is_none())
            .map(|window| window.id)
    });
    let target = match (window_id, desktop) {
        (Some(id), _) => PointerTarget::Window(id),
        (None, Some(_)) => PointerTarget::Desktop,
        (None, None) => PointerTarget::Unaddressed,
    };
    let space = (sess.origin_x, sess.origin_y, sess.output_w, sess.output_h);
    owner.pointer_gate(req, target, space, points)
}

/// wlroots virtual-pointer implementation of [`click`]. Falls back to libei via
/// [`with_libei_fallback`] when the compositor exposes no virtual-pointer.
fn click_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    at: AimedPoint,
    count: u32,
    button: u8,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop)?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let (x, y) = at.point;
    let centre = centres_origin_click(x, y, owner().is_some());
    let (px, py) = if centre {
        (w / 2, h / 2)
    } else {
        sess.abs(x, y)
    };
    let aimed = if centre {
        (sess.origin_x + px as i32, sess.origin_y + py as i32).into()
    } else {
        at
    };
    let gate = pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
    let btn = evdev_pointer_button(button);
    sess.point_at(req, px, py)?;
    req.pause(std::time::Duration::from_millis(15));
    gated_events(
        &mut sess,
        count,
        ("click", "presses"),
        |sess| {
            req.pause(std::time::Duration::from_millis(80));
            sess.motion(req, px, py)?;
            req.pause(std::time::Duration::from_millis(15));
            Ok(())
        },
        |_| gate::holds(gate.as_deref(), req),
        |sess, _| {
            sess.press(req, btn)?;
            req.pause(std::time::Duration::from_millis(20));
            sess.release(btn)
        },
    )?;
    // Keep the synthetic-cursor registry in sync with the warp we just
    // performed so a subsequent pointer metadata read reflects reality.
    record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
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
    point: Option<AimedPoint>,
    direction: &str,
    amount: u32,
) -> anyhow::Result<()> {
    let direction = direction.to_string();
    gate::bound(req, Some(window_id), |req| {
        with_libei_fallback(
            || scroll_vptr(req, Some(window_id), point, &direction, amount, None),
            #[cfg(feature = "portal-input")]
            || {
                libei::wait_scroll_ready()?;
                activate_window_for_input(req, window_id)?;
                if let Some(AimedPoint { point: (x, y), .. }) = point {
                    libei_move_absolute(req, x, y)?;
                }
                libei_scroll(req, &direction, amount)
            },
        )
    })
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
    point: Option<AimedPoint>,
    direction: &str,
    amount: u32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    // A window scroll without a point aims at the window's centre where the
    // compositor can place it, so the wheel provably reaches the window rather
    // than whatever is under the pointer.
    let point = match (point, window_id, owner()) {
        (None, Some(id), Some(owner)) => match owner.aim(id, None, false) {
            Outcome::Done((centre, _)) => Some(centre),
            Outcome::Refused(error) => return Err(error),
            Outcome::NotApplicable => None,
        },
        (point, ..) => point,
    };
    let mut sess = open_vptr_session_in(req, window_id, desktop)?;
    let mut gate = None;
    if let Some(aimed) = point {
        let (px, py) = sess.abs(aimed.point.0, aimed.point.1);
        gate = pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
        sess.point_at(req, px, py)?;
        record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
        req.pause(std::time::Duration::from_millis(15));
    }
    let (axis, sign) = wheel(direction)?;
    // axis_discrete: `value` is logical units (the wayland-rs wrapper
    // converts to wl_fixed internally); `discrete` is the tick count.
    let value: f64 = (sign as f64) * 10.0;
    gated_events(
        &mut sess,
        amount,
        ("scroll", "ticks"),
        |_| {
            req.pause(std::time::Duration::from_millis(25));
            Ok(())
        },
        |_| gate::holds(gate.as_deref(), req),
        |sess, _| {
            sess.send(req, |vptr| {
                vptr.axis_source(AxisSource::Wheel);
                vptr.axis_discrete(event_time_ms(), axis, value, sign);
            })
        },
    )?;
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
    pub(crate) fn read(self) -> anyhow::Result<Option<Pointer>> {
        let at = |(x, y): (i32, i32), source| Pointer {
            x: x.into(),
            y: y.into(),
            source,
        };
        match self {
            // The synthetic registry holds layout coordinates, not the
            // desktop frame, so a failed compositor query is an error.
            CursorReadoutRoute::Compositor(route) => route
                .compositor()
                .map_or(Outcome::NotApplicable, |compositor| {
                    compositor.cursor_position()
                })
                .map(|point| Some(at(point, PointerSource::Compositor)))
                .unwrap_or_refuse(|| anyhow::anyhow!("{route:?} does not report the pointer")),
            // Native Wayland has no protocol for clients to query the real
            // global cursor position, so report the synthetic registry that
            // records every `motion_absolute` this process emits.
            CursorReadoutRoute::LastSynthetic => {
                // The registry holds layout coordinates; a KWin or Mutter
                // desktop frame can start elsewhere, and agents read this in
                // that frame.
                let frame = logical_desktop_layout(false)
                    .map_err(|e| anyhow::anyhow!("Could not read the desktop layout: {e:#}"))?
                    .map(|l| l.frame);
                let in_frame =
                    |(x, y): (i32, i32)| frame.as_ref().map_or((x, y), |f| f.from_layout(x, y));
                Ok(last_synth_cursor_pos()
                    .map(|point| at(in_frame(point), PointerSource::LastSent)))
            }
            CursorReadoutRoute::X11 => {
                x11_pointer_position().map(|point| Some(at(point, PointerSource::X11)))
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

fn move_cursor_absolute_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    x: i32,
    y: i32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop)?;
    let (px, py) = sess.abs(x, y);
    pointer_gate(req, window_id, desktop, &sess, &[(x, y).into()])?;
    sess.motion(req, px, py)?;
    record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
    sess.finish()
}

/// Press-drag-release on a native Wayland toplevel. Emits one button press at
/// `points[0]`, then interpolated motion events through every waypoint to the
/// last point, then a release. Coordinates are output-relative; window-local
/// coords need the nested cua-compositor injection socket (`CUA_INJECT_SOCKET`).
pub fn drag(
    req: Request<'_>,
    window_id: u64,
    points: &[AimedPoint],
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "portal-input"))]
    let _ = duration_ms;
    anyhow::ensure!(points.len() >= 2, "drag requires at least 2 waypoints");
    gate::bound(req, Some(window_id), |req| {
        with_libei_fallback(
            || drag_vptr(req, Some(window_id), points, steps, button, None),
            #[cfg(feature = "portal-input")]
            || {
                libei::wait_pointer_ready()?;
                activate_window_for_input(req, window_id)?;
                let coords: Vec<(i32, i32)> = points.iter().map(|p| p.point).collect();
                libei_drag(req, &coords, steps, duration_ms, button)
            },
        )
    })
}

/// The most intermediate motions a drag sends: the `steps` maximum the drag
/// tools advertise.
pub(super) const MAX_DRAG_STEPS: u32 = 200;

/// A drag's motions after its press: points along `waypoints`, each aimed
/// through `aim`, then the end again.
fn drag_motions(
    waypoints: &[(i32, i32)],
    steps: u32,
    aim: impl Fn(i32, i32) -> (u32, u32),
) -> Vec<(u32, u32)> {
    let exact = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    let steps = steps.clamp(1, MAX_DRAG_STEPS) as usize;
    let path = DragPath::through(waypoints.iter().copied().map(exact).collect(), steps);
    let end = (path.end().0.round() as i32, path.end().1.round() as i32);
    path.points()
        .map(|(x, y)| aim(x.round() as i32, y.round() as i32))
        .chain([aim(end.0, end.1)])
        .collect()
}

/// wlroots virtual-pointer implementation of [`drag`].
fn drag_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    points: &[AimedPoint],
    steps: u32,
    button: u8,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    anyhow::ensure!(points.len() >= 2, "drag requires at least 2 waypoints");
    let mut sess = open_vptr_session_in(req, window_id, desktop)?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let btn = evdev_pointer_button(button);
    let (origin_x, origin_y) = (sess.origin_x, sess.origin_y);
    let clamp_xy = |x: i32, y: i32| pointer_abs(origin_x, origin_y, w, h, x, y);
    let coords: Vec<(i32, i32)> = points.iter().map(|p| p.point).collect();
    let (from_x, from_y) = coords[0];
    let (to_x, to_y) = *coords.last().expect("at least 2 waypoints");
    let (fx, fy) = clamp_xy(from_x, from_y);
    let (tx, ty) = clamp_xy(to_x, to_y);
    let gate = pointer_gate(req, window_id, desktop, &sess, points)?;
    sess.motion(req, fx, fy)?;
    req.pause(std::time::Duration::from_millis(15));
    gate::holds(gate.as_deref(), req)?;
    sess.press(req, btn)?;
    let path = drag_motions(&coords, steps, clamp_xy);
    held_motions(
        &mut sess,
        path.into_iter(),
        |_| gate::holds(gate.as_deref(), req),
        |sess, (x, y)| {
            sess.motion(req, x, y)?;
            req.pause(std::time::Duration::from_millis(8));
            Ok(())
        },
        |sess| sess.release(btn),
    )?;
    // Sync the synthetic-cursor registry with the drag endpoint so a
    // subsequent pointer metadata read reports where we left the pointer.
    record_synth_cursor(origin_x + tx as i32, origin_y + ty as i32);
    sess.release(btn)?;
    sess.finish()
}

/// The virtual pointer's answer to a desktop action at `points` of the layout.
fn at_layout<P, T>(
    points: anyhow::Result<P>,
    run: impl FnOnce(P) -> anyhow::Result<T>,
) -> Outcome<T> {
    match points {
        Ok(points) => virtual_pointer_outcome(attested_name(), run(points)),
        Err(error) => Outcome::Refused(error),
    }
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
                let btn = evdev_pointer_button(button);
                let click = format!("d {x} {y} {} {btn}", (count as u32).max(1));
                Outcome::when(is_inject_mode(), || inject_send(req, &[click]))
            }
            DesktopPointerRoute::VirtualPointer => at_layout(space.input_layout(x, y), |at| {
                click_vptr(req, None, at.into(), count as u32, button, Some(space))
            }),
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
            DesktopPointerRoute::Injected => Outcome::when(is_inject_mode(), || {
                inject_scroll_desktop(req, x, y, direction, ticks)
            }),
            DesktopPointerRoute::VirtualPointer => at_layout(space.input_layout(x, y), |at| {
                scroll_vptr(req, None, Some(at.into()), direction, ticks, Some(space))
            }),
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
            path,
            steps,
            duration_ms,
            button,
            modifiers,
        } = drag;
        let motions = steps as u32;
        let layout = || {
            path.iter()
                .map(|&(x, y)| space.input_layout(x, y))
                .collect::<anyhow::Result<Vec<_>>>()
        };
        match self {
            DesktopPointerRoute::Injected => Outcome::when(is_inject_mode(), || {
                let btn = evdev_pointer_button(button);
                inject_drag_desktop(req, path, motions, duration_ms, btn)
            }),
            DesktopPointerRoute::VirtualPointer => at_layout(layout(), |points| {
                let aimed: Vec<AimedPoint> = points.into_iter().map(Into::into).collect();
                drag_vptr(req, None, &aimed, motions, button, Some(space))
            }),
            #[cfg(feature = "portal-input")]
            DesktopPointerRoute::Libei => layout()
                .and_then(|points| {
                    libei::wait_pointer_ready()?;
                    libei_drag(req, &points, motions, duration_ms, button)
                })
                .into(),
            DesktopPointerRoute::X11 => {
                let exact: Vec<(f64, f64)> = path
                    .iter()
                    .map(|&(x, y)| (f64::from(x), f64::from(y)))
                    .collect();
                let drag_path = DragPath::through(exact, steps);
                crate::input::send_drag_path_xtest_desktop_with_modifiers(
                    req,
                    &drag_path,
                    button,
                    duration_ms,
                    modifiers,
                )
                .into()
            }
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
            DesktopPointerRoute::VirtualPointer => at_layout(space.input_layout(x, y), |(x, y)| {
                move_cursor_absolute_vptr(req, None, x, y, Some(space))?;
                Ok(ActionTransport::LinuxWaylandVirtualPointer)
            }),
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

/// Input goes only to the attested compositor `name`: a failed attested route
/// is refused, keeping its detail, rather than recovered.
fn refuse_libei(name: &str, detail: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "foreground_unavailable: {}; under {name} the libei/portal fallback is refused because it is not attested",
        detail.trim_end()
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A point past the pointer space is clamped onto another pixel; the
    /// niri gate must see that rather than admit the clamped point.
    #[test]
    fn clamped_points_are_not_reached() {
        // The lane's 1280x720 logical output at scale 1.5.
        assert!(pointer_reaches(0, 0, 1280, 720, 100, 719));
        assert!(!pointer_reaches(0, 0, 1280, 720, 100, 750));
        assert!(!pointer_reaches(0, 0, 1280, 720, -1, 10));
        assert!(pointer_reaches(-100, 0, 2773, 1080, -100, 0));
    }

    #[test]
    fn niri_never_recovers_input_through_libei() {
        let pointed: anyhow::Result<()> = libei_recovery(
            Some("niri"),
            || anyhow::bail!("{}: none bound", NO_VPTR_MARKER),
            #[cfg(feature = "portal-input")]
            || panic!("libei must not run under niri"),
        );
        assert_eq!(
            pointed.unwrap_err().to_string(),
            format!(
                "foreground_unavailable: {}: none bound; under niri the libei/portal fallback is refused because it is not attested",
                NO_VPTR_MARKER
            )
        );
    }

    #[test]
    fn a_gesture_stops_at_the_first_refused_event_and_reports_the_partial_effect() {
        // The first press of a double click closes the target window, which
        // uncovers another one under the point: the second press must not
        // reach it, and the error must not read as "nothing was delivered".
        let mut target_open = true;
        let mut delivered = 0;
        let stopped = gated_events(
            &mut target_open,
            2,
            ("click", "presses"),
            |_| Ok(()),
            |open| {
                anyhow::ensure!(*open, "foreground_unavailable: layout changed");
                Ok(())
            },
            |open, _| {
                delivered += 1;
                *open = false;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(delivered, 1);
        assert_eq!(
            stopped.to_string(),
            "click stopped after 1 of 2 presses: foreground_unavailable: layout changed"
        );
        assert_eq!(crate::input::foreground::error_code(&stopped), None);

        // A refusal before the first event still means no effect.
        let mut delivered = 0;
        let refused = gated_events(
            &mut (),
            5,
            ("scroll", "ticks"),
            |_| Ok(()),
            |_| anyhow::bail!("foreground_unavailable: layout changed"),
            |_, _| {
                delivered += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(delivered, 0);
        assert_eq!(
            crate::input::foreground::error_code(&refused),
            Some(crate::input::foreground::CODE_UNAVAILABLE)
        );
    }

    #[test]
    fn a_target_that_closes_while_the_pointer_re_aims_gets_no_further_press() {
        // The first press makes the target close itself a moment later,
        // while the pause and motion before the second press run: the check
        // must see that, not the state from before the gap.
        let mut target_open = true;
        let mut presses = 0;
        let stopped = gated_events(
            &mut target_open,
            3,
            ("click", "presses"),
            |open| {
                *open = false;
                Ok(())
            },
            |open| {
                anyhow::ensure!(*open, "foreground_unavailable: niri window 7 closed");
                Ok(())
            },
            |_, _| {
                presses += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(presses, 1);
        assert_eq!(
            stopped.to_string(),
            "click stopped after 1 of 3 presses: foreground_unavailable: niri window 7 closed"
        );
    }

    #[test]
    fn a_drag_sends_at_most_the_advertised_steps_and_ends_on_its_endpoint() {
        // `steps` comes from the caller, after the button is already down.
        let aim = |x, y| (x as u32, y as u32);
        let path = drag_motions(&[(0, 0), (100, 50)], u32::MAX, aim);
        assert_eq!(path.len(), 201);
        assert_eq!(path[99], (50, 25));
        assert_eq!(path.last(), Some(&(100, 50)));
        let path = drag_motions(&[(0, 0), (10, 0)], 0, aim);
        assert_eq!(path, [(10, 0), (10, 0)]);
        let corner = drag_motions(&[(0, 0), (100, 0), (100, 100)], 4, aim);
        assert_eq!(
            corner,
            [(50, 0), (100, 0), (100, 50), (100, 100), (100, 100)]
        );
    }

    #[test]
    fn a_drag_whose_layout_changes_mid_path_releases_and_reports_how_far_it_got() {
        // The press rescales the output: the remaining motions would land
        // elsewhere, so the drag releases the button instead of finishing.
        #[derive(Default)]
        struct Held {
            moved: Vec<(u32, u32)>,
            released: bool,
        }
        let mut held = Held::default();
        let stopped = held_motions(
            &mut held,
            [(10, 10), (20, 10), (30, 10)].into_iter(),
            |held| {
                anyhow::ensure!(
                    held.moved.len() < 2,
                    "foreground_unavailable: the niri pointer space changed"
                );
                Ok(())
            },
            |held, point| {
                held.moved.push(point);
                Ok(())
            },
            |held| {
                held.released = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(held.moved, [(10, 10), (20, 10)]);
        assert!(held.released);
        assert_eq!(
            stopped.to_string(),
            "drag stopped after 2 of 3 motions, and the button was released: \
             foreground_unavailable: the niri pointer space changed"
        );
        assert_eq!(crate::input::foreground::error_code(&stopped), None);
    }

    #[test]
    fn a_gated_window_or_a_session_without_a_pointer_has_no_element_route() {
        let asked = std::cell::Cell::new(false);
        let gated = pointer_gap(true, || {
            asked.set(true);
            true
        });
        assert_eq!(gated, Some("its compositor accepts only a verified point"));
        assert!(!asked.get(), "a gated window needs no probe");
        assert_eq!(
            pointer_gap(false, || false),
            Some("this session has no virtual pointer or portal input")
        );
        assert_eq!(pointer_gap(false, || true), None);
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

    pub(crate) mod vptr_output_mode_tests {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        use super::super::super::connection::is_current_output_mode;
        use super::super::super::frame::DesktopFrame;
        use super::super::*;
        use wayland_client::protocol::wl_output;
        use wayland_client::WEnum;

        const MODE_CURRENT: u32 = 0x1;
        const MODE_PREFERRED: u32 = 0x2;

        #[derive(Clone, Debug)]
        pub(crate) struct OutputSpec {
            pub(crate) name: &'static str,
            pub(crate) transform: i32,
            pub(crate) modes: Vec<(u32, i32, i32)>,
        }

        #[derive(Debug, PartialEq, Eq)]
        pub(crate) enum VptrReq {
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

        pub(crate) fn push_string(out: &mut Vec<u8>, s: &str) {
            let bytes = s.as_bytes();
            let padded = (bytes.len() + 4) & !3;
            out.extend_from_slice(&((bytes.len() + 1) as u32).to_ne_bytes());
            out.extend_from_slice(bytes);
            out.resize(out.len() + padded - bytes.len(), 0);
        }

        pub(crate) fn message(object: u32, opcode: u16, payload: &[u8]) -> Vec<u8> {
            let size = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(size as usize);
            out.extend_from_slice(&object.to_ne_bytes());
            out.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
            out.extend_from_slice(payload);
            out
        }

        pub(crate) fn global_event(
            registry: u32,
            name: u32,
            interface: &str,
            version: u32,
        ) -> Vec<u8> {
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

        pub(crate) fn word(bytes: &[u8], index: usize) -> u32 {
            let start = index * 4;
            u32::from_ne_bytes(bytes[start..start + 4].try_into().unwrap())
        }

        pub(crate) fn serve(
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
                    (obj, 0) if obj == vptr_mgr => {
                        vptr = word(&req, 3);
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

        fn snapshot_without_pointer() -> DesktopSnapshot {
            DesktopSnapshot {
                frame: DesktopFrame {
                    x: 0,
                    y: 0,
                    width: 1366,
                    height: 768,
                    scale: 1.0,
                    outputs: Vec::new(),
                },
                pointer: None,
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
            let snap = snapshot_without_pointer();
            let mut sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                None,
                None,
                Some(&snap),
            )
            .unwrap();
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
            let snap = snapshot_without_pointer();
            let mut sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                None,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (768, 1366));

            sess.sync().unwrap();
            assert_eq!(
                sess.client.state.outputs.all[0].rect.oriented_mode(),
                (720, 1280)
            );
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
            let snap = snapshot_without_pointer();
            let sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                None,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            let outputs = &sess.client.state.outputs.all;
            assert_eq!(outputs.len(), 2);
            assert_eq!(outputs[0].rect.name, "eDP-1");
            assert_eq!(outputs[0].rect.transform, 0);
            assert_eq!(outputs[1].rect.name, "HDMI-1");
            assert_eq!(outputs[1].rect.oriented_mode(), (480, 640));
            sess.finish().unwrap();
            compositor.join().unwrap();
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

    #[cfg(feature = "portal-input")]
    mod gated_libei_click_tests {
        use super::*;
        use crate::wayland::libei::local_eis::{record, Emitted};
        use cua_driver_core::desktop_state::Window;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct FakeGate {
            window: Option<u64>,
            holds_calls: AtomicUsize,
            activate_calls: AtomicUsize,
        }

        impl FakeGate {
            fn new(window: Option<u64>) -> Self {
                Self {
                    window,
                    holds_calls: AtomicUsize::new(0),
                    activate_calls: AtomicUsize::new(0),
                }
            }
        }

        impl InputGate for FakeGate {
            fn window(&self) -> Option<u64> {
                self.window
            }

            fn holds(&self, _req: Request<'_>) -> anyhow::Result<()> {
                self.holds_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }

            fn activate(&self, _req: Request<'_>, _pid: Option<u32>) -> anyhow::Result<()> {
                self.activate_calls.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }
        }

        #[test]
        fn armed_gate_for_target_window_clicks_directly_without_reactivating() {
            let gate = FakeGate::new(Some(42));
            let req = Request {
                target: Some(Window { pid: 1001, id: 42 }),
                gate: Some(&gate),
                ..Request::default()
            };
            let (result, events) = record(|| click_focused_libei(req, 350, 220, 1, 1));
            result.unwrap();
            assert_eq!(gate.holds_calls.load(Ordering::Relaxed), 0);
            assert_eq!(gate.activate_calls.load(Ordering::Relaxed), 0);
            assert_eq!(
                events,
                vec![
                    Emitted::Motion("wide".into(), 350.0, 220.0),
                    Emitted::Motion("wide".into(), 350.0, 220.0),
                    Emitted::Button(BTN_LEFT, true),
                    Emitted::Button(BTN_LEFT, false),
                ]
            );
        }

        #[test]
        fn armed_gate_for_different_window_refuses_without_emitting_input() {
            for armed in [Some(99), None] {
                let gate = FakeGate::new(armed);
                let req = Request {
                    target: Some(Window { pid: 1001, id: 42 }),
                    gate: Some(&gate),
                    ..Request::default()
                };
                let (result, events) = record(|| click_focused_libei(req, 350, 220, 1, 1));
                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with("foreground_unavailable: input is already bound to "),
                    "{err}"
                );
                assert!(
                    events.is_empty(),
                    "must emit nothing on mismatch: {events:?}"
                );
                assert_eq!(gate.holds_calls.load(Ordering::Relaxed), 0);
                assert_eq!(gate.activate_calls.load(Ordering::Relaxed), 0);
            }
        }
    }
}
