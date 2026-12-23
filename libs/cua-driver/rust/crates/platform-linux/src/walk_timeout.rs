// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux cold-start AT-SPI walk-timeout selection and process-lifetime
//! tracking for `get_window_state`.
//!
//! Kept free of X11, AT-SPI, and `/proc` I/O (aside from the small Linux-only
//! [`is_chromium_process`] wrapper) so its unit tests run on every host.
//!
//! On Linux, Chromium and Electron keep their AT-SPI tree off until the first
//! `GetAttributes` wake, then publish `DocumentWeb` children asynchronously
//! (bounded by a 500 ms settle in `atspi::native::settle_woken_chromium_tree`
//! after a wake wait of up to `CALL_TIMEOUT / 2` = 1500 ms). Because the wake,
//! settle, and initial ~1.4 s tree traversal share one operation deadline, the
//! general 2000 ms first-read budget (#4375) can be exhausted before the walk
//! finishes. Cold Chromium/Electron windows therefore receive the shared
//! [`CHROMIUM_COLD_START_TIMEOUT_MS`] bound (4000 ms, matching macOS's 4 s
//! materialization bound) on their first semantic read when neither an
//! explicit per-call `timeout_ms` nor a saved `get_window_state.timeout_ms` is
//! configured. Warm reads return to `TIMEOUT_MS_DEFAULT` (1000 ms), and
//! non-Chromium windows keep the 2000 ms first-read budget.

use cua_driver_core::walk_budget::CHROMIUM_COLD_START_TIMEOUT_MS;
use cua_driver_core::walk_defaults::WalkDefaults;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// First-read AT-SPI walk budget (ms) for a cold non-Chromium Linux window
/// when neither a per-call `timeout_ms` nor a saved `get_window_state.timeout_ms`
/// is set (#4375).
pub(crate) const COLD_START_WALK_TIMEOUT_MS: u64 = 2_000;

/// First-read AT-SPI walk budget (ms) for a cold Chromium or Electron Linux
/// window when neither a per-call `timeout_ms` nor a saved
/// `get_window_state.timeout_ms` is set: worst-case wake (1500 ms) + settle
/// (500 ms) + cold walk (2000 ms) = 4000 ms.
pub(crate) const COLD_START_CHROMIUM_WALK_TIMEOUT_MS: u64 = CHROMIUM_COLD_START_TIMEOUT_MS;

/// Upper bound on `(pid, window_id)` entries kept in [`ColdStartTracker`] so a
/// long-lived daemon never grows the map without bound.
const MAX_TRACKED_WINDOWS: usize = 1_024;

pub(crate) fn is_helium(name: &str) -> bool {
    Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("helium"))
}

pub(crate) fn is_chromium_identity(name: &str) -> bool {
    if is_helium(name) {
        return true;
    }
    let name = name.to_ascii_lowercase();
    let products = [
        "chrome", "chromium", "electron", "brave", "edge", "msedge", "vivaldi", "opera", "arc",
        "thorium", "iridium", "yandex",
    ];
    name.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| products.contains(&token))
}

pub(crate) fn is_chromium(name: &str) -> bool {
    // BrowserOS neo ships as browserclaw. Match the executable only, not a
    // directory token or a helper name, and keep product-specific setup off.
    Path::new(name)
        .file_name()
        .is_some_and(|file| file == "browserclaw")
        || is_chromium_identity(name)
}

/// Whether an AT-SPI `Application.ToolkitName` reports Chromium (covers
/// Chromium browsers, Electron apps, and CEF embedders).
pub(crate) fn is_chromium_toolkit(toolkit: &str) -> bool {
    toolkit.trim().eq_ignore_ascii_case("chromium")
}

/// Whether a process is Chromium- or Electron-based from single-process facts:
/// its executable path (including packaged Electron layouts via
/// `is_electron_app_layout`), process name, window/compositor app name, or
/// single-process Chromium helper argv.
pub(crate) fn is_chromium_or_electron(
    executable: Option<&Path>,
    process_name: Option<&str>,
    window_app_name: Option<&str>,
    cmdline: Option<&[u8]>,
) -> bool {
    if executable.is_some_and(cua_driver_core::browser::is_electron_app_layout) {
        return true;
    }
    if executable.is_some_and(|path| is_chromium(&path.to_string_lossy())) {
        return true;
    }
    if process_name.is_some_and(is_chromium) {
        return true;
    }
    if window_app_name.is_some_and(is_chromium) {
        return true;
    }
    cmdline.is_some_and(crate::at_point_policy::cmdline_is_chromium_helper)
}

/// Read single-process `/proc` facts for `pid` (never walks unrelated PIDs) to
/// decide whether it is a Chromium or Electron process.
#[cfg(target_os = "linux")]
pub(crate) fn is_chromium_process(pid: u32, window_app_name: Option<&str>) -> bool {
    let executable = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let process_name = crate::proc_fs::live_process_name(pid);
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok();
    is_chromium_or_electron(
        executable.as_deref(),
        process_name.as_deref(),
        window_app_name,
        cmdline.as_deref(),
    )
}

/// Bounded per-runtime tracker of Linux `(pid, window_id)` pairs that have
/// already completed a semantic AT-SPI snapshot for their current process
/// lifetime.
///
/// Keying each entry by the kernel process start-time token
/// (`/proc/<pid>/stat` field 22, matching macOS's `process_start_stamp`)
/// ensures an exited-and-reused PID — even reusing the same `window_id` — is
/// treated as cold again rather than inheriting a stale warm mark.
#[derive(Debug)]
pub(crate) struct ColdStartTracker {
    /// `(pid, window_id) -> (process_instance_id, insertion_seq)`.
    warm: HashMap<(u32, u64), (u64, u64)>,
    next_seq: u64,
    capacity: usize,
}

impl Default for ColdStartTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ColdStartTracker {
    pub(crate) fn new() -> Self {
        Self::with_capacity(MAX_TRACKED_WINDOWS)
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            warm: HashMap::new(),
            next_seq: 0,
            capacity,
        }
    }

    /// Whether `(pid, window_id)` is warm for `instance_id`. An unreadable
    /// `instance_id` (`None`) fails safe as cold. A mismatched `instance_id`
    /// indicates PID reuse and evicts every stale entry recorded for `pid`.
    pub(crate) fn is_warm(&mut self, pid: u32, window_id: u64, instance_id: Option<u64>) -> bool {
        let Some(instance_id) = instance_id else {
            return false;
        };
        match self.warm.get(&(pid, window_id)).copied() {
            Some((recorded, _)) if recorded == instance_id => true,
            Some(_) => {
                self.warm.retain(|&(entry_pid, _), &mut (recorded, _)| {
                    entry_pid != pid || recorded == instance_id
                });
                false
            }
            None => false,
        }
    }

    /// Record `(pid, window_id)` as warm for `instance_id`, clearing any stale
    /// entries for an earlier process that held `pid`. An unreadable
    /// `instance_id` (`None`) is never cached.
    pub(crate) fn mark_warm(&mut self, pid: u32, window_id: u64, instance_id: Option<u64>) {
        let Some(instance_id) = instance_id else {
            return;
        };
        if self.capacity == 0 {
            return;
        }
        self.warm.retain(|&(entry_pid, _), &mut (recorded, _)| {
            entry_pid != pid || recorded == instance_id
        });
        let key = (pid, window_id);
        if !self.warm.contains_key(&key) && self.warm.len() >= self.capacity {
            if let Some(oldest) = self
                .warm
                .iter()
                .min_by_key(|(_, &(_, seq))| seq)
                .map(|(&entry_key, _)| entry_key)
            {
                self.warm.remove(&oldest);
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.warm.insert(key, (instance_id, seq));
    }
}

/// First-read budget (ms) for a cold Linux window when no explicit or saved
/// `timeout_ms` applies.
pub(crate) fn cold_start_budget_ms(is_chromium: bool) -> u64 {
    if is_chromium {
        COLD_START_CHROMIUM_WALK_TIMEOUT_MS
    } else {
        COLD_START_WALK_TIMEOUT_MS
    }
}

/// Resolve the effective `timeout_ms` for a Linux `get_window_state` walk.
///
/// Explicit per-call `timeout_ms` always wins (clamped to the shared bounds),
/// followed by a saved `get_window_state.timeout_ms`, followed by the cold
/// first-read budget (4000 ms for Chromium/Electron, 2000 ms otherwise), and
/// finally `TIMEOUT_MS_DEFAULT` (1000 ms) for warm walks.
pub(crate) fn resolve_walk_timeout_ms(
    defaults: WalkDefaults,
    explicit: Option<&Value>,
    is_cold: bool,
    is_chromium: bool,
) -> u64 {
    defaults.resolve_timeout(explicit, is_cold.then(|| cold_start_budget_ms(is_chromium)))
}

/// Whether a finished walk should transition `(pid, window_id)` from cold to
/// warm.
///
/// - Capture-only previews, observation-only reads, and unscoped/failed walks
///   (`!published_snapshot`) never consume the cold-start budget.
/// - Complete walks and node-budget/huge-container cuts mark the window warm.
/// - `app_lookup_timeout` and `app_unresponsive` leave the window cold so it
///   can be retried once the app finishes launching or answers again.
/// - A plain `timeout` marks the window warm only when the walk already had at
///   least `cold_budget_ms`: a short explicit `timeout_ms` (e.g. 200 ms) does
///   not consume a later default call's cold-start budget, while a genuinely
///   huge window that exhausts the full cold budget falls back to 1000 ms so
///   subsequent reads do not stall repeatedly.
pub(crate) fn should_mark_warm(
    published_snapshot: bool,
    truncated: bool,
    truncation_reason: Option<&str>,
    effective_timeout_ms: u64,
    cold_budget_ms: u64,
) -> bool {
    if !published_snapshot {
        return false;
    }
    if !truncated {
        return true;
    }
    match truncation_reason {
        Some("timeout") => effective_timeout_ms >= cold_budget_ms,
        Some("app_lookup_timeout" | "app_unresponsive") => false,
        _ => true,
    }
}

/// Cold-start `degraded_reason` when a window's first AT-SPI walk ran out of
/// its wall-clock `timeout_ms` budget.
pub(crate) fn cold_start_timeout_reason(
    is_cold: bool,
    truncated: bool,
    truncation_reason: Option<&str>,
    timeout_ms: u64,
) -> Option<String> {
    (is_cold && truncated && truncation_reason == Some("timeout"))
        .then(|| cua_driver_core::walk_budget::cold_start_timeout_reason("atspi", timeout_ms))
}

/// User-facing note mirrored into `structured["web_content_pending"]` when a
/// Chromium or Electron window's AT-SPI wake or initial `DocumentWeb` settle
/// did not finish before walking.
pub(crate) fn web_content_pending_note(pending: bool) -> Option<&'static str> {
    pending.then_some(
        "This Chromium or Electron window has not finished publishing its web content to \
         AT-SPI yet, so the tree may hold browser chrome only. The driver requested its \
         accessibility tree and will retry settling on the next read; retry in a moment or \
         with a larger timeout_ms.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::tool_schema::{TIMEOUT_MS_DEFAULT, TIMEOUT_MS_MAX, TIMEOUT_MS_MIN};
    use serde_json::json;

    #[test]
    fn cold_chromium_first_walk_gets_extended_budget_and_warm_returns_to_default() {
        let defaults = WalkDefaults::default();
        let mut tracker = ColdStartTracker::new();
        let (pid, xid, instance) = (42, 7, Some(1001));

        let cold = !tracker.is_warm(pid, xid, instance);
        assert!(cold);
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, cold, true),
            COLD_START_CHROMIUM_WALK_TIMEOUT_MS
        );

        assert!(should_mark_warm(
            true,
            false,
            None,
            COLD_START_CHROMIUM_WALK_TIMEOUT_MS,
            COLD_START_CHROMIUM_WALK_TIMEOUT_MS
        ));
        tracker.mark_warm(pid, xid, instance);

        let warm = !tracker.is_warm(pid, xid, instance);
        assert!(!warm);
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, warm, true),
            TIMEOUT_MS_DEFAULT
        );

        // A second window in the same Chromium process is still cold until read.
        assert!(!tracker.is_warm(pid, xid + 1, instance));
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, true, true),
            COLD_START_CHROMIUM_WALK_TIMEOUT_MS
        );
    }

    #[test]
    fn non_chromium_keeps_general_first_read_and_warm_default_budgets() {
        let defaults = WalkDefaults::default();
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, true, false),
            COLD_START_WALK_TIMEOUT_MS
        );
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, false, false),
            TIMEOUT_MS_DEFAULT
        );
    }

    #[test]
    fn explicit_caller_budget_and_saved_default_are_always_honored() {
        let defaults = WalkDefaults::default();
        for (cold, chromium) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(&json!(250)), cold, chromium),
                250
            );
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(&json!(7_500)), cold, chromium),
                7_500
            );
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(&json!(1)), cold, chromium),
                TIMEOUT_MS_MIN
            );
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(&json!(999_999)), cold, chromium),
                TIMEOUT_MS_MAX
            );
        }

        let saved = WalkDefaults {
            timeout_ms: Some(1_500),
            ..WalkDefaults::default()
        };
        assert_eq!(resolve_walk_timeout_ms(saved, None, true, true), 1_500);
        assert_eq!(resolve_walk_timeout_ms(saved, None, false, false), 1_500);
        assert_eq!(
            resolve_walk_timeout_ms(saved, Some(&json!(3_000)), true, true),
            3_000
        );
    }

    #[test]
    fn process_exit_and_pid_reuse_reset_cold_start_tracking() {
        let mut tracker = ColdStartTracker::new();
        tracker.mark_warm(99, 1, Some(500));
        tracker.mark_warm(99, 2, Some(500));
        assert!(tracker.is_warm(99, 1, Some(500)));
        assert!(tracker.is_warm(99, 2, Some(500)));

        // Unreadable /proc start time (e.g. exited process) never reports warm
        // and never caches a stale entry.
        assert!(!tracker.is_warm(99, 1, None));
        tracker.mark_warm(100, 1, None);
        assert!(!tracker.is_warm(100, 1, Some(1)));

        // New process reusing pid 99 (and even window_id 1) starts cold again
        // and evicts every sibling window from the prior process lifetime.
        assert!(!tracker.is_warm(99, 1, Some(600)));
        assert!(!tracker.is_warm(99, 1, Some(500)));
        assert!(!tracker.is_warm(99, 2, Some(500)));

        // Marking a new window for the reused PID also evicts earlier instances.
        tracker.mark_warm(77, 10, Some(1));
        tracker.mark_warm(77, 11, Some(2));
        assert!(!tracker.is_warm(77, 10, Some(1)));
        assert!(tracker.is_warm(77, 11, Some(2)));
    }

    #[test]
    fn tracker_evicts_oldest_entry_at_capacity() {
        let mut tracker = ColdStartTracker::with_capacity(2);
        tracker.mark_warm(1, 1, Some(10));
        tracker.mark_warm(2, 1, Some(20));
        tracker.mark_warm(3, 1, Some(30));

        assert!(!tracker.is_warm(1, 1, Some(10)));
        assert!(tracker.is_warm(2, 1, Some(20)));
        assert!(tracker.is_warm(3, 1, Some(30)));
    }

    #[test]
    fn should_mark_warm_handles_previews_short_explicit_timeouts_and_full_cold_cuts() {
        let cold_cap = COLD_START_CHROMIUM_WALK_TIMEOUT_MS;
        // Capture-only / observation-only / unscoped walk never consumes grace.
        assert!(!should_mark_warm(false, false, None, cold_cap, cold_cap));
        // Complete walk consumes grace even under a small explicit timeout.
        assert!(should_mark_warm(true, false, None, 200, cold_cap));
        // Node-budget / huge-container cuts mean the app already answered fast.
        assert!(should_mark_warm(
            true,
            true,
            Some("node_budget"),
            200,
            cold_cap
        ));
        assert!(should_mark_warm(
            true,
            true,
            Some("huge_container"),
            200,
            cold_cap
        ));
        // A timeout under an explicit budget smaller than the cold cap keeps
        // the window cold for a later default call.
        assert!(!should_mark_warm(
            true,
            true,
            Some("timeout"),
            200,
            cold_cap
        ));
        assert!(!should_mark_warm(
            true,
            true,
            Some("timeout"),
            COLD_START_WALK_TIMEOUT_MS,
            cold_cap
        ));
        // Exhausting the full cold cap marks warm so huge apps do not stall
        // every subsequent read.
        assert!(should_mark_warm(
            true,
            true,
            Some("timeout"),
            cold_cap,
            cold_cap
        ));
        // Lookup timeout / unresponsive leave the window cold.
        assert!(!should_mark_warm(
            true,
            true,
            Some("app_lookup_timeout"),
            cold_cap,
            cold_cap
        ));
        assert!(!should_mark_warm(
            true,
            true,
            Some("app_unresponsive"),
            cold_cap,
            cold_cap
        ));
    }

    #[test]
    fn chromium_and_electron_detection_matches_browsers_layouts_and_helpers() {
        for name in [
            "chrome",
            "google-chrome",
            "chromium",
            "chromium-browser",
            "electron",
            "CuaTestHarness.Electron",
            "brave-browser",
            "msedge",
            "microsoft-edge",
            "vivaldi-bin",
            "opera",
            "helium",
            "/opt/browserclaw/browserclaw",
        ] {
            assert!(
                is_chromium_or_electron(None, Some(name), None, None),
                "{name}"
            );
        }
        assert!(is_chromium_or_electron(
            None,
            Some("flatpak-app"),
            Some("chromium"),
            None
        ));
        assert!(is_chromium_or_electron(
            Some(Path::new("/usr/lib/chromium/chromium (deleted)")),
            None,
            None,
            None
        ));
        assert!(is_chromium_or_electron(
            None,
            Some("custom-shell"),
            None,
            Some(b"/opt/app/shell\0--type=renderer\0")
        ));
        for non_chromium in [
            "firefox",
            "gedit",
            "kate",
            "soffice.bin",
            "gimp-3.0",
            "gnome-terminal",
            "search-worker",
            "ledger-service",
            "helium-helper",
            "browserclaw-helper",
        ] {
            assert!(
                !is_chromium_or_electron(None, Some(non_chromium), None, None),
                "{non_chromium}"
            );
        }

        // Packaged Electron app with an arbitrary executable name (e.g. `code`).
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("code");
        std::fs::write(&exe, b"").unwrap();
        assert!(!is_chromium_or_electron(
            Some(&exe),
            Some("code"),
            None,
            None
        ));
        let resources = dir.path().join("resources");
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("app.asar"), b"").unwrap();
        assert!(is_chromium_or_electron(
            Some(&exe),
            Some("code"),
            None,
            None
        ));

        assert!(is_chromium_toolkit("chromium"));
        assert!(is_chromium_toolkit(" Chromium "));
        assert!(!is_chromium_toolkit("GTK"));
        assert!(!is_chromium_toolkit("Qt"));
    }

    #[test]
    fn cold_start_reason_and_web_content_pending_note_fire_only_when_applicable() {
        let reason = cold_start_timeout_reason(true, true, Some("timeout"), 4_000).unwrap();
        assert!(reason.starts_with("atspi_cold_start_timeout:"));
        assert!(reason.contains("4000 ms"));

        assert_eq!(
            cold_start_timeout_reason(false, true, Some("timeout"), 1_000),
            None
        );
        assert_eq!(cold_start_timeout_reason(true, false, None, 4_000), None);
        assert_eq!(
            cold_start_timeout_reason(true, true, Some("node_budget"), 4_000),
            None
        );
        assert_eq!(
            cold_start_timeout_reason(true, true, Some("app_lookup_timeout"), 4_000),
            None
        );

        assert!(web_content_pending_note(true).is_some());
        assert_eq!(web_content_pending_note(false), None);
    }
}
