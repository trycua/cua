// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Generic staging `ext-foreign-toplevel-list-v1` window enumeration.
//!
//! Each window_id stands for one toplevel `identifier`, which the protocol
//! keeps unique and stable across clients. [`identifier_for`] maps it back,
//! so [`super::ext_screencopy::screenshot_toplevel`] can copy that exact
//! toplevel on a connection of its own.

use super::capture::{exact_toplevel, oriented_output};
use super::compositor::{Listing, WaylandCompositor};
use super::identity::{listed_pid_ownership, windows as ids, Source};
use super::windows::foreign_windows;
use std::collections::{HashMap, HashSet};

use wayland_client::{
    event_created_child, protocol::wl_registry, Connection, Dispatch, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};

use crate::routes::{Backend, Outcome};
use crate::x11::WindowInfo;
use cua_driver_core::image_utils::CapturedImage;

/// Globals a per-toplevel copy needs besides the list itself.
const TOPLEVEL_CAPTURE_GLOBALS: [&str; 2] = [
    "ext_foreign_toplevel_image_capture_source_manager_v1",
    "ext_image_copy_capture_manager_v1",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ToplevelRecord {
    identifier: String,
    title: String,
    app_id: String,
}

#[derive(Default)]
struct PendingRecord {
    identifier: Option<String>,
    title: Option<String>,
    app_id: Option<String>,
}

#[derive(Default)]
struct State {
    manager: Option<ExtForeignToplevelListV1>,
    capture_globals: [bool; TOPLEVEL_CAPTURE_GLOBALS.len()],
    pending: HashMap<u32, PendingRecord>,
    toplevels: HashMap<u32, ToplevelRecord>,
    finished: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == ExtForeignToplevelListV1::interface().name {
                state.manager = Some(registry.bind::<ExtForeignToplevelListV1, _, _>(
                    name,
                    version.min(1),
                    qh,
                    (),
                ));
            } else if let Some(index) = TOPLEVEL_CAPTURE_GLOBALS
                .iter()
                .position(|global| *global == interface)
            {
                state.capture_globals[index] = true;
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, ext_list::Event::Finished) {
            state.finished = true;
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let protocol_id = handle.id().protocol_id();
        match event {
            ext_handle::Event::Title { title } => {
                state.pending.entry(protocol_id).or_default().title = Some(title);
            }
            ext_handle::Event::AppId { app_id } => {
                state.pending.entry(protocol_id).or_default().app_id = Some(app_id);
            }
            ext_handle::Event::Identifier { identifier } => {
                state.pending.entry(protocol_id).or_default().identifier = Some(identifier);
            }
            ext_handle::Event::Done => {
                let pending = state.pending.remove(&protocol_id).unwrap_or_default();
                let record = state.toplevels.entry(protocol_id).or_default();
                if let Some(identifier) = pending.identifier {
                    record.identifier = identifier;
                }
                if let Some(title) = pending.title {
                    record.title = title;
                }
                if let Some(app_id) = pending.app_id {
                    record.app_id = app_id;
                }
            }
            ext_handle::Event::Closed => {
                state.pending.remove(&protocol_id);
                state.toplevels.remove(&protocol_id);
                handle.destroy();
            }
            _ => {}
        }
    }
}

/// The ext toplevel `identifier` a window_id from this module stands for.
pub fn identifier_for(id: u64) -> Option<String> {
    ids().ext(id)
}

#[cfg(test)]
pub(super) fn test_register_identifier(identifier: &str) -> u64 {
    ids()
        .assign(identifier, Source::Ext)
        .expect("register test ext toplevel identifier")
}

/// Enumerate ext toplevels and enrich them with AT-SPI pid and geometry data.
pub fn list_windows() -> anyhow::Result<Vec<WindowInfo>> {
    enumerate(false).map(|windows| windows.unwrap_or_default())
}

/// [`list_windows`], or `None` when the compositor cannot copy a toplevel
/// through `ext_foreign_toplevel_image_capture_source_manager_v1`.
pub fn list_capturable_windows() -> anyhow::Result<Option<Vec<WindowInfo>>> {
    enumerate(true)
}

struct RawRecords {
    native: Vec<(u64, ToplevelRecord)>,
    complete: bool,
}

fn enumerate(require_capture: bool) -> anyhow::Result<Option<Vec<WindowInfo>>> {
    let Some(records) = enumerate_records(require_capture)? else {
        return Ok(None);
    };
    Ok(Some(correlate_and_merge_records(
        records.native,
        records.complete,
        crate::atspi::list_windows(None),
        require_capture,
    )))
}

fn correlate_with_host_context(
    inputs: &[crate::foreign_toplevel_pid::ToplevelInput<'_>],
    atspi: &[WindowInfo],
    unmatched_app_ids: &[&str],
    initial: crate::foreign_toplevel_pid::ExactAtspiResult,
) -> crate::foreign_toplevel_pid::ExactAtspiResult {
    use crate::foreign_toplevel_pid::{
        correlate_unmatched, AtspiCandidate, SessionContext, X11Candidate,
    };

    let euid = crate::proc_fs::effective_uid();
    let self_pid = std::process::id();
    let processes = crate::proc_fs::list_same_uid_process_candidates(euid, self_pid);
    let exe_by_pid: HashMap<u32, &str> = processes
        .iter()
        .filter_map(|p| Some((p.pid, p.exe_name.as_deref()?)))
        .collect();
    let enriched_atspi: Vec<AtspiCandidate<'_>> = atspi
        .iter()
        .map(|w| AtspiCandidate {
            pid: w.pid,
            app_name: &w.app_name,
            title: &w.title,
            exe_name: w.pid.and_then(|pid| exe_by_pid.get(&pid).copied()),
        })
        .collect();
    let desktops = crate::installed_apps::lookup_desktop_entries_for_app_ids(unmatched_app_ids);
    let need_x11 = initial.matched.iter().enumerate().any(|(i, m)| {
        m.is_none() && !inputs[i].title.is_empty() && !inputs[i].app_id.trim().is_empty()
    }) && std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let x11_windows = if need_x11 {
        crate::x11::list_windows(None)
    } else {
        Vec::new()
    };
    let x11_candidates: Vec<X11Candidate<'_>> = x11_windows
        .iter()
        .map(|w| X11Candidate {
            pid: w.pid,
            app_name: &w.app_name,
            title: &w.title,
        })
        .collect();
    let wayland_display = std::env::var("WAYLAND_DISPLAY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let display = std::env::var("DISPLAY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let session = SessionContext {
        self_pid,
        effective_uid: euid,
        wayland_display: wayland_display.as_deref(),
        display: display.as_deref(),
        has_other_wayland_session: has_other_wayland_socket(wayland_display.as_deref()),
    };
    correlate_unmatched(
        inputs,
        true,
        &enriched_atspi,
        &x11_candidates,
        &processes,
        &desktops,
        &session,
        initial,
        crate::proc_fs::read_process_env_hint,
        crate::proc_fs::process_has_socket_fd,
    )
}

/// Return whether another numbered `wayland-*` socket exists alongside a
/// non-default `WAYLAND_DISPLAY` (for example `wayland-0` alongside a nested
/// `wayland-1`). Flatpak remaps any host socket to `wayland-0` inside its
/// sandbox, so when a nested session coexists with an outer one we fail closed
/// rather than attributing an outer Flatpak to the nested session.
fn has_other_wayland_socket(wayland_display: Option<&str>) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    let Some(raw) = wayland_display.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let path = std::path::Path::new(raw);
    let Some(current_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if current_name == "wayland-0" {
        return false;
    }
    let dir = if path.is_absolute() {
        let Some(parent) = path.parent() else {
            return false;
        };
        parent.to_path_buf()
    } else {
        let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty())
        else {
            return true;
        };
        std::path::PathBuf::from(runtime_dir)
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            return false;
        };
        name_str != current_name
            && name_str
                .strip_prefix("wayland-")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
            && entry.file_type().is_ok_and(|ft| ft.is_socket())
    })
}

fn correlate_and_merge_records(
    native: Vec<(u64, ToplevelRecord)>,
    complete: bool,
    atspi: Vec<WindowInfo>,
    unambiguous: bool,
) -> Vec<WindowInfo> {
    use crate::foreign_toplevel_pid::{match_atspi_exact, AtspiCandidate, ToplevelInput};

    let inputs: Vec<ToplevelInput<'_>> = native
        .iter()
        .map(|(_, record)| ToplevelInput {
            app_id: &record.app_id,
            title: &record.title,
        })
        .collect();
    let initial_atspi: Vec<AtspiCandidate<'_>> = atspi
        .iter()
        .map(|w| AtspiCandidate {
            pid: w.pid,
            app_name: &w.app_name,
            title: &w.title,
            exe_name: None,
        })
        .collect();
    let exact = match_atspi_exact(&inputs, &initial_atspi, unambiguous);
    let unmatched_app_ids: Vec<&str> = exact
        .matched
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            (m.is_none() && !native[i].1.app_id.trim().is_empty())
                .then_some(native[i].1.app_id.as_str())
        })
        .collect();

    let resolved = if !complete || unmatched_app_ids.is_empty() {
        exact
    } else {
        correlate_with_host_context(&inputs, &atspi, &unmatched_app_ids, exact)
    };

    apply_matches(native, atspi, resolved)
}

/// Apply fail-closed PID correlation (normalized AT-SPI, XWayland, systemd user
/// units, and `/proc` executables) to any `zwlr_foreign_toplevel_manager_v1`
/// windows that still have `pid = None` after exact AT-SPI enrichment.
///
/// When `unfiltered_atspi` is `Some`, reuse that unfiltered AT-SPI snapshot
/// instead of querying the accessibility bus a second time.
pub(crate) fn correlate_unmatched_wlr_windows(
    windows: &mut [WindowInfo],
    unfiltered_atspi: Option<&[WindowInfo]>,
) {
    use crate::foreign_toplevel_pid::{ExactAtspiResult, ToplevelInput, ToplevelMatch};

    let titles: Vec<String> = windows
        .iter()
        .map(|w| {
            if w.app_name.is_empty() {
                w.title.clone()
            } else {
                let suffix = format!(" [{}]", w.app_name);
                w.title.strip_suffix(&suffix).unwrap_or(&w.title).to_owned()
            }
        })
        .collect();
    let unmatched_app_ids: Vec<&str> = windows
        .iter()
        .filter(|w| w.pid.is_none() && !w.app_name.trim().is_empty())
        .map(|w| w.app_name.as_str())
        .collect();
    if unmatched_app_ids.is_empty() {
        return;
    }

    let inputs: Vec<ToplevelInput<'_>> = windows
        .iter()
        .zip(&titles)
        .map(|(w, title)| ToplevelInput {
            app_id: &w.app_name,
            title,
        })
        .collect();
    let fetched_atspi = if unfiltered_atspi.is_none() {
        crate::atspi::list_windows(None)
    } else {
        Vec::new()
    };
    let atspi = unfiltered_atspi.unwrap_or(&fetched_atspi);
    let initial = ExactAtspiResult {
        matched: windows
            .iter()
            .map(|w| w.pid.filter(|&p| p != 0).map(ToplevelMatch::Pid))
            .collect(),
        claimed_atspi: atspi
            .iter()
            .map(|a| {
                a.pid.is_some_and(|p| p != 0)
                    && windows.iter().zip(&titles).any(|(w, t)| {
                        w.pid == a.pid
                            && ((!t.is_empty() && t == &a.title)
                                || (!w.app_name.is_empty() && w.app_name == a.app_name))
                    })
            })
            .collect(),
    };
    let resolved = correlate_with_host_context(&inputs, atspi, &unmatched_app_ids, initial);
    for (window, found) in windows.iter_mut().zip(resolved.matched) {
        if window.pid.is_some() {
            continue;
        }
        match found {
            Some(ToplevelMatch::Atspi(index)) => {
                let enrichment = &atspi[index];
                window.pid = enrichment.pid;
                if window.width == 0 || window.height == 0 {
                    window.x = enrichment.x;
                    window.y = enrichment.y;
                    window.width = enrichment.width;
                    window.height = enrichment.height;
                }
                window.is_on_screen = enrichment.is_on_screen;
            }
            Some(ToplevelMatch::Pid(pid)) => {
                window.pid = Some(pid);
            }
            None => {}
        }
    }
}

fn enumerate_records(require_capture: bool) -> anyhow::Result<Option<RawRecords>> {
    let started = std::time::Instant::now();
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    if state.manager.is_none() {
        return Err(super::connection::ProtocolUnsupported("ext_foreign_toplevel_list_v1").into());
    }
    if require_capture && !state.capture_globals.iter().all(|advertised| *advertised) {
        return Ok(None);
    }
    for _ in 0..3 {
        queue.roundtrip(&mut state)?;
    }

    let mut complete = !state.finished && state.pending.is_empty();
    let mut native = Vec::with_capacity(state.toplevels.len());
    for record in state.toplevels.into_values() {
        if record.identifier.is_empty() {
            tracing::warn!("ignoring ext toplevel whose done batch had no identifier");
            complete = false;
            continue;
        }
        native.push((ids().assign(&record.identifier, Source::Ext)?, record));
    }
    if complete {
        ids().retire(crate::routes::Backend::Ext, started);
    }
    native.sort_unstable_by_key(|(id, _)| *id);
    Ok(Some(RawRecords { native, complete }))
}

/// Pair ext records with AT-SPI windows for pid and geometry. A capturable
/// listing pairs only unambiguous matches: its window_id yields that
/// toplevel's own pixels, so a pid guessed from a repeated title or app_id
/// would bind them to another application's accessibility tree.
#[cfg(test)]
fn merge_atspi_records(
    native: Vec<(u64, ToplevelRecord)>,
    atspi: Vec<WindowInfo>,
    unambiguous: bool,
) -> Vec<WindowInfo> {
    use crate::foreign_toplevel_pid::{
        correlate_unmatched, match_atspi_exact, AtspiCandidate, SessionContext, ToplevelInput,
    };
    let inputs: Vec<ToplevelInput<'_>> = native
        .iter()
        .map(|(_, record)| ToplevelInput {
            app_id: &record.app_id,
            title: &record.title,
        })
        .collect();
    let candidates: Vec<AtspiCandidate<'_>> = atspi
        .iter()
        .map(|w| AtspiCandidate {
            pid: w.pid,
            app_name: &w.app_name,
            title: &w.title,
            exe_name: None,
        })
        .collect();
    let exact = match_atspi_exact(&inputs, &candidates, unambiguous);
    let session = SessionContext {
        self_pid: std::process::id(),
        effective_uid: crate::proc_fs::effective_uid(),
        wayland_display: None,
        display: None,
        has_other_wayland_session: false,
    };
    let resolved = correlate_unmatched(
        &inputs,
        true,
        &candidates,
        &[],
        &[],
        &[],
        &session,
        exact,
        |_| None,
        |_| true,
    );
    apply_matches(native, atspi, resolved)
}

fn apply_matches(
    native: Vec<(u64, ToplevelRecord)>,
    atspi: Vec<WindowInfo>,
    resolved: crate::foreign_toplevel_pid::ExactAtspiResult,
) -> Vec<WindowInfo> {
    use crate::foreign_toplevel_pid::ToplevelMatch;
    let mut out = Vec::with_capacity(native.len() + atspi.len());
    let mut pid_matched = HashSet::new();
    for ((id, record), found) in native.into_iter().zip(resolved.matched) {
        let mut window = WindowInfo {
            xid: id,
            pid: None,
            app_name: record.app_id,
            title: record.title,
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        match found {
            Some(ToplevelMatch::Atspi(index)) => {
                let enrichment = &atspi[index];
                window.pid = enrichment.pid;
                window.is_on_screen = enrichment.is_on_screen;
                window.z_index = enrichment.z_index;
                window.x = enrichment.x;
                window.y = enrichment.y;
                window.width = enrichment.width;
                window.height = enrichment.height;
                if window.app_name.is_empty() {
                    window.app_name = enrichment.app_name.clone();
                }
                if window.title.is_empty() {
                    window.title = enrichment.title.clone();
                }
            }
            Some(ToplevelMatch::Pid(pid)) => {
                window.pid = Some(pid);
                pid_matched.insert(pid);
            }
            None => {}
        }
        out.push(window);
    }

    out.extend(atspi.into_iter().enumerate().filter_map(|(index, window)| {
        let covered_by_pid = window.pid.is_some_and(|pid| pid_matched.contains(&pid));
        (!resolved.claimed_atspi[index] && !covered_by_pid).then_some(window)
    }));
    out
}

/// The ext-foreign-toplevel-list protocols as a [`WaylandCompositor`]: a
/// toplevel the compositor lists can also be copied by its identifier.
pub(super) struct Adapter;

impl WaylandCompositor for Adapter {
    fn detect(&self) -> bool {
        super::is_wayland()
    }

    fn list_windows(&self, pid: Option<u32>) -> Outcome<Listing> {
        capture_listing().map_or(Outcome::NotApplicable, |windows| {
            Outcome::Done((foreign_windows(windows, pid, Backend::Ext), None))
        })
    }

    /// Copy the toplevel window `id` was listed as. When `pid` is given,
    /// fail closed unless it is the live, verified owner of the window.
    fn capture_window(&self, id: u64, pid: Option<u32>) -> Outcome<CapturedImage> {
        let Some(identifier) = identifier_for(id) else {
            return Outcome::NotApplicable;
        };
        let owned = pid.map_or(Ok(()), |pid| {
            crate::foreign_toplevel_pid::verify_capture_ownership(
                pid,
                id,
                listed_pid_ownership(pid, id),
            )
        });
        exact_toplevel(
            id,
            owned.and_then(|()| super::ext_screencopy::screenshot_toplevel(&identifier)),
        )
    }

    fn capture_display(&self) -> Outcome<CapturedImage> {
        oriented_output(super::ext_screencopy::capture_output().map(CapturedImage::Rgba))
    }
}

/// Windows listed through ext-foreign-toplevel-list when the compositor can
/// also copy each one by its handle. Sway and Umbriel, which keep their IPC
/// ids, are asked before; the nested compositor keeps its own targets.
pub(super) fn capture_listing() -> Option<Vec<WindowInfo>> {
    if super::is_inject_mode() {
        return None;
    }
    let windows = match list_capturable_windows() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::capture::is_surface_identity_unproven;
    use crate::wayland::identity::{remember_listed_windows, EXT};
    use cua_driver_core::image_utils::RgbaFrame;

    fn record(identifier: &str, title: &str, app_id: &str) -> ToplevelRecord {
        ToplevelRecord {
            identifier: identifier.to_owned(),
            title: title.to_owned(),
            app_id: app_id.to_owned(),
        }
    }

    fn atspi(xid: u64, pid: u32, title: &str, app_name: &str, x: i32) -> WindowInfo {
        WindowInfo {
            xid,
            pid: Some(pid),
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            is_on_screen: true,
            z_index: None,
            x,
            y: 20,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn merge_recovers_metadata_and_preserves_unmatched_records() {
        let native = vec![
            (EXT, record("a", "Editor", "org.editor")),
            (EXT + 1, record("b", "Other", "org.viewer")),
            (EXT + 2, record("c", "Native only", "org.native")),
        ];
        let merged = merge_atspi_records(
            native,
            vec![
                atspi(11, 101, "Editor", "unrelated-name", 10),
                atspi(12, 202, "Different title", "org.viewer", 30),
                atspi(13, 303, "AT-SPI only", "org.extra", 50),
            ],
            false,
        );

        assert_eq!(merged.len(), 4);
        assert_eq!(
            (merged[0].xid, merged[0].pid, merged[0].x),
            (EXT, Some(101), 10)
        );
        assert_eq!(merged[1].pid, Some(202));
        assert_eq!(merged[2].pid, None);
        assert_eq!((merged[3].xid, merged[3].pid), (13, Some(303)));
    }

    #[test]
    fn merge_does_not_guess_ambiguous_app_ids() {
        let merged = merge_atspi_records(
            vec![(EXT, record("a", "", "org.same"))],
            vec![
                atspi(11, 101, "One", "org.same", 10),
                atspi(12, 202, "Two", "org.same", 30),
            ],
            false,
        );
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].pid, None);
        assert_eq!(merged[1].pid, Some(101));
        assert_eq!(merged[2].pid, Some(202));
    }

    #[test]
    fn merge_pairs_repeated_exact_titles_one_to_one() {
        let merged = merge_atspi_records(
            vec![
                (EXT, record("a", "Document", "")),
                (EXT + 1, record("b", "Document", "")),
            ],
            vec![
                atspi(11, 101, "Document", "first", 10),
                atspi(12, 202, "Document", "second", 30),
            ],
            false,
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].pid, Some(101));
        assert_eq!(merged[1].pid, Some(202));
    }

    #[test]
    fn capturable_merge_refuses_repeated_titles_and_app_ids() {
        let merged = merge_atspi_records(
            vec![
                (EXT, record("a", "Document", "org.first")),
                (EXT + 1, record("b", "Document", "org.second")),
                (EXT + 2, record("c", "", "org.same")),
                (EXT + 3, record("d", "", "org.same")),
                (EXT + 4, record("e", "Unique", "org.unique")),
            ],
            vec![
                atspi(11, 101, "Document", "first", 10),
                atspi(13, 303, "Other", "org.same", 50),
                atspi(14, 404, "Unique", "org.unique", 70),
            ],
            true,
        );

        let pids: Vec<_> = merged[..5].iter().map(|window| window.pid).collect();
        assert_eq!(pids, [None, None, None, None, Some(404)]);
        assert_eq!(merged[4].x, 70);
        assert_eq!(merged.len(), 7);
    }

    #[test]
    fn capturable_merge_counts_windows_an_earlier_record_claimed() {
        let merged = merge_atspi_records(
            vec![
                (EXT, record("a", "Untitled", "org.editor")),
                (EXT + 1, record("b", "Shared", "org.other")),
                (EXT + 2, record("c", "Viewer A", "org.c")),
                (EXT + 3, record("d", "Unlisted", "org.viewer")),
            ],
            vec![
                atspi(11, 101, "Shared", "org.editor", 10),
                atspi(12, 202, "Shared", "org.unrelated", 30),
                atspi(13, 303, "Viewer A", "org.viewer", 50),
                atspi(14, 404, "Viewer B", "org.viewer", 70),
            ],
            true,
        );

        // `a` claims 11 by app_id, yet `b`'s title still matches two AT-SPI
        // windows; `c` claims 13 by title, yet `d`'s app_id still matches two.
        let pids: Vec<_> = merged[..4].iter().map(|window| window.pid).collect();
        assert_eq!(pids, [Some(101), None, Some(303), None]);
    }

    #[test]
    fn apply_matches_deduplicates_unclaimed_atspi_sharing_step3_or_4_pid() {
        use crate::foreign_toplevel_pid::{ExactAtspiResult, ToplevelMatch};
        let native = vec![(EXT, record("a", "Terminal", "com.system76.CosmicTerm"))];
        let atspi_list = vec![
            atspi(11, 500, "Other Title", "cosmic-term", 10),
            atspi(12, 600, "Separate App", "org.other", 20),
        ];
        let resolved = ExactAtspiResult {
            matched: vec![Some(ToplevelMatch::Pid(500))],
            claimed_atspi: vec![false, false],
        };
        let out = apply_matches(native, atspi_list, resolved);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].xid, EXT);
        assert_eq!(out[0].pid, Some(500));
        assert_eq!(out[1].xid, 12);
        assert_eq!(out[1].pid, Some(600));
    }

    #[test]
    fn ext_toplevel_window_capture_returns_the_toplevel_copy_without_a_crop() {
        let frame = RgbaFrame {
            width: 1,
            height: 1,
            rgba: vec![7; 4],
        };
        let Outcome::Done(CapturedImage::Rgba(copy)) =
            exact_toplevel(0xF000_0000, Ok(frame.clone()))
        else {
            panic!("an ext-listed window should capture through its toplevel source");
        };
        assert_eq!(copy, frame);
        assert!(
            matches!(Adapter.capture_window(0x2962, None), Outcome::NotApplicable),
            "a window not listed through ext-foreign-toplevel-list takes the next route"
        );
    }

    #[test]
    fn refused_ext_toplevel_copy_fails_closed_naming_the_cause() {
        let Outcome::Refused(error) = exact_toplevel(
            0xF000_0000,
            Err(anyhow::anyhow!(
                "compositor does not expose \
                 ext_foreign_toplevel_image_capture_source_manager_v1"
            )),
        ) else {
            panic!("a refused toplevel copy must not fall back to a crop");
        };

        assert!(is_surface_identity_unproven(&error));
        assert_eq!(
            error.to_string(),
            "surface_identity_unproven: Wayland capture cannot prove pixels belong to window \
             4026531840: ext toplevel capture: compositor does not expose \
             ext_foreign_toplevel_image_capture_source_manager_v1"
        );
    }

    #[test]
    fn ext_toplevel_capture_refuses_unproven_and_mismatched_pid() {
        let id = test_register_identifier("opaque-9668-ownership");
        let self_pid = std::process::id();

        // Unattributed toplevel: requesting capture with any explicit PID fails closed.
        let Outcome::Refused(unknown) = Adapter.capture_window(id, Some(self_pid)) else {
            panic!("unattributed ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&unknown), "{unknown}");
        assert!(unknown.to_string().contains("cannot verify"), "{unknown}");

        // Record self_pid as the live owner; a different PID must still be refused.
        remember_listed_windows(
            &[WindowInfo {
                xid: id,
                pid: Some(self_pid),
                app_name: "com.system76.CosmicTerm".into(),
                title: "Terminal".into(),
                is_on_screen: true,
                z_index: None,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            }],
            None,
        );
        let Outcome::Refused(wrong) = Adapter.capture_window(id, Some(u32::MAX - 3)) else {
            panic!("mismatched PID ext toplevel capture must fail closed");
        };
        assert!(is_surface_identity_unproven(&wrong), "{wrong}");
        assert!(wrong.to_string().contains("belongs to pid"), "{wrong}");
    }
}
