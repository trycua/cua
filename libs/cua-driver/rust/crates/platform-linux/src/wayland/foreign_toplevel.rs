// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window enumeration, and `zwlr_foreign_toplevel_manager_v1` sessions for the
//! compositors without an IPC of their own.

use super::capture::{capture_output, oriented_output, surface_identity_unproven};
use super::compositor::{Focused, Listing, WaylandCompositor, FOCUS_CONFIRM_CAP};
use super::compositor_peer::session;
use super::connection::{exposed, Client, ProtocolUnsupported, RoundTripTimedOut, State};
use super::cua_compositor::is_inject_mode;
use super::geometry::{crop_to_rect, Rect};
use super::identity::windows as ids;
use super::identity::{
    identity_for, listed_pid_ownership, remember_listed_windows, ToplevelIdentity,
};
use super::windows::{
    decorated_native_title, enrich_native_windows, fallback_windows, foreign_windows,
    undecorated_native_title, wayland_atspi_windows, window_info,
};
use super::{ext_toplevel, window_tree};
use crate::capture::pixels;
use crate::input::Request;
use crate::routes::{Backend, Outcome};
use crate::wlr_foreign_toplevel::{active_summary, LiveToplevel, SavePlan};
use crate::x11::WindowInfo;
use cua_driver_core::image_utils::RgbaFrame;
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Proxy as _};
use wayland_protocols_wlr::foreign_toplevel::v1::client::zwlr_foreign_toplevel_handle_v1::ZwlrForeignToplevelHandleV1;

pub(super) fn matching_handle(state: &State, id: u64) -> Option<ZwlrForeignToplevelHandleV1> {
    let protocol_id = match identity_for(id) {
        Some(identity) => {
            let toplevels = state.toplevels.values();
            identity
                .find(toplevels, |tl| (&tl.title, &tl.app_id), false)?
                .protocol_id
        }
        None => u32::try_from(id).ok()?,
    };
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
    let mut client = Client::open(Connection::connect_to_env()?, State::default(), None)?;
    exposed(&client.state.manager)?;
    // Manager emits a `toplevel` per window; each handle then emits title/app_id
    // and a `done`. A few roundtrips drain the initial enumeration.
    client.roundtrips(4, None)?;
    let mut unclaimed: Vec<_> = sway_windows.iter().collect();
    let listed = open_toplevels(&client.state).map(|tl| {
        let identity = ToplevelIdentity {
            title: tl.title.clone(),
            app_id: tl.app_id.clone(),
        };
        let sway = identity.find(
            unclaimed.iter().copied(),
            |window| (&window.title, &window.app_id),
            false,
        );
        let Some(sway) = sway else {
            ids().name(u64::from(tl.protocol_id), &tl.title, &tl.app_id);
            return unplaced(tl);
        };
        unclaimed.retain(|window| window.id != sway.id);
        window_info(
            sway.id,
            Some(sway.pid),
            tl.app_id.clone(),
            decorated_native_title(tl),
            sway.visible,
            sway.bounds(),
        )
    });
    Ok(listed.collect())
}

fn open_toplevels(state: &State) -> impl Iterator<Item = &LiveToplevel> {
    state.toplevels.values().filter(|toplevel| !toplevel.closed)
}

/// A toplevel as the protocol alone describes it: no process and no place.
fn unplaced(tl: &LiveToplevel) -> WindowInfo {
    window_info(
        u64::from(tl.protocol_id),
        None,
        tl.app_id.clone(),
        decorated_native_title(tl),
        true,
        Default::default(),
    )
}

/// Why a round trip of a foreground transaction failed.
fn unanswered(error: anyhow::Error) -> anyhow::Error {
    if error.is::<RoundTripTimedOut>() {
        anyhow::anyhow!(
            "foreground_unavailable: Wayland compositor did not answer a round trip in time"
        )
    } else {
        anyhow::anyhow!("foreground_unavailable: {error:#}")
    }
}

fn snapshot_toplevels(state: &State) -> Vec<LiveToplevel> {
    state.toplevels.values().cloned().collect()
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
    let mut enriched = enrich_native_windows(
        open_toplevels(state).map(unplaced).collect(),
        atspi_windows,
        false,
    );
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
/// [`crate::interaction::ForegroundGuard`] on a generic
/// wlroots compositor (such as `labwc`) with no dedicated IPC adapter.
///
/// Keeping a single connection alive keeps the server-assigned `protocol_id`s
/// for both the target and previously active toplevels valid from save through
/// restore without relying on cross-connection title lookups.
pub(crate) struct ForeignToplevelSession {
    client: Client<State>,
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
        let deadline = Some(deadline);
        let mut client = Client::open(conn, State::default(), deadline).map_err(unanswered)?;
        if client.state.manager.is_none() {
            return Ok(None);
        }
        client.roundtrips(4, deadline).map_err(unanswered)?;
        let Some(seat) = client.state.seats.selected() else {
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
            refresh_wlr_registry(&client.state, window_id, &fetched_atspi);
            ownership = listed_pid_ownership(pid, window_id);
            identity = cached_wlr_identity(window_id);
            atspi_windows = Some(fetched_atspi);
        }
        verify_pid_ownership(pid, window_id, ownership)?;

        if identity.is_none() {
            let fetched = atspi_windows.get_or_insert_with(|| wayland_atspi_windows(None));
            identity = atspi_wlr_identity(pid, window_id, fetched);
        }
        let snapshot = snapshot_toplevels(&client.state);
        let target_protocol_id = resolve_target(window_id, identity.as_ref(), &snapshot)
            .map_err(|error| anyhow::Error::msg(format_resolve_error(pid, window_id, error)))?;

        Ok(Some(Self {
            client,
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
        self.roundtrip(deadline)?;
        let snapshot = snapshot_toplevels(&self.client.state);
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
                let active = active_summary(&snapshot_toplevels(&self.client.state));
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
        self.roundtrip(deadline)?;
        let snapshot = snapshot_toplevels(&self.client.state);
        let RestorePlan::Activate(id) =
            plan_restore(self.target_protocol_id, Some(prior_id), &snapshot)
        else {
            return Ok(());
        };
        let label = format!("prior Wayland toplevel {id}");
        match self.activate_and_confirm(id, deadline, &label, "")? {
            ConfirmOutcome::Confirmed | ConfirmOutcome::Closed => Ok(()),
            ConfirmOutcome::TimedOut => {
                let active = active_summary(&snapshot_toplevels(&self.client.state));
                anyhow::bail!(
                    "Wayland compositor did not confirm activation of {label} (active: {active})"
                );
            }
        }
    }

    fn roundtrip(&mut self, deadline: std::time::Instant) -> anyhow::Result<()> {
        self.client.roundtrip(Some(deadline)).map_err(unanswered)
    }

    fn activate_and_confirm(
        &mut self,
        protocol_id: u32,
        deadline: std::time::Instant,
        label: &str,
        suffix: &str,
    ) -> anyhow::Result<ConfirmOutcome> {
        use crate::wlr_foreign_toplevel::{check_activation, ActivationState};
        let Some(handle) = self.client.state.handles.get(&protocol_id).cloned() else {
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
                self.roundtrip(limit)?;
                let snapshot = snapshot_toplevels(&self.client.state);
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
        generic_windows(pid)
            .map(|windows| Listing::plain(windows, None))
            .into()
    }

    fn activate(&self, req: Request<'_>, id: u64, _pid: Option<u32>) -> Outcome<()> {
        match activate(req, id) {
            Ok(true) => Outcome::Done(()),
            Ok(false) => Outcome::NotApplicable,
            Err(error) => Outcome::Refused(error),
        }
    }

    fn focus(
        &self,
        req: Request<'_>,
        target: cua_driver_core::desktop_state::Window,
    ) -> Outcome<Focused> {
        let confirm = || req.deadline(FOCUS_CONFIRM_CAP);
        let session = match ForeignToplevelSession::open(target.pid, target.id, confirm()) {
            Ok(Some(session)) => session,
            Ok(None) => return Outcome::NotApplicable,
            Err(error) => return Outcome::Refused(error),
        };
        crate::interaction::take_focus(
            session,
            |session| match session.save(confirm())? {
                SavePlan::AlreadyFocused => Ok(None),
                SavePlan::NeedsActivation { prior } => Ok(Some(prior)),
            },
            |session, _| session.focus(confirm()),
            |session, prior, cleanup| session.restore(prior, cleanup),
        )
        .map(Focused::Held)
        .into()
    }

    fn capture_window(&self, id: u64, _pid: Option<u32>) -> Outcome<RgbaFrame> {
        crop_attested_window(id, attested_window_crop, || {
            crate::desktop::desktop()
                .capture_display()
                .map(|(image, _)| image)
        })
        .into()
    }

    fn capture_display(&self) -> Outcome<RgbaFrame> {
        oriented_output(capture_output())
    }

    fn capture_output(&self, name: &str) -> Outcome<image::RgbaImage> {
        match super::capture::screencopy_output(Some(name)) {
            Ok(copy) => {
                pixels(copy.frame).and_then(|image| super::geometry::orient(image, copy.transform))
            }
            Err(_) => super::capture::grim_output(name),
        }
        .into()
    }
}

/// Ask the compositor to activate the toplevel `id` names and wait for it to
/// say so. `false` when the protocol, a seat or the toplevel is missing, or
/// the activation was not confirmed.
fn activate(req: Request<'_>, id: u64) -> anyhow::Result<bool> {
    let mut client = Client::open(Connection::connect_to_env()?, State::default(), None)?;
    client.roundtrips(4, None)?;
    let (Some(_), Some(seat), Some(handle)) = (
        client.state.manager.as_ref(),
        client.state.seats.selected(),
        matching_handle(&client.state, id),
    ) else {
        return Ok(false);
    };
    let protocol_id = handle.id().protocol_id();
    handle.activate(&seat);
    cua_driver_core::desktop_state::foreground::confirm(req.deadline(FOCUS_CONFIRM_CAP), |_| {
        client.roundtrip(None)?;
        Ok(client
            .state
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

/// Resolve a crop only from compositor-owned metadata that also proves the
/// surface is present on the currently rendered workspace. X11 geometry and
/// AT-SPI bounds are intentionally insufficient: an off-workspace XWayland
/// window retains both while the output contains another application's pixels.
fn attested_window_crop(xid: u64) -> anyhow::Result<Rect> {
    let unproven = |reason| Err(surface_identity_unproven(xid, reason));
    let Some(window) = window_tree::by_id(xid) else {
        return unproven("no compositor-attested window geometry is available");
    };
    if !window.visible {
        return unproven(
            "the compositor reports the surface is not visible on the active workspace",
        );
    }
    let (x, y, width, height) = window.bounds();
    if width == 0 || height == 0 {
        return unproven("the compositor reports empty surface geometry");
    }
    Ok(Rect {
        x,
        y,
        width,
        height,
    })
}

/// Crop the display capture to the window's compositor-attested geometry,
/// failing closed before any capture when the geometry is unproven.
fn crop_attested_window(
    xid: u64,
    wayland_crop: impl FnOnce(u64) -> anyhow::Result<Rect>,
    display_capture: impl FnOnce() -> anyhow::Result<RgbaFrame>,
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
    use super::super::identity::window_was_listed_for_pid;
    use super::*;

    #[test]
    fn refresh_wlr_registry_preserves_conflicting_cached_identity() {
        let protocol_id = 0xff00_6711_u32;
        let window_id = u64::from(protocol_id);
        let pid = std::process::id();
        ids().name(window_id, "New Tab", "chromium");
        let mut state = State::default();
        state.toplevels.insert(
            protocol_id,
            LiveToplevel {
                protocol_id,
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
                anyhow::bail!("unexpected display capture")
            },
        )
        .expect_err("Wayland output pixels cannot prove a window surface");

        assert!(is_surface_identity_unproven(&error));
        assert!(error.to_string().contains("window 10594"));
        assert!(!display_called.get());
    }

    #[test]
    fn compositor_attested_visible_wayland_surface_keeps_window_capture() {
        let source = RgbaFrame {
            width: 8,
            height: 6,
            format: Default::default(),
            pixels: [20, 40, 60, 255].repeat(48),
        };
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
            || Ok(source),
        )
        .expect("visible compositor-attested Wayland surface should capture");
        assert_eq!((cropped.width, cropped.height), (3, 4));
        assert_eq!(cropped.pixels, [20, 40, 60, 255].repeat(12));
    }
}
