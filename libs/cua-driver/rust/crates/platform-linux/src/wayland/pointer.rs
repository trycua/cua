// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicks, drags and scrolls: the `zwlr_virtual_pointer_v1` session, and the
//! route each pointer call takes.

#[cfg(feature = "portal-input")]
use super::activation::activate_window_for_input;
use super::activation::kwin_bound;
use super::compositor_peer::session;
use super::connection::{
    bounded_roundtrip, sync_by, wayland_connection, State, NIRI_POINTER_TIMEOUT,
};
use super::cua_compositor::{
    inject_drag_desktop, inject_scroll_desktop, inject_send, is_inject_mode,
};
use super::foreign_toplevel::matching_handle;
use super::frame::DesktopSnapshot;
use super::layout::{
    logical_desktop_layout, select_virtual_pointer_space, virtual_pointer_space, DesktopInputSpace,
};
#[cfg(feature = "portal-input")]
use super::libei;
#[cfg(feature = "portal-input")]
use super::libei_input::{
    libei_click, libei_click_point, libei_drag, libei_move_absolute, libei_scroll,
};
use super::niri::AimedPoint;
use super::windows::window_geometry;
use super::{hyprland, niri, umbriel_ipc, PORTAL_INPUT_ENABLED};
use crate::input::Request;
use crate::routes::{CursorReadout, CursorReadoutRoute, DesktopDrag, DesktopPointerRoute, Outcome};
use cua_driver_core::action_record::ActionTransport;
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::wl_seat::WlSeat;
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
        niri::is_session(),
        f,
        #[cfg(feature = "portal-input")]
        fallback,
    )
}

/// [`with_libei_fallback`] for a session known to be (or not be) niri.
/// libei finds its own EIS socket or portal, which nothing ties to the
/// attested niri, so under niri the failure is refused instead.
fn libei_recovery<T>(
    on_niri: bool,
    f: impl FnOnce() -> anyhow::Result<T>,
    #[cfg(feature = "portal-input")] fallback: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match virtual_pointer_outcome(on_niri, f()) {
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
/// refused under niri or without the feature.
fn virtual_pointer_outcome<T>(on_niri: bool, result: anyhow::Result<T>) -> Outcome<T> {
    match result {
        Err(e) if on_niri && is_no_vptr(&e) => Outcome::Refused(niri_refuses_libei(e.to_string())),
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
/// pointer op (click, scroll, drag) needs. Returned by [`open_vptr_session_in`].
pub struct VptrSession {
    pub conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    pub seat: WlSeat,
    pub vptr: ZwlrVirtualPointerV1,
    /// `motion_absolute` extent, in the same frame as caller coordinates.
    /// See [`virtual_pointer_space`].
    pub output_w: u32,
    pub output_h: u32,
    /// Layout position of pointer-space (0, 0). Callers pass layout
    /// coordinates; [`VptrSession::abs`] converts them for `motion_absolute`.
    pub origin_x: i32,
    pub origin_y: i32,
    /// On niri, the deadline every round trip is bounded by.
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
        sync_by(&self.conn, &mut self.queue, &mut self.state, self.deadline)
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
    /// short deadline of its own on niri.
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
        let _ = match self.deadline {
            Some(_) => bounded_roundtrip(
                &self.conn,
                &mut self.queue,
                &mut self.state,
                std::time::Instant::now() + cua_driver_core::desktop_state::foreground::CLEANUP_CAP,
            ),
            None => self.conn.flush().map_err(Into::into),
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

/// Open a virtual-pointer session, sized from `snapshot` when a desktop action
/// was addressed in one.
fn open_vptr_session_in(
    req: Request<'_>,
    activate_window_id: Option<u64>,
    snapshot: Option<&DesktopSnapshot>,
) -> anyhow::Result<VptrSession> {
    let niri = niri::is_session();
    let conn = wayland_connection(niri)?;
    open_vptr_session_on(req, conn, niri, activate_window_id, snapshot)
}

fn open_vptr_session_on(
    req: Request<'_>,
    conn: Connection,
    niri: bool,
    activate_window_id: Option<u64>,
    snapshot: Option<&DesktopSnapshot>,
) -> anyhow::Result<VptrSession> {
    // A niri window is activated by the pointer gate, once the action is
    // admitted; its id never reaches the foreign-toplevel match below.
    let deadline = niri.then(|| {
        req.action.map_or_else(
            || std::time::Instant::now() + NIRI_POINTER_TIMEOUT,
            |action| action.deadline(),
        )
    });
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    for _ in 0..5 {
        sync_by(&conn, &mut queue, &mut state, deadline)?;
    }

    // Evaluate the virtual-pointer / NO_VPTR_MARKER path FIRST: on compositors
    // that expose neither zwlr_virtual_pointer nor zwlr_foreign_toplevel
    // (KWin/Plasma, Mutter/GNOME) we must surface the marker so
    // `with_libei_fallback` re-routes through libei/portal. Requiring
    // foreign-toplevel up front would mask the marker and leave the libei
    // fallback dead. See #1982.
    // KWin's input gate sees only libei input, so the virtual pointer stands
    // down while one is armed.
    let vptr_manager = state.vptr_manager.clone().filter(|_| req.gate.is_none());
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

    let umbriel = umbriel_ipc::is_session();
    // foreign-toplevel is only needed to activate a specific window before
    // synthesising input; require it only when a caller actually asks for that.
    if activate_window_id.is_some() && !niri && !umbriel && state.manager.is_none() {
        anyhow::bail!("compositor does not expose zwlr_foreign_toplevel_manager_v1");
    }

    let seat = state.seats.selected().ok_or_else(|| {
        anyhow::anyhow!("compositor exposed no wl_seat for virtual-pointer input")
    })?;

    if let Some(id) = activate_window_id.filter(|_| !niri) {
        if umbriel {
            umbriel_ipc::activate(id, None)?;
        } else {
            let handle = matching_handle(&state, id)
                .ok_or_else(|| anyhow::anyhow!("no native Wayland toplevel for window_id {id}"))?;
            handle.activate(&seat);
            sync_by(&conn, &mut queue, &mut state, deadline)?;
        }
    }

    let vptr = mgr.create_virtual_pointer(Some(&seat), &qh, ());
    let (origin_x, origin_y, output_w, output_h) = match snapshot {
        Some(snapshot) => {
            select_virtual_pointer_space((state.output_w, state.output_h), snapshot.pointer)
        }
        None => virtual_pointer_space((state.output_w, state.output_h))?,
    };
    Ok(VptrSession {
        conn,
        queue,
        state,
        seat,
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

/// Click through a foreground target already guarded by
/// [`crate::interaction::with_target_foreground`]. wlroots keeps its native
/// virtual-pointer path.
/// If that path is unavailable and libei needs a potentially blocking portal
/// readiness wait, re-enter the exact foreground guard *after* readiness so
/// KWin/GNOME/Sway ownership and focus are freshly verified immediately before
/// the actual libei dispatch.
#[cfg(feature = "portal-input")]
pub fn click_focused(
    req: Request<'_>,
    at: AimedPoint,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    let (x, y) = at.point;
    with_libei_fallback(
        || click_vptr(req, None, at, count, button, None),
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
    at: AimedPoint,
    count: u32,
    button: u8,
) -> anyhow::Result<()> {
    click_vptr(req, None, at, count, button, None)
}

/// Refuse when the compositor's pointer space no longer matches the extent
/// the session scales `motion_absolute` by: every motion would land elsewhere.
pub(super) fn pointer_space_holds(
    session: (i32, i32, u32, u32),
    current: (i32, i32, u32, u32),
) -> anyhow::Result<()> {
    let current = select_virtual_pointer_space((1, 1), Some(current));
    anyhow::ensure!(
        session == current,
        "foreground_unavailable: the niri pointer space changed from {session:?} to {current:?}; take a new screenshot"
    );
    Ok(())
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
/// On Hyprland and niri callers address the global layout, where `(0, 0)` is
/// a real point (a window or bar at the top-left corner).
fn centres_origin_click(x: i32, y: i32, layout_addressed: bool) -> bool {
    x == 0 && y == 0 && !layout_addressed
}

/// On niri, admit the action's pointer input through [`niri::prepare_target`]:
/// input addressed to a window, by id or by an outer foreground target,
/// proves each layout point lands on that window and then activates it.
/// Desktop-scope input names no window: its points are pixels of the single
/// output. Recheck the gate with [`niri_gate_holds`] before each event.
fn niri_pointer_gate(
    req: Request<'_>,
    window_id: Option<u64>,
    desktop: Option<&DesktopInputSpace>,
    sess: &VptrSession,
    points: &[AimedPoint],
) -> anyhow::Result<Option<niri::PointerGate>> {
    if !niri::is_session() {
        return Ok(None);
    }
    let window_id = window_id.or_else(|| {
        req.target
            .filter(|_| desktop.is_none())
            .map(|window| window.id)
    });
    let target = match (window_id, desktop) {
        (Some(id), _) => niri::Target::Window(id),
        (None, Some(_)) => niri::Target::Desktop,
        (None, None) => niri::Target::Unaddressed,
    };
    let space = (sess.origin_x, sess.origin_y, sess.output_w, sess.output_h);
    niri::prepare_target(req, target, space, points)
}

fn niri_gate_holds(gate: &mut Option<niri::PointerGate>) -> anyhow::Result<()> {
    gate.as_mut().map_or(Ok(()), niri::PointerGate::holds)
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
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let (x, y) = at.point;
    let centre = centres_origin_click(
        x,
        y,
        hyprland::is_session() || niri::is_session() || umbriel_ipc::is_session(),
    );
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
    let mut gate = niri_pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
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
        |_| niri_gate_holds(&mut gate),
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
    kwin_bound(req, Some(window_id), |req| {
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

/// wlroots virtual-pointer implementation of [`scroll`].
fn scroll_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    point: Option<AimedPoint>,
    direction: &str,
    amount: u32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    // A niri window scroll without a point aims at the window's centre, so
    // the wheel provably reaches the window rather than whatever is under the
    // pointer.
    let point = match (point, window_id) {
        (None, Some(id)) if niri::is_session() => {
            let (_, _, width, height) = window_geometry(id).ok_or_else(|| {
                anyhow::anyhow!(
                    "foreground_unavailable: niri reports no on-screen place for window {id}; pass a point inside a floating window"
                )
            })?;
            Some(niri::aim(id, (width / 2) as i32, (height / 2) as i32)?)
        }
        (point, _) => point,
    };
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    let mut gate = None;
    if let Some(aimed) = point {
        let (px, py) = sess.abs(aimed.point.0, aimed.point.1);
        gate = niri_pointer_gate(req, window_id, desktop, &sess, &[aimed])?;
        sess.point_at(req, px, py)?;
        record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
        req.pause(std::time::Duration::from_millis(15));
    }
    let (axis, sign): (Axis, i32) = match direction.to_ascii_lowercase().as_str() {
        "up" => (Axis::VerticalScroll, -1),
        "down" => (Axis::VerticalScroll, 1),
        "left" => (Axis::HorizontalScroll, -1),
        "right" => (Axis::HorizontalScroll, 1),
        other => anyhow::bail!("unknown scroll direction: {other}"),
    };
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
        |_| niri_gate_holds(&mut gate),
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
    pub(crate) fn read(self) -> anyhow::Result<CursorReadout> {
        match self {
            // Hyprland reports the real pointer over IPC; return it in the
            // desktop-frame coordinates that get_desktop_state and desktop
            // actions use. The synthetic registry holds layout coordinates,
            // not the desktop frame, so a failed compositor query is an error.
            CursorReadoutRoute::Hyprland => hyprland::cursor_position()
                .and_then(|pos| {
                    let (x, y) = hyprland::cursor_in_frame(&hyprland::desktop_frame()?, pos);
                    Ok(CursorReadout::Compositor(x, y))
                })
                .map_err(|e| {
                    anyhow::anyhow!("Could not read the Hyprland pointer position: {e:#}")
                }),
            // Native Wayland has no protocol for clients to query the real
            // global cursor position, so report the synthetic registry that
            // records every `motion_absolute` this process emits.
            CursorReadoutRoute::LastSynthetic => {
                // The registry holds layout coordinates; a KWin or Mutter
                // desktop frame can start elsewhere, and agents read this in
                // that frame.
                let frame = logical_desktop_layout()
                    .map_err(|e| anyhow::anyhow!("Could not read the desktop layout: {e:#}"))?
                    .map(|l| l.frame);
                let in_frame =
                    |(x, y): (i32, i32)| frame.as_ref().map_or((x, y), |f| f.from_layout(x, y));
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

fn move_cursor_absolute_vptr(
    req: Request<'_>,
    window_id: Option<u64>,
    x: i32,
    y: i32,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    let (px, py) = sess.abs(x, y);
    niri_pointer_gate(req, window_id, desktop, &sess, &[(x, y).into()])?;
    sess.motion(req, px, py)?;
    record_synth_cursor(sess.origin_x + px as i32, sess.origin_y + py as i32);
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
    from: AimedPoint,
    to: AimedPoint,
    steps: u32,
    duration_ms: u64,
    button: u8,
) -> anyhow::Result<()> {
    #[cfg(not(feature = "portal-input"))]
    let _ = duration_ms;
    kwin_bound(req, Some(window_id), |req| {
        with_libei_fallback(
            || drag_vptr(req, Some(window_id), from, to, steps, button, None),
            #[cfg(feature = "portal-input")]
            || {
                libei::wait_pointer_ready()?;
                activate_window_for_input(req, window_id)?;
                libei_drag(req, from.point, to.point, steps, duration_ms, button)
            },
        )
    })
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
    from: AimedPoint,
    to: AimedPoint,
    steps: u32,
    button: u8,
    desktop: Option<&DesktopInputSpace>,
) -> anyhow::Result<()> {
    let mut sess = open_vptr_session_in(req, window_id, desktop.and_then(|d| d.snapshot.as_ref()))?;
    req.pause(std::time::Duration::from_millis(40));
    let (w, h) = (sess.output_w, sess.output_h);
    let btn = evdev_pointer_button(button);
    let (origin_x, origin_y) = (sess.origin_x, sess.origin_y);
    let clamp_xy = |x: i32, y: i32| pointer_abs(origin_x, origin_y, w, h, x, y);
    let ((from_x, from_y), (to_x, to_y)) = (from.point, to.point);
    let (fx, fy) = clamp_xy(from_x, from_y);
    let (tx, ty) = clamp_xy(to_x, to_y);
    let mut gate = niri_pointer_gate(req, window_id, desktop, &sess, &[from, to])?;
    sess.motion(req, fx, fy)?;
    req.pause(std::time::Duration::from_millis(15));
    niri_gate_holds(&mut gate)?;
    sess.press(req, btn)?;
    let path = drag_path((from_x, from_y), (to_x, to_y), steps, (tx, ty), clamp_xy);
    held_motions(
        &mut sess,
        path,
        |_| niri_gate_holds(&mut gate),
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
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    click_vptr(req, None, (x, y).into(), count as u32, button, Some(space)),
                )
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
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    scroll_vptr(
                        req,
                        None,
                        Some((x, y).into()),
                        direction,
                        ticks,
                        Some(space),
                    ),
                )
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
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    drag_vptr(
                        req,
                        None,
                        from.into(),
                        to.into(),
                        steps as u32,
                        button,
                        Some(space),
                    ),
                )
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
                let on_niri = niri::is_session();
                virtual_pointer_outcome(
                    on_niri,
                    move_cursor_absolute_vptr(req, None, x, y, Some(space))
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

/// Under niri, input goes only to the attested compositor: a failed
/// attested route is refused, keeping its detail, rather than recovered.
fn niri_refuses_libei(detail: String) -> anyhow::Error {
    anyhow::anyhow!(
        "foreground_unavailable: {}; under niri the libei/portal fallback is refused because it is not attested",
        detail.trim_end()
    )
}

#[cfg(test)]
mod tests {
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
            true,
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
    fn an_output_added_while_settling_refuses_the_pointer_input() {
        pointer_space_holds((0, 0, 854, 480), (0, 0, 854, 480)).unwrap();
        // The session scaled for one output; a second one doubles the extent,
        // so (350, 80) would land near (700, 80).
        assert_eq!(
            pointer_space_holds((0, 0, 854, 480), (0, 0, 1707, 480))
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the niri pointer space changed from (0, 0, 854, 480) to (0, 0, 1707, 480); take a new screenshot"
        );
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
        use super::super::super::frame::DesktopFrame;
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
                false,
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
                false,
                None,
                Some(&snap),
            )
            .unwrap();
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
            let snap = snapshot_without_pointer();
            let sess = open_vptr_session_on(
                crate::input::Request::default(),
                conn,
                false,
                None,
                Some(&snap),
            )
            .unwrap();
            assert_eq!((sess.output_w, sess.output_h), (1366, 768));
            assert_eq!(sess.state.output_transform, 0);
            assert_eq!(sess.state.output_name.as_deref(), Some("eDP-1"));
            let names: Vec<_> = sess
                .state
                .outputs
                .iter()
                .map(|(_, name)| name.as_deref())
                .collect();
            assert_eq!(names, vec![Some("eDP-1"), Some("HDMI-1")]);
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
}
