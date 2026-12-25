// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window handle resolves to: its process, geometry, class and output
//! position.

use super::compositor_peer::{connect_unix, session};
use super::cua_compositor::{apply_inject_geometry, inject_geometry, is_inject_mode};
use super::foreign_toplevel::generic_windows;
use super::identity::identity_for;
use super::identity::remember_listed_windows;
use super::identity::windows as ids;
use super::{ext_toplevel, is_wayland};
use crate::proc_fs::process_instance_id;
use crate::x11::WindowInfo;
use anyhow::Context as _;
use std::collections::HashSet;

/// `(x, y, width, height)` in layout coordinates.
type Bounds = (i32, i32, u32, u32);

/// How long one socket may take to accept the check for a listening compositor.
const LIVE_SOCKET_CAP: std::time::Duration = std::time::Duration::from_millis(200);

/// Translate window-local screenshot coordinates into output coordinates. No
/// standard protocol places a window, so the position is what its toolkit
/// reports, and a window without one is taken to start at the output origin.
pub fn window_local_to_output(window_id: u64, x: i32, y: i32) -> (i32, i32) {
    window_geometry(window_id).map_or((x, y), |(window_x, window_y, _, _)| {
        (window_x.saturating_add(x), window_y.saturating_add(y))
    })
}

/// The session can't say where a window is, so a pointer aimed inside it could
/// land in another application. Nothing was sent.
#[derive(Debug)]
pub struct WindowPositionUnproven(pub u64);

impl std::fmt::Display for WindowPositionUnproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "window_position_unproven: this Wayland session does not report where window {} is, \
             so the pointer could land in another application; no input was sent",
            self.0
        )
    }
}

impl std::error::Error for WindowPositionUnproven {}

/// Check that window `id` is where [`window_geometry`] says before a pointer is
/// aimed with it. A native client can't know its own position: its toolkit
/// reports the output origin, or a guess. The report holds in the nested
/// compositor, which places the window itself, for an XWayland client, whose X
/// server knows, and for a window that covers the only output.
pub fn ensure_window_placed(id: u64) -> anyhow::Result<()> {
    let from_x_server =
        || window_pid(id).is_some_and(|pid| !crate::x11::list_windows(Some(pid)).is_empty());
    let sole_output = || super::connection::sole_output_size().ok().flatten();
    let placed = is_inject_mode()
        || window_geometry(id)
            .is_some_and(|bounds| covers(bounds, sole_output()) || from_x_server());
    anyhow::ensure!(placed, WindowPositionUnproven(id));
    Ok(())
}

/// Whether a window of `bounds` leaves no part of the session's only output to
/// another window.
fn covers((x, y, width, height): Bounds, sole_output: Option<(u32, u32)>) -> bool {
    (x, y) == (0, 0)
        && sole_output.is_some_and(|(output_width, output_height)| {
            output_width > 0 && width >= output_width && height >= output_height
        })
}

/// The single match, `None` when none or several match.
fn only<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Resolve geometry through stable title/app identity when a foreign-toplevel
/// object ID came from an earlier Wayland connection. Protocol object IDs are
/// connection-local, so direct equality is only a fast path.
pub fn window_geometry(window_id: u64) -> Option<Bounds> {
    let identity = identity_for(window_id);
    let mut windows = list_windows_dispatch(None);
    windows.retain(|window| window.width > 0 && window.height > 0);
    let listed = windows.iter().find(|window| window.xid == window_id);
    let window =
        listed.or_else(|| {
            let identity = identity.as_ref()?;
            only(windows.iter().filter(|window| {
                !identity.title.is_empty() && undecorated_native_title(window) == identity.title
            }))
            .or_else(|| {
                only(windows.iter().filter(|window| {
                    !identity.app_id.is_empty() && window.app_name == identity.app_id
                }))
            })
        })?;
    Some((window.x, window.y, window.width, window.height))
}

/// The window of `pid` a recording hook means by `window_id`. An ext toplevel
/// id outlives a connection and names it exactly. A wlr foreign-toplevel id is
/// scoped to one connection and these hooks open a fresh one, so there the
/// target is resolved again by pid.
pub(crate) fn window_for_recording(pid: u32, window_id: Option<u64>) -> Option<WindowInfo> {
    let mut windows = list_windows_dispatch(Some(pid));
    let named = windows
        .iter()
        .position(|window| Some(window.xid) == window_id);
    (!windows.is_empty()).then(|| windows.swap_remove(named.unwrap_or(0)))
}

/// Resolve a window_id to its xdg app_id via the stable identity registry that
/// [`list_windows_dispatch`] populates (falling back to AT-SPI through
/// [`identity_for`]) — the nested cua-compositor injection protocol addresses
/// windows by app_id. Returns `None` when no identity is registered or the
/// resolved app_id is empty, so callers can surface a clear error.
pub fn app_id_for_window(window_id: u64) -> Option<String> {
    identity_for(window_id)
        .map(|identity| identity.app_id)
        .filter(|s| !s.is_empty())
}

/// Resolve the WM_CLASS-equivalent (instance, class) pair for a window. On
/// X11 reads `WM_CLASS`; on Wayland reuses [`app_id_for_window`] and returns
/// `(app_id, app_id)` — the closest analogue, since foreign-toplevel exposes
/// a single app_id and not the X11 instance/class split. Used by terminal
/// emulator detection on `is_terminal_window` so Ghostty / kitty / alacritty
/// are recognised on Wayland too.
pub fn wm_class_dispatch(window_id: u64) -> Option<(String, String)> {
    if is_wayland() {
        let app = app_id_for_window(window_id)?;
        return Some((app.clone(), app));
    }
    crate::x11::wm_class_for_window(window_id)
}

pub(super) fn wayland_atspi_windows(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    reconcile_wayland_atspi_windows(crate::atspi::list_windows(filter_pid))
}

fn wayland_atspi_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    Ok(reconcile_wayland_atspi_windows(
        crate::atspi::list_windows_checked(filter_pid)?,
    ))
}

fn reconcile_wayland_atspi_windows(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    if is_inject_mode() {
        for window in &mut windows {
            if let Some(pid) = window.pid {
                if let Some(geometry) = inject_geometry(pid) {
                    apply_inject_geometry(window, geometry);
                }
            }
        }
    }
    windows
}

/// Fallible window enumeration: native Wayland when available, else X11.
///
/// Propagates real compositor, AT-SPI, and X11 enumeration failures as
/// `Err` instead of collapsing them to an empty list, so security-critical
/// guards (such as [`crate::security_prompt`]) fail closed.
pub fn list_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    if let Some(message) = check_missing_wayland_display() {
        anyhow::bail!("{message}");
    }
    if !is_wayland() {
        return crate::x11::list_windows_checked(filter_pid)
            .context("X11 window enumeration unavailable");
    }
    let full_since = filter_pid.is_none().then(std::time::Instant::now);
    // A toplevel the compositor can also copy keeps that identity.
    let windows = match ext_toplevel::capture_listing() {
        Some(windows) => foreign_windows(windows, filter_pid, Protocol::Ext),
        None => generic_windows(filter_pid)?,
    };
    remember_listed_windows(&windows, full_since);
    Ok(windows)
}

fn check_missing_wayland_display() -> Option<String> {
    use crate::wayland_display::{
        classify_display_env, missing_display_message, MissingDisplayContext, WaylandDisplayState,
    };

    if !crate::desktop::wayland_opted_in() {
        return None;
    }
    let wayland_display = classify_display_env(std::env::var_os("WAYLAND_DISPLAY").as_deref());
    if wayland_display == WaylandDisplayState::Present {
        return None;
    }
    let non_empty = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    missing_display_message(&MissingDisplayContext {
        wayland_opted_in: true,
        wayland_display,
        wayland_socket_set: std::env::var_os("WAYLAND_SOCKET").is_some(),
        injected: non_empty("CUA_INJECT_SOCKET"),
        display_set: non_empty("DISPLAY"),
        session_type: std::env::var("XDG_SESSION_TYPE").ok().as_deref(),
        live_socket: live_wayland_socket().as_deref(),
    })
}

/// A `wayland-N` socket of this user that a compositor is listening on.
fn live_wayland_socket() -> Option<String> {
    let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
    let mut names: Vec<_> = super::wl_sockets(&dir).into_iter().collect();
    names.sort_unstable();
    let live = |name: &String| {
        connect_unix(&std::path::Path::new(&dir).join(name), LIVE_SOCKET_CAP).is_ok()
    };
    names.into_iter().find(live)
}

/// The owning process of window `id`, read without AT-SPI so that a wedged
/// application cannot stall the lookup.
pub(crate) fn window_pid(id: u64) -> Option<u32> {
    if id == 0 {
        return None;
    }
    let pid = if is_wayland() {
        let listed = ids().owner(id);
        listed
            .filter(|&(pid, start)| process_instance_id(pid) == Some(start))
            .map(|(pid, _)| pid)
            .or_else(|| crate::x11::window_pid(id))
    } else {
        crate::x11::window_pid(id).or_else(|| {
            crate::x11::list_windows(None)
                .into_iter()
                .find(|window| window.xid == id)
                .and_then(|window| window.pid)
        })
    };
    pid.filter(|&pid| pid != 0)
}

/// The process that receives desktop keys, when the session can say. No
/// Wayland protocol reports it.
pub(crate) fn focused_pid() -> Option<u32> {
    if is_wayland() {
        return None;
    }
    crate::x11::active_window().and_then(window_pid)
}

/// The protocol a window list came from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    Wlr,
    Ext,
}

/// A native list may have no pid metadata. Read AT-SPI at most once for
/// both the title join and the fallback when that join cannot resolve it.
pub(super) fn foreign_windows(
    mut ws: Vec<WindowInfo>,
    pid: Option<u32>,
    source: Protocol,
) -> Vec<WindowInfo> {
    session().foreign_toplevel = true;
    let mut accessible = None;
    if !ws.is_empty() {
        if source == Protocol::Wlr {
            let atspi = wayland_atspi_windows(pid);
            let injected = is_inject_mode();
            ws = enrich_native_windows(ws, &atspi, injected);
            if !injected
                && ws
                    .iter()
                    .any(|w| w.pid.is_none() && !w.app_name.trim().is_empty())
            {
                ext_toplevel::correlate_unmatched_wlr_windows(
                    &mut ws,
                    pid.is_none().then_some(atspi.as_slice()),
                );
            }
            accessible = Some(atspi);
        }
        let Some(pid) = pid else { return ws };
        if let Some(matches) = native_windows_for_pid(ws, pid) {
            return matches;
        }
    }
    let atspi = accessible.unwrap_or_else(|| wayland_atspi_windows(pid));
    if atspi.is_empty() {
        crate::x11::list_windows(pid)
    } else {
        atspi
    }
}

pub(super) fn fallback_windows(
    filter_pid: Option<u32>,
    native_error: anyhow::Error,
) -> anyhow::Result<Vec<WindowInfo>> {
    tracing::debug!(
        "native Wayland protocols unavailable ({native_error}); trying AT-SPI registry"
    );
    let atspi_ws = wayland_atspi_windows_checked(filter_pid).map_err(|atspi_error| {
        anyhow::anyhow!("{native_error}; AT-SPI window enumeration failed ({atspi_error:#})")
    })?;
    // On hybrid Wayland sessions without either foreign-toplevel
    // protocol (e.g. GNOME), combine
    // XWayland clients (real XID + geometry) with native AT-SPI
    // frames whose pid X11 did not expose (#1978).
    //
    // Caveats for the merged AT-SPI entries: they carry a synthetic
    // (non-X11) xid and zero geometry (x/y/w/h = 0), like the
    // wlroots AT-SPI fallback — so `bring_to_front` /
    // `screenshot_window` / pixel translation against them error
    // cleanly rather than acting. Dedup is per-pid, so the rare app
    // owning both an XWayland window and a separate native-Wayland
    // toplevel lists only the XWayland one.
    let mut ws = if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
        crate::x11::list_windows_checked(filter_pid)
            .context("XWayland window enumeration unavailable")?
    } else {
        Vec::new()
    };
    let seen: HashSet<u32> = ws.iter().filter_map(|w| w.pid).collect();
    let already_covered = filter_pid.is_some_and(|p| seen.contains(&p));
    if !already_covered {
        merge_atspi_windows(&mut ws, &seen, atspi_ws);
    }
    Ok(ws)
}

/// Window-enumeration dispatcher: native Wayland when available, else X11.
pub fn list_windows_dispatch(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    match list_windows_checked(filter_pid) {
        Ok(windows) => windows,
        Err(error) => {
            tracing::warn!("window enumeration unavailable: {error:#}");
            Vec::new()
        }
    }
}

fn merge_atspi_windows(
    windows: &mut Vec<WindowInfo>,
    x11_pids: &std::collections::HashSet<u32>,
    atspi_windows: Vec<WindowInfo>,
) {
    for window in atspi_windows {
        // XWayland apps appear in both lists; keep the X11 entry (real XID +
        // geometry) and retain every native frame whose pid X11 did not expose.
        if window.pid.is_none_or(|pid| !x11_pids.contains(&pid)) {
            windows.push(window);
        }
    }
}

pub(super) fn enrich_native_windows(
    mut native: Vec<WindowInfo>,
    atspi: &[WindowInfo],
    adopt_atspi_ids: bool,
) -> Vec<WindowInfo> {
    let mut claimed = std::collections::HashSet::new();
    for window in &mut native {
        if window.pid.is_some() {
            continue;
        }
        let native_title = undecorated_native_title(window);
        let title_match = atspi.iter().enumerate().find_map(|(index, candidate)| {
            (!claimed.contains(&index)
                && !native_title.is_empty()
                && candidate.title == native_title)
                .then_some(index)
        });
        let app_match = title_match.or_else(|| {
            let matches = atspi
                .iter()
                .enumerate()
                .filter(|(index, candidate)| {
                    !claimed.contains(index)
                        && !window.app_name.is_empty()
                        && candidate.app_name == window.app_name
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            (matches.len() == 1).then(|| matches[0])
        });
        let Some(index) = app_match else { continue };
        claimed.insert(index);
        let candidate = &atspi[index];
        window.pid = candidate.pid;
        if adopt_atspi_ids {
            window.xid = candidate.xid;
            ids().name(
                window.xid,
                undecorated_native_title(window),
                &window.app_name,
            );
        }
        if window.width == 0 || window.height == 0 {
            window.x = candidate.x;
            window.y = candidate.y;
            window.width = candidate.width;
            window.height = candidate.height;
        }
        if adopt_atspi_ids {
            if let Some(pid) = candidate.pid {
                if let Some(geometry) = inject_geometry(pid) {
                    apply_inject_geometry(window, geometry);
                }
            }
        }
        window.is_on_screen = candidate.is_on_screen;
    }
    native
}

pub(super) fn undecorated_native_title(window: &WindowInfo) -> &str {
    if window.app_name.is_empty() {
        return &window.title;
    }
    let suffix = format!(" [{}]", window.app_name);
    window.title.strip_suffix(&suffix).unwrap_or(&window.title)
}

/// Return native records only when they contain a real match for a pid-scoped
/// request. Ext records whose AT-SPI merge left pid unknown must not suppress
/// the later AT-SPI and X11 fallback providers.
fn native_windows_for_pid(windows: Vec<WindowInfo>, pid: u32) -> Option<Vec<WindowInfo>> {
    let matching: Vec<_> = windows
        .into_iter()
        .filter(|window| window.pid == Some(pid))
        .collect();
    (!matching.is_empty()).then_some(matching)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::wayland) fn window(xid: u64, pid: Option<u32>, title: &str) -> WindowInfo {
        WindowInfo {
            xid,
            pid,
            app_name: String::new(),
            title: title.to_owned(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        }
    }

    #[test]
    fn only_a_window_over_the_whole_output_proves_its_own_position() {
        let output = Some((1280, 720));
        assert!(covers((0, 0, 1280, 720), output));
        // Every tile of a tiling compositor reports the output origin.
        assert!(!covers((0, 0, 640, 720), output));
        assert!(!covers((0, 0, 1280, 700), output));
        // With several outputs it could cover any of them.
        assert!(!covers((0, 0, 1280, 720), None));
        assert!(!covers((0, 0, 1280, 720), Some((0, 0))));
    }

    #[test]
    fn atspi_merge_keeps_x11_geometry_owner_and_native_only_frames() {
        let mut windows = vec![window(10, Some(100), "XWayland")];
        let x11_pids = std::collections::HashSet::from([100]);
        merge_atspi_windows(
            &mut windows,
            &x11_pids,
            vec![
                window(100 << 16, Some(100), "XWayland duplicate"),
                window(200 << 16, Some(200), "Native Wayland"),
                window(1, None, "Unknown native frame"),
            ],
        );
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].xid, 10);
        assert_eq!(windows[1].pid, Some(200));
        assert_eq!(windows[2].pid, None);
    }

    #[test]
    fn native_enrichment_matches_plain_atspi_title() {
        let mut native = window(42, None, "CUA Fixture [cua-fixture]");
        native.app_name = "cua-fixture".into();
        let mut accessible = window(123 << 16, Some(123), "CUA Fixture");
        accessible.x = 20;
        accessible.y = 30;
        accessible.width = 800;
        accessible.height = 600;

        let enriched = enrich_native_windows(vec![native], &[accessible], false);

        assert_eq!(enriched[0].xid, 42);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!((enriched[0].x, enriched[0].y), (20, 30));
        assert_eq!((enriched[0].width, enriched[0].height), (800, 600));
    }

    #[test]
    fn unmatched_ext_windows_do_not_satisfy_pid_filter() {
        let windows = vec![window(0xF000_0000, None, "Protocol-only")];
        assert!(native_windows_for_pid(windows, 4242).is_none());
    }

    #[test]
    fn native_title_match_recovers_pid_without_replacing_native_id() {
        let native = vec![window(77, None, "CuaTestHarness")];
        let mut accessible = window(123 << 16, Some(123), "CuaTestHarness");
        accessible.x = 20;
        accessible.y = 30;
        accessible.width = 800;
        accessible.height = 600;
        let enriched = enrich_native_windows(native, &[accessible], false);
        assert_eq!(enriched[0].xid, 77);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!(
            (
                enriched[0].x,
                enriched[0].y,
                enriched[0].width,
                enriched[0].height
            ),
            (20, 30, 800, 600)
        );
    }

    #[test]
    fn nested_enrichment_adopts_stable_atspi_id() {
        let native = vec![window(77, None, "CuaTestHarness")];
        let accessible = window(123 << 16, Some(123), "CuaTestHarness");
        let enriched = enrich_native_windows(native, &[accessible], true);
        assert_eq!(enriched[0].xid, 123 << 16);
        assert_eq!(enriched[0].pid, Some(123));
        assert_eq!(
            identity_for(enriched[0].xid).unwrap().title,
            "CuaTestHarness"
        );
    }
}
