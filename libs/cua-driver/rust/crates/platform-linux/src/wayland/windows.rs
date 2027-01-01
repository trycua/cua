// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window handle resolves to: its process, geometry, class and output
//! position.

use super::compositor::{ask, owner, owner_route, Bounds, Listing};
use super::compositor_peer::session;
use super::cua_compositor::{apply_inject_geometry, inject_geometry, is_inject_mode};
use super::gate::AimedPoint;
use super::identity::{
    atspi_identity, identity_for, remember_listed_windows, windows as ids, ToplevelIdentity,
};
use super::{compositor_peer, ext_toplevel, hyprland, is_wayland, kwin, sway_ipc, window_tree};
use crate::foreign_toplevel_pid::{
    match_atspi_exact, AtspiCandidate, ToplevelInput, ToplevelMatch,
};
use crate::routes::{Backend, Outcome, LISTING_ROUTES, WINDOW_PID_ROUTES};
use crate::wlr_foreign_toplevel::LiveToplevel;
use crate::x11::WindowInfo;
use anyhow::Context as _;
use std::collections::HashSet;

/// Translate window-local screenshot coordinates into compositor output
/// coordinates when the active compositor exposes the target geometry. A
/// compositor that aims itself refuses a window without a place, and its point
/// carries the rectangle used, so the pointer gate refuses if the window moved
/// before the input is sent.
pub fn window_local_to_output(window_id: u64, x: i32, y: i32) -> anyhow::Result<AimedPoint> {
    aim_window(window_id, x, y, false).map(|(point, _)| point)
}

pub(crate) fn window_local_to_output_with_frame(
    window_id: u64,
    x: i32,
    y: i32,
) -> anyhow::Result<(AimedPoint, Option<(i32, i32)>)> {
    aim_window(window_id, x, y, true)
}

fn aim_window(
    window_id: u64,
    x: i32,
    y: i32,
    report: bool,
) -> anyhow::Result<(AimedPoint, Option<(i32, i32)>)> {
    let aimed = owner().map_or(Outcome::NotApplicable, |owner| {
        owner.aim(window_id, Some((x, y)))
    });
    match aimed {
        Outcome::Done(points) => return Ok(points),
        Outcome::Refused(error) => return Err(error),
        Outcome::NotApplicable => {}
    }
    let ((left, top), origin) = match owner_window_with_origin(window_id)? {
        Some(origins) => origins,
        None => {
            let (left, top, ..) = window_geometry(window_id).unwrap_or_default();
            let origin = if report {
                super::layout::desktop_frame_origin()
                    .ok()
                    .map(Option::unwrap_or_default)
            } else {
                None
            };
            ((left, top), origin)
        }
    };
    let (x, y) = (left.saturating_add(x), top.saturating_add(y));
    let frame = origin.map(|(ox, oy)| (x.saturating_sub(ox), y.saturating_sub(oy)));
    Ok(((x, y).into(), frame))
}

type WindowOrigins = ((i32, i32), Option<(i32, i32)>);

pub(crate) fn owner_window_with_origin(id: u64) -> anyhow::Result<Option<WindowOrigins>> {
    let Some((backend, owner)) = owner_route() else {
        return Ok(None);
    };
    let listing = match owner.list_windows(None) {
        Outcome::Done(listing) => listing,
        Outcome::Refused(error) => anyhow::bail!(
            "foreground_unavailable: could not read geometry for window {id}: {error:#}"
        ),
        Outcome::NotApplicable => return Ok(None),
    };
    let window = owner_window(backend, &listing.windows, id).with_context(|| {
        format!("foreground_unavailable: window {id} has no on-screen geometry")
    })?;
    Ok(Some((
        (window.x, window.y),
        listing.origin.and_then(Result::ok),
    )))
}

fn owner_window(backend: Backend, windows: &[WindowInfo], id: u64) -> Option<&WindowInfo> {
    if let Some(window) = windows.iter().find(|window| window.xid == id) {
        return (window.width > 0 && window.height > 0).then_some(window);
    }
    if backend != Backend::Umbriel {
        return None;
    }
    let cached = ids().label(id);
    let identity = cached.or_else(|| atspi_identity(id))?;
    by_identity(windows, &identity)
}

fn by_identity<'a>(
    windows: &'a [WindowInfo],
    identity: &ToplevelIdentity,
) -> Option<&'a WindowInfo> {
    identity.find(
        windows.iter().filter(|w| w.width > 0 && w.height > 0),
        |w| (undecorated_native_title(w), &w.app_name),
        true,
    )
}

/// Resolve geometry through stable title/app identity when a foreign-toplevel
/// object ID came from an earlier Wayland connection. Protocol object IDs are
/// connection-local, so direct equality is only a fast path.
pub fn window_geometry(window_id: u64) -> Option<Bounds> {
    if let Some(Outcome::Done(bounds)) = owner().map(|owner| owner.window_bounds(window_id)) {
        return bounds;
    }
    if let Some(window) = window_tree::by_id(window_id) {
        return Some(window.bounds());
    }

    let identity = identity_for(window_id);
    if let Some(identity) = identity.as_ref() {
        let windows = sway_ipc::list_windows().unwrap_or_default();
        let window = identity.find(windows.iter(), |w| (&w.title, &w.app_id), true);
        if let Some(window) = window {
            return Some(window.bounds());
        }
    }

    let windows = list_windows_dispatch(None);
    let listed = windows
        .iter()
        .find(|w| w.xid == window_id && w.width > 0 && w.height > 0);
    let window = listed.or_else(|| by_identity(&windows, identity.as_ref()?))?;
    Some((window.x, window.y, window.width, window.height))
}

/// The window of `pid` a recording hook means by `window_id`. Compositor ids
/// that outlive a connection name it exactly. A foreign-toplevel id is scoped
/// to one connection and these hooks open a fresh one, so elsewhere the target
/// is resolved again by pid.
pub(crate) fn window_for_recording(pid: u32, window_id: Option<u64>) -> Option<WindowInfo> {
    let mut windows = list_windows_dispatch(Some(pid));
    if matches!(owner_route(), Some((Backend::Niri | Backend::Hyprland, _))) {
        return match window_id {
            Some(id) => windows.into_iter().find(|window| window.xid == id),
            None if windows.len() == 1 => windows.pop(),
            None => None,
        };
    }
    if let Some(window) = window_id.and_then(|id| kwin::window_for_recording(&windows, id)) {
        return Some(window.clone());
    }
    windows.into_iter().next()
}

/// Resolve a window_id to its xdg app_id via the stable identity registry that
/// [`list_windows`] populates (falling back to sway IPC / AT-SPI through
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
    // Toolkits can retain their default placement after the compositor moved them.
    if !windows.is_empty() {
        if let Some(tree) = window_tree::snapshot() {
            for window in &mut windows {
                window_tree::reconcile(&tree, window);
            }
        }
    }
    if is_inject_mode() {
        for window in &mut windows {
            if let Some(geometry) = window.pid.and_then(inject_geometry) {
                apply_inject_geometry(window, geometry);
            }
        }
    }
    windows
}

/// Compositor geometry is in logical coordinates. Unknown placements
/// have an empty rectangle, never a guessed origin or stacking order.
pub(super) fn window_info(
    xid: u64,
    pid: Option<u32>,
    app_name: String,
    title: String,
    is_on_screen: bool,
    (x, y, width, height): (i32, i32, u32, u32),
) -> WindowInfo {
    WindowInfo {
        xid,
        pid,
        app_name,
        title,
        is_on_screen,
        z_index: None,
        x,
        y,
        width,
        height,
    }
}

pub(super) fn apply_pid_filter(
    mut windows: Vec<WindowInfo>,
    filter_pid: Option<u32>,
) -> Vec<WindowInfo> {
    if let Some(pid) = filter_pid {
        windows.retain(|window| window.pid == Some(pid));
    }
    windows
}

/// Fallible window enumeration: native Wayland when available, else X11.
///
/// Propagates real compositor, helper, AT-SPI, and X11 enumeration failures as
/// `Err` instead of collapsing them to an empty list, so security-critical
/// guards (such as [`crate::security_prompt`]) fail closed.
pub fn list_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    list_windows_checked_with_frame(filter_pid).map(|listing| listing.windows)
}

fn check_missing_wayland_display() -> Option<String> {
    use crate::wayland_display::{
        classify_display_env, expects_native_wayland, missing_display_message, IpcCompositor,
        IpcSocketState, MissingDisplayContext, WaylandDisplayState,
    };
    use std::path::Path;

    let non_empty = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let wayland_choice = crate::desktop::wayland_choice();
    let display_set = non_empty("DISPLAY").is_some();
    if !expects_native_wayland(wayland_choice, display_set) {
        return None;
    }
    let wayland_display = std::env::var_os("WAYLAND_DISPLAY");
    let display_state = classify_display_env(wayland_display.as_deref());
    if display_state == WaylandDisplayState::Present {
        return None;
    }
    let injected = std::env::var("CUA_INJECT_SOCKET")
        .ok()
        .is_some_and(|value| !value.is_empty());
    if injected {
        return None;
    }
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    if session_type
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("x11"))
    {
        return None;
    }
    let probe_env_socket =
        |name| non_empty(name).map(|value| compositor_peer::probe_ipc_socket(Path::new(&value)));
    let hyprland_state = non_empty("HYPRLAND_INSTANCE_SIGNATURE").map(|_| {
        hyprland::ipc_path().map_or(IpcSocketState::Inconclusive, |path| {
            compositor_peer::probe_ipc_socket(&path)
        })
    });
    let current_desktop = std::env::var("XDG_CURRENT_DESKTOP").ok();
    let session_desktop = std::env::var("XDG_SESSION_DESKTOP").ok();
    let desktop_session = std::env::var("DESKTOP_SESSION").ok();
    let ctx = MissingDisplayContext {
        wayland_choice,
        wayland_display: display_state,
        wayland_socket_set: std::env::var_os("WAYLAND_SOCKET").is_some(),
        injected: false,
        display_set,
        session_type: session_type.as_deref(),
        desktop_vars: [
            current_desktop.as_deref(),
            session_desktop.as_deref(),
            desktop_session.as_deref(),
        ],
        ipc_sockets: [
            (IpcCompositor::Niri, probe_env_socket("NIRI_SOCKET")),
            (IpcCompositor::Hyprland, hyprland_state),
            (IpcCompositor::Sway, probe_env_socket("SWAYSOCK")),
            (IpcCompositor::Umbriel, probe_env_socket("UMBRIEL_SOCKET")),
        ],
    };
    missing_display_message(&ctx)
}

/// Like [`list_windows_checked`], retaining the enumeration note and the
/// desktop origin observed alongside the windows.
pub(crate) fn list_windows_checked_with_frame(filter_pid: Option<u32>) -> anyhow::Result<Listing> {
    if let Some(message) = check_missing_wayland_display() {
        anyhow::bail!("{message}");
    }
    if !is_wayland() {
        return crate::x11::list_windows_checked(filter_pid)
            .map(|windows| Listing::plain(windows, None))
            .context("X11 window enumeration unavailable");
    }
    let full_since = filter_pid.is_none().then(std::time::Instant::now);
    let result = ask(&LISTING_ROUTES, |compositor| {
        compositor.list_windows(filter_pid)
    })
    .unwrap_or_refuse(|| {
        anyhow::anyhow!("no Linux window enumeration route applies to this desktop")
    })?;
    remember_listed_windows(&result.windows, full_since);
    Ok(result)
}

/// The owning process of window `id`, read without AT-SPI so that a wedged
/// application cannot stall the lookup.
pub(crate) fn window_pid(id: u64) -> Option<u32> {
    if id == 0 {
        return None;
    }
    let pid = if is_wayland() {
        match ask(&WINDOW_PID_ROUTES, |compositor| compositor.window_pid(id)) {
            Outcome::Done(pid) => pid,
            _ => crate::x11::window_pid(id),
        }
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

/// The process that receives desktop keys, when the session can say.
pub(crate) fn focused_pid() -> Option<u32> {
    if !is_wayland() {
        return crate::x11::active_window().and_then(window_pid);
    }
    match ask(&WINDOW_PID_ROUTES, |compositor| compositor.focused_pid()) {
        Outcome::Done(pid) => pid,
        _ => None,
    }
}

/// A native list may have no pid metadata. Read AT-SPI at most once for
/// both the title join and the fallback when that join cannot resolve it.
pub(super) fn foreign_windows(
    mut ws: Vec<WindowInfo>,
    pid: Option<u32>,
    source: Backend,
) -> Vec<WindowInfo> {
    session().foreign_toplevel = true;
    let mut accessible = None;
    if !ws.is_empty() {
        if source != Backend::Ext {
            let atspi = wayland_atspi_windows(pid);
            let injected = is_inject_mode();
            ws = enrich_native_windows(ws, &atspi, injected);
            if source == Backend::Wlr
                && !injected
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
    // protocol (e.g. GNOME without the helper extension), combine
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
    let mut unowned: Vec<_> = native.iter_mut().filter(|w| w.pid.is_none()).collect();
    let toplevels: Vec<_> = unowned.iter().map(|w| native_toplevel(w)).collect();
    let found = match_atspi_exact(&toplevels, &atspi_candidates(atspi), false).matched;
    for (window, found) in unowned.iter_mut().zip(found) {
        let Some(ToplevelMatch::Atspi(index)) = found else {
            continue;
        };
        let candidate = &atspi[index];
        adopt_accessible(window, candidate);
        if adopt_atspi_ids {
            window.xid = candidate.xid;
            ids().name(
                window.xid,
                undecorated_native_title(window),
                &window.app_name,
            );
            if let Some(geometry) = candidate.pid.and_then(inject_geometry) {
                apply_inject_geometry(window, geometry);
            }
        }
    }
    native
}

/// Give `window` the process and visibility of the accessible window it was
/// matched to, and its place when the compositor reported none.
pub(super) fn adopt_accessible(window: &mut WindowInfo, accessible: &WindowInfo) {
    window.pid = accessible.pid;
    window.is_on_screen = accessible.is_on_screen;
    if window.width == 0 || window.height == 0 {
        window.x = accessible.x;
        window.y = accessible.y;
        window.width = accessible.width;
        window.height = accessible.height;
    }
}

pub(super) fn atspi_candidates(windows: &[WindowInfo]) -> Vec<AtspiCandidate<'_>> {
    windows
        .iter()
        .map(|window| AtspiCandidate {
            pid: window.pid,
            app_name: &window.app_name,
            title: &window.title,
            exe_name: None,
        })
        .collect()
}

/// A listed window as the toplevel its compositor named.
pub(super) fn native_toplevel(window: &WindowInfo) -> ToplevelInput<'_> {
    ToplevelInput {
        app_id: &window.app_name,
        title: undecorated_native_title(window),
    }
}

/// The app id folded into the title, so a caller can match on either.
pub(super) fn decorated_native_title(toplevel: &LiveToplevel) -> String {
    if toplevel.app_id.is_empty() {
        return toplevel.title.clone();
    }
    format!("{} [{}]", toplevel.title, toplevel.app_id)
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
    Some(apply_pid_filter(windows, Some(pid))).filter(|matching| !matching.is_empty())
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
    fn only_umbriel_matches_a_foreign_handle_to_a_unique_sized_window() {
        if std::env::var_os("CUA_TEST_CHILD").is_none() {
            let runtime = tempfile::tempdir().unwrap();
            let test = "wayland::windows::tests::only_umbriel_matches_a_foreign_handle_to_a_unique_sized_window";
            crate::test_env::assert_passes(&mut crate::test_env::child(test, runtime.path()));
            return;
        }
        let foreign = 0xdecaf;
        ids().name(foreign, "Editor", "app");
        let placed = |id, title: &str| {
            window_info(
                id,
                None,
                "app".into(),
                title.into(),
                true,
                (10, 20, 300, 200),
            )
        };
        let mut windows = [
            placed(7, "Editor [app]"),
            placed(8, "Editor"),
            placed(9, "Other"),
        ];
        windows[1].width = 0;
        let lookup = |backend, windows: &[WindowInfo]| {
            owner_window(backend, windows, foreign).map(|w| w.xid)
        };
        assert_eq!(lookup(Backend::Umbriel, &windows), Some(7));
        assert_eq!(lookup(Backend::Hyprland, &windows), None);
        assert!(owner_window(Backend::Umbriel, &windows, 8).is_none());
        windows[2].title = "Editor".into();
        assert_eq!(lookup(Backend::Umbriel, &windows), None);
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
    fn pid_filter_excludes_other_process_windows() {
        let filtered = apply_pid_filter(
            vec![
                window(10, Some(100), "wanted"),
                window(20, Some(200), "other"),
                window(30, None, "unknown"),
            ],
            Some(100),
        );
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].pid, Some(100));
        assert_eq!(filtered[0].xid, 10);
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
