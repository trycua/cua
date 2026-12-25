// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window enumeration, and `zwlr_foreign_toplevel_manager_v1` sessions for the
//! compositors without an IPC of their own.

use super::capture::{capture_output, oriented_output, surface_identity_unproven};
use super::compositor::{Body, Focused, Listing, WaylandCompositor, FOCUS_CONFIRM_CAP};
use super::compositor_peer::session;
use super::connection::{bounded_roundtrip, ProtocolUnsupported, RoundTripTimedOut, State};
use super::cua_compositor::is_inject_mode;
use super::geometry::{crop_to_rect, Rect};
use super::identity::windows as ids;
use super::identity::{identity_for, remember_identity};
use super::identity::{listed_pid_ownership, remember_listed_windows};
use super::windows::{
    enrich_native_windows, fallback_windows, foreign_windows, undecorated_native_title,
    wayland_atspi_windows,
};
use super::{ext_toplevel, window_tree};
use crate::capture::pixels;
use crate::input::Request;
use crate::routes::{Backend, Outcome};
use crate::wlr_foreign_toplevel::SavePlan;
use crate::x11::WindowInfo;
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
use std::collections::HashSet;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Proxy as _};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1;

pub(super) fn matching_handle(state: &State, id: u64) -> Option<ZwlrForeignToplevelHandleV1> {
    if let Some(identity) = identity_for(id) {
        let by_title = state.toplevels.iter().find_map(|(protocol_id, toplevel)| {
            (!identity.title.is_empty() && toplevel.title == identity.title)
                .then(|| state.handles.get(protocol_id).cloned())
                .flatten()
        });
        return by_title.or_else(|| {
            state.toplevels.iter().find_map(|(protocol_id, toplevel)| {
                (!identity.app_id.is_empty() && toplevel.app_id == identity.app_id)
                    .then(|| state.handles.get(protocol_id).cloned())
                    .flatten()
            })
        });
    }

    let protocol_id = u32::try_from(id).ok()?;
    state.handles.get(&protocol_id).cloned()
}

/// Enumerate native Wayland toplevels via wlr-foreign-toplevel-management.
/// `xid` begins as the foreign-toplevel handle's connection-scoped protocol id.
/// The dispatcher replaces it with a stable compositor or AT-SPI identity when
/// available. pid is unknown (not exposed by the protocol); geometry is 0
/// (the protocol does not surface position/size). app_id is folded into the
/// title (`"<title> [<app_id>]"`) so callers matching on either still match.
/// A window of `sway_windows` with the same title or app id supplies its
/// stable id, process and geometry.
pub(super) fn list_windows_with_sway(
    sway_windows: &[window_tree::Window],
) -> anyhow::Result<Vec<WindowInfo>> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    queue.roundtrip(&mut state)?; // registry globals -> bind manager
    if state.manager.is_none() {
        return Err(ProtocolUnsupported("zwlr_foreign_toplevel_manager_v1").into());
    }
    // Manager emits a `toplevel` per window; each handle then emits title/app_id
    // and a `done`. A few roundtrips drain the initial enumeration.
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }

    let mut used_sway_ids = HashSet::new();
    let mut out = Vec::new();
    for (id, tl) in &state.toplevels {
        if tl.closed {
            continue;
        }
        let title = if tl.app_id.is_empty() {
            tl.title.clone()
        } else {
            format!("{} [{}]", tl.title, tl.app_id)
        };
        let sway = sway_windows
            .iter()
            .find(|window| {
                !used_sway_ids.contains(&window.id)
                    && !tl.title.is_empty()
                    && window.title == tl.title
            })
            .or_else(|| {
                sway_windows.iter().find(|window| {
                    !used_sway_ids.contains(&window.id)
                        && !tl.app_id.is_empty()
                        && window.app_id == tl.app_id
                })
            });
        let stable_id = sway.map(|window| window.id).unwrap_or(*id as u64);
        if let Some(window) = sway {
            used_sway_ids.insert(window.id);
        }
        if sway.is_none() {
            remember_identity(stable_id, tl);
        }
        out.push(WindowInfo {
            xid: stable_id,
            pid: sway.map(|window| window.pid),
            app_name: tl.app_id.clone(),
            title,
            is_on_screen: sway.map(|window| window.visible).unwrap_or(true),
            z_index: None,
            x: sway.map(|window| window.x).unwrap_or(0),
            y: sway.map(|window| window.y).unwrap_or(0),
            width: sway.map(|window| window.width).unwrap_or(0),
            height: sway.map(|window| window.height).unwrap_or(0),
        });
    }
    Ok(out)
}

fn wlr_roundtrip(
    connection: &Connection,
    queue: &mut wayland_client::EventQueue<State>,
    state: &mut State,
    deadline: std::time::Instant,
) -> anyhow::Result<()> {
    bounded_roundtrip(connection, queue, state, deadline).map_err(|error| {
        if error.is::<RoundTripTimedOut>() {
            anyhow::anyhow!(
                "foreground_unavailable: Wayland compositor did not answer a round trip in time"
            )
        } else {
            anyhow::anyhow!("foreground_unavailable: {error:#}")
        }
    })
}

fn snapshot_toplevels(state: &State) -> Vec<crate::wlr_foreign_toplevel::LiveToplevel> {
    state
        .toplevels
        .iter()
        .map(
            |(&protocol_id, tl)| crate::wlr_foreign_toplevel::LiveToplevel {
                protocol_id,
                title: tl.title.clone(),
                app_id: tl.app_id.clone(),
                activated: tl.activated,
                closed: tl.closed,
            },
        )
        .collect()
}

fn wlr_windows_from_state(state: &State) -> Vec<WindowInfo> {
    let mut out = Vec::new();
    for (&id, tl) in &state.toplevels {
        if tl.closed {
            continue;
        }
        let title = if tl.app_id.is_empty() {
            tl.title.clone()
        } else {
            format!("{} [{}]", tl.title, tl.app_id)
        };
        out.push(WindowInfo {
            xid: u64::from(id),
            pid: None,
            app_name: tl.app_id.clone(),
            title,
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        });
    }
    out
}

fn cached_wlr_identity(id: u64) -> Option<crate::wlr_foreign_toplevel::TargetIdentity> {
    ids()
        .label(id)
        .map(|cached| crate::wlr_foreign_toplevel::TargetIdentity {
            title: cached.title,
            app_id: cached.app_id,
            app_id_exact: true,
        })
}

fn atspi_wlr_identity(
    pid: u32,
    id: u64,
    atspi_windows: &[WindowInfo],
) -> Option<crate::wlr_foreign_toplevel::TargetIdentity> {
    atspi_windows
        .iter()
        .find(|window| {
            window.pid == Some(pid) && (window.xid == id || u64::from(window.xid as u32) == id)
        })
        .map(|window| crate::wlr_foreign_toplevel::TargetIdentity {
            title: window.title.clone(),
            app_id: window.app_name.clone(),
            app_id_exact: false,
        })
}

fn refresh_wlr_registry(state: &State, window_id: u64, atspi_windows: &[WindowInfo]) {
    let mut enriched = enrich_native_windows(wlr_windows_from_state(state), atspi_windows, false);
    if !is_inject_mode()
        && enriched
            .iter()
            .any(|w| w.pid.is_none() && !w.app_name.trim().is_empty())
    {
        ext_toplevel::correlate_unmatched_wlr_windows(&mut enriched, Some(atspi_windows));
    }
    let mut to_remember = Vec::new();
    for window in enriched {
        let live_title = undecorated_native_title(&window);
        let known = ids().label(window.xid);
        let conflicts = known.as_ref().is_some_and(|prior| {
            crate::wlr_foreign_toplevel::identity_conflicts(
                &prior.title,
                &prior.app_id,
                live_title,
                &window.app_name,
            )
        });
        if conflicts {
            continue;
        }
        if known.is_none() {
            ids().name(window.xid, live_title, &window.app_name);
        }
        to_remember.push(window);
    }
    remember_listed_windows(&to_remember, None);

    let is_live_wlr_id = u32::try_from(window_id).is_ok_and(|id| state.toplevels.contains_key(&id));
    if !is_live_wlr_id {
        let ext_matched = ext_toplevel::capture_listing().is_some_and(|ext_windows| {
            let matched = ext_windows.iter().any(|window| window.xid == window_id);
            remember_listed_windows(&ext_windows, None);
            matched
        });
        if !ext_matched {
            let matching: Vec<WindowInfo> = atspi_windows
                .iter()
                .filter(|window| window.xid == window_id)
                .cloned()
                .collect();
            remember_listed_windows(&matching, None);
        }
    }
}

enum ConfirmOutcome {
    Confirmed,
    TimedOut,
    Closed,
}

/// Live `zwlr_foreign_toplevel_manager_v1` connection held across one
/// [`crate::interaction::with_target_foreground`] transaction on a generic
/// wlroots compositor (such as `labwc`) with no dedicated IPC adapter.
///
/// Keeping a single connection alive keeps the server-assigned `protocol_id`s
/// for both the target and previously active toplevels valid from save through
/// restore without relying on cross-connection title lookups.
pub(crate) struct ForeignToplevelSession {
    conn: Connection,
    queue: wayland_client::EventQueue<State>,
    state: State,
    seat: WlSeat,
    target_protocol_id: u32,
    target_pid: u32,
    target_window_id: u64,
}

impl ForeignToplevelSession {
    /// Open a session and resolve `(pid, window_id)` when the compositor
    /// advertises `zwlr_foreign_toplevel_manager_v1`.
    ///
    /// Returns `Ok(None)` when the protocol is absent so callers keep the
    /// standard no-adapter refusal. Returns `Err` with a
    /// `foreground_unavailable:` prefix when the protocol is present but the
    /// display is unreachable, no seat is exposed, PID ownership cannot be
    /// verified, or the target is missing/ambiguous.
    pub(crate) fn open(
        pid: u32,
        window_id: u64,
        deadline: std::time::Instant,
    ) -> anyhow::Result<Option<Self>> {
        use crate::wlr_foreign_toplevel::{
            format_resolve_error, resolve_target, verify_pid_ownership, PidOwnership,
        };

        let conn = Connection::connect_to_env().map_err(|error| {
            anyhow::anyhow!(
                "foreground_unavailable: could not connect to Wayland display to activate window \
                 {window_id} for pid {pid}: {error}; no input was sent"
            )
        })?;
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        wlr_roundtrip(&conn, &mut queue, &mut state, deadline)?;
        if state.manager.is_none() {
            return Ok(None);
        }
        for _ in 0..4 {
            wlr_roundtrip(&conn, &mut queue, &mut state, deadline)?;
        }
        let Some(seat) = state.seats.selected() else {
            anyhow::bail!(
                "foreground_unavailable: Wayland compositor exposed \
                 zwlr_foreign_toplevel_manager_v1 but no wl_seat to activate window {window_id} \
                 for pid {pid}; no input was sent"
            );
        };

        let mut ownership = listed_pid_ownership(pid, window_id);
        let mut identity = cached_wlr_identity(window_id);
        let mut atspi_windows: Option<Vec<WindowInfo>> = None;
        if pid != 0
            && crate::proc_fs::process_instance_id(pid).is_some()
            && (ownership == PidOwnership::Unknown || identity.is_none())
        {
            let fetched_atspi = wayland_atspi_windows(None);
            refresh_wlr_registry(&state, window_id, &fetched_atspi);
            ownership = listed_pid_ownership(pid, window_id);
            identity = cached_wlr_identity(window_id);
            atspi_windows = Some(fetched_atspi);
        }
        verify_pid_ownership(pid, window_id, ownership)?;

        if identity.is_none() {
            let fetched = atspi_windows.get_or_insert_with(|| wayland_atspi_windows(None));
            identity = atspi_wlr_identity(pid, window_id, fetched);
        }
        let snapshot = snapshot_toplevels(&state);
        let target_protocol_id = resolve_target(window_id, identity.as_ref(), &snapshot)
            .map_err(|error| anyhow::Error::msg(format_resolve_error(pid, window_id, error)))?;

        Ok(Some(Self {
            conn,
            queue,
            state,
            seat,
            target_protocol_id,
            target_pid: pid,
            target_window_id: window_id,
        }))
    }

    /// Refresh live toplevel state inside the foreground transaction lock and
    /// return whether the target must be activated (and which prior toplevel
    /// to restore afterwards).
    pub(crate) fn save(
        &mut self,
        deadline: std::time::Instant,
    ) -> anyhow::Result<crate::wlr_foreign_toplevel::SavePlan> {
        use crate::wlr_foreign_toplevel::{format_resolve_error, plan_save};
        wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, deadline)?;
        let snapshot = snapshot_toplevels(&self.state);
        plan_save(self.target_protocol_id, &snapshot).map_err(|error| {
            anyhow::Error::msg(format_resolve_error(
                self.target_pid,
                self.target_window_id,
                error,
            ))
        })
    }

    /// Activate the resolved target toplevel and confirm via read-back that it
    /// became activated before `deadline`.
    pub(crate) fn focus(&mut self, deadline: std::time::Instant) -> anyhow::Result<()> {
        let label = format!(
            "Wayland window {} for pid {}",
            self.target_window_id, self.target_pid
        );
        match self.activate_and_confirm(
            self.target_protocol_id,
            deadline,
            &label,
            "; no input was sent",
        )? {
            ConfirmOutcome::Confirmed => Ok(()),
            ConfirmOutcome::Closed => anyhow::bail!(
                "foreground_unavailable: {label} closed before activation was confirmed; \
                 no input was sent"
            ),
            ConfirmOutcome::TimedOut => {
                let active =
                    crate::wlr_foreign_toplevel::active_summary(&snapshot_toplevels(&self.state));
                anyhow::bail!(
                    "foreground_unavailable: Wayland compositor did not confirm activation of \
                     {label} (active: {active}); no input was sent"
                );
            }
        }
    }

    /// Restore `prior` when it is still open, not already active, and focus
    /// did not move to a third window during the transaction body.
    pub(crate) fn restore(
        &mut self,
        prior: Option<u32>,
        deadline: std::time::Instant,
    ) -> anyhow::Result<()> {
        use crate::wlr_foreign_toplevel::{plan_restore, RestorePlan};
        let Some(prior_id) = prior else {
            return Ok(());
        };
        wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, deadline)?;
        let snapshot = snapshot_toplevels(&self.state);
        let RestorePlan::Activate(id) =
            plan_restore(self.target_protocol_id, Some(prior_id), &snapshot)
        else {
            return Ok(());
        };
        let label = format!("prior Wayland toplevel {id}");
        match self.activate_and_confirm(id, deadline, &label, "")? {
            ConfirmOutcome::Confirmed | ConfirmOutcome::Closed => Ok(()),
            ConfirmOutcome::TimedOut => {
                let active =
                    crate::wlr_foreign_toplevel::active_summary(&snapshot_toplevels(&self.state));
                anyhow::bail!(
                    "Wayland compositor did not confirm activation of {label} (active: {active})"
                );
            }
        }
    }

    fn activate_and_confirm(
        &mut self,
        protocol_id: u32,
        deadline: std::time::Instant,
        label: &str,
        suffix: &str,
    ) -> anyhow::Result<ConfirmOutcome> {
        use crate::wlr_foreign_toplevel::{check_activation, ActivationState};
        let Some(handle) = self.state.handles.get(&protocol_id).cloned() else {
            return Ok(ConfirmOutcome::Closed);
        };
        if std::time::Instant::now() >= deadline {
            anyhow::bail!(
                "foreground_unavailable: action deadline expired before activating {label}{suffix}"
            );
        }
        handle.activate(&self.seat);
        let mut closed = false;
        let confirmed = cua_driver_core::desktop_state::foreground::confirm(
            deadline,
            |limit| -> anyhow::Result<bool> {
                wlr_roundtrip(&self.conn, &mut self.queue, &mut self.state, limit)?;
                let snapshot = snapshot_toplevels(&self.state);
                match check_activation(protocol_id, &snapshot) {
                    ActivationState::Confirmed => Ok(true),
                    ActivationState::Pending => Ok(false),
                    ActivationState::Closed => {
                        closed = true;
                        Ok(true)
                    }
                }
            },
        )?;
        if closed {
            Ok(ConfirmOutcome::Closed)
        } else if confirmed {
            Ok(ConfirmOutcome::Confirmed)
        } else {
            Ok(ConfirmOutcome::TimedOut)
        }
    }
}

/// The generic wlroots protocols as a [`WaylandCompositor`]: toplevels and
/// focus over `zwlr_foreign_toplevel_manager_v1`, pixels over screencopy.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        super::is_wayland()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        generic_windows(pid).map(|windows| (windows, None)).into()
    }

    fn activate(&self, req: Request<'_>, id: u64, _pid: Option<u32>) -> Outcome<()> {
        match activate(req, id) {
            Ok(true) => Outcome::Done(()),
            Ok(false) => Outcome::NotApplicable,
            Err(error) => Outcome::Refused(error),
        }
    }

    fn with_focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
        body: &mut Body<'_>,
    ) -> Outcome<Focused> {
        let confirm = || req.deadline(FOCUS_CONFIRM_CAP);
        let mut session = match ForeignToplevelSession::open(target.pid, target.id, confirm()) {
            Ok(Some(session)) => session,
            Ok(None) => return Outcome::NotApplicable,
            Err(error) => return Outcome::Refused(error),
        };
        crate::interaction::transaction(
            req,
            &mut session,
            |session| match session.save(confirm())? {
                SavePlan::AlreadyFocused => Ok(None),
                SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |session, _| session.focus(confirm()),
            body,
            |session, prior, cleanup| session.restore(prior, cleanup),
        )
        .map(|()| Focused::Ran)
        .into()
    }

    fn capture_window(&self, id: u64, _pid: Option<u32>) -> Outcome<CapturedImage> {
        crop_attested_window(id, attested_window_crop, || {
            crate::desktop::desktop()
                .capture_display()
                .map(|(image, _)| image)
        })
        .map(CapturedImage::Rgba)
        .into()
    }

    fn capture_display(&self) -> Outcome<CapturedImage> {
        oriented_output(capture_output())
    }
}

/// Ask the compositor to activate the toplevel `id` names and wait for it to
/// say so. `false` when the protocol, a seat or the toplevel is missing, or
/// the activation was not confirmed.
fn activate(req: Request<'_>, id: u64) -> anyhow::Result<bool> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    for _ in 0..5 {
        queue.roundtrip(&mut state)?;
    }
    let (Some(_), Some(seat), Some(handle)) = (
        state.manager.as_ref(),
        state.seats.selected(),
        matching_handle(&state, id),
    ) else {
        return Ok(false);
    };
    let protocol_id = handle.id().protocol_id();
    handle.activate(&seat);
    cua_driver_core::desktop_state::foreground::confirm(req.deadline(FOCUS_CONFIRM_CAP), |_| {
        queue.roundtrip(&mut state)?;
        Ok(state
            .toplevels
            .get(&protocol_id)
            .is_some_and(|toplevel| toplevel.activated))
    })
}

fn generic_windows(pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    match list_windows_with_sway(&[]) {
        Ok(ws) if !ws.is_empty() => Ok(foreign_windows(ws, pid, Backend::Wlr)),
        Ok(_) => {
            // An empty supported list is still a successful observation.
            let ws = ext_toplevel::list_windows().unwrap_or_else(|error| {
                tracing::debug!(
                    "ext toplevel fallback unavailable after empty wlr list: {error:#}"
                );
                Vec::new()
            });
            Ok(foreign_windows(ws, pid, Backend::Ext))
        }
        Err(wlr) if wlr.is::<ProtocolUnsupported>() => match ext_toplevel::list_windows() {
            Ok(ws) => Ok(foreign_windows(ws, pid, Backend::Ext)),
            Err(ext) => {
                let error =
                    anyhow::anyhow!("wlr provider failed ({wlr}); ext provider failed ({ext})");
                if !ext.is::<ProtocolUnsupported>() || session().foreign_toplevel {
                    return Err(error);
                }
                fallback_windows(pid, error)
            }
        },
        Err(error) => Err(error.context("wlroots window enumeration unavailable")),
    }
}

fn attested_crop(
    xid: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    visible: bool,
) -> anyhow::Result<Rect> {
    if !visible {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports the surface is not visible on the active workspace",
        ));
    }
    if width == 0 || height == 0 {
        return Err(surface_identity_unproven(
            xid,
            "the compositor reports empty surface geometry",
        ));
    }
    Ok(Rect {
        x,
        y,
        width,
        height,
    })
}

/// Resolve a crop only from compositor-owned metadata that also proves the
/// surface is present on the currently rendered workspace. X11 geometry and
/// AT-SPI bounds are intentionally insufficient: an off-workspace XWayland
/// window retains both while the output contains another application's pixels.
fn attested_window_crop(xid: u64) -> anyhow::Result<Rect> {
    if let Some(window) = window_tree::by_id(xid) {
        return attested_crop(
            xid,
            window.x,
            window.y,
            window.width,
            window.height,
            window.visible,
        );
    }
    Err(surface_identity_unproven(
        xid,
        "no compositor-attested window geometry is available",
    ))
}

/// Crop the display capture to the window's compositor-attested geometry,
/// failing closed before any capture when the geometry is unproven.
fn crop_attested_window(
    xid: u64,
    wayland_crop: impl FnOnce(u64) -> anyhow::Result<Rect>,
    display_capture: impl FnOnce() -> anyhow::Result<CapturedImage>,
) -> anyhow::Result<RgbaFrame> {
    let crop = wayland_crop(xid)?;
    crop_to_rect(
        pixels(display_capture()?)?,
        crop,
        &format!("Wayland window {xid}"),
    )
}

#[cfg(test)]
mod tests {
    use super::super::capture::is_surface_identity_unproven;
    use super::super::connection::Toplevel;
    use super::super::identity::window_was_listed_for_pid;
    use super::*;

    #[test]
    fn refresh_wlr_registry_preserves_conflicting_cached_identity() {
        let protocol_id = 0xff00_6711_u32;
        let window_id = u64::from(protocol_id);
        let pid = std::process::id();
        remember_identity(
            window_id,
            &Toplevel {
                title: "New Tab".into(),
                app_id: "chromium".into(),
                closed: false,
                activated: false,
            },
        );
        let mut state = State::default();
        state.toplevels.insert(
            protocol_id,
            Toplevel {
                title: "bash".into(),
                app_id: "foot".into(),
                closed: false,
                activated: true,
            },
        );
        let atspi = [WindowInfo {
            xid: 0x000f_6711_0002,
            pid: Some(pid),
            app_name: "foot".into(),
            title: "bash".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }];
        refresh_wlr_registry(&state, window_id, &atspi);
        let identity = cached_wlr_identity(window_id).expect("cached identity preserved");
        assert_eq!(identity.title, "New Tab");
        assert_eq!(identity.app_id, "chromium");
        assert!(!window_was_listed_for_pid(pid, window_id));
    }

    #[test]
    fn unproven_wayland_geometry_fails_closed_before_capture() {
        let display_called = std::cell::Cell::new(false);
        let error = crop_attested_window(
            0x2962,
            |xid| {
                Err(surface_identity_unproven(
                    xid,
                    "fixture surface is off-workspace",
                ))
            },
            || {
                display_called.set(true);
                Ok(CapturedImage::Png(vec![9, 9, 9]))
            },
        )
        .expect_err("Wayland output pixels cannot prove a window surface");

        assert!(is_surface_identity_unproven(&error));
        assert!(error.to_string().contains("window 10594"));
        assert!(!display_called.get());
    }

    #[test]
    fn compositor_attested_visible_wayland_surface_keeps_window_capture() {
        let source = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            6,
            image::Rgba([20, 40, 60, 255]),
        ));
        let mut encoded = std::io::Cursor::new(Vec::new());
        source
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode fixture PNG");
        let cropped = crop_attested_window(
            42,
            |_| {
                Ok(Rect {
                    x: 2,
                    y: 1,
                    width: 3,
                    height: 4,
                })
            },
            || Ok(CapturedImage::Png(encoded.into_inner())),
        )
        .expect("visible compositor-attested Wayland surface should capture");
        assert_eq!((cropped.width, cropped.height), (3, 4));
        assert_eq!(cropped.rgba, [20, 40, 60, 255].repeat(12));
    }
}
