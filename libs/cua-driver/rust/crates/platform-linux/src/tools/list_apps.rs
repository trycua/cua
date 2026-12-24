// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::impl_::{exec_basename, window_record_json};
use cua_driver_contract::AppInfo;
use cua_driver_core::os_backend::{AppList, Applications};

pub(super) fn applications() -> AppList {
    let processes = crate::proc_fs::list_processes();
    let installed = crate::installed_apps::list_installed_apps();
    let windows = crate::wayland::list_windows_dispatch(None);
    let mut catalog = Applications::default();
    let mut by_pid = std::collections::HashMap::new();
    for (i, app) in installed.iter().enumerate() {
        // A desktop entry can have a different launcher and WM_CLASS.
        let owner = windows
            .iter()
            .find(|w| w.pid.is_some() && app.owns_window_class(&w.app_name))
            .and_then(|w| w.pid);
        if let Some(pid) = owner {
            by_pid.entry(pid).or_insert(i);
        }
        catalog.install(
            exec_basename(&app.launch_path),
            AppInfo {
                pid: owner.unwrap_or_default(),
                name: app.name.clone(),
                running: owner.is_some(),
                active: false,
                kind: Some("desktop".into()),
                bundle_id: Some(app.bundle_id.clone()),
                launch_path: Some(app.launch_path.clone()),
                last_used: app.last_used.clone(),
            },
        );
    }
    for p in processes {
        let command = if p.cmdline.is_empty() {
            &p.name
        } else {
            &p.cmdline
        };
        let key = exec_basename(command);
        if key.is_empty() {
            continue;
        }
        let index = catalog
            .executable(&key, command.split_whitespace().next())
            .or_else(|| by_pid.get(&p.pid).copied());
        catalog.process(
            p.pid,
            false,
            if p.name.is_empty() { key } else { p.name },
            index,
            None,
        );
    }
    let classes: std::collections::HashMap<_, _> =
        installed.iter().map(|a| (&a.bundle_id, a)).collect();
    let mut owned = std::collections::HashMap::<u32, Vec<_>>::new();
    for w in &windows {
        if let Some(pid) = w.pid {
            owned.entry(pid).or_default().push(w);
        }
    }
    catalog
        .finish()
        .into_iter()
        .map(|app| {
            let class = app.bundle_id.as_ref().and_then(|id| classes.get(id));
            let windows = owned
                .get(&app.pid)
                .into_iter()
                .flatten()
                .filter(|w| class.is_none_or(|a| a.owns_window_class(&w.app_name)))
                .map(|w| window_record_json(w))
                .collect();
            (app, windows)
        })
        .collect()
}
