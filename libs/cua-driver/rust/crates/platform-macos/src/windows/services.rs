// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows a system service draws for an app: the Open and Save panels of a
//! sandboxed app, and the indicator of a shared window.

use super::*;
use crate::apps::ProcessStartStamp;
use std::collections::HashMap;
use std::sync::OnceLock;

/// AppKit's theme-widget XPC service. While something holds a window-sharing
/// capture on an app, macOS attaches a small indicator window to that app,
/// and this service draws the indicator's only control in its own window on
/// top of it.
const THEME_WIDGET_SERVICE_PATH: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/ThemeWidgetControlViewService.xpc/Contents/MacOS/ThemeWidgetControlViewService";

/// The size class of the window-sharing indicator, in points (66 x 20
/// measured on macOS 26). The theme-widget service also hosts controls
/// inside full-size app windows, which this keeps unclassified.
const INDICATOR_WIDTH: std::ops::RangeInclusive<f64> = 32.0..=200.0;
const INDICATOR_HEIGHT: std::ops::RangeInclusive<f64> = 12.0..=40.0;

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

fn responsible_pid_for(pid: i32) -> i32 {
    if pid <= 0 {
        return -1;
    }
    unsafe { responsibility_get_pid_responsible_for_pid(pid) }
}

/// Ids of the window-sharing indicators, on screen or retained off screen
/// (issue #3909).
///
/// WindowServer describes an indicator exactly like an ordinary layer-0
/// window owned by the captured app. What sets it apart: it is
/// indicator-sized, and a window of AppKit's theme-widget service lies inside
/// its bounds. Every window is described, whatever `list_windows` was asked
/// to filter, because the service's window belongs to another process.
pub(crate) fn window_sharing_indicator_ids() -> HashSet<u32> {
    window_sharing_indicator_ids_in(&all_descriptions())
}

/// [`window_sharing_indicator_ids`] among windows already read.
pub(crate) fn window_sharing_indicator_ids_in(windows: &[WindowDescription]) -> HashSet<u32> {
    sharing_indicators_in(windows, is_theme_widget_service)
}

/// [`window_sharing_indicator_ids`] over a window list in any order: an
/// indicator-sized layer-0 window enclosing a window of the theme-widget
/// service, owned by another process. Only the owners of enclosed windows
/// are asked about.
fn sharing_indicators_in(
    windows: &[WindowDescription],
    mut is_theme_widget_service: impl FnMut(i32) -> bool,
) -> HashSet<u32> {
    let mut service_pids = HashMap::new();
    windows
        .iter()
        .filter(|host| indicator_shaped(host.layer, &host.bounds))
        .filter(|host| {
            windows.iter().any(|widget| {
                widget.pid != host.pid
                    && widget.window_id != host.window_id
                    && contains(&host.bounds, &widget.bounds)
                    && *service_pids
                        .entry(widget.pid)
                        .or_insert_with(|| is_theme_widget_service(widget.pid))
            })
        })
        .map(|host| host.window_id)
        .collect()
}

pub(crate) fn is_indicator_shaped(window: &WindowInfo) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

pub(crate) fn is_description_indicator_shaped(window: &WindowDescription) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

fn indicator_shaped(layer: i32, bounds: &WindowBounds) -> bool {
    layer == 0
        && INDICATOR_WIDTH.contains(&bounds.width)
        && INDICATOR_HEIGHT.contains(&bounds.height)
}

fn contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

const MAX_PANEL_SERVICE_CACHE_ENTRIES: usize = 2048;
const PANEL_SERVICE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPanelService {
    stamp: ProcessStartStamp,
    is_panel: bool,
    fetched_at: Instant,
    last_used: u64,
}

struct PanelServiceCache {
    clock: u64,
    entries: HashMap<i32, CachedPanelService>,
}

impl PanelServiceCache {
    fn new() -> Self {
        Self {
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn lookup(&mut self, pid: i32, stamp: ProcessStartStamp, now: Instant) -> Option<bool> {
        let entry = self.entries.get_mut(&pid)?;
        if entry.stamp != stamp
            || now
                .checked_duration_since(entry.fetched_at)
                .unwrap_or(Duration::ZERO)
                >= PANEL_SERVICE_CACHE_TTL
        {
            self.entries.remove(&pid);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.is_panel)
    }

    fn remember(&mut self, pid: i32, stamp: ProcessStartStamp, is_panel: bool, now: Instant) {
        if !self.entries.contains_key(&pid) && self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES
        {
            self.entries.retain(|_, entry| {
                now.checked_duration_since(entry.fetched_at)
                    .unwrap_or(Duration::ZERO)
                    < PANEL_SERVICE_CACHE_TTL
            });
            if self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES {
                if let Some((&oldest, _)) =
                    self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            pid,
            CachedPanelService {
                stamp,
                is_panel,
                fetched_at: now,
                last_used: self.clock,
            },
        );
    }
}

fn panel_service_cache() -> &'static Mutex<PanelServiceCache> {
    static CACHE: OnceLock<Mutex<PanelServiceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PanelServiceCache::new()))
}

fn path_is_open_save_panel_service(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && path.contains("/com.apple.appkit.xpc.openAndSavePanelService.xpc/")
}

fn is_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    mut get_stamp: impl FnMut(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
) -> bool {
    if pid <= 1 {
        return false;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp, now)
        {
            return hit;
        }
    }
    let Some(path) = executable_path(pid) else {
        return false;
    };
    let is_panel = path_is_open_save_panel_service(&path);
    // Re-read the start stamp after probing so PID reuse during
    // `proc_pidpath` cannot poison the cache for a replacement process.
    if let Some(stamp) = stamp {
        if get_stamp(pid) == Some(stamp) {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember(pid, stamp, is_panel, now);
        }
    }
    is_panel
}

/// Whether `pid` is AppKit's Open and Save Panel Service. Cached by
/// `(pid, kernel start stamp)` with bounded LRU eviction and a 60 s TTL so
/// PID reuse invalidates immediately without calling `proc_pidpath` on every
/// process for every click.
fn is_open_save_panel_service(pid: i32) -> bool {
    is_open_save_panel_service_with(
        panel_service_cache(),
        pid,
        Instant::now(),
        crate::ax::enablement::process_start_stamp,
        executable_for_pid,
    )
}

/// Return `true` when any process running as the current effective UID is
/// AppKit's `openAndSavePanelService` XPC helper (or `true` fail-closed if
/// `proc_listpids` fails). Avoids calling `CGWindowListCopyWindowInfo` for the
/// full non-desktop window list on every pixel click when no panel service is
/// alive.
fn current_user_pids() -> Option<Vec<i32>> {
    // `<sys/proc_info.h>`: `#define PROC_UID_ONLY 4`.
    const PROC_UID_ONLY: u32 = 4;
    unsafe extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let uid = unsafe { libc::geteuid() };
    current_user_pids_with(|buf| {
        let (ptr, len) = match buf {
            Some(slice) => (
                slice.as_mut_ptr().cast(),
                libc::c_int::try_from(std::mem::size_of_val(slice)).ok()?,
            ),
            None => (std::ptr::null_mut(), 0),
        };
        let ret = unsafe { proc_listpids(PROC_UID_ONLY, uid, ptr, len) };
        (ret >= 0).then_some(ret as usize)
    })
}

fn current_user_pids_with(
    mut query: impl FnMut(Option<&mut [i32]>) -> Option<usize>,
) -> Option<Vec<i32>> {
    let pid_size = std::mem::size_of::<i32>();
    let mut min_capacity = 0usize;
    // Retry once with a larger buffer if new processes spawned between sizing
    // and filling; fail closed (`None`) if still filled to capacity so trailing
    // PIDs can never be silently truncated.
    for slack in [32usize, 256usize] {
        let needed = query(None)?;
        if needed == 0 {
            return Some(Vec::new());
        }
        let capacity = needed
            .div_ceil(pid_size)
            .max(min_capacity)
            .checked_add(slack)?;
        let cap_bytes = capacity.checked_mul(pid_size)?;
        let _ = libc::c_int::try_from(cap_bytes).ok()?;
        let mut pids = vec![0i32; capacity];
        let written = query(Some(&mut pids))?;
        if written >= cap_bytes {
            min_capacity = capacity;
            continue;
        }
        pids.truncate(written / pid_size);
        pids.retain(|pid| *pid > 0);
        return Some(pids);
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RunningPanelServices {
    Pids(Vec<i32>),
    /// `proc_listpids` failed; callers must fail closed to the full window scan.
    Unknown,
    /// The caller's deadline expired before completing the PID scan.
    TimedOut,
}

fn filter_panel_service_pids_with(
    cache: &Mutex<PanelServiceCache>,
    pids: &[i32],
    now: Instant,
    mut get_stamp: impl FnMut(i32) -> Option<ProcessStartStamp>,
    mut executable_path: impl FnMut(i32) -> Option<String>,
    mut is_expired: impl FnMut() -> bool,
) -> Option<Vec<i32>> {
    if is_expired() {
        return None;
    }
    let mut stamped = Vec::with_capacity(pids.len());
    for (idx, &pid) in pids.iter().enumerate() {
        if idx & 31 == 0 && is_expired() {
            return None;
        }
        if pid > 1 {
            stamped.push((pid, get_stamp(pid)));
        }
    }
    if is_expired() {
        return None;
    }
    let mut panel_pids = Vec::new();
    let mut misses = Vec::new();
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        for &(pid, stamp) in &stamped {
            if let Some(stamp) = stamp {
                match guard.lookup(pid, stamp, now) {
                    Some(true) => panel_pids.push(pid),
                    Some(false) => {}
                    None => misses.push((pid, Some(stamp))),
                }
            } else {
                misses.push((pid, None));
            }
        }
    }
    if !misses.is_empty() {
        let mut to_remember = Vec::new();
        for (pid, stamp) in misses {
            if is_expired() {
                return None;
            }
            let Some(path) = executable_path(pid) else {
                continue;
            };
            let is_panel = path_is_open_save_panel_service(&path);
            if is_panel {
                panel_pids.push(pid);
            }
            // Re-read the start stamp after probing so PID reuse during
            // `proc_pidpath` cannot poison the cache for a replacement process.
            if let Some(stamp) = stamp {
                if get_stamp(pid) == Some(stamp) {
                    to_remember.push((pid, stamp, is_panel));
                }
            }
        }
        if !to_remember.is_empty() {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            for (pid, stamp, is_panel) in to_remember {
                guard.remember(pid, stamp, is_panel, now);
            }
        }
    }
    Some(panel_pids)
}

fn running_panel_service_pids_before(deadline: Option<Instant>) -> RunningPanelServices {
    let is_expired = || deadline.is_some_and(|d| Instant::now() >= d);
    if is_expired() {
        return RunningPanelServices::TimedOut;
    }
    let Some(pids) = current_user_pids() else {
        return RunningPanelServices::Unknown;
    };
    match filter_panel_service_pids_with(
        panel_service_cache(),
        &pids,
        Instant::now(),
        crate::ax::enablement::process_start_stamp,
        executable_for_pid,
        is_expired,
    ) {
        Some(panel_pids) => RunningPanelServices::Pids(panel_pids),
        None => RunningPanelServices::TimedOut,
    }
}

fn has_matching_panel_service_for_host(
    host_pid: i32,
    panel_pids: &[i32],
    mut responsible_for: impl FnMut(i32) -> i32,
) -> bool {
    if host_pid <= 1 || panel_pids.is_empty() {
        return false;
    }
    let host_resp = responsible_for(host_pid);
    panel_pids.iter().any(|&svc_pid| {
        if svc_pid <= 1 || svc_pid == host_pid {
            return false;
        }
        let svc_resp = responsible_for(svc_pid);
        svc_resp == host_pid || (host_resp > 1 && svc_resp == host_resp)
    })
}

fn is_theme_widget_service(pid: i32) -> bool {
    executable_for_pid(pid).as_deref() == Some(THEME_WIDGET_SERVICE_PATH)
}

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds. Only the owner of such a window is asked what it runs: asking
/// every process of the user costs more than the window list.
pub(crate) fn is_open_save_panel(window: &WindowDescription) -> bool {
    is_open_save_panel_in(&all_descriptions(), window, is_open_save_panel_service)
}

/// Verified `com.apple.appkit.xpc.openAndSavePanelService` window(s) that draw
/// a host app's panel frame (same layer and bounds, unique panel service PID,
/// matching process responsibility).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PanelServiceOverlay {
    pub(crate) pid: i32,
    pub(crate) window_ids: Vec<u32>,
    /// `true` when `responsibility_get_pid_responsible_for_pid(pid)` equals the
    /// host app's own PID directly rather than a shared ancestor PID (such as a
    /// parent launcher or test runner), and no other non-service child process
    /// sharing that same responsible root owns a window at identical
    /// `(layer, bounds)`.
    ///
    /// Note: macOS's `responsibility_get_pid_responsible_for_pid` returns the
    /// root responsible process of the TCC chain, not the direct XPC client, so
    /// a launcher (`Terminal`, an IDE, or a harness) also appears as the
    /// responsible root for a spawned child app's `openAndSavePanelService`.
    /// Callers must only trust `strictly_responsible == true` for the absent
    /// host-focus fallback after verifying the service's own `AXFocusedWindow`
    /// matches `window_ids`.
    pub(crate) strictly_responsible: bool,
}

impl PanelServiceOverlay {
    pub(crate) fn contains_window(&self, window_id: u32) -> bool {
        window_id != 0 && self.window_ids.contains(&window_id)
    }
}

/// Outcome of resolving a unique `openAndSavePanelService` overlay for
/// `(pid, window)`. Distinguishes an unavailable snapshot (null WindowServer
/// reply or elapsed deadline) from a confirmed absence so callers map
/// `Unavailable` to `Indeterminate` instead of `SheetInTransition`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PanelOverlayLookup {
    /// A unique verified overlay matches `(pid, window)`.
    Found(PanelServiceOverlay),
    /// No matching panel service is running, or no unique verified overlay exists.
    None,
    /// The window snapshot was unavailable or the scan deadline elapsed.
    Unavailable,
}

/// Snapshot of all non-desktop WindowServer windows (including off-screen
/// windows, because WindowServer reports `openAndSavePanelService` windows as
/// not on screen even while the panel is visible).
#[derive(Clone)]
pub(crate) enum PanelOverlayWindows {
    /// No `openAndSavePanelService` process compatible with the target host app
    /// is running for the current user.
    NoServiceRunning,
    /// Full non-desktop window snapshot across all layers (shared across
    /// strictly concurrent single-flight callers).
    Windows(Arc<[WindowDescription]>),
    /// `CGWindowListCopyWindowInfo` returned null or the caller's deadline
    /// expired; callers must fail closed.
    Unavailable,
}

fn panel_overlay_windows_for_host_with(
    host_pid: i32,
    mut is_expired: impl FnMut() -> bool,
    scan_services: impl FnOnce() -> RunningPanelServices,
    responsible_for: impl FnMut(i32) -> i32,
    fetch_windows: impl FnOnce() -> Option<Arc<[WindowDescription]>>,
) -> PanelOverlayWindows {
    if is_expired() {
        return PanelOverlayWindows::Unavailable;
    }
    if host_pid <= 1 {
        return PanelOverlayWindows::NoServiceRunning;
    }
    match scan_services() {
        RunningPanelServices::Pids(pids) => {
            if !has_matching_panel_service_for_host(host_pid, &pids, responsible_for) {
                return PanelOverlayWindows::NoServiceRunning;
            }
        }
        RunningPanelServices::Unknown => {
            // Fail closed to the full WindowServer snapshot when `proc_listpids` fails.
        }
        RunningPanelServices::TimedOut => return PanelOverlayWindows::Unavailable,
    }
    if is_expired() {
        return PanelOverlayWindows::Unavailable;
    }
    match fetch_windows() {
        Some(windows) => PanelOverlayWindows::Windows(windows),
        None => PanelOverlayWindows::Unavailable,
    }
}

/// Fetch a single-flight, cache-fenced, deadline-bounded [`PanelOverlayWindows`]
/// snapshot for `host_pid`. Skips `CGWindowListCopyWindowInfo` completely when
/// no running `openAndSavePanelService` matches `host_pid`'s responsibility
/// chain, and returns [`PanelOverlayWindows::Unavailable`] without invoking
/// `proc_listpids` or WindowServer once `deadline` has elapsed.
pub(crate) fn panel_overlay_windows_for_host_checked(
    host_pid: i32,
    deadline: Instant,
) -> PanelOverlayWindows {
    panel_overlay_windows_for_host_with(
        host_pid,
        || Instant::now() >= deadline,
        || running_panel_service_pids_before(Some(deadline)),
        responsible_pid_for,
        || all_non_desktop_descriptions_shared(Some(deadline)),
    )
}

fn panel_service_responsibility(
    host_pid: i32,
    candidate_pid: i32,
    mut responsible_for: impl FnMut(i32) -> i32,
) -> Option<bool> {
    // Reject invalid PIDs and PID 1 (`launchd`) on both sides so unrelated
    // processes cannot claim strict or shared responsibility.
    if host_pid <= 1 || candidate_pid <= 1 || host_pid == candidate_pid {
        return None;
    }
    let candidate_resp = responsible_for(candidate_pid);
    if candidate_resp == host_pid {
        return Some(true);
    }
    let host_resp = responsible_for(host_pid);
    // Reject PID 1 (`launchd`) and invalid PIDs so unrelated apps cannot match.
    (host_resp > 1 && candidate_resp == host_resp).then_some(false)
}

fn windows_may_share_space(
    host_wid: u32,
    other_wid: u32,
    space_query: &std::cell::OnceCell<Option<crate::input::skylight::SpaceQuery>>,
    host_spaces: &std::cell::OnceCell<Option<Vec<u64>>>,
) -> bool {
    if crate::input::skylight::SpaceQuery::cached_all_displays_single_space() {
        return true;
    }
    let Some(query) = space_query
        .get_or_init(crate::input::skylight::SpaceQuery::new)
        .as_ref()
    else {
        return true;
    };
    if query.all_displays_single_space() {
        return true;
    }
    let Some(hs) = host_spaces
        .get_or_init(|| query.window_space_ids(host_wid))
        .as_deref()
        .filter(|ids| !ids.is_empty())
    else {
        return true;
    };
    let Some(os) = query.window_space_ids(other_wid) else {
        return true;
    };
    if os.is_empty() {
        return true;
    }
    os.iter().any(|id| hs.contains(id))
}

fn panel_service_overlay_in(
    windows: &[WindowDescription],
    pid: i32,
    window: u32,
    mut match_panel_for_app: impl FnMut(i32) -> Option<bool>,
    mut is_responsible_child: impl FnMut(i32) -> bool,
    mut may_share_space: impl FnMut(u32, u32) -> bool,
) -> Option<PanelServiceOverlay> {
    if pid <= 1 || window == 0 {
        return None;
    }
    let host = windows
        .iter()
        .find(|w| w.window_id == window && w.pid == pid)?;
    if host.bounds.width <= 1.0 || host.bounds.height <= 1.0 {
        return None;
    }
    let mut matched: Option<PanelServiceOverlay> = None;
    let mut has_same_pid_stacked = false;
    let mut competing_non_service_pids: Vec<i32> = Vec::new();
    for candidate in windows
        .iter()
        .filter(|w| w.window_id != window && w.layer == host.layer && w.bounds == host.bounds)
    {
        if candidate.pid == pid {
            if candidate.is_on_screen && candidate.alpha > 0.0 {
                has_same_pid_stacked = true;
            }
            continue;
        }
        let Some(strictly_responsible) = match_panel_for_app(candidate.pid) else {
            if candidate.pid > 1 && !competing_non_service_pids.contains(&candidate.pid) {
                competing_non_service_pids.push(candidate.pid);
            }
            continue;
        };
        if !may_share_space(host.window_id, candidate.window_id) {
            continue;
        }
        match &mut matched {
            None => {
                matched = Some(PanelServiceOverlay {
                    pid: candidate.pid,
                    window_ids: vec![candidate.window_id],
                    strictly_responsible,
                });
            }
            Some(overlay) if overlay.pid == candidate.pid => {
                if !overlay.window_ids.contains(&candidate.window_id) {
                    overlay.window_ids.push(candidate.window_id);
                }
            }
            Some(_) => return None,
        }
    }
    let mut overlay = matched?;
    // Two visible host windows of the same PID stacked at identical
    // `(layer, bounds)` make overlay-to-sheet attribution ambiguous (fail closed).
    if has_same_pid_stacked {
        return None;
    }
    // `responsibility_get_pid_responsible_for_pid` returns the root responsible
    // process of the TCC chain (e.g. a launcher, IDE, or harness), not the
    // direct XPC client. If another non-service process sharing `pid` as its
    // responsible root also owns a window at identical `(layer, bounds)` (even
    // off-screen / on another Space), downgrade `strictly_responsible` to
    // `false` so the launcher cannot treat a child app's panel service as its
    // own during the absent-host-focus fallback.
    if overlay.strictly_responsible
        && competing_non_service_pids
            .into_iter()
            .any(&mut is_responsible_child)
    {
        overlay.strictly_responsible = false;
    }
    Some(overlay)
}

/// Resolve the unique `openAndSavePanelService` overlay window(s) shadowing
/// `(pid, window)` from a cached [`PanelOverlayWindows`] snapshot.
pub(crate) fn panel_service_overlay_from(
    overlay_windows: &PanelOverlayWindows,
    pid: i32,
    window: u32,
) -> PanelOverlayLookup {
    if window == 0 || pid <= 1 {
        return PanelOverlayLookup::None;
    }
    let windows = match overlay_windows {
        PanelOverlayWindows::NoServiceRunning => return PanelOverlayLookup::None,
        PanelOverlayWindows::Unavailable => return PanelOverlayLookup::Unavailable,
        PanelOverlayWindows::Windows(windows) => windows,
    };
    let space_query = std::cell::OnceCell::new();
    let host_spaces = std::cell::OnceCell::new();
    match panel_service_overlay_in(
        windows,
        pid,
        window,
        |candidate| {
            if !is_open_save_panel_service(candidate) {
                return None;
            }
            panel_service_responsibility(pid, candidate, responsible_pid_for)
        },
        |other_pid| responsible_pid_for(other_pid) == pid,
        |host_wid, other_wid| {
            windows_may_share_space(host_wid, other_wid, &space_query, &host_spaces)
        },
    ) {
        Some(overlay) => PanelOverlayLookup::Found(overlay),
        None => PanelOverlayLookup::None,
    }
}

fn window_shadowed_by_panel_service_in(
    windows: &[WindowDescription],
    window: &WindowDescription,
    mut is_panel_service: impl FnMut(i32) -> bool,
    mut matches_responsibility: impl FnMut(i32, i32) -> bool,
) -> bool {
    windows.iter().any(|other| {
        other.pid != window.pid
            && (other.layer == window.layer || other.layer == MODAL_PANEL_LAYER)
            && other.bounds == window.bounds
            && is_panel_service(other.pid)
            && matches_responsibility(window.pid, other.pid)
    })
}

fn window_has_panel_overlay_in_snapshot_with(
    windows: &[WindowDescription],
    window: &WindowDescription,
    mut is_panel_service: impl FnMut(i32) -> bool,
    matches_responsibility: impl FnMut(i32, i32) -> bool,
) -> bool {
    if is_panel_service(window.pid) {
        return true;
    }
    // Re-resolve `window` inside `windows` (same snapshot `T2`) before comparing
    // `(layer, bounds)` so a moving/animating unparented sheet cannot miss its
    // overlay due to `T1` (`on_screen`) vs `T2` (full overlay) snapshot skew.
    // Fail closed (`true`) if `window` disappeared between snapshots or was
    // promoted to the modal-panel layer.
    let Some(current) = windows
        .iter()
        .find(|w| w.window_id == window.window_id && w.pid == window.pid)
    else {
        return true;
    };
    if current.layer == MODAL_PANEL_LAYER {
        return true;
    }
    window_shadowed_by_panel_service_in(windows, current, is_panel_service, matches_responsibility)
}

/// Whether `window` is an Open/Save panel service window or is shadowed in
/// `windows` (same snapshot) by a responsibility-compatible
/// `openAndSavePanelService` window with identical bounds (same or modal-panel
/// layer). Reuses the caller's `windows` slice without issuing another
/// WindowServer enumeration.
pub(crate) fn window_has_open_save_panel_service_overlay(
    windows: &[WindowDescription],
    window: &WindowDescription,
) -> bool {
    is_open_save_panel_service(window.pid)
        || window_shadowed_by_panel_service_in(
            windows,
            window,
            is_open_save_panel_service,
            |host_pid, svc_pid| {
                panel_service_responsibility(host_pid, svc_pid, responsible_pid_for).is_some()
            },
        )
}

/// Like [`window_has_open_save_panel_service_overlay`], re-resolving `window`
/// inside `windows` (a distinct, later snapshot) by `(window_id, pid)` before
/// comparing `(layer, bounds)` to avoid two-snapshot bounds skew.
pub(crate) fn window_has_open_save_panel_service_overlay_in_snapshot(
    windows: &[WindowDescription],
    window: &WindowDescription,
) -> bool {
    window_has_panel_overlay_in_snapshot_with(
        windows,
        window,
        is_open_save_panel_service,
        |host_pid, svc_pid| {
            panel_service_responsibility(host_pid, svc_pid, responsible_pid_for).is_some()
        },
    )
}

fn is_open_save_panel_in(
    windows: &[WindowDescription],
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
) -> bool {
    is_panel_service(window.pid)
        || windows.iter().any(|other| {
            other.pid != window.pid && other.bounds == window.bounds && is_panel_service(other.pid)
        })
}

/// Chrome can own the frame while AppKit's Open and Save Panel Service
/// draws the field and receives its keys. Match the focused frame only.
///
/// The service's windows are read from the full window list: WindowServer
/// does not report them as on screen even while the panel is showing (seen on
/// a macOS 26.5 guest), so an on-screen-only list never finds them.
pub(crate) fn panel_key_recipient(pid: i32, window: u32) -> Option<i32> {
    let mut windows = all_descriptions();
    windows.retain(|window| window.layer == 0);
    panel_key_recipient_in(&windows, pid, window, |candidate| {
        let app = unsafe { responsibility_get_pid_responsible_for_pid(candidate) };
        app == pid && is_open_save_panel_service(candidate)
    })
}

fn panel_key_recipient_in(
    windows: &[WindowDescription],
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let host = windows
        .iter()
        .find(|w| w.window_id == window && w.pid == pid)?;
    let mut matches = windows.iter().filter(|w| {
        w.pid != pid && w.layer == host.layer && w.bounds == host.bounds && is_panel_for_app(w.pid)
    });
    let recipient = matches.next()?.pid;
    matches.all(|w| w.pid == recipient).then_some(recipient)
}

/// Where the keys for a sheet of `pid` really go: the Open and Save Panel
/// Service drawing it over the app's own frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelRoute {
    pub(crate) recipient: i32,
    sheet: u32,
}

/// The sheet whose service may take the keys: the app's focused window, when
/// it is the addressed `window` (or none was addressed), and, with
/// `sheet_only`, when it is a sheet of another window. The last check keeps an
/// ordinary window from paying for a window-list read on every key.
fn panel_sheet(
    focused: crate::ax::exact_target::AxWindowId,
    window: Option<u32>,
    sheet_only: bool,
) -> Option<u32> {
    if window.is_some_and(|w| !focused.is(w)) || (sheet_only && focused.own == focused.root) {
        return None;
    }
    Some(focused.own)
}

impl PanelRoute {
    pub(crate) fn find(pid: i32, window: Option<u32>, sheet_only: bool) -> Option<Self> {
        Self::find_with_focused(pid, window, sheet_only, None)
    }

    /// Like [`Self::find`], reusing `cached_focused` when the caller just read
    /// `AXFocusedWindow` under the same connected `DesktopState` epoch.
    pub(crate) fn find_with_focused(
        pid: i32,
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
    ) -> Option<Self> {
        Self::find_with_focused_and(
            window,
            sheet_only,
            cached_focused,
            || crate::ax::bindings::focused_window_id_of_pid(pid),
            |sheet| panel_key_recipient(pid, sheet),
        )
    }

    fn find_with_focused_and(
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
        read_focused: impl FnOnce() -> Option<crate::ax::exact_target::AxWindowId>,
        resolve_recipient: impl FnOnce(u32) -> Option<i32>,
    ) -> Option<Self> {
        let focused = cached_focused.or_else(read_focused)?;
        let sheet = panel_sheet(focused, window, sheet_only)?;
        resolve_recipient(sheet).map(|recipient| Self { recipient, sheet })
    }

    /// The same sheet is still the app's focused window. Checked before each
    /// key, so a panel that closed mid-send stops the send.
    pub(crate) fn holds(&self, pid: i32, window: Option<u32>) -> bool {
        crate::ax::bindings::focused_window_id_of_pid(pid).is_some_and(|focused| {
            focused.own == self.sheet && window.is_none_or(|w| focused.is(w))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{super::tests::cover_window, *};

    fn sized(window_id: u32, pid: i32, x: f64, y: f64, side: (f64, f64)) -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x,
                y,
                width: side.0,
                height: side.1,
            },
            ..cover_window(window_id, pid, 0, 1.0, 0.0)
        }
    }

    /// The roster measured in issue #3909: TextEdit's real window, the 66x20
    /// indicator in front of it, and the theme-widget service's 14x14 control
    /// on the indicator. Only the indicator is classified.
    #[test]
    fn the_window_hosting_a_theme_widget_is_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let windows = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10871, TEXTEDIT, 100., 200., (66., 20.)),
            sized(10870, TEXTEDIT, 0., 0., (800., 600.)),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, HashSet::from([10871]));

        // Without the service no window is an indicator, and a widget no
        // window contains marks none.
        assert!(sharing_indicators_in(&windows, |_| false).is_empty());
        let stray = [
            sized(20, SERVICE, 2000., 2000., (14., 14.)),
            windows[2].clone(),
        ];
        assert!(sharing_indicators_in(&stray, |pid| pid == SERVICE).is_empty());
    }

    /// The service also hosts controls inside ordinary app windows (four on
    /// the roster measured in #3910). A full-size host, or one off layer 0,
    /// is not an indicator.
    /// #3910 measured the indicator while macOS retained it off screen; it
    /// is classified the same way, whatever order the windows come in.
    #[test]
    fn an_off_screen_indicator_is_still_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let windows = [
            off(sized(10870, TEXTEDIT, 0., 0., (800., 600.))),
            off(sized(10871, TEXTEDIT, 100., 200., (66., 20.))),
            off(sized(20, SERVICE, 103., 203., (14., 14.))),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, HashSet::from([10871]));
    }

    #[test]
    fn a_full_size_or_accessory_host_is_not_a_sharing_indicator() {
        const APP: i32 = 758;
        const SERVICE: i32 = 900;
        let full_size = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10870, APP, 0., 0., (800., 600.)),
        ];
        assert!(sharing_indicators_in(&full_size, |pid| pid == SERVICE).is_empty());
        let accessory = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            WindowDescription {
                layer: 3,
                ..sized(10871, APP, 100., 200., (66., 20.))
            },
        ];
        assert!(sharing_indicators_in(&accessory, |pid| pid == SERVICE).is_empty());
    }

    #[test]
    fn panel_keys_require_a_unique_service_over_the_addressed_frame() {
        let mut frame = cover_window(20684, 800, MODAL_PANEL_LAYER, 1.0, 0.0);
        frame.bounds.x = -1200.;
        let mut service = frame.clone();
        service.window_id = 20685;
        service.pid = 900;
        let mut windows = vec![cover_window(11, 800, 0, 1.0, 0.0), frame, service];
        let recipient = |rows: &[WindowDescription], id| {
            panel_key_recipient_in(rows, 800, id, |pid| pid == 900)
        };
        assert_eq!(recipient(&windows, 20684), Some(900));
        assert_eq!(recipient(&windows, 11), None);
        assert_eq!(recipient(&windows, 20685), None);
        assert_eq!(
            panel_key_recipient_in(&windows, 800, 20684, |_| false),
            None
        );
        windows[2].bounds.x += 1.;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].bounds.x -= 1.;
        windows[2].layer = 0;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].layer = MODAL_PANEL_LAYER;
        let mut other = windows[2].clone();
        other.pid = 901;
        other.window_id = 20686;
        windows.push(other);
        assert_eq!(panel_key_recipient_in(&windows, 800, 20684, |_| true), None);
    }

    #[test]
    fn a_window_the_panel_service_shadows_is_an_open_save_panel() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let service = |pid| pid == SERVICE;
        let target = cover_window(1, APP, 0, 1.0, 0.0);
        let mut shadow = WindowDescription {
            app_name: "Open and Save Panel Service".into(),
            // WindowServer omits the on-screen flag on the panel service's shadow window.
            is_on_screen: false,
            ..cover_window(2, SERVICE, 0, 1.0, 0.0)
        };
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));

        // Raw descriptions keep non-layer-0 windows; a higher-layer panel service
        // shadow at the same bounds still fails closed.
        shadow.layer = MODAL_PANEL_LAYER;
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));
        shadow.layer = 0;

        // Same-PID siblings sharing the bounds do not mark the window as a panel.
        let same_pid = cover_window(3, APP, 0, 1.0, 0.0);
        assert!(!is_open_save_panel_in(&[same_pid], &target, service));

        // Unmatched bounds do not match and never probe `is_panel_service`.
        shadow.bounds.x += 1.0;
        let probed = std::cell::RefCell::new(Vec::new());
        assert!(!is_open_save_panel_in(&[shadow.clone()], &target, |pid| {
            probed.borrow_mut().push(pid);
            pid == SERVICE
        }));
        assert_eq!(probed.into_inner(), vec![APP]);

        // Other apps' windows of the same bounds do not match.
        shadow.bounds.x -= 1.0;
        shadow.pid = 30;
        assert!(!is_open_save_panel_in(&[shadow], &target, service));

        // The service's own window needs no shadow.
        let owned = WindowDescription {
            pid: SERVICE,
            ..target
        };
        assert!(is_open_save_panel_in(&[], &owned, service));
    }

    #[test]
    fn panel_service_cache_hits_and_invalidates_on_pid_reuse_ttl_and_capacity() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
             com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/\
             com.apple.appkit.xpc.openAndSavePanelService";
        let safari_path = "/Applications/Safari.app/Contents/MacOS/Safari";

        for pid in [0, 1] {
            assert!(!is_open_save_panel_service_with(
                &cache,
                pid,
                t0,
                |_| panic!("pid <= 1 must not query stamp"),
                |_| panic!("pid <= 1 must not query path"),
            ));
        }
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0,
            |_| Some((1, 2)),
            |_| Some(safari_path.to_owned()),
        ));
        // Same (pid, stamp) within TTL returns cached negative result.
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(30),
            |_| Some((1, 2)),
            |_| panic!("cached negative panel service result must hit"),
        ));
        // PID reuse (different start stamp) invalidates immediately.
        assert!(is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(31),
            |_| Some((1, 3)),
            |_| Some(panel_path.to_owned()),
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(60),
            |_| Some((1, 3)),
            |_| panic!("cached positive panel service result must hit"),
        ));
        // TTL expiry refreshes even when stamp is unchanged.
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(91),
            |_| Some((1, 3)),
            |_| Some(safari_path.to_owned()),
        ));
        // PID reuse during `proc_pidpath` is not cached.
        let reused_stamp = std::cell::Cell::new((5u64, 102u64));
        assert!(is_open_save_panel_service_with(
            &cache,
            102,
            t0,
            |_| Some(reused_stamp.get()),
            |_| {
                reused_stamp.set((6, 102));
                Some(panel_path.to_owned())
            },
        ));
        assert!(!cache.lock().unwrap().entries.contains_key(&102));
        // Missing executable path is not cached.
        assert!(!is_open_save_panel_service_with(
            &cache,
            101,
            t0,
            |_| Some((9, 9)),
            |_| None,
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            101,
            t0,
            |_| Some((9, 9)),
            |_| Some(panel_path.to_owned()),
        ));
        // LRU capacity eviction keeps cache bounded.
        let mut guard = cache.lock().unwrap();
        guard.entries.clear();
        for pid in 1..=(MAX_PANEL_SERVICE_CACHE_ENTRIES as i32 + 1) {
            guard.remember(pid, (1, pid as u64), false, t0);
        }
        assert_eq!(guard.entries.len(), MAX_PANEL_SERVICE_CACHE_ENTRIES);
        assert!(!guard.entries.contains_key(&1));
    }

    #[test]
    fn current_user_pids_retries_on_full_buffer_and_fails_closed() {
        let pid_size = std::mem::size_of::<i32>();

        // Fits on first try; filters non-positive PIDs.
        let ok = current_user_pids_with(|buf| match buf {
            None => Some(2 * pid_size),
            Some(slice) => {
                slice[0] = 0;
                slice[1] = -3;
                slice[2] = 42;
                Some(3 * pid_size)
            }
        });
        assert_eq!(ok, Some(vec![42]));

        // Full buffer on first attempt retries with a strictly larger buffer.
        let mut seen_caps = Vec::new();
        let retried = current_user_pids_with(|buf| match buf {
            None => Some(4 * pid_size),
            Some(slice) => {
                seen_caps.push(slice.len());
                if seen_caps.len() == 1 {
                    Some(std::mem::size_of_val(slice))
                } else {
                    slice[0] = 99;
                    Some(pid_size)
                }
            }
        });
        assert_eq!(retried, Some(vec![99]));
        assert_eq!(seen_caps.len(), 2);
        assert!(seen_caps[1] > seen_caps[0]);

        // Full buffer on both attempts fails closed (`None`).
        let mut attempts = 0usize;
        let truncated = current_user_pids_with(|buf| match buf {
            None => Some(4 * pid_size),
            Some(slice) => {
                attempts += 1;
                Some(std::mem::size_of_val(slice))
            }
        });
        assert_eq!(attempts, 2);
        assert_eq!(truncated, None);

        // Query error fails closed.
        assert_eq!(current_user_pids_with(|_| None), None);
    }

    fn surface(
        window_id: u32,
        pid: i32,
        title: &str,
        layer: i32,
        x: f64,
        y: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Google Chrome".into(),
            title: title.into(),
            bounds: WindowBounds {
                x,
                y,
                width: 200.,
                height: 100.,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    #[test]
    fn panel_service_responsibility_and_overlay_matching_fail_closed() {
        // Direct responsible PID is strict; shared non-launchd ancestor is non-strict.
        assert_eq!(panel_service_responsibility(800, 900, |_| 800), Some(true));
        assert_eq!(panel_service_responsibility(800, 900, |_| 500), Some(false));
        assert_eq!(panel_service_responsibility(800, 900, |_| 1), None);
        assert_eq!(panel_service_responsibility(800, 900, |_| 0), None);
        assert_eq!(panel_service_responsibility(800, 800, |_| 800), None);
        // PID <= 1 (including `launchd` PID 1) is rejected on both sides.
        assert_eq!(panel_service_responsibility(1, 900, |_| 1), None);
        assert_eq!(panel_service_responsibility(0, 900, |_| 0), None);
        assert_eq!(panel_service_responsibility(800, 1, |_| 800), None);
        assert_eq!(
            panel_service_responsibility(800, 900, |p| if p == 800 { 800 } else { 777 }),
            None
        );

        let no_child = |_: i32| false;
        let same_space = |_: u32, _: u32| true;

        let mut host = surface(43, 800, "Save", 0, 100.0, 200.0);
        host.bounds.width = 370.0;
        host.bounds.height = 182.0;
        let mut service = host.clone();
        service.window_id = 44;
        service.pid = 900;
        service.is_on_screen = false;
        let mut helper = service.clone();
        helper.window_id = 49;
        helper.bounds.width = 500.0;
        helper.bounds.height = 500.0;

        // Off-screen matching overlay is returned without unrelated same-PID helper.
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), service.clone(), helper],
                800,
                43,
                |p| (p == 900).then_some(true),
                no_child,
                same_space,
            ),
            Some(PanelServiceOverlay {
                pid: 900,
                window_ids: vec![44],
                strictly_responsible: true,
            })
        );

        // Modal-panel layer also matches (not restricted to layer 0).
        let mut modal_host = host.clone();
        modal_host.layer = MODAL_PANEL_LAYER;
        let mut modal_service = service.clone();
        modal_service.layer = MODAL_PANEL_LAYER;
        assert_eq!(
            panel_service_overlay_in(
                &[modal_host, modal_service],
                800,
                43,
                |p| (p == 900).then_some(false),
                no_child,
                same_space,
            ),
            Some(PanelServiceOverlay {
                pid: 900,
                window_ids: vec![44],
                strictly_responsible: false,
            })
        );

        // Multiple windows owned by the same service PID at identical bounds collect cleanly
        // when there is only a single visible host window at those bounds.
        let mut service_dup = service.clone();
        service_dup.window_id = 45;
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), service.clone(), service_dup],
                800,
                43,
                |p| (p == 900).then_some(true),
                no_child,
                same_space,
            ),
            Some(PanelServiceOverlay {
                pid: 900,
                window_ids: vec![44, 45],
                strictly_responsible: true,
            })
        );

        // Two visible same-PID host windows stacked at identical `(layer, bounds)` fail closed.
        let mut stacked_host = host.clone();
        stacked_host.window_id = 47;
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), stacked_host.clone(), service.clone()],
                800,
                43,
                |p| (p == 900).then_some(true),
                no_child,
                same_space,
            ),
            None
        );
        // Off-screen or transparent same-PID duplicate does not trigger stacked-sheet ambiguity.
        stacked_host.is_on_screen = false;
        assert!(panel_service_overlay_in(
            &[host.clone(), stacked_host.clone(), service.clone()],
            800,
            43,
            |p| (p == 900).then_some(true),
            no_child,
            same_space,
        )
        .is_some());
        stacked_host.is_on_screen = true;
        stacked_host.alpha = 0.0;
        assert!(panel_service_overlay_in(
            &[host.clone(), stacked_host, service.clone()],
            800,
            43,
            |p| (p == 900).then_some(true),
            no_child,
            same_space,
        )
        .is_some());

        // Launcher/ancestor-as-host: when a non-service child process sharing `host`
        // as its responsible root also owns a window at identical `(layer, bounds)`
        // (even off-screen on another Space), downgrade `strictly_responsible` to `false`.
        let mut launcher_host = host.clone();
        launcher_host.pid = 500;
        let mut child_app_win = host.clone();
        child_app_win.window_id = 70;
        child_app_win.pid = 800;
        child_app_win.is_on_screen = false;
        assert_eq!(
            panel_service_overlay_in(
                &[launcher_host.clone(), child_app_win, service.clone()],
                500,
                43,
                |p| (p == 900).then_some(true),
                |other| other == 800,
                same_space,
            ),
            Some(PanelServiceOverlay {
                pid: 900,
                window_ids: vec![44],
                strictly_responsible: false,
            })
        );
        // An unrelated non-service app at identical bounds does not downgrade strictness.
        let mut unrelated_win = host.clone();
        unrelated_win.window_id = 71;
        unrelated_win.pid = 700;
        assert_eq!(
            panel_service_overlay_in(
                &[launcher_host, unrelated_win, service.clone()],
                500,
                43,
                |p| (p == 900).then_some(true),
                |other| other == 800,
                same_space,
            ),
            Some(PanelServiceOverlay {
                pid: 900,
                window_ids: vec![44],
                strictly_responsible: true,
            })
        );

        // Candidate proven on a disjoint Space is skipped.
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), service.clone()],
                800,
                43,
                |p| (p == 900).then_some(true),
                no_child,
                |_, _| false,
            ),
            None
        );

        // Mismatched layer, non-panel PID, or degenerate host bounds fail closed.
        let mut wrong_layer = service.clone();
        wrong_layer.layer = MODAL_PANEL_LAYER;
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), wrong_layer],
                800,
                43,
                |p| (p == 900).then_some(true),
                no_child,
                same_space,
            ),
            None
        );
        assert_eq!(
            panel_service_overlay_in(
                &[host.clone(), service.clone()],
                800,
                43,
                |_| None,
                no_child,
                same_space,
            ),
            None
        );
        let mut tiny = host.clone();
        tiny.bounds.width = 1.0;
        let mut tiny_svc = tiny.clone();
        tiny_svc.window_id = 45;
        tiny_svc.pid = 900;
        assert_eq!(
            panel_service_overlay_in(
                &[tiny, tiny_svc],
                800,
                43,
                |_| Some(true),
                no_child,
                same_space
            ),
            None
        );

        // Two distinct matching panel service PIDs are ambiguous -> None.
        let mut other_service = service.clone();
        other_service.window_id = 46;
        other_service.pid = 901;
        assert_eq!(
            panel_service_overlay_in(
                &[host, service, other_service],
                800,
                43,
                |_| Some(true),
                no_child,
                same_space,
            ),
            None
        );

        // `panel_service_overlay_from` preserves `Unavailable` separately from `None`.
        assert_eq!(
            panel_service_overlay_from(&PanelOverlayWindows::Unavailable, 800, 43),
            PanelOverlayLookup::Unavailable
        );
        assert_eq!(
            panel_service_overlay_from(&PanelOverlayWindows::NoServiceRunning, 800, 43),
            PanelOverlayLookup::None
        );
        assert_eq!(
            panel_service_overlay_from(&PanelOverlayWindows::Unavailable, 1, 43),
            PanelOverlayLookup::None
        );
        assert_eq!(
            panel_service_overlay_from(&PanelOverlayWindows::Unavailable, 800, 0),
            PanelOverlayLookup::None
        );
    }

    #[test]
    fn panel_overlay_scan_filters_responsibility_batches_cache_and_bounds_deadlines() {
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
             com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/\
             com.apple.appkit.xpc.openAndSavePanelService";
        let app_path = "/Applications/TextEdit.app/Contents/MacOS/TextEdit";

        // Batched lookup skips PID <= 1, resolves misses, and avoids `executable_path` on hits.
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let pids = [0, 1, 100, 200, 300];
        let path_calls = std::cell::Cell::new(0usize);
        let found = filter_panel_service_pids_with(
            &cache,
            &pids,
            t0,
            |pid| Some((1, pid as u64)),
            |pid| {
                path_calls.set(path_calls.get() + 1);
                Some(if pid == 200 { panel_path } else { app_path }.to_owned())
            },
            || false,
        );
        assert_eq!(found, Some(vec![200]));
        assert_eq!(path_calls.get(), 3);

        // Warm hit: zero `executable_path` calls.
        let found_cached = filter_panel_service_pids_with(
            &cache,
            &pids,
            t0 + Duration::from_secs(10),
            |pid| Some((1, pid as u64)),
            |_| panic!("warm batched cache must not call executable_path"),
            || false,
        );
        assert_eq!(found_cached, Some(vec![200]));

        // PID reuse during `proc_pidpath` is not cached.
        let reused_stamp = std::cell::Cell::new((1u64, 400u64));
        let reused = filter_panel_service_pids_with(
            &cache,
            &[400],
            t0,
            |_| Some(reused_stamp.get()),
            |_| {
                reused_stamp.set((2, 400));
                Some(panel_path.to_owned())
            },
            || false,
        );
        assert_eq!(reused, Some(vec![400]));
        assert!(!cache.lock().unwrap().entries.contains_key(&400));

        // Expired deadline returns `None` without touching `get_stamp` or `executable_path`.
        assert_eq!(
            filter_panel_service_pids_with(
                &cache,
                &pids,
                t0,
                |_| panic!("must not read stamps once expired"),
                |_| panic!("must not read paths once expired"),
                || true,
            ),
            None
        );

        // `panel_overlay_windows_for_host_with`: expired deadline -> Unavailable, zero scans.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || true,
                || panic!("must not scan services when expired"),
                |_| panic!("must not query responsibility when expired"),
                || panic!("must not fetch windows when expired"),
            ),
            PanelOverlayWindows::Unavailable
        ));

        // `host_pid <= 1` -> NoServiceRunning, zero scans.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                1,
                || false,
                || panic!("must not scan services for pid <= 1"),
                |_| panic!("must not query responsibility for pid <= 1"),
                || panic!("must not fetch windows for pid <= 1"),
            ),
            PanelOverlayWindows::NoServiceRunning
        ));

        // No running panel services -> skips both responsibility and full window list.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || false,
                || RunningPanelServices::Pids(Vec::new()),
                |_| panic!("must not query responsibility when no service runs"),
                || panic!("must not fetch windows when no service runs"),
            ),
            PanelOverlayWindows::NoServiceRunning
        ));

        // Unrelated app's panel service -> skips full window list completely.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || false,
                || RunningPanelServices::Pids(vec![601]),
                |p| if p == 601 { 600 } else { p },
                || panic!("must not fetch windows for unrelated app's panel service"),
            ),
            PanelOverlayWindows::NoServiceRunning
        ));

        // Shared `launchd` PID 1 ancestor -> skips full window list.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || false,
                || RunningPanelServices::Pids(vec![601]),
                |_| 1,
                || panic!("must not match launchd PID 1 as shared ancestor"),
            ),
            PanelOverlayWindows::NoServiceRunning
        ));

        // Matching direct or shared non-launchd panel service -> fetches windows.
        for resp in [800, 500] {
            let fetched = std::cell::Cell::new(false);
            let res = panel_overlay_windows_for_host_with(
                800,
                || false,
                || RunningPanelServices::Pids(vec![900]),
                |_| resp,
                || {
                    fetched.set(true);
                    Some(Arc::from([]))
                },
            );
            assert!(fetched.get());
            assert!(matches!(res, PanelOverlayWindows::Windows(_)));
        }

        // `proc_listpids` failure (`Unknown`) fails closed to `fetch_windows`; null -> `Unavailable`.
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || false,
                || RunningPanelServices::Unknown,
                |_| 800,
                || None,
            ),
            PanelOverlayWindows::Unavailable
        ));

        // Deadline expiring right after `scan_services` skips `fetch_windows`.
        let step = std::cell::Cell::new(0usize);
        assert!(matches!(
            panel_overlay_windows_for_host_with(
                800,
                || {
                    let s = step.get();
                    step.set(s + 1);
                    s >= 1
                },
                || RunningPanelServices::Pids(vec![900]),
                |_| 800,
                || panic!("must not fetch windows after deadline expired"),
            ),
            PanelOverlayWindows::Unavailable
        ));
    }

    #[test]
    fn panel_overlay_snapshot_check_resolves_t1_t2_skew() {
        let mut t1 = surface(43, 800, "Save", 0, 100.0, 200.0);
        t1.bounds.width = 370.0;
        t1.bounds.height = 182.0;

        // Window and service both moved between T1 and T2 -> matches via T2 re-resolution.
        let mut t2 = t1.clone();
        t2.bounds.y = 240.0;
        let mut svc_t2 = t2.clone();
        svc_t2.window_id = 44;
        svc_t2.pid = 900;
        svc_t2.is_on_screen = false;
        assert!(window_has_panel_overlay_in_snapshot_with(
            &[t2.clone(), svc_t2.clone()],
            &t1,
            |p| p == 900,
            |_, _| true,
        ));

        // Window moved to T2 while service still sits at stale T1 bounds -> false.
        let mut svc_stale = t1.clone();
        svc_stale.window_id = 44;
        svc_stale.pid = 900;
        svc_stale.is_on_screen = false;
        assert!(!window_has_panel_overlay_in_snapshot_with(
            &[t2.clone(), svc_stale],
            &t1,
            |p| p == 900,
            |_, _| true,
        ));

        // Window disappeared between T1 and T2 -> fails closed (true).
        assert!(window_has_panel_overlay_in_snapshot_with(
            &[svc_t2.clone()],
            &t1,
            |p| p == 900,
            |_, _| true,
        ));

        // Window promoted to MODAL_PANEL_LAYER between T1 and T2 -> fails closed (true).
        let mut t2_modal = t2.clone();
        t2_modal.layer = MODAL_PANEL_LAYER;
        assert!(window_has_panel_overlay_in_snapshot_with(
            &[t2_modal],
            &t1,
            |_| false,
            |_, _| false,
        ));

        // Higher-layer modal shadow fails closed; unrelated layer and unrelated responsibility -> false.
        let mut svc_modal = svc_t2.clone();
        svc_modal.layer = MODAL_PANEL_LAYER;
        assert!(window_has_panel_overlay_in_snapshot_with(
            &[t2.clone(), svc_modal],
            &t1,
            |p| p == 900,
            |_, _| true,
        ));
        let mut svc_other_layer = svc_t2.clone();
        svc_other_layer.layer = 25;
        assert!(!window_has_panel_overlay_in_snapshot_with(
            &[t2.clone(), svc_other_layer],
            &t1,
            |p| p == 900,
            |_, _| true,
        ));
        assert!(!window_has_panel_overlay_in_snapshot_with(
            &[t2, svc_t2],
            &t1,
            |p| p == 900,
            |_, _| false,
        ));
    }

    #[test]
    fn panel_sheet_is_the_focused_sheet_of_the_addressed_window() {
        use crate::ax::exact_target::AxWindowId;
        let plain = AxWindowId::window(50);
        let sheet = AxWindowId::sheet(60, 50);
        // A sheet answers to its parent, so keys addressed to the parent
        // while the sheet is focused belong to the sheet.
        assert_eq!(panel_sheet(sheet, Some(50), true), Some(60));
        assert_eq!(panel_sheet(sheet, None, true), Some(60));
        // Another window addressed: its keys are not the sheet's.
        assert_eq!(panel_sheet(sheet, Some(51), true), None);
        // An ordinary window skips the window-list read when sheet_only.
        assert_eq!(panel_sheet(plain, Some(50), true), None);
        assert_eq!(panel_sheet(plain, Some(50), false), Some(50));
    }

    #[test]
    fn panel_service_windows_are_found_even_when_not_on_screen() {
        // WindowServer lists the service's windows as off screen while its
        // panel is showing, so the lookup must not require is_on_screen.
        let frame = cover_window(1253, 800, 0, 1.0, 0.0);
        let mut service = frame.clone();
        service.window_id = 1251;
        service.pid = 900;
        service.is_on_screen = false;
        assert_eq!(
            panel_key_recipient_in(&[frame, service], 800, 1253, |pid| pid == 900),
            Some(900)
        );
    }

    #[test]
    fn panel_route_find_with_focused_reuses_cached_window_and_resolves_sheets() {
        use crate::ax::exact_target::AxWindowId;

        // Ordinary window (own == root) with sheet_only: skips both AX read and recipient scan.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::window(7)),
                || panic!("must reuse cached focused window"),
                |_| panic!("must not look up panel recipient for non-sheet"),
            ),
            None
        );

        // Sheet attached to window 7: skips AX read, resolves recipient.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::sheet(99, 7)),
                || panic!("must reuse cached focused sheet"),
                |sheet| {
                    assert_eq!(sheet, 99);
                    Some(500)
                },
            ),
            Some(PanelRoute {
                recipient: 500,
                sheet: 99,
            })
        );

        // Cache miss: falls back to live focused window reader.
        let mut reads = 0;
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                None,
                || {
                    reads += 1;
                    Some(AxWindowId::sheet(88, 7))
                },
                |_| Some(501),
            ),
            Some(PanelRoute {
                recipient: 501,
                sheet: 88,
            })
        );
        assert_eq!(reads, 1);
    }
}
