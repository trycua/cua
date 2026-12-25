// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window handle resolves to: its process, geometry, class and output
//! position.

use super::compositor_peer::session;
use super::connection::ProtocolUnsupported;
use super::cua_compositor::{apply_inject_geometry, inject_geometry, is_inject_mode};
use super::foreign_toplevel::list_windows_with_sway;
use super::identity::identity_for;
use super::identity::remember_listed_windows;
use super::identity::windows as ids;
use super::niri::AimedPoint;
use super::{
    compositor_peer, ext_toplevel, hyprland, is_wayland, kwin_access, kwin_capture, kwin_helper,
    niri, shell_helper, sway_ipc, umbriel_ipc, window_tree,
};
use crate::routes::{Backend, Outcome};
use crate::x11::WindowInfo;
use std::collections::HashSet;

/// Translate window-local screenshot coordinates into compositor output
/// coordinates when the active compositor exposes the target geometry.
/// On niri a window without a reported place (a tiled one) refuses: passing
/// `(x, y)` through would aim window-local coordinates at the layout origin.
/// On niri the point carries the rectangle used, so the pointer gate refuses
/// if the window moved before the input is sent.
pub fn window_local_to_output(window_id: u64, x: i32, y: i32) -> anyhow::Result<AimedPoint> {
    if niri::is_session() {
        return niri::aim(window_id, x, y);
    }
    Ok(window_geometry(window_id)
        .map(|(window_x, window_y, _, _)| (window_x.saturating_add(x), window_y.saturating_add(y)))
        .unwrap_or((x, y))
        .into())
}

/// Resolve geometry through stable title/app identity when a foreign-toplevel
/// object ID came from an earlier Wayland connection. Protocol object IDs are
/// connection-local, so direct equality is only a fast path.
pub fn window_geometry(window_id: u64) -> Option<(i32, i32, u32, u32)> {
    if is_wayland() && hyprland::is_session() {
        // Do not fall back to title, app-id, X11, or another compositor when
        // an explicit native Hyprland address is missing.
        return hyprland::window_for_address(window_id).map(|w| (w.x, w.y, w.width, w.height));
    }
    if niri::is_session() {
        // Only a placed floating niri window has geometry. A tiled one has
        // none, and no title or app-id match may supply it.
        let placed = niri::window_for_id(window_id).ok()?.placement.ok()?;
        return Some((
            placed.rect.x,
            placed.rect.y,
            placed.rect.width,
            placed.rect.height,
        ));
    }
    if let Some(window) = window_tree::by_id(window_id) {
        return Some((window.x, window.y, window.width, window.height));
    }

    let identity = identity_for(window_id);
    if let Some(identity) = identity.as_ref() {
        if let Some(windows) = sway_ipc::list_windows() {
            let title_matches = windows
                .iter()
                .filter(|window| !identity.title.is_empty() && window.title == identity.title)
                .collect::<Vec<_>>();
            if title_matches.len() == 1 {
                let window = title_matches[0];
                return Some((window.x, window.y, window.width, window.height));
            }
            let app_matches = windows
                .iter()
                .filter(|window| !identity.app_id.is_empty() && window.app_id == identity.app_id)
                .collect::<Vec<_>>();
            if app_matches.len() == 1 {
                let window = app_matches[0];
                return Some((window.x, window.y, window.width, window.height));
            }
        }
    }

    let windows = list_windows_dispatch(None);
    if let Some(window) = windows
        .iter()
        .find(|window| window.xid == window_id && window.width > 0 && window.height > 0)
    {
        return Some((window.x, window.y, window.width, window.height));
    }
    let identity = identity?;
    let title_matches = windows
        .iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && !identity.title.is_empty()
                && undecorated_native_title(window) == identity.title
        })
        .collect::<Vec<_>>();
    if title_matches.len() == 1 {
        let window = title_matches[0];
        return Some((window.x, window.y, window.width, window.height));
    }
    let app_matches = windows
        .iter()
        .filter(|window| {
            window.width > 0
                && window.height > 0
                && !identity.app_id.is_empty()
                && window.app_name == identity.app_id
        })
        .collect::<Vec<_>>();
    (app_matches.len() == 1).then(|| {
        let window = app_matches[0];
        (window.x, window.y, window.width, window.height)
    })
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
            if let Some(pid) = window.pid {
                if let Some(geometry) = inject_geometry(pid) {
                    apply_inject_geometry(window, geometry);
                }
            }
        }
    }
    windows
}

/// Compositor geometry is in logical coordinates. Unknown placements
/// have an empty rectangle, never a guessed origin or stacking order.
fn window_info(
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

/// Windows listed through ext-foreign-toplevel-list when the compositor can
/// also copy each one by its handle. Callers handle Sway (which keeps its
/// IPC-attested container ids) first, and the cua compositor / Umbriel keep
/// their own targets, so none of those switch.
pub(super) fn ext_capture_listing() -> Option<Vec<WindowInfo>> {
    if is_inject_mode() || umbriel_ipc::is_session() {
        return None;
    }
    let windows = match ext_toplevel::list_capturable_windows() {
        Ok(windows) => windows?,
        Err(error) => {
            tracing::debug!("ext toplevel capture listing unavailable: {error:#}");
            return None;
        }
    };
    // wlroots activation still resolves a window by title and app_id.
    for window in &windows {
        ids().name(window.xid, &window.title, &window.app_name);
    }
    (!windows.is_empty()).then_some(windows)
}

fn apply_pid_filter(mut windows: Vec<WindowInfo>, filter_pid: Option<u32>) -> Vec<WindowInfo> {
    if let Some(pid) = filter_pid {
        windows.retain(|window| window.pid == Some(pid));
    }
    windows
}

type Listing = (Vec<WindowInfo>, Option<String>);

/// Fallible window enumeration: native Wayland when available, else X11.
///
/// Propagates real compositor, helper, AT-SPI, and X11 enumeration failures as
/// `Err` instead of collapsing them to an empty list, so security-critical
/// guards (such as [`crate::security_prompt`]) fail closed.
pub fn list_windows_checked(filter_pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    list_windows_checked_with_note(filter_pid).map(|(windows, _)| windows)
}

fn check_missing_wayland_display() -> Option<String> {
    use crate::wayland_display::{
        classify_display_env, missing_display_message, IpcSocketState, MissingDisplayContext,
        WaylandCompositor, WaylandDisplayState,
    };
    use std::path::Path;

    if !crate::desktop::wayland_opted_in() {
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
    let non_empty = |name| std::env::var_os(name).filter(|value| !value.is_empty());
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
        wayland_opted_in: true,
        wayland_display: display_state,
        wayland_socket_set: std::env::var_os("WAYLAND_SOCKET").is_some(),
        injected: false,
        display_set: non_empty("DISPLAY").is_some(),
        session_type: session_type.as_deref(),
        desktop_vars: [
            current_desktop.as_deref(),
            session_desktop.as_deref(),
            desktop_session.as_deref(),
        ],
        ipc_sockets: [
            (WaylandCompositor::Niri, probe_env_socket("NIRI_SOCKET")),
            (WaylandCompositor::Hyprland, hyprland_state),
            (WaylandCompositor::Sway, probe_env_socket("SWAYSOCK")),
            (
                WaylandCompositor::Umbriel,
                probe_env_socket("UMBRIEL_SOCKET"),
            ),
        ],
    };
    missing_display_message(&ctx)
}

/// Like [`list_windows_checked`], also returning an optional plain-text note
/// (for example when native KWin enumeration falls back to the read-only KWin
/// helper because of a desktop-entry mismatch).
pub(crate) fn list_windows_checked_with_note(
    filter_pid: Option<u32>,
) -> anyhow::Result<(Vec<WindowInfo>, Option<String>)> {
    use Backend::*;
    if let Some(message) = check_missing_wayland_display() {
        anyhow::bail!("{message}");
    }
    let native = is_wayland();
    // Dedicated IPC owns the ID namespace once recognized. In particular,
    // a nested niri can inherit a Hyprland environment, and Sway IDs must
    // take precedence over connection-local foreign toplevel handles.
    let adapters: &[Backend] = if native {
        &[Niri, Hyprland, Umbriel, Gnome, KWin, Sway, Ext, Wlr]
    } else {
        &[X11]
    };
    let full_since = filter_pid.is_none().then(std::time::Instant::now);
    let result = crate::routes::first_route("window enumeration", adapters, |adapter| {
        Outcome::optional(adapter.windows(filter_pid))
    })?;
    if native {
        remember_listed_windows(&result.0, full_since);
    }
    Ok(result)
}

impl Backend {
    fn windows(self, pid: Option<u32>) -> anyhow::Result<Option<Listing>> {
        use anyhow::Context as _;
        let (windows, note) = match self {
            Self::Niri if niri::is_session() => {
                let ws = niri::list_windows().context("niri window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            let bounds = w
                                .placement
                                .map(|p| (p.rect.x, p.rect.y, p.rect.width, p.rect.height))
                                .unwrap_or_default();
                            window_info(w.id, w.pid, w.app_id, w.title, w.on_screen, bounds)
                        })
                        .collect(),
                    None,
                )
            }
            Self::Hyprland if hyprland::is_session() => {
                let ws =
                    hyprland::list_windows().context("Hyprland window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            window_info(
                                w.address,
                                Some(w.pid),
                                w.app_id,
                                w.title,
                                w.visible,
                                (w.x, w.y, w.width, w.height),
                            )
                        })
                        .collect(),
                    None,
                )
            }
            Self::Umbriel if umbriel_ipc::is_session() => {
                let ws = umbriel_ipc::list_windows_result()
                    .context("Umbriel window enumeration unavailable")?;
                (
                    ws.into_iter()
                        .map(|w| {
                            window_info(
                                w.id,
                                Some(w.pid),
                                w.app_id,
                                w.title,
                                w.visible,
                                (w.x, w.y, w.width, w.height),
                            )
                        })
                        .collect(),
                    None,
                )
            }
            Self::Gnome => return Ok(shell_helper::list_windows_checked(pid)?.map(|ws| (ws, None))),
            Self::KWin => match kwin_windows()? {
                Some(listing) => listing,
                None => return Ok(None),
            },
            Self::Sway => {
                let Some(sway) = sway_ipc::list_windows_checked()
                    .context("Sway IPC window enumeration unavailable")?
                else {
                    return Ok(None);
                };
                let ws = list_windows_with_sway(Some(&sway))
                    .context("Sway/wlroots window enumeration unavailable")?;
                return Ok(Some((foreign_windows(ws, pid, Self::Sway), None)));
            }
            Self::Ext => {
                return Ok(
                    ext_capture_listing().map(|ws| (foreign_windows(ws, pid, Backend::Ext), None))
                )
            }
            Self::Wlr => return Ok(Some((generic_windows(pid)?, None))),
            Self::X11 => {
                return Ok(Some((
                    crate::x11::list_windows_checked(pid)
                        .context("X11 window enumeration unavailable")?,
                    None,
                )))
            }
            _ => return Ok(None),
        };
        Ok(Some((apply_pid_filter(windows, pid), note)))
    }
}

fn kwin_windows() -> anyhow::Result<Option<Listing>> {
    let failure = if kwin_capture::may_be_session() && kwin_access::allowed() {
        match kwin_capture::list_windows() {
            Ok(ws) => {
                kwin_capture::mark_session_recognized();
                return Ok(Some((ws, None)));
            }
            Err(error) => Some(error),
        }
    } else {
        None
    };
    let hint = |error: &anyhow::Error| {
        kwin_capture::is_protocol_unavailable(error)
            .then(kwin_access::enumeration_fallback_hint)
            .flatten()
    };
    if let Some(ws) = kwin_helper::list_window_infos_checked()? {
        kwin_capture::mark_session_recognized();
        let note = failure.and_then(|error| {
            let hint = hint(&error);
            tracing::warn!("KWin window enumeration unavailable ({error:#}); fell back to the read-only KWin helper. {}", hint.as_deref().unwrap_or_default());
            hint.map(|hint| crate::kwin_registration::helper_fallback_note(&hint))
        });
        return Ok(Some((ws, note)));
    }
    if let Some(error) = failure {
        if kwin_capture::is_confirmed_session() {
            let context = crate::kwin_registration::append_hint(
                "KWin window enumeration unavailable",
                hint(&error).as_deref(),
            );
            tracing::warn!("{context}: {error:#}");
            return Err(error.context(context));
        }
        tracing::debug!("KWin window enumeration unavailable: {error:#}");
    }
    Ok(None)
}

fn generic_windows(pid: Option<u32>) -> anyhow::Result<Vec<WindowInfo>> {
    match list_windows_with_sway(Some(&[])) {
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

/// A native list may have no pid metadata. Read AT-SPI at most once for
/// both the title join and the fallback when that join cannot resolve it.
fn foreign_windows(mut ws: Vec<WindowInfo>, pid: Option<u32>, source: Backend) -> Vec<WindowInfo> {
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

fn fallback_windows(
    filter_pid: Option<u32>,
    native_error: anyhow::Error,
) -> anyhow::Result<Vec<WindowInfo>> {
    use anyhow::Context as _;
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
