// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `list_apps`: the running and the installed applications.

use cua_driver_contract::AppInfo;
use cua_driver_core::os_backend::{AppList, Applications};
use std::collections::{HashMap, HashSet};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

pub(super) fn applications() -> AppList {
    // Win32 gives process order without an accessibility walk. Only
    // processes with a top-level window are applications.
    let windows = crate::win32::list_windows_via_win32(None);
    let mut foreground = 0;
    unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut foreground));
    }
    let mut processes: HashMap<u32, String> = crate::win32::list_processes()
        .into_iter()
        .map(|p| (p.pid, p.name))
        .collect();
    let installed = crate::win32::list_installed_apps();
    let mut catalog = Applications::default();
    for app in &installed {
        let key = if app.kind == "desktop" {
            std::path::Path::new(&app.launch_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase()
        } else {
            String::new()
        };
        catalog.install(
            key,
            AppInfo {
                pid: 0,
                name: app.name.clone(),
                running: false,
                active: false,
                bundle_id: Some(app.bundle_id.clone()),
                kind: Some(app.kind.clone()),
                launch_path: Some(app.launch_path.clone()),
                last_used: app.last_used.clone(),
            },
        );
    }
    let mut seen = HashSet::new();
    for pid in windows
        .into_iter()
        .map(|w| w.pid)
        .filter(|pid| seen.insert(*pid))
    {
        let name = processes
            .remove(&pid)
            .unwrap_or_else(|| "<unknown>".to_owned());
        let package = crate::win32::process_package_identity(pid);
        let index = packaged_installed_match(&package, &installed)
            .or_else(|| catalog.executable(&name.to_ascii_lowercase(), None));
        catalog.process(pid, pid == foreground, name, index, Some("desktop".into()));
    }
    catalog
        .finish()
        .into_iter()
        .map(|app| (app, Some(Vec::new())))
        .collect()
}

/// Pick the installed UWP entry for a running packaged process from the
/// identity Windows attests for it. Precedence:
///   1. the entry whose launch_path is exactly `shell:appsFolder\{AUMID}`
///   2. when the process has no AUMID (a packaged helper that was not
///      activated as an application), the only entry of its package family
///
/// A process whose AUMID names a different app of the same package gets no
/// match, so it never borrows a sibling app's launch_path.
fn packaged_installed_match(
    package: &crate::win32::PackageIdentity,
    installed: &[crate::win32::InstalledApp],
) -> Option<usize> {
    let mut uwp = installed
        .iter()
        .enumerate()
        .filter(|(_, app)| app.kind == "uwp");
    if let Some(aumid) = package.app_user_model_id.as_deref() {
        let launch_path = format!("shell:appsFolder\\{aumid}");
        return uwp
            .find(|(_, app)| app.launch_path.eq_ignore_ascii_case(&launch_path))
            .map(|(index, _)| index);
    }
    let family = package.family_name.as_deref()?;
    let mut matches = uwp.filter(|(_, app)| app.bundle_id.eq_ignore_ascii_case(family));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

#[cfg(test)]
mod packaged_identity_tests;
