// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows a system service draws for an app: the Open and Save panels of a
//! sandboxed app, and the indicator of a shared window.

use super::*;
use crate::event_cache::Bounded;
type ProcessStartStamp = (u64, u64);
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelServiceProbe {
    NotService,
    Service(ProcessStartStamp),
    ServiceWithoutStamp,
}

fn probe_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    get_stamp: impl FnOnce(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
) -> PanelServiceProbe {
    if pid <= 0 {
        return PanelServiceProbe::NotService;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp, now)
        {
            return if hit {
                PanelServiceProbe::Service(stamp)
            } else {
                PanelServiceProbe::NotService
            };
        }
    }
    let Some(path) = executable_path(pid) else {
        return PanelServiceProbe::NotService;
    };
    let is_panel = path_is_open_save_panel_service(&path);
    if let Some(stamp) = stamp {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(pid, stamp, is_panel, now);
        if is_panel {
            PanelServiceProbe::Service(stamp)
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
) -> bool {
    !matches!(
        probe_open_save_panel_service_with(cache, pid, now, get_stamp, executable_path),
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

fn open_save_panel_service_instances_with(
    pids: Option<Vec<i32>>,
    mut probe: impl FnMut(i32) -> PanelServiceProbe,
) -> Option<PanelServiceKey> {
    let pids = pids?;
    let mut instances = Vec::new();
    for pid in pids {
        match probe(pid) {
            PanelServiceProbe::NotService => {}
            PanelServiceProbe::Service(stamp) => instances.push((pid, stamp)),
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
        )
    })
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

    fn lookup(
        &self,
        services: &[(i32, ProcessStartStamp)],
        windows_epoch: u64,
        ttl: Duration,
        now: Instant,
    ) -> Option<Vec<WindowDescription>> {
        let entry = self.entry.as_ref()?;
        if entry.services.as_slice() != services || entry.windows_epoch != windows_epoch {
            return None;
        }
        let age = now.checked_duration_since(entry.fetched_at)?;
        (age < ttl).then(|| entry.windows.clone())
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

struct PanelServiceFlightState {
    /// `None` while the worker runs, `Some(Some(windows))` on normal return,
    /// and `Some(None)` if the lookup returned `None` or the worker panicked.
    result: Option<Option<Vec<WindowDescription>>>,
    /// Active callers still waiting on this flight.
    waiters: usize,
    /// Set once the last active waiter times out so later cold callers fail
    /// fast without spawning extra worker threads until the abandoned worker
    /// exits.
    stalled: bool,
}

struct PanelServiceFlight {
    services: PanelServiceKey,
    fence: PanelServiceWindowsFence,
    state: Mutex<PanelServiceFlightState>,
    done: Condvar,
    expired: Arc<AtomicBool>,
}

/// Single-slot, generation-fenced worker gate for bounded
/// [`panel_service_windows`] lookups.
///
/// Concurrent callers sharing the same `(services, fence)` coalesce onto one
/// worker thread up to their own `effective_deadline`. Once every waiter has
/// timed out, the flight is marked `stalled` and `expired`: later cold callers
/// return [`Bounded::TimedOut`] immediately (capping abandoned WindowServer
/// worker threads to one) and a late result is not written into the cache.
/// Callers observing a newer `(services, fence)` while a healthy flight runs
/// wait on `slot_changed` up to their deadline so they neither join stale data
/// nor spawn a second concurrent worker.
///
/// Lock order is strictly `current` -> `flight.state` (never reversed, and the
/// cache mutex is never held while acquiring either lock).
struct PanelServiceWindowsGate {
    current: Mutex<Option<Arc<PanelServiceFlight>>>,
    slot_changed: Condvar,
}

impl PanelServiceWindowsGate {
    fn new() -> Self {
        Self {
            current: Mutex::new(None),
            slot_changed: Condvar::new(),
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

    #[cfg(test)]
    fn has_active_flight(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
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
    ) -> Bounded<Option<Vec<WindowDescription>>>
    where
        T: FnMut() -> Result<Vec<WindowDescription>, (PanelServiceWindowsFence, Instant)>,
        F: FnOnce(
                PanelServiceWindowsFence,
                Instant,
                Arc<AtomicBool>,
            ) -> Option<Vec<WindowDescription>>
            + Send
            + 'static,
    {
        let mut probe = Some(probe);
        let flight = loop {
            let (fence, started_at) = match probe_cache() {
                Ok(cached) => return Bounded::Ready(Some(cached)),
                Err(miss) => miss,
            };
            if Instant::now() >= effective_deadline {
                return Bounded::TimedOut;
            }
            let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref() {
                let stalled = {
                    let mut st = existing.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stalled {
                        true
                    } else if existing.services == *services && existing.fence == fence {
                        st.waiters = st.waiters.saturating_add(1);
                        break Arc::clone(existing);
                    } else {
                        false
                    }
                };
                if stalled {
                    return Bounded::TimedOut;
                }
                let Some(remaining) = effective_deadline.checked_duration_since(Instant::now())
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
            let flight = Arc::new(PanelServiceFlight {
                services: services.clone(),
                fence,
                state: Mutex::new(PanelServiceFlightState {
                    result: None,
                    waiters: 1,
                    stalled: false,
                }),
                done: Condvar::new(),
                expired: Arc::new(AtomicBool::new(false)),
            });
            let worker_gate = Arc::clone(self);
            let worker_flight = Arc::clone(&flight);
            let worker_expired = Arc::clone(&flight.expired);
            let run_probe = probe.take().expect("gate spawns probe at most once");
            if std::thread::Builder::new()
                .name("cua-panel-windows".into())
                .spawn(move || {
                    let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_probe(fence, started_at, worker_expired)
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
                .is_err()
            {
                return Bounded::Ready(None);
            }
            *slot = Some(Arc::clone(&flight));
            break flight;
        };

        let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.result.is_none() {
            let Some(remaining) = effective_deadline.checked_duration_since(Instant::now()) else {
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
            flight.expired.store(true, Ordering::Release);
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
    let Some(services) = services else {
        return Bounded::Ready(None);
    };
    if services.is_empty() {
        return Bounded::Ready(Some(Vec::new()));
    }
    let effective_deadline = deadline.unwrap_or_else(|| Instant::now() + default_timeout);
    let now = Arc::new(now);
    let current_windows_epoch = Arc::new(current_windows_epoch);

    let cache_for_probe = Arc::clone(cache);
    let now_for_probe = Arc::clone(&now);
    let epoch_for_probe = Arc::clone(&current_windows_epoch);
    let services_for_probe = services.clone();
    let probe_cache = move || {
        let guard = cache_for_probe.lock().unwrap_or_else(|e| e.into_inner());
        let windows_epoch = epoch_for_probe();
        let current_now = now_for_probe();
        if let Some(cached) = guard.lookup(&services_for_probe, windows_epoch, ttl, current_now) {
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
    };

    let cache_for_worker = Arc::clone(cache);
    let services_for_worker = services.clone();
    let worker_pids: Vec<i32> = services.iter().map(|&(pid, _)| pid).collect();
    gate.fetch(
        &services,
        effective_deadline,
        probe_cache,
        move |fence, started_at, expired| {
            if expired.load(Ordering::Acquire) {
                return None;
            }
            {
                let guard = cache_for_worker.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(cached) =
                    guard.lookup(&services_for_worker, current_windows_epoch(), ttl, now())
                {
                    return Some(cached);
                }
            }
            let answer = fetch(worker_pids);
            if let Some(ref windows) = answer {
                if !expired.load(Ordering::Acquire) {
                    let mut guard = cache_for_worker.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.generation == fence.generation
                        && current_windows_epoch() == fence.windows_epoch
                    {
                        guard.store(
                            fence.generation,
                            services_for_worker,
                            fence.windows_epoch,
                            started_at,
                            windows.clone(),
                        );
                    }
                }
            }
            answer
        },
    )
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

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds, bounded by `deadline`.
///
/// When no panel service process is running for the current user (checked from
/// local kernel process tables), returns `Bounded::Ready(false)` with zero
/// WindowServer IPC. When one or more panel services are alive, their windows
/// are fetched through a short-TTL, event-invalidated, single-flight bounded
/// gate (never the full window list). Fails closed: unreadable services or
/// service windows return `Bounded::Ready(true)`, and an expired deadline or
/// stalled earlier worker returns [`Bounded::TimedOut`].
pub(crate) fn is_open_save_panel_within(
    window: &WindowDescription,
    deadline: Option<Instant>,
) -> Bounded<bool> {
    is_open_save_panel_within_with(window, is_open_save_panel_service, || {
        let services = open_save_panel_service_instances();
        if services.as_ref().is_some_and(|list| !list.is_empty()) {
            let _ = super::cache::ensure_window_description_observers();
        }
        cached_panel_service_windows_with(
            panel_service_windows_cache(),
            panel_service_windows_gate(),
            services,
            PANEL_SERVICE_WINDOWS_CACHE_TTL,
            PANEL_SERVICE_WINDOWS_DEFAULT_TIMEOUT,
            deadline,
            Instant::now,
            || {
                cua_driver_core::desktop_state::desktop()
                    .snapshot()
                    .windows_epoch
            },
            |pids| panel_service_windows(Some(pids), &[]),
        )
    })
}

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
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(1),
            |_| Some((1, 2)),
            |_| panic!("cache hit must skip proc_pidpath"),
        ));
        // PID reuse (different start stamp) re-probes immediately.
        assert!(!is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2),
            |_| Some((9, 9)),
            |_| Some("/usr/bin/true".into()),
        ));
        // Expired TTL re-probes.
        assert!(is_open_save_panel_service_with(
            &cache,
            50,
            t0 + Duration::from_secs(2) + PANEL_SERVICE_CACHE_TTL,
            |_| Some((9, 9)),
            |_| Some(panel_path.into()),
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
                10 => PanelServiceProbe::Service((1, 2)),
                20 => PanelServiceProbe::NotService,
                30 => PanelServiceProbe::Service((3, 4)),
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
            ),
            PanelServiceProbe::ServiceWithoutStamp
        );
        assert_eq!(
            open_save_panel_service_instances_with(Some(vec![10, 77]), |pid| {
                if pid == 10 {
                    PanelServiceProbe::Service((1, 2))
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

        // 2. When the last waiter times out, the flight becomes stalled and
        //    expired: later cold callers fail fast without spawning, empty
        //    service lists still short-circuit, and late writeback is dropped.
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let stale = vec![roster[0].clone()];
        let cs = Arc::clone(&cache);
        let gs = Arc::clone(&gate);
        let ss = services.clone();
        let stalling_caller = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &cs,
                &gs,
                Some(ss),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_millis(150)),
                Instant::now,
                || 1,
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(stale)
                },
            )
        });
        entered_rx.recv().unwrap();
        assert_eq!(stalling_caller.join().unwrap(), Bounded::TimedOut);
        assert!(gate.is_stalled());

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
                |_| panic!("stalled gate must fail fast without fetching"),
            ),
            Bounded::TimedOut
        );
        assert_eq!(
            cached_panel_service_windows_with(
                &cache,
                &gate,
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
        wait_until(|| !gate.has_active_flight());
        assert!(cache.lock().unwrap().entry.is_none());

        // 3. Mid-flight invalidation blocks stale writeback and prevents a
        //    newer-fence caller from joining the older flight.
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

        // 3b. A newer-fence caller waiting on `slot_changed` wakes immediately
        //     with `Bounded::TimedOut` when the older flight stalls.
        cache.lock().unwrap().invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c5 = Arc::clone(&cache);
        let g5 = Arc::clone(&gate);
        let s5 = services.clone();
        let stalling = std::thread::spawn(move || {
            cached_panel_service_windows_with(
                &c5,
                &g5,
                Some(s5),
                ttl,
                Duration::from_secs(2),
                Some(Instant::now() + Duration::from_millis(150)),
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
        let g6 = Arc::clone(&gate);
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
            "newer-fence waiter should wake when older flight stalls"
        );
        let _ = release_tx.send(());
        wait_until(|| !gate.has_active_flight());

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
}
