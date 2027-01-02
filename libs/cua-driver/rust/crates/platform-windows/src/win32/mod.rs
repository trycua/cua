// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Win32 API wrappers for window/process enumeration.

pub(crate) mod apps;
pub(crate) mod combo;
pub(crate) mod edit;
pub(crate) mod installed_apps;
pub mod windows;

pub use apps::list_processes;
pub(crate) use apps::{
    process_exists, process_package_identity, related_processes, PackageIdentity,
};
pub(crate) use installed_apps::{list_installed_apps, InstalledApp};
pub(crate) use windows::{
    active_menu_owner_root, capture_foreground_target, find_new_explorer_windows,
    foreground_after_click_matches, foreground_matches_target_or_owned_window,
    has_shell_defview_child, is_desktop_worker_host, launch_or_reuse_packaged_app,
    list_windows_via_win32, lookup_window_for_pid, owned_windows, probe_packaged_launch_windows,
    snapshot_visible_explorer_windows, target_has_active_menu, visible_windows,
    window_closed_or_hidden, window_display_scale, window_monitor_dpi, window_owner,
    window_owner_pid, PidWindowLookup,
};
pub use windows::{list_windows, WindowInfo};
