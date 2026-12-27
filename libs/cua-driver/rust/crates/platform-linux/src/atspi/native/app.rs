// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The application behind a pid: an exact pid match, or nothing.

use super::*;

/// Keep the first matching application as a compatibility fallback, but allow
/// a later registration with a real child tree to win. Some Qt processes
/// publish an empty application object before their populated one (#2678,
/// #2706).
pub(super) struct ApplicationSelection<T> {
    pub(super) target_pid: u32,
    pub(super) fallback: Option<T>,
    pub(super) populated: Vec<T>,
}

impl<T> ApplicationSelection<T> {
    pub(super) fn new(target_pid: u32) -> Self {
        Self {
            target_pid,
            fallback: None,
            populated: Vec::new(),
        }
    }

    pub(super) fn matches_pid(&self, candidate_pid: Option<u32>) -> bool {
        candidate_pid == Some(self.target_pid)
    }

    /// Retain every populated exact-PID candidate so resolution can reject an
    /// ambiguous registry instead of silently choosing whichever entry sorted
    /// first. The first childless candidate remains the compatibility fallback
    /// for applications that genuinely expose no top-level accessibles.
    pub(super) fn consider_matching(&mut self, candidate: T, has_children: bool) {
        if has_children {
            self.populated.push(candidate);
        } else if self.fallback.is_none() {
            self.fallback = Some(candidate);
        }
    }

    pub(super) fn into_selected(mut self) -> std::result::Result<Option<T>, usize> {
        match self.populated.len() {
            0 => Ok(self.fallback),
            1 => Ok(self.populated.pop()),
            count => Err(count),
        }
    }
}

/// An application accessible plus the top-level children its selection probe
/// already fetched (`None` when that probe timed out or failed), so callers do
/// not pay a second `GetChildren` round-trip — on an application that never
/// answers it, that was a second full CALL_TIMEOUT.
pub(super) struct ResolvedApp<'a> {
    pub(super) app: AccessibleProxy<'a>,
    pub(super) children: Option<Vec<RawObjectRef>>,
    pub(super) scoped_frame: Option<usize>,
}

pub(super) const REGISTRATION_WINDOW_TAG: u64 = 1 << 52;

pub(super) fn is_registration_window(xid: u64) -> bool {
    (REGISTRATION_WINDOW_TAG..2 * REGISTRATION_WINDOW_TAG).contains(&xid)
}

pub(super) fn registration_window_id(pid: u32, bus: &str, frame: &RawObjectRef) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut key = DefaultHasher::new();
    (pid, bus, &frame.name, &frame.path).hash(&mut key);
    REGISTRATION_WINDOW_TAG | (key.finish() & (REGISTRATION_WINDOW_TAG - 1))
}

pub(super) fn unique_match<T>(mut matches: impl Iterator<Item = T>) -> Option<T> {
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

pub(super) fn registered_frames<'a>(
    apps: &'a [ResolvedApp<'_>],
) -> impl Iterator<Item = (usize, usize, &'a str, &'a RawObjectRef)> {
    apps.iter().enumerate().flat_map(|(app_index, app)| {
        let bus = app.app.inner().destination().as_str();
        app.children
            .as_deref()
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(move |(ordinal, frame)| (app_index, ordinal, bus, frame))
    })
}

pub(super) fn registration_frame(
    pid: u32,
    xid: u64,
    apps: &[ResolvedApp<'_>],
) -> Option<(usize, usize)> {
    unique_match(
        registered_frames(apps).filter_map(|(index, ordinal, bus, frame)| {
            (registration_window_id(pid, bus, frame) == xid).then_some((index, ordinal))
        }),
    )
}

pub(super) fn is_window_role(role: &str) -> bool {
    matches!(
        role,
        "frame" | "window" | "dialog" | "alert" | "file chooser"
    )
}

pub(super) async fn registered_window(
    conn: &AccessibilityConnection,
    pid: u32,
    xid: u64,
    apps: &[ResolvedApp<'_>],
) -> Option<(usize, usize)> {
    if is_registration_window(xid) {
        return registration_frame(pid, xid, apps);
    }
    let (locations, seeds): (Vec<_>, Vec<_>) = registered_frames(apps)
        .map(|(index, ordinal, _, frame)| ((index, ordinal), frame.clone()))
        .unzip();
    let matched = resolve_window_frame(conn, pid, xid, &seeds).await?;
    locations.get(matched).copied()
}

pub(super) async fn application_frames(app: &AccessibleProxy<'_>) -> Option<Vec<RawObjectRef>> {
    let children = call(app.get_children()).await?.ok()?;
    Some(
        children
            .iter()
            .filter_map(RawObjectRef::from_atspi)
            .collect(),
    )
}

/// Locate the application accessible whose backing process is `pid`.
pub(super) async fn app_for_pid<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<AccessibleProxy<'a>>> {
    Ok(resolve_app_for_pid(conn, pid, 0).await?.map(|r| r.app))
}

/// Best-effort executable/process name for `pid`, read from `/proc/<pid>/comm`
/// (Linux only; falls back to `None` on any error, e.g. the process already
/// exited or `/proc` is unavailable in a sandbox).
pub(super) fn process_name(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) async fn resolve_app_for_pid<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
) -> Result<Option<ResolvedApp<'a>>> {
    let zconn = conn.connection();
    // Every AT-SPI round-trip below can block on an app whose main loop isn't
    // servicing D-Bus — most commonly one holding a modal grab (an "Add/Edit/
    // Preferences" dialog). Without a bound, `GetConnectionUnixProcessID` stalls
    // on the zbus default (~25s) per such app, which made get_window_state and
    // type_text hang on real apps (#1936). Bound each step with CALL_TIMEOUT and
    // skip/return instead of stalling — for type_text this returns fast so the
    // tool falls back to XTEST, which still types into the focused dialog field.
    let root = match call(conn.root_accessible_on_registry()).await {
        Some(Ok(r)) => r,
        Some(Err(e)) => return Err(anyhow!("registry root unavailable: {e}")),
        None => {
            tracing::debug!("registry root lookup timed out");
            return Ok(None);
        }
    };
    let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
        .await
        .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;

    let apps = match call(root.get_children()).await {
        Some(r) => r.unwrap_or_default(),
        None => {
            tracing::debug!("registry get_children timed out");
            return Ok(None);
        }
    };
    tracing::debug!(
        "registry root has {} application(s); seeking pid {pid}",
        apps.len()
    );
    let mut selection = ApplicationSelection::new(pid);
    // Retained for a name-based fallback pass below (#2706-adjacent gap): a
    // blind prelaunched app whose AT-SPI application object registered under
    // a *different* pid than the one the caller targets (e.g. a launcher
    // shim re-execs into the real binary, or a toolkit forks once before
    // registering with the a11y bus) is otherwise invisible even though its
    // process name matches exactly.
    let mut other_apps: Vec<(atspi::ObjectRefOwned, u32)> = Vec::new();
    let dbus = &dbus;
    let apps = futures_util::stream::iter(apps)
        .map(|child| async move { (call(pid_of(dbus, &child)).await, child) })
        .buffered(crate::snapshot_queries::SNAPSHOT_QUERY_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    for (cpid, child) in apps {
        let cpid = match cpid {
            Some(p) => p,
            None => {
                tracing::debug!(
                    "  pid_of timed out for bus={:?}, skipping",
                    child.name_as_str()
                );
                continue;
            }
        };
        tracing::debug!("  app bus={:?} pid={:?}", child.name_as_str(), cpid);
        if !selection.matches_pid(cpid) {
            if let Some(cpid) = cpid {
                other_apps.push((child, cpid));
            }
            continue;
        }
        let child = match RawObjectRef::from_atspi(&child) {
            Some(child) => child,
            None => continue,
        };
        let app = match call(accessible_for(conn, &child)).await {
            Some(Ok(app)) => app,
            Some(Err(error)) => {
                tracing::debug!("  accessible_for failed for pid {pid}: {error:#}");
                continue;
            }
            None => {
                tracing::debug!("  accessible_for timed out for pid {pid}");
                continue;
            }
        };
        let children = application_frames(&app).await;
        let has_children = children.as_ref().is_some_and(|c| !c.is_empty());
        tracing::debug!("  matching app has_children={has_children}");
        selection.consider_matching(
            ResolvedApp {
                app,
                children,
                scoped_frame: None,
            },
            has_children,
        );
    }
    if xid != 0
        && crate::wayland::is_wayland()
        && (is_registration_window(xid)
            || (selection.populated.len() > 1 && crate::wayland::kwin_capture::listed(xid)))
    {
        let count = selection.populated.len();
        if count == 0 {
            return Ok(None);
        }
        let Some((app_index, ordinal)) =
            registered_window(conn, pid, xid, &selection.populated).await
        else {
            anyhow::bail!("window_scope_unproven: window {xid} does not identify a unique frame among {count} AT-SPI applications for pid {pid}");
        };
        let mut selected = selection.populated.swap_remove(app_index);
        selected.scoped_frame = Some(ordinal);
        return Ok(Some(selected));
    }
    match selection.into_selected() {
        Ok(Some(app)) => Ok(Some(app)),
        Ok(None) => {
            tracing::debug!("no application accessible matched pid {pid} by exact pid; trying WM_CLASS/process-name fallback");
            // Exact-pid match failed. Fall back to matching by process
            // executable name across every OTHER AT-SPI-registered
            // application; accept it only when exactly one candidate shares
            // the target's process name, so an ambiguous match still
            // refuses rather than guessing.
            let Some(target_name) = process_name(pid) else {
                return Ok(None);
            };
            let mut name_matches: Vec<(atspi::ObjectRefOwned, u32)> = Vec::new();
            for (child, cpid) in other_apps {
                if process_name(cpid).as_deref() == Some(target_name.as_str()) {
                    name_matches.push((child, cpid));
                }
            }
            if name_matches.len() != 1 {
                tracing::debug!(
                    "process-name fallback for pid {pid} ({target_name}) found {} candidate(s); refusing",
                    name_matches.len()
                );
                return Ok(None);
            }
            let (child, fallback_pid) = name_matches.into_iter().next().unwrap();
            tracing::debug!("process-name fallback matched pid {pid} ({target_name}) to AT-SPI app pid {fallback_pid}");
            let child = match RawObjectRef::from_atspi(&child) {
                Some(child) => child,
                None => return Ok(None),
            };
            let app = match call(accessible_for(conn, &child)).await {
                Some(Ok(app)) => app,
                _ => return Ok(None),
            };
            let children = application_frames(&app).await;
            Ok(Some(ResolvedApp {
                app,
                children,
                scoped_frame: None,
            }))
        }
        Err(count) => Err(anyhow!(
            "ambiguous AT-SPI application selection for pid {pid}: \
             {count} populated application accessibles matched"
        )),
    }
}
