// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Win32 API wrappers for window/process enumeration.

pub mod apps;
pub mod combo;
pub mod edit;
pub mod installed_apps;
pub mod windows;

pub use apps::{
    list_descendants, list_processes, process_exists, process_package_identity, related_processes,
    PackageIdentity, ProcessInfo,
};
pub use installed_apps::{list_installed_apps, InstalledApp};
pub(crate) use windows::{
    capture_foreground_target, find_new_explorer_windows, find_window_by_pid_and_handle,
    foreground_after_click_matches, foreground_matches_target_or_owned_window, hosted_app_pid,
    launch_or_reuse_packaged_app, list_windows_via_win32, lookup_window_for_pid, owned_windows,
    probe_packaged_launch_windows, snapshot_visible_explorer_windows, visible_windows,
    window_closed_or_hidden, window_display_scale, window_monitor_dpi, window_owner,
    window_owner_pid, PidWindowLookup,
};
pub use windows::{list_windows, resolve_uwp_host_window, WindowInfo};
