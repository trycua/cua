// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows a system service draws for an app: the Open and Save panels of a
//! sandboxed app, and the indicator of a shared window.

use super::*;
use crate::event_cache::{jittered_observer_ttl, Bounded, GaveUp};
type ProcessStartStamp = (u64, u64);
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, Once, OnceLock,
    },
    time::{Duration, Instant},
};

const MAX_PANEL_SERVICE_CACHE_ENTRIES: usize = 2048;
const PANEL_SERVICE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPanelService {
    stamp: ProcessStartStamp,
    is_panel: bool,
    responsible_pid: Option<i32>,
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

    fn lookup(
        &mut self,
        pid: i32,
        stamp: ProcessStartStamp,
        now: Instant,
    ) -> Option<(bool, Option<i32>)> {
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
        Some((entry.is_panel, entry.responsible_pid))
    }

    fn remember(
        &mut self,
        pid: i32,
        stamp: ProcessStartStamp,
        is_panel: bool,
        responsible_pid: Option<i32>,
        now: Instant,
    ) {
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
                responsible_pid: responsible_pid.filter(|&resp| resp > 0),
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

pub(crate) fn is_bounds_indicator_shaped(layer: i32, bounds: &WindowBounds) -> bool {
    indicator_shaped(layer, bounds)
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

fn path_is_open_save_panel_service(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && path.contains("/com.apple.appkit.xpc.openAndSavePanelService.xpc/")
}

fn responsible_pid_of(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    let resp = unsafe { responsibility_get_pid_responsible_for_pid(pid) };
    (resp > 0).then_some(resp)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelServiceProbe {
    NotService,
    Service {
        stamp: ProcessStartStamp,
        responsible_pid: Option<i32>,
    },
    ServiceWithoutStamp,
}

fn probe_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    get_stamp: impl FnOnce(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
    get_responsible: impl FnOnce(i32) -> Option<i32>,
) -> PanelServiceProbe {
    if pid <= 0 {
        return PanelServiceProbe::NotService;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        if let Some((is_panel, responsible_pid)) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp, now)
        {
            return if is_panel {
                PanelServiceProbe::Service {
                    stamp,
                    responsible_pid,
                }
            } else {
                PanelServiceProbe::NotService
            };
        }
    }
    let Some(path) = executable_path(pid) else {
        return PanelServiceProbe::NotService;
    };
    let is_panel = path_is_open_save_panel_service(&path);
    let responsible_pid = if is_panel {
        get_responsible(pid).filter(|&resp| resp > 0)
    } else {
        None
    };
    if let Some(stamp) = stamp {
        cache.lock().unwrap_or_else(|e| e.into_inner()).remember(
            pid,
            stamp,
            is_panel,
            responsible_pid,
            now,
        );
        if is_panel {
            PanelServiceProbe::Service {
                stamp,
                responsible_pid,
            }
        } else {
            PanelServiceProbe::NotService
        }
    } else if is_panel {
        PanelServiceProbe::ServiceWithoutStamp
    } else {
        PanelServiceProbe::NotService
    }
}

fn is_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    get_stamp: impl FnOnce(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
    get_responsible: impl FnOnce(i32) -> Option<i32>,
) -> bool {
    !matches!(
        probe_open_save_panel_service_with(
            cache,
            pid,
            now,
            get_stamp,
            executable_path,
            get_responsible
        ),
        PanelServiceProbe::NotService
    )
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
        responsible_pid_of,
    )
}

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

/// The current user's processes that are AppKit's Open and Save Panel
/// Service, or `None` when the processes cannot be listed.
fn open_save_panel_service_pids() -> Option<Vec<i32>> {
    current_user_pids().map(|pids| {
        pids.into_iter()
            .filter(|&pid| is_open_save_panel_service(pid))
            .collect()
    })
}

type PanelServiceKey = Vec<(i32, ProcessStartStamp)>;

/// Whether a running `openAndSavePanelService` instance can belong to
/// `target_pid` (or fails closed when attribution is unavailable).
///
/// AppKit spawns one XPC panel service per host app, so its responsible PID is
/// the host application. Unattributed (`<= 0` / `None`) or self-attributed
/// (`== service_pid`) services, as well as targets whose own responsible PID is
/// unavailable (`<= 0` / `None`), are always kept fail-closed.
fn panel_service_matches_target(
    service_pid: i32,
    service_responsible: Option<i32>,
    target_pid: i32,
    target_responsible: Option<i32>,
) -> bool {
    if target_pid <= 0 {
        return true;
    }
    let service_resp = service_responsible.filter(|&pid| pid > 0);
    let target_resp = target_responsible.filter(|&pid| pid > 0);
    match service_resp {
        None => true,
        Some(resp) if resp == service_pid => true,
        Some(resp) if resp == target_pid => true,
        Some(resp) => target_resp.is_none_or(|target| target == resp),
    }
}

fn open_save_panel_service_instances_with(
    pids: Option<Vec<i32>>,
    mut probe: impl FnMut(i32) -> PanelServiceProbe,
) -> Option<PanelServiceKey> {
    let pids = pids?;
    let mut instances = Vec::new();
    for pid in pids {
        match probe(pid) {
            PanelServiceProbe::NotService => {}
            PanelServiceProbe::Service { stamp, .. } => instances.push((pid, stamp)),
            // Fail closed when a panel service exists without a verifiable start
            // stamp so PID reuse can never masquerade as a cached process.
            PanelServiceProbe::ServiceWithoutStamp => return None,
        }
    }
    instances.sort_unstable();
    instances.dedup();
    Some(instances)
}

fn open_save_panel_service_instances_for_pid_with(
    target_pid: i32,
    pids: Option<Vec<i32>>,
    mut get_responsible: impl FnMut(i32) -> Option<i32>,
    mut probe: impl FnMut(i32) -> PanelServiceProbe,
) -> Option<PanelServiceKey> {
    let pids = pids?;
    let mut instances = Vec::new();
    let mut target_responsible: Option<Option<i32>> = None;
    for pid in pids {
        match probe(pid) {
            PanelServiceProbe::NotService => {}
            PanelServiceProbe::Service {
                stamp,
                responsible_pid,
            } => {
                let target_resp = *target_responsible.get_or_insert_with(|| {
                    (target_pid > 0)
                        .then(|| get_responsible(target_pid).filter(|&resp| resp > 0))
                        .flatten()
                });
                if panel_service_matches_target(pid, responsible_pid, target_pid, target_resp) {
                    instances.push((pid, stamp));
                }
            }
            // Fail closed when a panel service exists without a verifiable start
            // stamp so PID reuse can never masquerade as a cached process.
            PanelServiceProbe::ServiceWithoutStamp => return None,
        }
    }
    instances.sort_unstable();
    instances.dedup();
    Some(instances)
}

/// Canonical `(pid, start stamp)` list of the current user's running AppKit
/// Open and Save Panel Service processes, read strictly from local kernel
/// process tables with zero WindowServer IPC. Returns `None` (fail-closed) if
/// the process list cannot be read or a panel service lacks a start stamp.
fn open_save_panel_service_instances() -> Option<PanelServiceKey> {
    let now = Instant::now();
    open_save_panel_service_instances_with(current_user_pids(), |pid| {
        probe_open_save_panel_service_with(
            panel_service_cache(),
            pid,
            now,
            crate::ax::enablement::process_start_stamp,
            executable_for_pid,
            responsible_pid_of,
        )
    })
}

/// Like [`open_save_panel_service_instances`], scoped to panel services whose
/// XPC responsible PID matches `target_pid`, `target_pid`'s responsible PID,
/// is unattributed/self-attributed, or cannot be ruled out because
/// `target_pid`'s responsible PID is unavailable (fail-closed). Idle panel
/// services belonging to unrelated apps are skipped with zero WindowServer IPC.
fn open_save_panel_service_instances_for_pid(target_pid: i32) -> Option<PanelServiceKey> {
    let now = Instant::now();
    open_save_panel_service_instances_for_pid_with(
        target_pid,
        current_user_pids(),
        responsible_pid_of,
        |pid| {
            probe_open_save_panel_service_with(
                panel_service_cache(),
                pid,
                now,
                crate::ax::enablement::process_start_stamp,
                executable_for_pid,
                responsible_pid_of,
            )
        },
    )
}

/// Short safety TTL for cached [`panel_service_windows`] snapshots (measured
/// from when the WindowServer lookup started, not when it finished). Invalidated
/// immediately by [`invalidate_panel_service_windows_cache`] on window, sheet,
/// menu, workspace, Space, display, and screen-lock changes, on any
/// `windows_epoch` bump, and whenever the live `(pid, start stamp)` set of
/// running panel services changes.
const PANEL_SERVICE_WINDOWS_CACHE_TTL: Duration = Duration::from_millis(250);

/// Fallback bound on a single [`panel_service_windows`] lookup when the caller
/// passes no explicit `deadline`.
const PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long an orphaned single-flight [`panel_service_windows`] probe may run
/// after earlier waiters time out before subsequent callers fail fast instead
/// of coalescing onto it. Matches [`PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT`] so
/// one tight-deadline caller timing out cannot starve follow-up callers during
/// a slow cold lookup, while genuinely wedged probes still fail fast past 5 s.
const PANEL_SERVICE_STALL_PATIENCE: Duration = PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT;

/// Shorter stall patience for speculative background prewarm flights that have
/// no active foreground waiter. Keeps different-service and newer-fence callers
/// (and post-timeout follow-up callers) from waiting up to 5 s behind an
/// unjoined prewarm, while still letting matching same-fence callers arriving
/// within 1 s coalesce onto the in-flight probe (and once joined, wait up to
/// their own deadline capped by [`PANEL_SERVICE_STALL_PATIENCE`]).
const PANEL_SERVICE_PREWARM_STALL_PATIENCE: Duration = Duration::from_secs(1);

/// Observer-backed safety TTL for per-window negative Open/Save panel
/// confirmations (scaled per process by [`jittered_observer_ttl`]), matching
/// [`crate::capture::parent`]'s observer-scoped caching contract.
const PANEL_NEGATIVE_CACHE_CONNECTED_TTL: Duration = Duration::from_secs(300);
const MAX_PANEL_NEGATIVE_CACHE_ENTRIES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelWindowScope {
    /// Connected to an active `AXObserver` for `pid` subscribed to
    /// `AXWindowCreated`, `AXUIElementDestroyed`, `AXSheetCreated`, `AXMoved`,
    /// and `AXResized`, with system display, workspace, Space, and screen-lock
    /// push invalidators installed. Survives unrelated `clear_on_screen_cache()`
    /// / `windows_epoch` bumps.
    Observed { observer_generation: u64 },
    /// No active panel-invalidating observer for `pid`; keyed on the global
    /// `windows_epoch` with the short fallback TTL.
    Unobserved { windows_epoch: u64 },
}

impl PanelWindowScope {
    fn is_observed(self) -> bool {
        matches!(self, Self::Observed { .. })
    }
}

fn bounds_finite(bounds: &WindowBounds) -> bool {
    bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite()
}

fn bounds_finite_eq(left: &WindowBounds, right: &WindowBounds) -> bool {
    bounds_finite(left) && bounds_finite(right) && left == right
}

struct CachedPanelNegative {
    pid: i32,
    bounds: WindowBounds,
    services: PanelServiceKey,
    scope: PanelWindowScope,
    fetched_at: Instant,
}

#[derive(Default)]
struct PanelNegativeCache {
    generation: u64,
    entries: HashMap<u32, CachedPanelNegative>,
}

impl PanelNegativeCache {
    fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }

    fn invalidate_window(&mut self, window_id: u32) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(&window_id);
    }

    fn invalidate_pid(&mut self, pid: i32) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.retain(|_, entry| entry.pid != pid);
    }

    fn lookup(
        &self,
        window: &WindowDescription,
        services: &[(i32, ProcessStartStamp)],
        scope: PanelWindowScope,
        ttl: Duration,
        now: Instant,
    ) -> bool {
        if !scope.is_observed()
            || window.window_id == 0
            || !window.is_on_screen
            || window.layer != 0
            || !bounds_finite(&window.bounds)
        {
            return false;
        }
        let Some(entry) = self.entries.get(&window.window_id) else {
            return false;
        };
        entry.pid == window.pid
            && bounds_finite_eq(&entry.bounds, &window.bounds)
            && entry.services.as_slice() == services
            && entry.scope == scope
            && now
                .checked_duration_since(entry.fetched_at)
                .is_some_and(|age| age < ttl)
    }

    fn store(
        &mut self,
        expected_generation: u64,
        window: &WindowDescription,
        services: PanelServiceKey,
        scope: PanelWindowScope,
        fetched_at: Instant,
    ) {
        if self.generation != expected_generation
            || !scope.is_observed()
            || window.window_id == 0
            || !window.is_on_screen
            || window.layer != 0
            || !bounds_finite(&window.bounds)
        {
            return;
        }
        if !self.entries.contains_key(&window.window_id)
            && self.entries.len() >= MAX_PANEL_NEGATIVE_CACHE_ENTRIES
        {
            if let Some((&oldest, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.fetched_at)
            {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(
            window.window_id,
            CachedPanelNegative {
                pid: window.pid,
                bounds: window.bounds.clone(),
                services,
                scope,
                fetched_at,
            },
        );
    }
}

fn panel_negative_cache() -> &'static Mutex<PanelNegativeCache> {
    static CACHE: OnceLock<Mutex<PanelNegativeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PanelNegativeCache::default()))
}

/// Immediately discard all observer-scoped negative panel confirmations and
/// advance the cache generation so in-flight lookups cannot write back stale
/// negative results. Also invalidates `panel_service_windows_cache` first
/// (without holding nested locks) so a pre-event snapshot cannot be promoted
/// into the long-lived negative cache.
pub(crate) fn invalidate_panel_negative_cache() {
    invalidate_panel_service_windows_cache();
    panel_negative_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_all();
}

/// Discard any observer-scoped negative panel confirmation for `window_id` and
/// advance the cache generation, invalidating `panel_service_windows_cache`
/// first (without holding nested locks) so a pre-event snapshot cannot be
/// promoted into the negative cache.
pub(crate) fn invalidate_panel_negative_window(window_id: u32) {
    if window_id != 0 {
        invalidate_panel_service_windows_cache();
        panel_negative_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_window(window_id);
    }
}

/// Discard all observer-scoped negative panel confirmations for `pid` and
/// advance the cache generation, invalidating `panel_service_windows_cache`
/// first (without holding nested locks) so a pre-event snapshot cannot be
/// promoted into the negative cache.
pub(crate) fn invalidate_panel_negative_for_pid(pid: i32) {
    if pid > 0 {
        invalidate_panel_service_windows_cache();
        panel_negative_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_pid(pid);
    }
}

#[cfg(test)]
pub(crate) fn seed_panel_negative_for_test(window_id: u32, pid: i32) {
    let mut guard = panel_negative_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let generation = guard.generation;
    let window = WindowDescription {
        window_id,
        pid,
        app_name: String::new(),
        title: String::new(),
        bounds: WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        },
        layer: 0,
        alpha: 1.0,
        is_on_screen: true,
    };
    guard.store(
        generation,
        &window,
        vec![(999, (1, 1))],
        PanelWindowScope::Observed {
            observer_generation: 1,
        },
        Instant::now(),
    );
}

#[cfg(test)]
pub(crate) fn has_cached_panel_negative_for_test(window_id: u32) -> bool {
    panel_negative_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .contains_key(&window_id)
}

#[cfg(test)]
pub(crate) fn seed_panel_service_windows_for_test() {
    let mut guard = panel_service_windows_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let generation = guard.generation;
    guard.store(
        generation,
        vec![(999, (1, 1))],
        1,
        Instant::now(),
        Vec::new(),
    );
}

#[cfg(test)]
pub(crate) fn has_cached_panel_service_windows_for_test() -> bool {
    panel_service_windows_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry
        .is_some()
}

fn ensure_panel_service_observers() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    let display_ok = crate::os::screen::watch_displays();
    let workspace_ok = crate::apps::ensure_frontmost_pid_observer();
    let space_ok = crate::input::skylight::ensure_active_space_observer();
    let lock_ok = crate::session::install_screen_lock_observer();
    if display_ok && workspace_ok && space_ok && lock_ok {
        invalidate_panel_negative_cache();
        INSTALLED.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

fn panel_negative_cache_ttl(observer_backed: bool) -> Duration {
    if observer_backed {
        jittered_observer_ttl(PANEL_NEGATIVE_CACHE_CONNECTED_TTL)
    } else {
        PANEL_SERVICE_WINDOWS_CACHE_TTL
    }
}

fn current_panel_window_scope(pid: i32) -> (PanelWindowScope, Duration) {
    let observers_ready = ensure_panel_service_observers();
    let snap = cua_driver_core::desktop_state::desktop().snapshot();
    // Capture `observer_generation` strictly before any WindowServer query so
    // an entry read prior to observer attachment can never be stamped with a
    // later generation.
    let scope = if observers_ready && snap.connected && pid > 0 {
        match crate::events::active_panel_observer_generation(pid as u32) {
            Some(observer_generation) => PanelWindowScope::Observed {
                observer_generation,
            },
            None => PanelWindowScope::Unobserved {
                windows_epoch: snap.windows_epoch,
            },
        }
    } else {
        PanelWindowScope::Unobserved {
            windows_epoch: snap.windows_epoch,
        }
    };
    (scope, panel_negative_cache_ttl(scope.is_observed()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PanelServiceWindowsFence {
    generation: u64,
    windows_epoch: u64,
}

struct CachedPanelServiceWindows {
    services: PanelServiceKey,
    windows_epoch: u64,
    fetched_at: Instant,
    windows: Vec<WindowDescription>,
}

#[derive(Default)]
struct PanelServiceWindowsCache {
    generation: u64,
    entry: Option<CachedPanelServiceWindows>,
}

impl PanelServiceWindowsCache {
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = None;
    }

    fn lookup_stamped(
        &self,
        services: &[(i32, ProcessStartStamp)],
        windows_epoch: u64,
        ttl: Duration,
        now: Instant,
    ) -> Option<(Vec<WindowDescription>, Instant)> {
        let entry = self.entry.as_ref()?;
        if entry.services.as_slice() != services || entry.windows_epoch != windows_epoch {
            return None;
        }
        let age = now.checked_duration_since(entry.fetched_at)?;
        (age < ttl).then(|| (entry.windows.clone(), entry.fetched_at))
    }

    fn store(
        &mut self,
        expected_generation: u64,
        services: PanelServiceKey,
        windows_epoch: u64,
        fetched_at: Instant,
        windows: Vec<WindowDescription>,
    ) {
        if self.generation == expected_generation {
            self.entry = Some(CachedPanelServiceWindows {
                services,
                windows_epoch,
                fetched_at,
                windows,
            });
        }
    }
}

fn panel_service_windows_cache() -> &'static Arc<Mutex<PanelServiceWindowsCache>> {
    static CACHE: OnceLock<Arc<Mutex<PanelServiceWindowsCache>>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(Mutex::new(PanelServiceWindowsCache::default())))
}

/// Immediately discard any cached panel-service window snapshot and advance its
/// generation so an in-flight lookup cannot write stale descriptions back.
pub(super) fn invalidate_panel_service_windows_cache() {
    panel_service_windows_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate();
}

type StampedPanelWindows = (Vec<WindowDescription>, Instant);

struct PanelServiceFlightState {
    /// `None` while the worker runs, `Some(Some((windows, fetched_at)))` on
    /// normal return, and `Some(None)` if the lookup returned `None` or the
    /// worker panicked.
    result: Option<Option<StampedPanelWindows>>,
    /// Active callers still waiting on this flight.
    waiters: usize,
    /// Set once the last active waiter times out. Follow-up callers observing
    /// the same `(services, fence)` while the flight is younger than
    /// `stall_patience` re-join it; once `stall_patience` elapses with no
    /// active waiters, later cold callers fail fast until the worker exits.
    stalled: bool,
}

struct PanelServiceFlight {
    services: PanelServiceKey,
    fence: PanelServiceWindowsFence,
    wall_started_at: Instant,
    is_prewarm: bool,
    state: Mutex<PanelServiceFlightState>,
    done: Condvar,
}

enum SlotAction {
    FailFast,
    Join(Arc<PanelServiceFlight>, Instant),
    Wait(Instant),
}

/// Single-slot, generation-fenced worker gate for bounded
/// [`panel_service_windows`] lookups.
///
/// Concurrent callers sharing the same `(services, fence)` coalesce onto one
/// worker thread up to their own `effective_deadline`. Once every waiter has
/// timed out, the flight is marked `stalled`: a follow-up caller with the same
/// `(services, fence)` arriving before `stall_patience` elapses re-joins the
/// in-flight probe (capped to remaining patience) instead of immediately
/// dropping the warm-up work. Once `stall_patience` elapses with no active
/// waiters, later callers return [`Bounded::TimedOut`] immediately (capping
/// abandoned WindowServer worker threads to one). A completed valid probe still
/// warms [`PanelServiceWindowsCache`] (stamped with pre-probe `started_at`) as
/// long as its generation and `windows_epoch` fence remain unchanged.
///
/// Lock order is strictly `current` -> `flight.state` (never reversed, and the
/// cache mutex is never held while acquiring either lock).
struct PanelServiceWindowsGate {
    current: Mutex<Option<Arc<PanelServiceFlight>>>,
    slot_changed: Condvar,
    stall_patience: Duration,
    prewarm_stall_patience: Duration,
}

impl PanelServiceWindowsGate {
    fn new() -> Self {
        Self::with_stall_patiences(
            PANEL_SERVICE_STALL_PATIENCE,
            PANEL_SERVICE_PREWARM_STALL_PATIENCE,
        )
    }

    #[cfg(test)]
    fn with_stall_patience(stall_patience: Duration) -> Self {
        Self::with_stall_patiences(
            stall_patience,
            stall_patience.min(PANEL_SERVICE_PREWARM_STALL_PATIENCE),
        )
    }

    fn with_stall_patiences(stall_patience: Duration, prewarm_stall_patience: Duration) -> Self {
        Self {
            current: Mutex::new(None),
            slot_changed: Condvar::new(),
            stall_patience,
            prewarm_stall_patience: prewarm_stall_patience.min(stall_patience),
        }
    }

    #[cfg(test)]
    fn active_waiters(&self) -> usize {
        let slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().map_or(0, |flight| {
            flight
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .waiters
        })
    }

    fn has_active_flight(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn spawn_flight<F>(
        self: &Arc<Self>,
        services: &PanelServiceKey,
        fence: PanelServiceWindowsFence,
        started_at: Instant,
        is_prewarm: bool,
        run_probe: F,
    ) -> Option<Arc<PanelServiceFlight>>
    where
        F: FnOnce(PanelServiceWindowsFence, Instant) -> Option<StampedPanelWindows>
            + Send
            + 'static,
    {
        let flight = Arc::new(PanelServiceFlight {
            services: services.clone(),
            fence,
            wall_started_at: Instant::now(),
            is_prewarm,
            state: Mutex::new(PanelServiceFlightState {
                result: None,
                waiters: usize::from(!is_prewarm),
                stalled: is_prewarm,
            }),
            done: Condvar::new(),
        });
        let worker_gate = Arc::clone(self);
        let worker_flight = Arc::clone(&flight);
        std::thread::Builder::new()
            .name("cua-panel-windows".into())
            .spawn(move || {
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_probe(fence, started_at)
                }))
                .ok()
                .flatten();
                // Publish and clear under `current` -> `flight.state` so no
                // caller can join a finished flight and nothing is retained.
                let mut slot = worker_gate
                    .current
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if slot
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &worker_flight))
                {
                    *slot = None;
                }
                let mut st = worker_flight
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.result = Some(answer);
                drop(st);
                drop(slot);
                worker_flight.done.notify_all();
                worker_gate.slot_changed.notify_all();
            })
            .ok()?;
        Some(flight)
    }

    /// Opportunistically start a single background prewarm flight when the
    /// cache is cold and no flight is currently active.
    ///
    /// Returns immediately without queueing behind foreground work or holding a
    /// waiter slot (`waiters = 0, stalled = true`, `is_prewarm = true`). While
    /// unjoined, the flight uses `prewarm_stall_patience` (1 s in production)
    /// rather than `stall_patience` (5 s): different-service and newer-fence
    /// callers wait at most `prewarm_stall_patience`, and callers arriving once
    /// it elapses fail fast immediately. Matching same-fence callers arriving
    /// within `prewarm_stall_patience` still coalesce onto the flight and wait
    /// up to their own `effective_deadline` capped by `stall_patience`.
    fn try_start_prewarm<T, F>(
        self: &Arc<Self>,
        services: &PanelServiceKey,
        mut probe_cache: T,
        probe: F,
    ) -> bool
    where
        T: FnMut() -> Result<StampedPanelWindows, (PanelServiceWindowsFence, Instant)>,
        F: FnOnce(PanelServiceWindowsFence, Instant) -> Option<StampedPanelWindows>
            + Send
            + 'static,
    {
        let Err((fence, started_at)) = probe_cache() else {
            return false;
        };
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return false;
        }
        let Some(flight) = self.spawn_flight(services, fence, started_at, true, probe) else {
            return false;
        };
        *slot = Some(flight);
        true
    }

    #[cfg(test)]
    fn is_stalled(&self) -> bool {
        let slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|flight| {
            flight
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .stalled
        })
    }

    fn fetch<T, F>(
        self: &Arc<Self>,
        services: &PanelServiceKey,
        effective_deadline: Instant,
        mut probe_cache: T,
        probe: F,
    ) -> Bounded<Option<StampedPanelWindows>>
    where
        T: FnMut() -> Result<StampedPanelWindows, (PanelServiceWindowsFence, Instant)>,
        F: FnOnce(PanelServiceWindowsFence, Instant) -> Option<StampedPanelWindows>
            + Send
            + 'static,
    {
        let mut probe = Some(probe);
        let (flight, wait_deadline) = loop {
            let (fence, started_at) = match probe_cache() {
                Ok(cached) => return Bounded::Ready(Some(cached)),
                Err(miss) => miss,
            };
            if Instant::now() >= effective_deadline {
                return Bounded::TimedOut;
            }
            let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref() {
                let flight_patience = if existing.is_prewarm {
                    self.prewarm_stall_patience
                } else {
                    self.stall_patience
                };
                let patience_deadline = existing.wall_started_at + flight_patience;
                let join_patience_deadline = existing.wall_started_at + self.stall_patience;
                let action = {
                    let mut st = existing.state.lock().unwrap_or_else(|e| e.into_inner());
                    if existing.services == *services && existing.fence == fence {
                        if st.stalled {
                            if Instant::now() >= patience_deadline {
                                SlotAction::FailFast
                            } else {
                                // Re-admit caller while orphaned probe is still
                                // within its stall patience so a tight-deadline
                                // caller cannot starve follow-up cold lookups;
                                // once joined on a matching fence, cap the wait
                                // by `stall_patience` (not `prewarm_stall_patience`).
                                st.stalled = false;
                                st.waiters = st.waiters.saturating_add(1);
                                SlotAction::Join(
                                    Arc::clone(existing),
                                    effective_deadline.min(join_patience_deadline),
                                )
                            }
                        } else {
                            st.waiters = st.waiters.saturating_add(1);
                            SlotAction::Join(Arc::clone(existing), effective_deadline)
                        }
                    } else if st.stalled {
                        if Instant::now() >= patience_deadline {
                            SlotAction::FailFast
                        } else {
                            SlotAction::Wait(effective_deadline.min(patience_deadline))
                        }
                    } else {
                        SlotAction::Wait(effective_deadline)
                    }
                };
                match action {
                    SlotAction::FailFast => return Bounded::TimedOut,
                    SlotAction::Join(flight, deadline) => break (flight, deadline),
                    SlotAction::Wait(wait_until) => {
                        let Some(remaining) = wait_until.checked_duration_since(Instant::now())
                        else {
                            return Bounded::TimedOut;
                        };
                        if remaining.is_zero() {
                            return Bounded::TimedOut;
                        }
                        let (_guard, timeout) = self
                            .slot_changed
                            .wait_timeout(slot, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        if timeout.timed_out() {
                            return Bounded::TimedOut;
                        }
                        continue;
                    }
                }
            }
            let run_probe = probe.take().expect("gate spawns probe at most once");
            let Some(flight) = self.spawn_flight(services, fence, started_at, false, run_probe)
            else {
                return Bounded::Ready(None);
            };
            *slot = Some(Arc::clone(&flight));
            break (flight, effective_deadline);
        };

        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.result.is_none() {
            let Some(remaining) = wait_deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            let (guard, timeout) = flight
                .done
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if timeout.timed_out() {
                break;
            }
        }
        st.waiters = st.waiters.saturating_sub(1);
        if let Some(answer) = st.result.clone() {
            return Bounded::Ready(answer);
        }
        let became_stalled = if st.waiters == 0 {
            st.stalled = true;
            true
        } else {
            false
        };
        drop(st);
        if became_stalled {
            // Serialize briefly with `current` so a caller inspecting
            // `st.stalled` cannot miss the `slot_changed` notification.
            let _slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
            drop(_slot);
            self.slot_changed.notify_all();
        }
        Bounded::TimedOut
    }
}

fn panel_service_windows_gate() -> &'static Arc<PanelServiceWindowsGate> {
    static GATE: OnceLock<Arc<PanelServiceWindowsGate>> = OnceLock::new();
    GATE.get_or_init(|| Arc::new(PanelServiceWindowsGate::new()))
}

#[allow(clippy::type_complexity)]
fn make_panel_probe_cache<N, E>(
    cache: &Arc<Mutex<PanelServiceWindowsCache>>,
    services: PanelServiceKey,
    ttl: Duration,
    now: Arc<N>,
    current_windows_epoch: Arc<E>,
) -> impl FnMut() -> Result<StampedPanelWindows, (PanelServiceWindowsFence, Instant)>
where
    N: Fn() -> Instant + Send + Sync + 'static,
    E: Fn() -> u64 + Send + Sync + 'static,
{
    let cache = Arc::clone(cache);
    move || {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let windows_epoch = current_windows_epoch();
        let current_now = now();
        if let Some(cached) = guard.lookup_stamped(&services, windows_epoch, ttl, current_now) {
            Ok(cached)
        } else {
            Err((
                PanelServiceWindowsFence {
                    generation: guard.generation,
                    windows_epoch,
                },
                current_now,
            ))
        }
    }
}

fn make_panel_worker_probe<N, E, F>(
    cache: &Arc<Mutex<PanelServiceWindowsCache>>,
    services: PanelServiceKey,
    ttl: Duration,
    now: Arc<N>,
    current_windows_epoch: Arc<E>,
    fetch: F,
) -> impl FnOnce(PanelServiceWindowsFence, Instant) -> Option<StampedPanelWindows> + Send + 'static
where
    N: Fn() -> Instant + Send + Sync + 'static,
    E: Fn() -> u64 + Send + Sync + 'static,
    F: FnOnce(Vec<i32>) -> Option<Vec<WindowDescription>> + Send + 'static,
{
    let cache = Arc::clone(cache);
    let worker_pids: Vec<i32> = services.iter().map(|&(pid, _)| pid).collect();
    move |fence, started_at| {
        {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) =
                guard.lookup_stamped(&services, current_windows_epoch(), ttl, now())
            {
                return Some(cached);
            }
        }
        let answer = fetch(worker_pids);
        if let Some(windows) = answer {
            // Allow a completed valid probe to seed the cache even after an
            // earlier tight-deadline caller timed out, fenced strictly by
            // cache generation and `windows_epoch` and stamped with
            // pre-probe `started_at`.
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation == fence.generation
                && current_windows_epoch() == fence.windows_epoch
            {
                guard.store(
                    fence.generation,
                    services,
                    fence.windows_epoch,
                    started_at,
                    windows.clone(),
                );
            }
            return Some((windows, started_at));
        }
        None
    }
}

/// [`Bounded::TimedOut`] here also covers `default_timeout` and the gate's
/// stall patience, so a caller that may pass no `deadline` tells them apart
/// with [`Bounded::or_gave_up`].
#[allow(clippy::too_many_arguments)]
fn cached_panel_service_windows_stamped_with<N, E, F>(
    cache: &Arc<Mutex<PanelServiceWindowsCache>>,
    gate: &Arc<PanelServiceWindowsGate>,
    services: Option<PanelServiceKey>,
    ttl: Duration,
    default_timeout: Duration,
    deadline: Option<Instant>,
    now: N,
    current_windows_epoch: E,
    fetch: F,
) -> Bounded<Option<StampedPanelWindows>>
where
    N: Fn() -> Instant + Send + Sync + 'static,
    E: Fn() -> u64 + Send + Sync + 'static,
    F: FnOnce(Vec<i32>) -> Option<Vec<WindowDescription>> + Send + 'static,
{
    let Some(services) = services else {
        return Bounded::Ready(None);
    };
    if services.is_empty() {
        return Bounded::Ready(Some((Vec::new(), now())));
    }
    let effective_deadline = deadline.unwrap_or_else(|| Instant::now() + default_timeout);
    let now = Arc::new(now);
    let current_windows_epoch = Arc::new(current_windows_epoch);
    let probe_cache = make_panel_probe_cache(
        cache,
        services.clone(),
        ttl,
        Arc::clone(&now),
        Arc::clone(&current_windows_epoch),
    );
    let worker_probe = make_panel_worker_probe(
        cache,
        services.clone(),
        ttl,
        now,
        current_windows_epoch,
        fetch,
    );
    gate.fetch(&services, effective_deadline, probe_cache, worker_probe)
}

fn prewarm_panel_service_windows_with<N, E, F>(
    cache: &Arc<Mutex<PanelServiceWindowsCache>>,
    gate: &Arc<PanelServiceWindowsGate>,
    services: PanelServiceKey,
    ttl: Duration,
    now: N,
    current_windows_epoch: E,
    fetch: F,
) -> bool
where
    N: Fn() -> Instant + Send + Sync + 'static,
    E: Fn() -> u64 + Send + Sync + 'static,
    F: FnOnce(Vec<i32>) -> Option<Vec<WindowDescription>> + Send + 'static,
{
    if services.is_empty() {
        return false;
    }
    let now = Arc::new(now);
    let current_windows_epoch = Arc::new(current_windows_epoch);
    let probe_cache = make_panel_probe_cache(
        cache,
        services.clone(),
        ttl,
        Arc::clone(&now),
        Arc::clone(&current_windows_epoch),
    );
    let worker_probe = make_panel_worker_probe(
        cache,
        services.clone(),
        ttl,
        now,
        current_windows_epoch,
        fetch,
    );
    gate.try_start_prewarm(&services, probe_cache, worker_probe)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn cached_panel_service_windows_with<N, E, F>(
    cache: &Arc<Mutex<PanelServiceWindowsCache>>,
    gate: &Arc<PanelServiceWindowsGate>,
    services: Option<PanelServiceKey>,
    ttl: Duration,
    default_timeout: Duration,
    deadline: Option<Instant>,
    now: N,
    current_windows_epoch: E,
    fetch: F,
) -> Bounded<Option<Vec<WindowDescription>>>
where
    N: Fn() -> Instant + Send + Sync + 'static,
    E: Fn() -> u64 + Send + Sync + 'static,
    F: FnOnce(Vec<i32>) -> Option<Vec<WindowDescription>> + Send + 'static,
{
    match cached_panel_service_windows_stamped_with(
        cache,
        gate,
        services,
        ttl,
        default_timeout,
        deadline,
        now,
        current_windows_epoch,
        fetch,
    ) {
        Bounded::Ready(Some((windows, _))) => Bounded::Ready(Some(windows)),
        Bounded::Ready(None) => Bounded::Ready(None),
        Bounded::TimedOut => Bounded::TimedOut,
    }
}

struct ResetPrewarmFlag(&'static AtomicBool);

impl Drop for ResetPrewarmFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn warm_panel_services_snapshot(services: PanelServiceKey) {
    if services.is_empty() {
        return;
    }
    let _ = super::cache::ensure_window_description_observers();
    let _ = ensure_panel_service_observers();
    let _ = prewarm_panel_service_windows_with(
        panel_service_windows_cache(),
        panel_service_windows_gate(),
        services,
        PANEL_SERVICE_WINDOWS_CACHE_TTL,
        Instant::now,
        || {
            cua_driver_core::desktop_state::desktop()
                .snapshot()
                .windows_epoch
        },
        panel_service_window_geometries,
    );
}

fn startup_prewarm_panel_services_with(
    instances: Option<PanelServiceKey>,
    mut warm_snapshot: impl FnMut(PanelServiceKey),
) {
    if let Some(services) = instances.filter(|list| list.len() == 1) {
        warm_snapshot(services);
    }
}

/// Spawn one non-blocking background prewarm at startup to install observers,
/// warm the one-time `GetProcessForPID` LaunchServices check-in, populate
/// [`panel_service_cache`] from local kernel metadata, and—when exactly one
/// panel service is already running—start a non-blocking snapshot prewarm.
/// Multi-service sets are left to per-PID prewarm so startup never occupies the
/// single-slot [`PanelServiceWindowsGate`] with an unscoped key that per-PID
/// callers cannot coalesce onto. No-op without graphic access.
pub(crate) fn prewarm_panel_service_cache() {
    static STARTED: Once = Once::new();
    if STARTED.is_completed() || !crate::session::has_graphic_access() {
        return;
    }
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("cua-panel-prewarm".into())
            .spawn(|| {
                let _ = super::cache::ensure_window_description_observers();
                let _ = ensure_panel_service_observers();
                crate::input::skylight::warm_process_lookup();
                startup_prewarm_panel_services_with(
                    open_save_panel_service_instances(),
                    warm_panel_services_snapshot,
                );
            });
    });
}

fn spawn_panel_service_prewarm(resolve: impl FnOnce() -> Option<PanelServiceKey> + Send + 'static) {
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if !crate::session::has_graphic_access() || panel_service_windows_gate().has_active_flight() {
        return;
    }
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    if std::thread::Builder::new()
        .name("cua-panel-pid-prewarm".into())
        .spawn(move || {
            let _reset = ResetPrewarmFlag(&IN_FLIGHT);
            if let Some(services) = resolve() {
                warm_panel_services_snapshot(services);
            }
        })
        .is_err()
    {
        IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Non-blocking off-critical-path prewarm for `pid`: resolves any matching
/// panel service for `pid` and opportunistically starts a single-flight
/// background fetch (when the gate is idle) so cold WindowServer IPC overlaps
/// with preflight/accessibility work without holding a foreground waiter slot.
pub(crate) fn prewarm_panel_service_for_pid(pid: i32) {
    if pid <= 0 {
        return;
    }
    spawn_panel_service_prewarm(move || open_save_panel_service_instances_for_pid(pid));
}

/// Opportunistic off-critical-path prewarm for unscoped window listings: warms
/// the panel-service connection and snapshot only when exactly one panel
/// service is running (so callers targeting a single service coalesce onto the
/// same key) and the gate is currently idle.
pub(crate) fn prewarm_panel_service_if_single() {
    spawn_panel_service_prewarm(|| {
        open_save_panel_service_instances().filter(|list| list.len() == 1)
    });
}

fn is_theme_widget_service(pid: i32) -> bool {
    executable_for_pid(pid).as_deref() == Some(THEME_WIDGET_SERVICE_PATH)
}

/// Every window of the panel service processes `services`, on screen or not,
/// with the windows `extra`, described in one lookup. Nothing is read when no
/// service runs.
///
/// Each service's windows are listed from its own WindowServer connection
/// ([`crate::input::skylight::window_ids_of_pid`]). The full window list is
/// never read: WindowServer reports the service's windows as off screen even
/// while its panel shows (seen on macOS 26), so the on-screen list does not
/// hold them, and describing every window in the session takes seconds on a
/// busy desktop.
///
/// `None` when the services are unknown or the windows of one of them cannot
/// be read.
fn panel_service_windows_with(
    services: Option<Vec<i32>>,
    window_ids_of: impl Fn(i32) -> Option<Vec<u32>>,
    extra: &[u32],
    describe: impl FnOnce(Vec<u32>) -> Option<Vec<WindowDescription>>,
) -> Option<Vec<WindowDescription>> {
    let services = services?;
    let mut ids = Vec::new();
    for &pid in &services {
        ids.extend(window_ids_of(pid)?);
    }
    if ids.is_empty() {
        return Some(Vec::new());
    }
    ids.extend_from_slice(extra);
    ids.sort_unstable();
    ids.dedup();
    let mut windows = describe(ids)?;
    // An id is described for whoever owns it now. Keep only windows a service
    // still owns, and the extras asked for.
    windows.retain(|w| services.contains(&w.pid) || extra.contains(&w.window_id));
    Some(windows)
}

fn panel_service_windows(
    services: Option<Vec<i32>>,
    extra: &[u32],
) -> Option<Vec<WindowDescription>> {
    panel_service_windows_with(
        services,
        crate::input::skylight::window_ids_of_pid,
        extra,
        read_ids,
    )
}

fn describe_window_geometries_with(
    ids: Vec<u32>,
    query: impl FnOnce(&[u32]) -> Option<Vec<crate::input::skylight::QueriedWindowGeometry>>,
    fallback: impl FnOnce(Vec<u32>) -> Option<Vec<WindowDescription>>,
) -> Option<Vec<WindowDescription>> {
    if let Some(records) = query(&ids) {
        let all_covered = if records.len() == ids.len() {
            let seen: HashSet<u32> = records.iter().map(|record| record.window_id).collect();
            seen.len() == ids.len() && ids.iter().all(|id| seen.contains(id))
        } else {
            false
        };
        if all_covered {
            return Some(
                records
                    .into_iter()
                    .map(|record| WindowDescription {
                        window_id: record.window_id,
                        pid: record.pid,
                        app_name: String::new(),
                        title: String::new(),
                        bounds: record.bounds,
                        layer: record.layer,
                        is_on_screen: false,
                        alpha: 1.0,
                    })
                    .collect(),
            );
        }
    }
    fallback(ids)
}

/// Lightweight panel-service window lookup for [`is_open_save_panel_within`].
///
/// Uses `SLSWindowQueryWindows` (`query_window_geometries`) to read only
/// `(window_id, pid, layer, bounds)`—avoiding `CGWindowListCreateDescriptionFromArray`
/// and its name/title/dictionary serialization on contended WindowServer
/// instances—and falls back to [`read_ids`] whenever the SkyLight query SPI is
/// unavailable or omits any requested id. Only `window_id`, `pid`, `layer`, and
/// `bounds` are populated on the fast path; callers needing `app_name`, `title`,
/// `alpha`, or `is_on_screen` must use [`panel_service_windows`].
fn panel_service_window_geometries(pids: Vec<i32>) -> Option<Vec<WindowDescription>> {
    panel_service_windows_with(
        Some(pids),
        crate::input::skylight::window_ids_of_pid,
        &[],
        |ids| {
            describe_window_geometries_with(
                ids,
                crate::input::skylight::query_window_geometries,
                read_ids,
            )
        },
    )
}

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds, bounded by `deadline`.
///
/// When no panel service process is running for the current user (checked from
/// local kernel process tables), returns `Bounded::Ready(false)` with zero
/// WindowServer IPC. When one or more panel services are alive, their windows
/// are fetched through a short-TTL, event-invalidated, single-flight bounded
/// gate (never the full window list). Fails closed: unreadable services or
/// service windows return `Bounded::Ready(Ok(true))`, and an expired deadline or
/// stalled earlier worker returns [`Bounded::TimedOut`]. Without a `deadline`
/// the read still ends after [`PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT`], and
/// that or a stalled earlier worker returns [`GaveUp`].
pub(crate) fn is_open_save_panel_within(
    window: &WindowDescription,
    deadline: Option<Instant>,
) -> Bounded<Result<bool, GaveUp>> {
    if is_open_save_panel_service(window.pid) {
        return Bounded::Ready(Ok(true));
    }
    let Some(services) = open_save_panel_service_instances_for_pid(window.pid) else {
        return Bounded::Ready(Ok(true));
    };
    if services.is_empty() {
        return Bounded::Ready(Ok(false));
    }
    let _ = super::cache::ensure_window_description_observers();
    let (scope, negative_ttl) = current_panel_window_scope(window.pid);
    is_open_save_panel_cached_with(
        panel_negative_cache(),
        window,
        Some(services),
        scope,
        negative_ttl,
        Instant::now,
        is_open_save_panel_service,
        |matching_services| {
            cached_panel_service_windows_stamped_with(
                panel_service_windows_cache(),
                panel_service_windows_gate(),
                Some(matching_services),
                PANEL_SERVICE_WINDOWS_CACHE_TTL,
                PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT,
                deadline,
                Instant::now,
                || {
                    cua_driver_core::desktop_state::desktop()
                        .snapshot()
                        .windows_epoch
                },
                panel_service_window_geometries,
            )
        },
    )
    .or_gave_up(deadline)
}

#[allow(clippy::too_many_arguments)]
fn is_open_save_panel_cached_with(
    negative_cache: &Mutex<PanelNegativeCache>,
    window: &WindowDescription,
    services: Option<PanelServiceKey>,
    scope: PanelWindowScope,
    negative_ttl: Duration,
    now: impl Fn() -> Instant,
    is_panel_service: impl Fn(i32) -> bool,
    service_windows: impl FnOnce(PanelServiceKey) -> Bounded<Option<StampedPanelWindows>>,
) -> Bounded<bool> {
    if is_panel_service(window.pid) {
        return Bounded::Ready(true);
    }
    let Some(services) = services else {
        return Bounded::Ready(true);
    };
    if services.is_empty() {
        return Bounded::Ready(false);
    }
    let neg_generation = {
        let guard = negative_cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.lookup(window, &services, scope, negative_ttl, now()) {
            return Bounded::Ready(false);
        }
        guard.generation
    };
    match service_windows(services.clone()) {
        Bounded::Ready(Some((windows, fetched_at))) => {
            let is_panel = is_open_save_panel_in(&windows, window, is_panel_service);
            if !is_panel {
                negative_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .store(neg_generation, window, services, scope, fetched_at);
            }
            Bounded::Ready(is_panel)
        }
        Bounded::Ready(None) => Bounded::Ready(true),
        Bounded::TimedOut => Bounded::TimedOut,
    }
}

#[cfg(test)]
fn is_open_save_panel_within_with(
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
    service_windows: impl FnOnce() -> Bounded<Option<Vec<WindowDescription>>>,
) -> Bounded<bool> {
    if is_panel_service(window.pid) {
        return Bounded::Ready(true);
    }
    match service_windows() {
        Bounded::Ready(Some(windows)) => {
            Bounded::Ready(is_open_save_panel_in(&windows, window, is_panel_service))
        }
        Bounded::Ready(None) => Bounded::Ready(true),
        Bounded::TimedOut => Bounded::TimedOut,
    }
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
/// The service's windows are read per process with the frame itself
/// ([`panel_service_windows`]): WindowServer does not report them as on screen
/// even while the panel is showing (seen on a macOS 26.5 guest), so an
/// on-screen-only list never finds them.
pub(crate) fn panel_key_recipient(pid: i32, window: u32) -> Option<i32> {
    let is_panel_for_app = move |candidate: i32| {
        let app = unsafe { responsibility_get_pid_responsible_for_pid(candidate) };
        app == pid && is_open_save_panel_service(candidate)
    };
    panel_key_recipient_with(
        || {
            let services = open_save_panel_service_pids()
                .map(|pids| pids.into_iter().filter(|&c| is_panel_for_app(c)).collect());
            panel_service_windows(services, &[window])
        },
        all_descriptions,
        pid,
        window,
        is_panel_for_app,
    )
}

/// The recipient among `service_windows`. When those cannot be read, the full
/// window list still answers: key delivery has no capture deadline to keep,
/// and a route found late beats keys sent to the wrong process.
fn panel_key_recipient_with(
    service_windows: impl FnOnce() -> Option<Vec<WindowDescription>>,
    all_windows: impl FnOnce() -> Vec<WindowDescription>,
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let mut windows = service_windows().unwrap_or_else(all_windows);
    windows.retain(|window| window.layer == 0);
    panel_key_recipient_in(&windows, pid, window, is_panel_for_app)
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

    /// The measured roster of a sandboxed app showing a Save panel: the app's
    /// on-screen panel frame, the service's off-screen shadow of the same
    /// bounds, and another service window.
    fn save_panel_roster() -> (WindowDescription, Vec<WindowDescription>) {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let frame = sized(28052, APP, 775., 219., (370., 204.));
        let shadow = WindowDescription {
            is_on_screen: false,
            ..sized(28053, SERVICE, 775., 219., (370., 204.))
        };
        let other = WindowDescription {
            is_on_screen: false,
            ..sized(28059, SERVICE, 0., 580., (500., 500.))
        };
        (frame, vec![shadow, other])
    }

    #[test]
    fn is_open_save_panel_reads_only_the_service_windows() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let service = |pid| pid == SERVICE;
        let (frame, service_windows) = save_panel_roster();

        // A window the service owns needs no read at all.
        let owned = WindowDescription {
            pid: SERVICE,
            ..frame.clone()
        };
        assert_eq!(
            is_open_save_panel_within_with(&owned, service, || panic!(
                "must not read windows for a service-owned window"
            )),
            Bounded::Ready(true)
        );

        // The app's frame is matched by the off-screen shadow.
        assert_eq!(
            is_open_save_panel_within_with(&frame, service, || Bounded::Ready(Some(
                service_windows.clone()
            ))),
            Bounded::Ready(true)
        );

        // Another window of the same app is not a panel.
        let document = sized(28058, APP, 200., 448., (600., 432.));
        assert_eq!(
            is_open_save_panel_within_with(&document, service, || Bounded::Ready(Some(
                service_windows.clone()
            ))),
            Bounded::Ready(false)
        );

        // No service running: nothing to match.
        assert_eq!(
            is_open_save_panel_within_with(&frame, service, || Bounded::Ready(Some(Vec::new()))),
            Bounded::Ready(false)
        );

        // Unknown services, unreadable service windows, and timeouts fail closed.
        assert_eq!(
            is_open_save_panel_within_with(&document, service, || Bounded::Ready(None)),
            Bounded::Ready(true)
        );
        assert_eq!(
            is_open_save_panel_within_with(&document, service, || Bounded::TimedOut),
            Bounded::TimedOut
        );
    }

    /// Check an ordinary window with empty caches, reading the service windows
    /// through `gate` with `fetch`.
    fn check_panel_with(
        gate: &Arc<PanelServiceWindowsGate>,
        default_timeout: Duration,
        deadline: Option<Instant>,
        fetch: impl FnOnce(Vec<i32>) -> Option<Vec<WindowDescription>> + Send + 'static,
    ) -> Bounded<Result<bool, GaveUp>> {
        is_open_save_panel_cached_with(
            &Mutex::new(PanelNegativeCache::default()),
            &sized(100, 10, 0., 0., (800., 600.)),
            Some(vec![(20, (1, 1))]),
            PanelWindowScope::Observed {
                observer_generation: 1,
            },
            Duration::from_secs(300),
            Instant::now,
            |pid| pid == 20,
            |services| {
                cached_panel_service_windows_stamped_with(
                    &Arc::new(Mutex::new(PanelServiceWindowsCache::default())),
                    gate,
                    Some(services),
                    Duration::from_millis(250),
                    default_timeout,
                    deadline,
                    Instant::now,
                    || 1,
                    fetch,
                )
            },
        )
        .or_gave_up(deadline)
    }

    #[test]
    fn a_stalled_panel_check_times_out_only_for_a_caller_with_a_deadline() {
        use std::sync::mpsc;

        let short = Duration::from_millis(20);
        let long = Duration::from_secs(60);

        // Without a deadline, the default timeout ends the read.
        let gate = Arc::new(PanelServiceWindowsGate::with_stall_patience(short));
        let (release, held) = mpsc::channel::<()>();
        let stalled = move |_| {
            let _ = held.recv();
            None
        };
        assert_eq!(
            check_panel_with(&gate, short, None, stalled),
            Bounded::Ready(Err(GaveUp))
        );
        assert!(gate.is_stalled());

        // The worker above is still stuck past the patience: later checks fail
        // at once instead of waiting for `long`.
        std::thread::sleep(short);
        let never = |_: Vec<i32>| -> Option<Vec<WindowDescription>> {
            panic!("a stalled gate must not start another read")
        };
        assert_eq!(
            check_panel_with(&gate, long, None, never),
            Bounded::Ready(Err(GaveUp))
        );
        assert_eq!(
            check_panel_with(&gate, long, Some(Instant::now() + long), never),
            Bounded::TimedOut
        );
        drop(release);

        // An expired caller deadline stays a timeout.
        let gate = Arc::new(PanelServiceWindowsGate::new());
        let (release, held) = mpsc::channel::<()>();
        let stalled = move |_| {
            let _ = held.recv();
            None
        };
        assert_eq!(
            check_panel_with(&gate, long, Some(Instant::now() + short), stalled),
            Bounded::TimedOut
        );
        drop(release);
    }

    #[test]
    fn panel_service_windows_are_listed_per_process_and_described_once() {
        const SERVICE: i32 = 20;
        const OTHER_SERVICE: i32 = 21;
        let (frame, service_windows) = save_panel_roster();
        let ids_of = |pid| match pid {
            SERVICE => Some(vec![28053, 28059]),
            OTHER_SERVICE => Some(vec![]),
            _ => None,
        };

        // No service running: nothing is listed or described.
        assert_eq!(
            panel_service_windows_with(
                Some(Vec::new()),
                |_| panic!("no service to list"),
                &[],
                |_| panic!("nothing to describe"),
            ),
            Some(Vec::new())
        );
        // Services without windows: nothing is described.
        assert_eq!(
            panel_service_windows_with(Some(vec![OTHER_SERVICE]), ids_of, &[1], |_| panic!(
                "nothing to describe"
            )),
            Some(Vec::new())
        );

        // Several services: one description lookup with every id and the
        // extras, sorted and deduplicated.
        let mut asked = None;
        let mut described = service_windows.clone();
        described.push(frame.clone());
        let found = panel_service_windows_with(
            Some(vec![SERVICE, OTHER_SERVICE]),
            ids_of,
            &[28052, 28053],
            |ids| {
                asked = Some(ids);
                Some(described.clone())
            },
        )
        .unwrap();
        assert_eq!(asked, Some(vec![28052, 28053, 28059]));
        assert_eq!(found.len(), 3);

        // An id now owned by another process is dropped unless asked for.
        let reused = sized(28059, 99, 0., 0., (10., 10.));
        let found = panel_service_windows_with(Some(vec![SERVICE]), ids_of, &[], |_| {
            Some(vec![service_windows[0].clone(), reused.clone()])
        })
        .unwrap();
        assert_eq!(found, vec![service_windows[0].clone()]);

        // Unknown services, an unreadable service, or a failed description
        // give no answer.
        assert_eq!(
            panel_service_windows_with(None, ids_of, &[], |_| panic!("not reached")),
            None
        );
        assert_eq!(
            panel_service_windows_with(Some(vec![SERVICE, 30]), ids_of, &[], |_| panic!(
                "not reached"
            )),
            None
        );
        assert_eq!(
            panel_service_windows_with(Some(vec![SERVICE]), ids_of, &[], |_| None),
            None
        );
    }

    #[test]
    fn panel_key_recipient_reads_the_full_list_only_without_service_windows() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let (frame, mut windows) = save_panel_roster();
        windows.push(frame.clone());

        // Service windows answer without the full list.
        assert_eq!(
            panel_key_recipient_with(
                || Some(windows.clone()),
                || panic!("must not read the full window list"),
                APP,
                frame.window_id,
                |pid| pid == SERVICE,
            ),
            Some(SERVICE)
        );
        // No service running: no recipient, and no full list.
        assert_eq!(
            panel_key_recipient_with(
                || Some(Vec::new()),
                || panic!("must not read the full window list"),
                APP,
                frame.window_id,
                |_| true,
            ),
            None
        );
        // Unreadable service windows: the full list still routes the keys.
        assert_eq!(
            panel_key_recipient_with(
                || None,
                || windows.clone(),
                APP,
                frame.window_id,
                |pid| pid == SERVICE,
            ),
            Some(SERVICE)
        );
    }

    #[test]
    fn panel_service_cache_and_current_user_pids_handle_reuse_ttl_and_growth() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService";

        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0,
            |_| Some((1, 2)),
            |_| Some(panel_path.into()),
            |_| Some(900),
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(1),
            |_| Some((1, 2)),
            |_| panic!("cache hit must skip proc_pidpath"),
            |_| panic!("cache hit must skip responsibility lookup"),
        ));
        // PID reuse (different start stamp) re-probes immediately.
        assert!(!is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2),
            |_| Some((9, 9)),
            |_| Some("/usr/bin/true".into()),
            |_| panic!("non-panel process must not query responsibility"),
        ));
        // Expired TTL re-probes.
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2) + PANEL_SERVICE_CACHE_TTL,
            |_| Some((9, 9)),
            |_| Some(panel_path.into()),
            |_| Some(901),
        ));

        // Sizing retry and fail-closed None on persistent overflow.
        let pid_size = std::mem::size_of::<i32>();
        let mut attempts = 0;
        let pids = current_user_pids_with(|buf| match buf {
            None => Some(pid_size * 2),
            Some(slice) => {
                attempts += 1;
                if attempts == 1 {
                    Some(std::mem::size_of_val(slice))
                } else {
                    slice[0] = 101;
                    slice[1] = 0;
                    slice[2] = 202;
                    Some(pid_size * 3)
                }
            }
        });
        assert_eq!(pids, Some(vec![101, 202]));
        assert_eq!(
            current_user_pids_with(|buf| match buf {
                None => Some(pid_size),
                Some(slice) => Some(std::mem::size_of_val(slice)),
            }),
            None
        );
    }

    #[test]
    fn open_save_panel_service_instances_sorts_dedups_and_fails_closed_without_stamp() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/com.apple.appkit.xpc.openAndSavePanelService";

        assert_eq!(
            open_save_panel_service_instances_with(None, |_| panic!("must not probe")),
            None
        );
        assert_eq!(
            open_save_panel_service_instances_with(Some(vec![]), |_| panic!("must not probe")),
            Some(vec![])
        );
        assert_eq!(
            open_save_panel_service_instances_with(Some(vec![30, 10, 20, 10]), |pid| match pid {
                10 => PanelServiceProbe::Service {
                    stamp: (1, 2),
                    responsible_pid: Some(100),
                },
                20 => PanelServiceProbe::NotService,
                30 => PanelServiceProbe::Service {
                    stamp: (3, 4),
                    responsible_pid: None,
                },
                _ => unreachable!(),
            }),
            Some(vec![(10, (1, 2)), (30, (3, 4))])
        );
        // A panel service whose start stamp cannot be read fails closed so PID
        // reuse can never alias a cached entry.
        assert_eq!(
            probe_open_save_panel_service_with(
                &cache,
                77,
                t0,
                |_| None,
                |_| Some(panel_path.into()),
                |_| Some(100),
            ),
            PanelServiceProbe::ServiceWithoutStamp
        );
        assert_eq!(
            open_save_panel_service_instances_with(Some(vec![10, 77]), |pid| {
                if pid == 10 {
                    PanelServiceProbe::Service {
                        stamp: (1, 2),
                        responsible_pid: Some(100),
                    }
                } else {
                    PanelServiceProbe::ServiceWithoutStamp
                }
            }),
            None
        );
    }

    fn wait_until(cond: impl Fn() -> bool) {
        let limit = Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(Instant::now() < limit, "timed out waiting for condition");
            std::thread::yield_now();
        }
    }

    #[test]
    fn panel_service_windows_cache_fast_paths_ttl_pre_probe_stamp_and_invalidation() {
        use std::sync::atomic::{AtomicU64, AtomicUsize};

        let (_, roster) = save_panel_roster();
        let cache = Arc::new(Mutex::new(PanelServiceWindowsCache::default()));
        let gate = Arc::new(PanelServiceWindowsGate::new());
        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let epoch = Arc::new(AtomicU64::new(1));
        let ttl = Duration::from_millis(250);
        let default_timeout = Duration::from_secs(2);
        let expired_deadline = Some(Instant::now() - Duration::from_millis(1));
        let fetches = Arc::new(AtomicUsize::new(0));

        let call = |services: Option<PanelServiceKey>,
                    deadline: Option<Instant>,
                    result: Option<Vec<WindowDescription>>,
                    advance_ms: u64| {
            let clock_r = Arc::clone(&clock);
            let clock_f = Arc::clone(&clock);
            let epoch_r = Arc::clone(&epoch);
            let fetches_f = Arc::clone(&fetches);
            cached_panel_service_windows_with(
                &cache,
                &gate,
                services,
                ttl,
                default_timeout,
                deadline,
                move || *clock_r.lock().unwrap(),
                move || epoch_r.load(Ordering::SeqCst),
                move |_| {
                    fetches_f.fetch_add(1, Ordering::SeqCst);
                    if advance_ms > 0 {
                        *clock_f.lock().unwrap() += Duration::from_millis(advance_ms);
                    }
                    result
                },
            )
        };

        // No running services short-circuits even when the deadline already expired.
        assert_eq!(
            call(Some(vec![]), expired_deadline, None, 0),
            Bounded::Ready(Some(vec![]))
        );
        // Unreadable service list fails closed without fetching.
        assert_eq!(call(None, expired_deadline, None, 0), Bounded::Ready(None));
        // Cold miss with expired deadline times out without fetching.
        assert_eq!(
            call(
                Some(vec![(20, (1, 1))]),
                expired_deadline,
                Some(roster.clone()),
                0
            ),
            Bounded::TimedOut
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 0);

        // Slow fetch advancing clock by 100 ms stamps `fetched_at` at `t0` (pre-probe).
        assert_eq!(
            call(Some(vec![(20, (1, 1))]), None, Some(roster.clone()), 100),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Warm hit at t0 + 249 ms skips fetching even with an expired deadline.
        *clock.lock().unwrap() = t0 + Duration::from_millis(249);
        assert_eq!(
            call(Some(vec![(20, (1, 1))]), expired_deadline, None, 0),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // At t0 + 250 ms (ttl from pre-probe start), the entry expires.
        *clock.lock().unwrap() = t0 + ttl;
        let t1 = t0 + ttl;
        assert_eq!(
            call(Some(vec![(20, (1, 1))]), None, Some(roster.clone()), 0),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 2);

        // Clock regression misses the cache.
        *clock.lock().unwrap() = t1 - Duration::from_millis(1);
        assert_eq!(
            call(Some(vec![(20, (1, 1))]), None, Some(roster.clone()), 0),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 3);

        // PID reuse (different start stamp) or a new panel service PID misses immediately.
        assert_eq!(
            call(Some(vec![(20, (1, 2))]), None, Some(roster.clone()), 0),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 4);
        assert_eq!(
            call(
                Some(vec![(20, (1, 2)), (21, (2, 1))]),
                None,
                Some(roster.clone()),
                0
            ),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 5);

        // `windows_epoch` change misses immediately.
        epoch.store(2, Ordering::SeqCst);
        assert_eq!(
            call(
                Some(vec![(20, (1, 2)), (21, (2, 1))]),
                None,
                Some(roster.clone()),
                0
            ),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 6);

        // Explicit invalidation misses immediately.
        cache.lock().unwrap().invalidate();
        assert_eq!(
            call(
                Some(vec![(20, (1, 2)), (21, (2, 1))]),
                None,
                Some(roster.clone()),
                0
            ),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 7);

        // Failed lookup (`None`) is never cached; next call retries and succeeds.
        cache.lock().unwrap().invalidate();
        assert_eq!(
            call(Some(vec![(20, (1, 2))]), None, None, 0),
            Bounded::Ready(None)
        );
        assert_eq!(
            call(Some(vec![(20, (1, 2))]), None, Some(roster.clone()), 0),
            Bounded::Ready(Some(roster))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn panel_service_windows_gate_coalesces_bounds_stalls_and_recovers_from_panic() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        let (_, roster) = save_panel_roster();
        let cache = Arc::new(Mutex::new(PanelServiceWindowsCache::default()));
        let gate = Arc::new(PanelServiceWindowsGate::new());
        let services = vec![(20, (1, 1))];
        let ttl = Duration::from_secs(10);
        let fetches = Arc::new(AtomicUsize::new(0));

        // 1. Concurrent callers coalesce; a tight-deadline caller timing out
        //    does not stall or expire the flight while a follower still waits.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c1 = Arc::clone(&cache);
        let g1 = Arc::clone(&gate);
        let s1 = services.clone();
        let f1 = Arc::clone(&fetches);
        let r1 = roster.clone();
        let follower = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c1,
                &g1,
                Some(s1),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                move |_| {
                    f1.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(r1)
                },
            )
        });
        entered_rx.recv().unwrap();

        let tight = cached_panel_service_windows_with(
            &cache,
            &gate,
            Some(services.clone()),
            ttl,
            Duration::from_secs(2),
            Some(Instant::now() + Duration::from_millis(15)),
            Instant::now,
            || 1,
            |_| panic!("tight caller must coalesce onto active flight"),
        );
        assert_eq!(tight, Bounded::TimedOut);
        assert!(!gate.is_stalled());

        let c2 = Arc::clone(&cache);
        let g2 = Arc::clone(&gate);
        let s2 = services.clone();
        let second_follower = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c2,
                &g2,
                Some(s2),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("second follower must coalesce onto active flight"),
            )
        });
        wait_until(|| gate.active_waiters() == 2);
        let _ = release_tx.send(());
        assert_eq!(
            follower.join().unwrap(),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(
            second_follower.join().unwrap(),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);

        // Result was cached because at least one waiter remained until completion.
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &gate,
                Some(services.clone()),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("must hit cache populated by coalesced flight"),
            ),
            Bounded::Ready(Some(roster.clone()))
        );

        // 2a. Within `stall_patience`, a follow-up caller with the same
        //     `(services, fence)` coalesces onto an orphaned flight instead of
        //     failing fast, and a completed late probe warms the cache under a
        //     matching generation and epoch.
        let short_gate = Arc::new(PanelServiceWindowsGate::with_stall_patience(
            Duration::from_millis(80),
        ));
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cs = Arc::clone(&cache);
        let gs = Arc::clone(&gate);
        let ss = services.clone();
        let warm_roster = vec![roster[0].clone()];
        let tight_leader = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cs,
                &gs,
                Some(ss),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_millis(20)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(warm_roster)
                },
            )
        });
        entered_rx.recv().unwrap();
        assert_eq!(tight_leader.join().unwrap(), Bounded::TimedOut);
        assert!(gate.is_stalled());

        let c_follow = Arc::clone(&cache);
        let g_follow = Arc::clone(&gate);
        let s_follow = services.clone();
        let coalesced_followup = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c_follow,
                &g_follow,
                Some(s_follow),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("follow-up within stall_patience must coalesce onto orphaned flight"),
            )
        });
        wait_until(|| gate.active_waiters() == 1 && !gate.is_stalled());
        let _ = release_tx.send(());
        assert_eq!(
            coalesced_followup.join().unwrap(),
            Bounded::Ready(Some(vec![roster[0].clone()]))
        );
        wait_until(|| !gate.has_active_flight());
        assert!(cache.lock().unwrap().entry.is_some());

        // 2b. Past `stall_patience`, later cold callers fail fast without
        //     spawning, empty service lists still short-circuit, and a late
        //     valid completion still warms the cache (fenced by generation).
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let late_warm = vec![roster[0].clone()];
        let cs = Arc::clone(&cache);
        let gs = Arc::clone(&short_gate);
        let ss = services.clone();
        let started_stalling = Instant::now();
        let stalling_caller = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cs,
                &gs,
                Some(ss),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_millis(20)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(late_warm)
                },
            )
        });
        entered_rx.recv().unwrap();
        assert_eq!(stalling_caller.join().unwrap(), Bounded::TimedOut);
        assert!(short_gate.is_stalled());
        if let Some(remaining) = Duration::from_millis(100).checked_sub(started_stalling.elapsed())
        {
            std::thread::sleep(remaining);
        }

        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &short_gate,
                Some(services.clone()),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("probe past stall_patience must fail fast without fetching"),
            ),
            Bounded::TimedOut
        );
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &short_gate,
                Some(vec![]),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("empty services must bypass stalled gate"),
            ),
            Bounded::Ready(Some(vec![]))
        );

        let _ = release_tx.send(());
        wait_until(|| !short_gate.has_active_flight());
        assert_eq!(
            cache.lock().unwrap().entry.as_ref().map(|e| &e.windows),
            Some(&vec![roster[0].clone()]),
            "late valid probe under unchanged generation and epoch must warm cache"
        );

        // 3. Mid-flight invalidation blocks stale writeback and prevents a
        //    newer-fence caller from joining the older flight.
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c3 = Arc::clone(&cache);
        let g3 = Arc::clone(&gate);
        let s3 = services.clone();
        let old_roster = vec![roster[0].clone()];
        let old_caller = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c3,
                &g3,
                Some(s3),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(old_roster)
                },
            )
        });
        entered_rx.recv().unwrap();
        cache.lock().unwrap().invalidate();

        let (fresh_entered_tx, fresh_entered_rx) = mpsc::channel();
        let c4 = Arc::clone(&cache);
        let g4 = Arc::clone(&gate);
        let s4 = services.clone();
        let fresh_roster = roster.clone();
        let new_caller = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c4,
                &g4,
                Some(s4),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = fresh_entered_tx.send(());
                    Some(fresh_roster)
                },
            )
        });
        // Wait briefly to confirm the newer caller does not start a second worker
        // while the older healthy flight is still running.
        assert!(fresh_entered_rx
            .recv_timeout(Duration::from_millis(20))
            .is_err());
        let _ = release_tx.send(());
        assert_eq!(
            old_caller.join().unwrap(),
            Bounded::Ready(Some(vec![roster[0].clone()]))
        );
        assert_eq!(
            new_caller.join().unwrap(),
            Bounded::Ready(Some(roster.clone()))
        );

        // 3b. A newer-fence caller waiting on `slot_changed` wakes with
        //     `Bounded::TimedOut` once the older orphaned flight exceeds
        //     `stall_patience`, and late writeback from the invalidated flight
        //     is strictly blocked by the generation fence.
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c5 = Arc::clone(&cache);
        let g5 = Arc::clone(&short_gate);
        let s5 = services.clone();
        let stalling = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c5,
                &g5,
                Some(s5),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_millis(20)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(vec![])
                },
            )
        });
        entered_rx.recv().unwrap();
        cache.lock().unwrap().invalidate();
        let c6 = Arc::clone(&cache);
        let g6 = Arc::clone(&short_gate);
        let s6 = services.clone();
        let long_waiter_start = Instant::now();
        let long_waiter = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c6,
                &g6,
                Some(s6),
                ttl,
                Duration::from_secs(5),
                Some(Instant::now() + Duration::from_secs(5)),
                Instant::now,
                || 1,
                |_| panic!("must not start while older flight stalled"),
            )
        });
        assert_eq!(stalling.join().unwrap(), Bounded::TimedOut);
        assert_eq!(long_waiter.join().unwrap(), Bounded::TimedOut);
        assert!(
            long_waiter_start.elapsed() < Duration::from_secs(2),
            "newer-fence waiter should wake when older flight exceeds stall_patience"
        );
        let _ = release_tx.send(());
        wait_until(|| !short_gate.has_active_flight());
        assert!(
            cache.lock().unwrap().entry.is_none(),
            "generation fence must block late writeback after mid-flight invalidation"
        );

        // 4. Worker panic returns fail-closed None and leaves the gate reusable.
        cache.lock().unwrap().invalidate();
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &gate,
                Some(services.clone()),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("panel lookup boom"),
            ),
            Bounded::Ready(None)
        );
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &gate,
                Some(services),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                {
                    let expected = roster.clone();
                    move |_| Some(expected)
                },
            ),
            Bounded::Ready(Some(roster))
        );
    }

    #[test]
    fn window_cache_invalidations_clear_panel_service_windows_cache() {
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (_, roster) = save_panel_roster();
        let cache = panel_service_windows_cache();
        let seed = || {
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            let generation = guard.generation;
            guard.store(
                generation,
                vec![(20, (1, 1))],
                1,
                Instant::now(),
                roster.clone(),
            );
            generation
        };

        for (label, invalidate) in [
            ("clear_on_screen_cache", clear_on_screen_cache as fn()),
            (
                "invalidate_window_description_cache",
                invalidate_window_description_cache as fn(),
            ),
            (
                "invalidate_window_description",
                (|| invalidate_window_description(42)) as fn(),
            ),
            (
                "invalidate_space_cache",
                crate::input::skylight::invalidate_space_cache as fn(),
            ),
        ] {
            let before = seed();
            invalidate();
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            assert_ne!(guard.generation, before, "{label} must advance generation");
            assert!(guard.entry.is_none(), "{label} must clear cached entry");
        }
    }

    #[test]
    fn panel_service_discovery_scopes_by_responsible_pid_and_fails_closed() {
        const TARGET_APP: i32 = 100;
        const HELPER_CHILD: i32 = 101;
        const UNRELATED_APP: i32 = 200;

        // 1. Panel services belonging solely to an unrelated app are skipped.
        let skipped = open_save_panel_service_instances_for_pid_with(
            TARGET_APP,
            Some(vec![10, 20, 30]),
            |pid| match pid {
                TARGET_APP => Some(TARGET_APP),
                _ => None,
            },
            |pid| match pid {
                10 => PanelServiceProbe::Service {
                    stamp: (1, 1),
                    responsible_pid: Some(UNRELATED_APP),
                },
                20 => PanelServiceProbe::NotService,
                30 => PanelServiceProbe::Service {
                    stamp: (3, 1),
                    responsible_pid: Some(UNRELATED_APP + 1),
                },
                _ => unreachable!(),
            },
        );
        assert_eq!(skipped, Some(vec![]));

        // 2. Keeps services attributed to target_pid, attributed to target_pid's
        //    responsible PID (helper/child process), or unattributed/self-attributed
        //    (<= 0 / None / == service_pid, fail-closed).
        let kept = open_save_panel_service_instances_for_pid_with(
            HELPER_CHILD,
            Some(vec![11, 12, 13, 14, 15, 16]),
            |pid| match pid {
                HELPER_CHILD => Some(TARGET_APP),
                _ => None,
            },
            |pid| match pid {
                // Direct match on window.pid
                11 => PanelServiceProbe::Service {
                    stamp: (11, 1),
                    responsible_pid: Some(HELPER_CHILD),
                },
                // Shared host app responsible PID match
                12 => PanelServiceProbe::Service {
                    stamp: (12, 1),
                    responsible_pid: Some(TARGET_APP),
                },
                // Unattributed (None) -> fail-closed kept
                13 => PanelServiceProbe::Service {
                    stamp: (13, 1),
                    responsible_pid: None,
                },
                // Self-attributed (== service_pid) -> fail-closed kept
                14 => PanelServiceProbe::Service {
                    stamp: (14, 1),
                    responsible_pid: Some(14),
                },
                // Negative / zero responsible PID -> fail-closed kept
                15 => PanelServiceProbe::Service {
                    stamp: (15, 1),
                    responsible_pid: Some(-1),
                },
                // Unrelated app -> skipped
                16 => PanelServiceProbe::Service {
                    stamp: (16, 1),
                    responsible_pid: Some(UNRELATED_APP),
                },
                _ => unreachable!(),
            },
        );
        assert_eq!(
            kept,
            Some(vec![
                (11, (11, 1)),
                (12, (12, 1)),
                (13, (13, 1)),
                (14, (14, 1)),
                (15, (15, 1)),
            ])
        );

        // 3. Unreadable process list or missing start stamp still fails closed (`None`).
        assert_eq!(
            open_save_panel_service_instances_for_pid_with(
                TARGET_APP,
                None,
                |_| panic!("must not read responsibility"),
                |_| panic!("must not probe"),
            ),
            None
        );
        assert_eq!(
            open_save_panel_service_instances_for_pid_with(
                TARGET_APP,
                Some(vec![11, 99]),
                |_| Some(TARGET_APP),
                |pid| {
                    if pid == 11 {
                        PanelServiceProbe::Service {
                            stamp: (11, 1),
                            responsible_pid: Some(UNRELATED_APP),
                        }
                    } else {
                        PanelServiceProbe::ServiceWithoutStamp
                    }
                },
            ),
            None
        );

        // 4. Missing or non-positive target responsible PID fails closed and
        //    retains the panel service instead of dropping it.
        for missing_target_resp in [None, Some(0), Some(-1)] {
            assert_eq!(
                open_save_panel_service_instances_for_pid_with(
                    HELPER_CHILD,
                    Some(vec![12]),
                    |_| missing_target_resp,
                    |_| PanelServiceProbe::Service {
                        stamp: (12, 1),
                        responsible_pid: Some(UNRELATED_APP),
                    },
                ),
                Some(vec![(12, (12, 1))]),
                "missing target responsibility ({missing_target_resp:?}) must fail closed"
            );
        }
    }

    #[test]
    fn panel_negative_cache_observed_scope_invalidates_precisely_and_never_caches_positive_or_offscreen(
    ) {
        use std::cell::Cell;

        let neg_cache = Mutex::new(PanelNegativeCache::default());
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let ttl = Duration::from_secs(300);
        let scope = PanelWindowScope::Observed {
            observer_generation: 7,
        };
        let services = vec![(20, (1, 1))];
        let doc_win = sized(100, 10, 0., 0., (800., 600.));
        let probes = Cell::new(0usize);

        // First probe misses and caches the negative confirmation under Observed scope.
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &doc_win,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 1);

        // Repeated check hits negative cache with 0 WindowServer probes.
        clock.set(t0 + Duration::from_secs(10));
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &doc_win,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| panic!("observed negative cache hit must not probe"),
            ),
            Bounded::Ready(false)
        );

        // New window_id (newly opened free-standing panel) always misses immediately.
        let panel_frame = sized(101, 10, 120., 120., (640., 420.));
        let panel_shadow = sized(201, 20, 120., 120., (640., 420.));
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &panel_frame,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![panel_shadow.clone()], clock.get())))
                },
            ),
            Bounded::Ready(true)
        );
        assert_eq!(probes.get(), 2);

        // Positive (`true`) result is NEVER cached in PanelNegativeCache.
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &panel_frame,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![panel_shadow.clone()], clock.get())))
                },
            ),
            Bounded::Ready(true)
        );
        assert_eq!(probes.get(), 3);

        // Off-screen window (`!is_on_screen`) is NEVER cached even when negative.
        let mut off_screen = sized(102, 10, 0., 0., (800., 600.));
        off_screen.is_on_screen = false;
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &off_screen,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &off_screen,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 5);

        // Bounds change misses immediately.
        let moved_doc = sized(100, 10, 10., 0., (800., 600.));
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 6);

        // Panel-service set change (new service or PID reuse) misses immediately.
        let changed_services = vec![(20, (1, 2))];
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(changed_services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 7);

        // Unobserved scope never hits or writes PanelNegativeCache.
        let unobserved = PanelWindowScope::Unobserved { windows_epoch: 1 };
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(changed_services.clone()),
                unobserved,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 8);

        // Per-window, per-pid, and global invalidations all miss immediately.
        neg_cache.lock().unwrap().invalidate_window(100);
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(changed_services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 9);

        neg_cache.lock().unwrap().invalidate_pid(10);
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(changed_services.clone()),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 10);

        // TTL expiry misses immediately.
        clock.set(t0 + Duration::from_secs(10) + ttl);
        assert_eq!(
            is_open_save_panel_cached_with(
                &neg_cache,
                &moved_doc,
                Some(changed_services),
                scope,
                ttl,
                || clock.get(),
                |pid| pid == 20,
                |_| {
                    probes.set(probes.get() + 1);
                    Bounded::Ready(Some((vec![], clock.get())))
                },
            ),
            Bounded::Ready(false)
        );
        assert_eq!(probes.get(), 11);
    }

    #[test]
    fn panel_negative_cache_survives_clear_on_screen_cache_and_clears_on_space_and_workspace_events(
    ) {
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let doc_win = sized(777, 10, 0., 0., (800., 600.));
        let services = vec![(20, (1, 1))];
        let scope = PanelWindowScope::Observed {
            observer_generation: 3,
        };
        let seed = || {
            let mut guard = panel_negative_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let gen = guard.generation;
            guard.store(gen, &doc_win, services.clone(), scope, Instant::now());
            gen
        };

        // Unrelated `clear_on_screen_cache()` and `InvalidateWindowCacheGuard`
        // must NOT clear observer-scoped negative confirmations.
        seed();
        clear_on_screen_cache();
        assert!(panel_negative_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(
                &doc_win,
                &services,
                scope,
                Duration::from_secs(300),
                Instant::now()
            ));
        invalidate_window_description_cache();
        assert!(panel_negative_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(
                &doc_win,
                &services,
                scope,
                Duration::from_secs(300),
                Instant::now()
            ));

        // Space/display/lock invalidation (`invalidate_space_cache`) and
        // workspace hide/terminate notifications MUST clear it immediately.
        for (label, invalidate) in [
            (
                "invalidate_space_cache",
                crate::input::skylight::invalidate_space_cache as fn(),
            ),
            (
                "workspace_did_hide",
                (|| {
                    crate::apps::handle_workspace_invalidation_notification(
                        "NSWorkspaceDidHideApplicationNotification",
                    )
                }) as fn(),
            ),
        ] {
            let before = seed();
            invalidate();
            let guard = panel_negative_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            assert_ne!(guard.generation, before, "{label} must advance generation");
            assert!(
                guard.entries.is_empty(),
                "{label} must clear observer-scoped negative confirmations"
            );
        }
    }

    #[test]
    fn panel_negative_invalidations_clear_service_windows_cache_and_prevent_stale_promotion() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let doc_win = sized(778, 10, 0., 0., (800., 600.));
        let panel_shadow = sized(888, 20, 0., 0., (800., 600.));
        let services = vec![(20, (1, 1))];
        let scope = PanelWindowScope::Observed {
            observer_generation: 5,
        };

        for (label, invalidate) in [
            (
                "invalidate_panel_negative_cache",
                invalidate_panel_negative_cache as fn(),
            ),
            (
                "invalidate_panel_negative_window",
                (|| invalidate_panel_negative_window(778)) as fn(),
            ),
            (
                "invalidate_panel_negative_for_pid",
                (|| invalidate_panel_negative_for_pid(10)) as fn(),
            ),
        ] {
            let t0 = Instant::now();
            let win_gen_before = {
                let mut guard = panel_service_windows_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let gen = guard.generation;
                guard.store(gen, services.clone(), 1, t0, Vec::new());
                gen
            };
            let neg_gen_before = {
                let mut guard = panel_negative_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let gen = guard.generation;
                guard.store(gen, &doc_win, services.clone(), scope, t0);
                gen
            };

            invalidate();

            {
                let guard = panel_service_windows_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                assert_ne!(
                    guard.generation, win_gen_before,
                    "{label} must advance PanelServiceWindowsCache generation"
                );
                assert!(
                    guard.entry.is_none(),
                    "{label} must clear PanelServiceWindowsCache entry"
                );
            }
            {
                let guard = panel_negative_cache()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                assert_ne!(
                    guard.generation, neg_gen_before,
                    "{label} must advance PanelNegativeCache generation"
                );
                assert!(
                    !guard.entries.contains_key(&778),
                    "{label} must evict negative entry for window 778"
                );
            }

            // A follow-up check still within the 250 ms TTL must re-probe rather
            // than promoting the pre-event empty snapshot into PanelNegativeCache.
            let probes = Arc::new(AtomicUsize::new(0));
            let probes_for_fetch = Arc::clone(&probes);
            let shadow = panel_shadow.clone();
            let gate = Arc::new(PanelServiceWindowsGate::new());
            let after_event = t0 + Duration::from_millis(10);
            let result = is_open_save_panel_cached_with(
                panel_negative_cache(),
                &doc_win,
                Some(services.clone()),
                scope,
                Duration::from_secs(300),
                || after_event,
                |pid| pid == 20,
                |matching_services| {
                    cached_panel_service_windows_stamped_with(
                        panel_service_windows_cache(),
                        &gate,
                        Some(matching_services),
                        PANEL_SERVICE_WINDOWS_CACHE_TTL,
                        PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT,
                        None,
                        move || after_event,
                        || 1,
                        move |_| {
                            probes_for_fetch.fetch_add(1, Ordering::AcqRel);
                            Some(vec![shadow])
                        },
                    )
                },
            );
            assert_eq!(
                result,
                Bounded::Ready(true),
                "{label} must force a fresh probe that sees the newly opened panel"
            );
            assert_eq!(probes.load(Ordering::Acquire), 1);
            assert!(
                !has_cached_panel_negative_for_test(778),
                "{label} must not promote a stale empty snapshot into PanelNegativeCache"
            );
        }

        // Zero / non-positive identifiers remain no-ops for both caches.
        let t0 = Instant::now();
        {
            let mut guard = panel_service_windows_cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let gen = guard.generation;
            guard.store(gen, services, 1, t0, Vec::new());
        }
        invalidate_panel_negative_window(0);
        invalidate_panel_negative_for_pid(0);
        invalidate_panel_negative_for_pid(-5);
        assert!(has_cached_panel_service_windows_for_test());

        invalidate_panel_negative_cache();
    }

    #[test]
    fn startup_prewarm_only_warms_snapshot_for_single_service() {
        let s1 = (10, (1, 1));
        let s2 = (20, (2, 1));
        let mut warmed: Vec<PanelServiceKey> = Vec::new();

        startup_prewarm_panel_services_with(None, |s| warmed.push(s));
        startup_prewarm_panel_services_with(Some(Vec::new()), |s| warmed.push(s));
        startup_prewarm_panel_services_with(Some(vec![s1, s2]), |s| warmed.push(s));
        assert!(warmed.is_empty());

        startup_prewarm_panel_services_with(Some(vec![s1]), |s| warmed.push(s));
        assert_eq!(warmed, vec![vec![s1]]);
    }

    #[test]
    fn prewarm_panel_service_windows_is_nonblocking_coalesces_and_skips_when_busy() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        assert_eq!(PANEL_SERVICE_PREWARM_STALL_PATIENCE, Duration::from_secs(1));
        assert!(PANEL_SERVICE_PREWARM_STALL_PATIENCE < PANEL_SERVICE_STALL_PATIENCE);

        let (_, roster) = save_panel_roster();
        let cache = Arc::new(Mutex::new(PanelServiceWindowsCache::default()));
        let gate = Arc::new(PanelServiceWindowsGate::new());
        let services = vec![(20, (1, 1))];
        let ttl = Duration::from_secs(10);

        // Empty service list is a no-op.
        assert!(!prewarm_panel_service_windows_with(
            &cache,
            &gate,
            Vec::new(),
            ttl,
            Instant::now,
            || 1,
            |_| panic!("empty services must not fetch"),
        ));

        // Cold prewarm starts immediately without holding a foreground waiter slot.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fetches = Arc::new(AtomicUsize::new(0));
        let f1 = Arc::clone(&fetches);
        let r1 = roster.clone();
        assert!(prewarm_panel_service_windows_with(
            &cache,
            &gate,
            services.clone(),
            ttl,
            Instant::now,
            || 1,
            move |_| {
                f1.fetch_add(1, Ordering::SeqCst);
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Some(r1)
            },
        ));
        entered_rx.recv().unwrap();
        assert_eq!(gate.active_waiters(), 0);
        assert!(gate.is_stalled());

        // A second prewarm while a flight is active returns immediately without queueing.
        assert!(!prewarm_panel_service_windows_with(
            &cache,
            &gate,
            vec![(21, (2, 1))],
            ttl,
            Instant::now,
            || 1,
            |_| panic!("prewarm must skip while gate is busy"),
        ));

        // A matching same-fence foreground caller coalesces onto the in-flight prewarm.
        let cf = Arc::clone(&cache);
        let gf = Arc::clone(&gate);
        let sf = services.clone();
        let follower = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cf,
                &gf,
                Some(sf),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                |_| panic!("matching caller must coalesce onto active prewarm"),
            )
        });
        wait_until(|| gate.active_waiters() == 1 && !gate.is_stalled());
        let _ = release_tx.send(());
        assert_eq!(
            follower.join().unwrap(),
            Bounded::Ready(Some(roster.clone()))
        );
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        wait_until(|| !gate.has_active_flight());

        // Warm cache skips prewarm without fetching.
        assert!(!prewarm_panel_service_windows_with(
            &cache,
            &gate,
            services.clone(),
            ttl,
            Instant::now,
            || 1,
            |_| panic!("warm cache must skip prewarm"),
        ));

        // Prewarm uses `prewarm_stall_patience` (shorter than the 5 s
        // `stall_patience`) while unjoined: different-service and newer-fence
        // callers exit at `prewarm_stall_patience`, post-expiry matching
        // callers fail fast immediately, and a stale-fence prewarm never writes
        // back to the cache.
        let split_gate = Arc::new(PanelServiceWindowsGate::with_stall_patiences(
            Duration::from_secs(5),
            Duration::from_millis(60),
        ));
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let stale_roster = roster.clone();
        assert!(prewarm_panel_service_windows_with(
            &cache,
            &split_gate,
            services.clone(),
            ttl,
            Instant::now,
            || 1,
            move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Some(stale_roster)
            },
        ));
        entered_rx.recv().unwrap();
        let waited_start = Instant::now();
        let result = cached_panel_service_windows_with(
            &cache,
            &split_gate,
            Some(vec![(21, (2, 1))]),
            ttl,
            Duration::from_secs(5),
            Some(Instant::now() + Duration::from_secs(5)),
            Instant::now,
            || 1,
            |_| panic!("must not spawn while stalled prewarm occupies gate"),
        );
        assert_eq!(result, Bounded::TimedOut);
        assert!(
            waited_start.elapsed() < Duration::from_secs(2),
            "different-service caller must stop at prewarm_stall_patience, not 5 s stall_patience"
        );
        // Once `prewarm_stall_patience` elapsed, both a same-service matching
        // caller and a same-service newer-fence caller fail fast immediately.
        let fast_start = Instant::now();
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &split_gate,
                Some(services.clone()),
                ttl,
                Duration::from_secs(5),
                Some(Instant::now() + Duration::from_secs(5)),
                Instant::now,
                || 1,
                |_| panic!("must fail fast past prewarm_stall_patience"),
            ),
            Bounded::TimedOut
        );
        cache.lock().unwrap().invalidate();
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &split_gate,
                Some(services.clone()),
                ttl,
                Duration::from_secs(5),
                Some(Instant::now() + Duration::from_secs(5)),
                Instant::now,
                || 1,
                |_| panic!("newer-fence caller must fail fast past prewarm_stall_patience"),
            ),
            Bounded::TimedOut
        );
        assert!(fast_start.elapsed() < Duration::from_secs(1));
        drop(release_tx);
        wait_until(|| !split_gate.has_active_flight());
        assert!(
            cache.lock().unwrap().entry.is_none(),
            "stale-fence prewarm must not write back to cache"
        );

        // A matching same-fence caller joining a prewarm before
        // `prewarm_stall_patience` may wait past `prewarm_stall_patience` (up
        // to `stall_patience`) and succeed when the slow probe completes.
        let slow_gate = Arc::new(PanelServiceWindowsGate::with_stall_patiences(
            Duration::from_secs(5),
            Duration::from_millis(80),
        ));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let slow_roster = roster.clone();
        assert!(prewarm_panel_service_windows_with(
            &cache,
            &slow_gate,
            services.clone(),
            ttl,
            Instant::now,
            || 1,
            move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Some(slow_roster)
            },
        ));
        entered_rx.recv().unwrap();
        let cs = Arc::clone(&cache);
        let gs = Arc::clone(&slow_gate);
        let ss = services.clone();
        let joined = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cs,
                &gs,
                Some(ss),
                ttl,
                Duration::from_secs(5),
                Some(Instant::now() + Duration::from_secs(5)),
                Instant::now,
                || 1,
                |_| panic!("must coalesce onto prewarm"),
            )
        });
        wait_until(|| slow_gate.active_waiters() == 1 && !slow_gate.is_stalled());
        std::thread::sleep(Duration::from_millis(100));
        drop(release_tx);
        assert_eq!(joined.join().unwrap(), Bounded::Ready(Some(roster)));
        wait_until(|| !slow_gate.has_active_flight());

        // Prewarm skips immediately when a foreground flight occupies the gate.
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let cf = Arc::clone(&cache);
        let gf = Arc::clone(&gate);
        let sf = services.clone();
        let fg = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cf,
                &gf,
                Some(sf),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_secs(2)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(Vec::new())
                },
            )
        });
        entered_rx.recv().unwrap();
        assert!(!prewarm_panel_service_windows_with(
            &cache,
            &gate,
            services,
            ttl,
            Instant::now,
            || 1,
            |_| panic!("prewarm must skip while foreground flight is active"),
        ));
        drop(release_tx);
        assert_eq!(fg.join().unwrap(), Bounded::Ready(Some(Vec::new())));
        wait_until(|| !gate.has_active_flight());
    }

    #[test]
    fn describe_window_geometries_prefers_skylight_and_falls_back_on_missing_or_partial() {
        use crate::input::skylight::QueriedWindowGeometry;

        let make_geo = |window_id, pid| QueriedWindowGeometry {
            window_id,
            pid,
            layer: 0,
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 300.0,
                height: 200.0,
            },
        };
        let fallback_desc = vec![sized(10, 20, 10.0, 20.0, (300.0, 200.0))];

        // Complete SkyLight query (even reordered) skips fallback.
        let fast = describe_window_geometries_with(
            vec![10, 11],
            |_| Some(vec![make_geo(11, 20), make_geo(10, 20)]),
            |_| panic!("must not invoke fallback when SkyLight covers all ids"),
        )
        .expect("complete SkyLight result");
        assert_eq!(fast.len(), 2);
        assert_eq!(fast[0].window_id, 11);
        assert_eq!(fast[1].window_id, 10);

        // Empty query skips fallback.
        let empty = describe_window_geometries_with(
            Vec::new(),
            |_| Some(Vec::new()),
            |_| panic!("must not invoke fallback for empty ids"),
        );
        assert_eq!(empty, Some(Vec::new()));

        // Unavailable, partial, empty-for-non-empty, or duplicate/mismatched
        // results fall back cleanly to `read_ids`.
        for bad in [
            None,
            Some(Vec::new()),
            Some(vec![make_geo(10, 20)]),
            Some(vec![make_geo(10, 20), make_geo(10, 20)]),
            Some(vec![make_geo(10, 20), make_geo(99, 20)]),
            Some(vec![make_geo(10, 20), make_geo(11, 20), make_geo(12, 20)]),
        ] {
            let mut fell_back = false;
            let res = describe_window_geometries_with(
                vec![10, 11],
                |_| bad.clone(),
                |ids| {
                    assert_eq!(ids, vec![10, 11]);
                    fell_back = true;
                    Some(fallback_desc.clone())
                },
            );
            assert!(fell_back, "expected fallback for {bad:?}");
            assert_eq!(res, Some(fallback_desc.clone()));
        }

        // Duplicate input ids also fall back conservatively.
        let mut fell_back = false;
        let res = describe_window_geometries_with(
            vec![10, 10],
            |_| Some(vec![make_geo(10, 20), make_geo(10, 20)]),
            |ids| {
                assert_eq!(ids, vec![10, 10]);
                fell_back = true;
                Some(fallback_desc.clone())
            },
        );
        assert!(fell_back);
        assert_eq!(res, Some(fallback_desc));
    }
}
