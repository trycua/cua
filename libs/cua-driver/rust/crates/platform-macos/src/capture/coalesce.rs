// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Zero-TTL single-flight coalescing and bounded busy waiting for
//! ScreenCaptureKit window captures.
//!
//! Callers requesting the same `window_id` at an equal or lower `max_dim`
//! (`0` = native) with matching preflight identity attach to the active
//! ScreenCaptureKit worker instead of queuing a duplicate capture. Followers
//! that join a higher-resolution flight downscale the shared frame on their own
//! thread via [`CapturedImage::downscaled_to`] while preserving `native_size`.
//!
//! Lock order is strictly `state -> gate` everywhere:
//! - `WindowCaptureCoordinator::start_or_join_with_ticket` locks `state` before
//!   calling into `SingleFlight` (`gate`).
//! - `WindowCaptureWaiter::detach` locks `state` before calling
//!   `SingleFlightDeadline::expire`.
//! - `WindowCaptureFinishGuard::drop` drops `SingleFlightPermit` before locking
//!   `state`.
//! - `WINDOW_NATIVE_SIZES` is never nested with `state` or `gate`.

use super::{sck, CapturedImage, Miss, SCREENCAPTUREKIT};
use crate::windows::WindowDescription;
use cua_driver_core::{
    os::AttemptOutcome,
    single_flight::{BusyWait, SingleFlight, SingleFlightDeadline, SingleFlightPermit, Unanswered},
};
use objc2::rc::autoreleasepool;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, LazyLock, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

const NATIVE_SIZE_CACHE_TTL: Duration = Duration::from_secs(60);
const NATIVE_SIZE_CACHE_CAPACITY: usize = 32;

fn f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0.0_f64.to_bits()
    } else {
        value.to_bits()
    }
}

pub(super) fn remaining_budget_at(deadline: Instant, now: Instant) -> Option<Duration> {
    deadline
        .checked_duration_since(now)
        .filter(|remaining| !remaining.is_zero())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowCaptureFlightKey {
    pub(super) window_id: u32,
    pub(super) max_dim: u32,
}

impl WindowCaptureFlightKey {
    /// Whether an in-flight capture with `self` captures enough resolution to
    /// satisfy a caller requesting `requested` (`0` means native resolution).
    pub(super) const fn satisfies(self, requested: Self) -> bool {
        self.window_id == requested.window_id
            && (self.max_dim == 0 || (requested.max_dim != 0 && self.max_dim >= requested.max_dim))
    }
}

/// Normalize `max_dim` to `0` (native resolution) when a verified cached
/// native pixel long edge already fits within `max_dim`.
pub(super) const fn normalize_max_dim(max_dim: u32, native_long_edge: Option<u32>) -> u32 {
    match native_long_edge {
        Some(edge) if edge > 0 && max_dim != 0 && max_dim >= edge => 0,
        _ => max_dim,
    }
}

/// Zero-IPC bit-exact subset of [`WindowDescription`] used to avoid coalescing
/// callers that observed different window ownership, layer, visibility, or
/// geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PreflightWindowIdentity {
    pid: i32,
    layer: i32,
    is_on_screen: bool,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
}

impl PreflightWindowIdentity {
    pub(super) fn from_description(
        window_id: u32,
        preflight: Option<&WindowDescription>,
    ) -> Option<Self> {
        let desc = preflight.filter(|desc| desc.window_id == window_id)?;
        Some(Self {
            pid: desc.pid,
            layer: desc.layer,
            is_on_screen: desc.is_on_screen,
            x: f64_bits(desc.bounds.x),
            y: f64_bits(desc.bounds.y),
            width: f64_bits(desc.bounds.width),
            height: f64_bits(desc.bounds.height),
        })
    }

    fn matches(a: Option<Self>, b: Option<Self>) -> bool {
        a == b
    }
}

#[derive(Clone, Copy)]
struct CachedNativeSize {
    identity: PreflightWindowIdentity,
    long_edge: u32,
    stored_at: Instant,
}

pub(super) struct NativeSizeCache {
    entries: HashMap<u32, CachedNativeSize>,
}

impl NativeSizeCache {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    pub(super) fn get(
        &self,
        window_id: u32,
        identity: PreflightWindowIdentity,
        now: Instant,
    ) -> Option<u32> {
        let entry = self.entries.get(&window_id)?;
        let fresh = now.saturating_duration_since(entry.stored_at) < NATIVE_SIZE_CACHE_TTL;
        (fresh && entry.identity == identity && entry.long_edge > 0).then_some(entry.long_edge)
    }

    pub(super) fn insert(
        &mut self,
        window_id: u32,
        identity: PreflightWindowIdentity,
        native: (u32, u32),
        now: Instant,
    ) {
        let long_edge = native.0.max(native.1);
        if long_edge == 0 {
            return;
        }
        if !self.entries.contains_key(&window_id)
            && self.entries.len() >= NATIVE_SIZE_CACHE_CAPACITY
        {
            self.entries.retain(|_, entry| {
                now.saturating_duration_since(entry.stored_at) < NATIVE_SIZE_CACHE_TTL
            });
            if self.entries.len() >= NATIVE_SIZE_CACHE_CAPACITY {
                if let Some(&oldest_id) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.stored_at)
                    .map(|(id, _)| id)
                {
                    self.entries.remove(&oldest_id);
                }
            }
        }
        self.entries.insert(
            window_id,
            CachedNativeSize {
                identity,
                long_edge,
                stored_at: now,
            },
        );
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

static WINDOW_NATIVE_SIZES: LazyLock<Mutex<NativeSizeCache>> =
    LazyLock::new(|| Mutex::new(NativeSizeCache::new()));

fn lock_native_sizes() -> MutexGuard<'static, NativeSizeCache> {
    WINDOW_NATIVE_SIZES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cached_window_native_long_edge(
    window_id: u32,
    identity: PreflightWindowIdentity,
    now: Instant,
) -> Option<u32> {
    lock_native_sizes().get(window_id, identity, now)
}

fn record_window_native_size(
    window_id: u32,
    verified: &WindowDescription,
    native: (u32, u32),
    now: Instant,
) {
    if let Some(identity) = PreflightWindowIdentity::from_description(window_id, Some(verified)) {
        lock_native_sizes().insert(window_id, identity, native, now);
    }
}

#[derive(Clone, Debug)]
pub(super) struct CapturedWindow {
    pub(super) image: CapturedImage,
    pub(super) native_size: (u32, u32),
    pub(super) verified_window: WindowDescription,
}

/// Materialize a caller's [`CapturedWindow`] from a shared flight result,
/// downscaling directly from the shared frame when the caller joined a
/// higher-resolution flight and preserving the original native pixel size.
pub(super) fn unpack_captured_window(
    shared: Arc<CapturedWindow>,
    downscale_to: Option<u32>,
) -> anyhow::Result<CapturedWindow> {
    if let Some(max_dim) = downscale_to {
        if let Some((image, _prev_size)) = shared.image.downscaled_to(max_dim)? {
            return Ok(CapturedWindow {
                image,
                native_size: shared.native_size,
                verified_window: shared.verified_window.clone(),
            });
        }
    }
    Ok(Arc::try_unwrap(shared).unwrap_or_else(|shared| (*shared).clone()))
}

#[derive(Debug, Clone)]
pub(super) struct SharedMiss {
    outcome: AttemptOutcome,
    detail: String,
    /// Set when the worker exited on a synthetic cancellation abort while this
    /// waiter still had remaining budget, so the waiter may start one fresh
    /// capture instead of inheriting an earlier caller's expiry.
    retry_after_abort: bool,
}

impl SharedMiss {
    fn from_miss(miss: Miss) -> Self {
        Self {
            outcome: miss.outcome,
            detail: miss.detail,
            retry_after_abort: false,
        }
    }

    fn into_miss(self) -> Miss {
        Miss::new(self.outcome, self.detail)
    }
}

pub(super) type FlightResult<T> = Result<Arc<T>, SharedMiss>;
type WindowCaptureNotify<T> = Box<dyn FnOnce(FlightResult<T>) + Send>;

struct WindowCaptureWaiterEntry<T> {
    id: u64,
    deadline: Instant,
    notify: WindowCaptureNotify<T>,
}

struct InFlightWindowCapture<T> {
    id: u64,
    key: WindowCaptureFlightKey,
    preflight: Option<PreflightWindowIdentity>,
    gate_deadline: SingleFlightDeadline,
    gate_expired: bool,
    cancelled: Arc<AtomicBool>,
    waiters: Vec<WindowCaptureWaiterEntry<T>>,
}

struct WindowCaptureCoordinatorState<T> {
    next_flight_id: u64,
    next_waiter_id: u64,
    current_flight_id: Option<u64>,
    flights: Vec<InFlightWindowCapture<T>>,
}

impl<T> WindowCaptureCoordinatorState<T> {
    const fn new() -> Self {
        Self {
            next_flight_id: 0,
            next_waiter_id: 0,
            current_flight_id: None,
            flights: Vec::new(),
        }
    }

    fn alloc_flight_id(&mut self) -> u64 {
        let id = self.next_flight_id;
        self.next_flight_id = self.next_flight_id.wrapping_add(1);
        id
    }

    fn alloc_waiter_id(&mut self) -> u64 {
        let id = self.next_waiter_id;
        self.next_waiter_id = self.next_waiter_id.wrapping_add(1);
        id
    }
}

fn lock_state<T>(
    state: &Mutex<WindowCaptureCoordinatorState<T>>,
) -> MutexGuard<'_, WindowCaptureCoordinatorState<T>> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct WindowCaptureFinishGuard<T: Send + Sync + 'static> {
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
    flight_id: u64,
    permit: Option<SingleFlightPermit>,
    outcome: Option<FlightResult<T>>,
    synthetic_abort: bool,
}

fn deliver_outcome<T>(
    waiter: WindowCaptureWaiterEntry<T>,
    mut outcome: FlightResult<T>,
    synthetic_abort: bool,
    now: Instant,
) {
    if synthetic_abort && remaining_budget_at(waiter.deadline, now).is_some() {
        if let Err(ref mut err) = outcome {
            err.retry_after_abort = true;
        }
    }
    (waiter.notify)(outcome);
}

impl<T: Send + Sync + 'static> Drop for WindowCaptureFinishGuard<T> {
    fn drop(&mut self) {
        // Release the SingleFlight permit before locking `state` so the lock
        // order is strictly `state -> gate` everywhere, and any waiter woken
        // below sees the gate already reopened.
        drop(self.permit.take());

        let (removed_flight, mut waiters) = {
            let mut state = lock_state(&self.state);
            if state.current_flight_id == Some(self.flight_id) {
                state.current_flight_id = None;
            }
            let removed = state
                .flights
                .iter()
                .position(|flight| flight.id == self.flight_id)
                .map(|index| state.flights.swap_remove(index));
            if let Some(mut flight) = removed {
                let waiters = std::mem::take(&mut flight.waiters);
                (Some(flight), waiters)
            } else {
                (None, Vec::new())
            }
        };
        drop(removed_flight);

        let (outcome, synthetic_abort) = match self.outcome.take() {
            Some(outcome) => (outcome, self.synthetic_abort),
            None => (
                Err(SharedMiss::from_miss(Miss::unanswered(
                    "ScreenCaptureKit",
                    Unanswered::Lost,
                    Duration::ZERO,
                ))),
                false,
            ),
        };
        let finish_now = Instant::now();
        // Notify outside the lock and move `outcome` to the final waiter so a
        // sole waiter receives `Arc::strong_count == 1` with zero buffer clone.
        if let Some(last) = waiters.pop() {
            for waiter in waiters {
                deliver_outcome(waiter, outcome.clone(), synthetic_abort, finish_now);
            }
            deliver_outcome(last, outcome, synthetic_abort, finish_now);
        }
    }
}

/// Caller subscription to a coalesced ScreenCaptureKit window capture flight.
///
/// Dropping or expiring a subscription removes only this caller's waiter and
/// expires the underlying [`SingleFlight`] gate only when no waiters remain.
pub(super) struct WindowCaptureWaiter<T> {
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
    flight_id: u64,
    waiter_id: u64,
    flight_max_dim: u32,
    requested_max_dim: u32,
    active: bool,
}

impl<T> WindowCaptureWaiter<T> {
    /// Non-zero cap to downscale to when this caller's request is narrower than
    /// the flight it joined or started (including after normalizing against a
    /// cached size).
    pub(super) const fn downscale_target(&self) -> Option<u32> {
        if self.requested_max_dim != 0 && self.requested_max_dim != self.flight_max_dim {
            Some(self.requested_max_dim)
        } else {
            None
        }
    }

    pub(super) fn complete(&mut self) {
        self.active = false;
    }

    pub(super) fn expire(mut self) {
        self.detach();
    }

    fn detach(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let removed_notify = {
            let mut state = lock_state(&self.state);
            let Some(flight) = state
                .flights
                .iter_mut()
                .find(|flight| flight.id == self.flight_id)
            else {
                return;
            };
            let Some(index) = flight
                .waiters
                .iter()
                .position(|entry| entry.id == self.waiter_id)
            else {
                return;
            };
            let removed = flight.waiters.swap_remove(index);
            if flight.waiters.is_empty() {
                if flight.gate_expired {
                    flight.cancelled.store(true, Ordering::Release);
                } else {
                    flight.gate_expired = true;
                    // Lock order: `state -> gate`.
                    flight.gate_deadline.expire();
                }
            }
            removed.notify
        };
        drop(removed_notify);
    }
}

impl<T> Drop for WindowCaptureWaiter<T> {
    fn drop(&mut self) {
        self.detach();
    }
}

/// Zero-TTL single-flight coalescer paired with a [`SingleFlight`] gate for
/// ScreenCaptureKit window captures.
pub(super) struct WindowCaptureCoordinator<T: Send + Sync + 'static> {
    gate: Arc<SingleFlight>,
    state: Arc<Mutex<WindowCaptureCoordinatorState<T>>>,
}

impl<T: Send + Sync + 'static> WindowCaptureCoordinator<T> {
    pub(super) fn new(gate: Arc<SingleFlight>) -> Self {
        Self {
            gate,
            state: Arc::new(Mutex::new(WindowCaptureCoordinatorState::new())),
        }
    }

    pub(super) fn wait_while_busy_until(&self, ticket: Option<u64>, until: Instant) -> BusyWait {
        self.gate.wait_while_busy_until(ticket, until)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_or_join_with<N, F>(
        &self,
        thread_name: &str,
        key: WindowCaptureFlightKey,
        preflight: Option<PreflightWindowIdentity>,
        deadline: Instant,
        now: Instant,
        notify: N,
        work: F,
    ) -> Result<WindowCaptureWaiter<T>, Miss>
    where
        N: FnOnce(FlightResult<T>) + Send + 'static,
        F: FnOnce(&AtomicBool) -> anyhow::Result<T> + Send + 'static,
    {
        self.start_or_join_with_ticket(thread_name, key, preflight, deadline, now, notify, work)
            .map_err(|(err, _)| err)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_or_join_with_ticket<N, F>(
        &self,
        thread_name: &str,
        key: WindowCaptureFlightKey,
        preflight: Option<PreflightWindowIdentity>,
        deadline: Instant,
        now: Instant,
        notify: N,
        work: F,
    ) -> Result<WindowCaptureWaiter<T>, (Miss, Option<u64>)>
    where
        N: FnOnce(FlightResult<T>) + Send + 'static,
        F: FnOnce(&AtomicBool) -> anyhow::Result<T> + Send + 'static,
    {
        if remaining_budget_at(deadline, now).is_none() {
            return Err((
                Miss::unanswered("ScreenCaptureKit", Unanswered::TimedOut, Duration::ZERO),
                None,
            ));
        }

        let mut state = lock_state(&self.state);
        if let Some(current_id) = state.current_flight_id {
            if let Some(index) = state.flights.iter().position(|flight| {
                flight.id == current_id
                    && flight.key.satisfies(key)
                    && PreflightWindowIdentity::matches(flight.preflight, preflight)
            }) {
                let waiter_id = state.alloc_waiter_id();
                let flight = &mut state.flights[index];
                let flight_max_dim = flight.key.max_dim;
                flight.waiters.push(WindowCaptureWaiterEntry {
                    id: waiter_id,
                    deadline,
                    notify: Box::new(notify),
                });
                flight.cancelled.store(false, Ordering::Release);
                return Ok(WindowCaptureWaiter {
                    state: Arc::clone(&self.state),
                    flight_id: current_id,
                    waiter_id,
                    flight_max_dim,
                    requested_max_dim: key.max_dim,
                    active: true,
                });
            }
        }

        let cancelled = Arc::new(AtomicBool::new(false));
        // Lock order: `state -> gate`.
        let permit = self
            .gate
            .try_acquire_for_with_flag_or_ticket(u64::from(key.window_id), Arc::clone(&cancelled))
            .map_err(|(refusal, ticket)| {
                (
                    Miss::unanswered(
                        "ScreenCaptureKit",
                        Unanswered::Refused(refusal),
                        Duration::ZERO,
                    ),
                    ticket,
                )
            })?;
        let flight_id = state.alloc_flight_id();
        let waiter_id = state.alloc_waiter_id();
        let gate_deadline = permit.deadline();
        let guard_state = Arc::clone(&self.state);
        let worker_cancelled = Arc::clone(&cancelled);
        // Spawn while holding `state` so the worker cannot finish and look up
        // `flight_id` before we publish the flight entry below. If spawning
        // fails, the closure (and `permit`) drops without stalling the gate
        // while still respecting lock order `state -> gate`.
        std::thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let mut finish = WindowCaptureFinishGuard {
                    state: guard_state,
                    flight_id,
                    permit: Some(permit),
                    outcome: None,
                    synthetic_abort: false,
                };
                let (outcome, synthetic_abort) =
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        work(&worker_cancelled)
                    })) {
                        Ok(Ok(value)) => (Ok(Arc::new(value)), false),
                        Ok(Err(err)) => {
                            let detail = format!("{err:#}");
                            let synthetic = detail.contains(sck::GIVEN_UP);
                            (Err(SharedMiss::from_miss(Miss::error(detail))), synthetic)
                        }
                        Err(_) => (
                            Err(SharedMiss::from_miss(Miss::unanswered(
                                "ScreenCaptureKit",
                                Unanswered::Lost,
                                Duration::ZERO,
                            ))),
                            false,
                        ),
                    };
                finish.synthetic_abort = synthetic_abort;
                finish.outcome = Some(outcome);
            })
            .map_err(|err| {
                (
                    Miss::unanswered(
                        "ScreenCaptureKit",
                        Unanswered::NotStarted(err),
                        Duration::ZERO,
                    ),
                    None,
                )
            })?;

        state.flights.push(InFlightWindowCapture {
            id: flight_id,
            key,
            preflight,
            gate_deadline,
            gate_expired: false,
            cancelled,
            waiters: vec![WindowCaptureWaiterEntry {
                id: waiter_id,
                deadline,
                notify: Box::new(notify),
            }],
        });
        state.current_flight_id = Some(flight_id);
        Ok(WindowCaptureWaiter {
            state: Arc::clone(&self.state),
            flight_id,
            waiter_id,
            flight_max_dim: key.max_dim,
            requested_max_dim: key.max_dim,
            active: true,
        })
    }

    #[cfg(test)]
    pub(super) fn in_flight_count(&self) -> usize {
        lock_state(&self.state).flights.len()
    }

    #[cfg(test)]
    pub(super) fn total_waiter_count(&self) -> usize {
        lock_state(&self.state)
            .flights
            .iter()
            .map(|flight| flight.waiters.len())
            .sum()
    }
}

impl WindowCaptureCoordinator<CapturedWindow> {
    fn start_or_join_sck_with_ticket<N>(
        &self,
        seen: WindowDescription,
        max_dim: u32,
        deadline: Instant,
        notify: N,
    ) -> Result<WindowCaptureWaiter<CapturedWindow>, (Miss, Option<u64>)>
    where
        N: FnOnce(FlightResult<CapturedWindow>) + Send + 'static,
    {
        let now = Instant::now();
        let window_id = seen.window_id;
        let identity = PreflightWindowIdentity::from_description(window_id, Some(&seen));
        let native_long_edge = (max_dim != 0)
            .then_some(identity)
            .flatten()
            .and_then(|id| cached_window_native_long_edge(window_id, id, now));
        let effective_max_dim = normalize_max_dim(max_dim, native_long_edge);
        let key = WindowCaptureFlightKey {
            window_id,
            max_dim: effective_max_dim,
        };
        let mut waiter = self.start_or_join_with_ticket(
            "cua-sck-window-capture",
            key,
            identity,
            deadline,
            now,
            notify,
            move |gave_up| {
                autoreleasepool(|_| {
                    let (shot, verified_window) = sck::window(seen, effective_max_dim, gave_up)?;
                    let native_size = shot.native;
                    record_window_native_size(
                        window_id,
                        &verified_window,
                        native_size,
                        Instant::now(),
                    );
                    Ok(CapturedWindow {
                        image: CapturedImage::Rgba(shot.frame),
                        native_size,
                        verified_window,
                    })
                })
            },
        )?;
        // Preserve the caller's original cap so a frame larger than the cached
        // size (for example after a backing-scale change) is still downscaled.
        waiter.requested_max_dim = max_dim;
        Ok(waiter)
    }
}

fn coordinator() -> &'static WindowCaptureCoordinator<CapturedWindow> {
    static COORDINATOR: LazyLock<WindowCaptureCoordinator<CapturedWindow>> =
        LazyLock::new(|| WindowCaptureCoordinator::new(Arc::clone(&SCREENCAPTUREKIT)));
    &COORDINATOR
}

pub(super) enum SckWaiter {
    Coalesced(WindowCaptureWaiter<CapturedWindow>),
    #[cfg(test)]
    Fake,
}

impl SckWaiter {
    const fn downscale_target(&self) -> Option<u32> {
        match self {
            Self::Coalesced(waiter) => waiter.downscale_target(),
            #[cfg(test)]
            Self::Fake => None,
        }
    }

    fn complete(&mut self) {
        match self {
            Self::Coalesced(waiter) => waiter.complete(),
            #[cfg(test)]
            Self::Fake => {}
        }
    }

    fn expire(self) {
        match self {
            Self::Coalesced(waiter) => waiter.expire(),
            #[cfg(test)]
            Self::Fake => {}
        }
    }
}

/// Start or join a coalesced ScreenCaptureKit capture. When `fallback_reserve`
/// is non-zero and strictly less than the remaining budget at entry, execution
/// (including any retry after a synthetic cancellation abort) is bounded to
/// `deadline - fallback_reserve` so a fallback backend keeps its reserve. On a
/// healthy `Busy` refusal, waits boundedly up to `deadline - fallback_reserve`
/// and retries ScreenCaptureKit when the gate changes before the reserve or
/// immediately when the active holder stalls.
pub(super) fn run_with_busy_wait<C, S, R, B>(
    deadline: Instant,
    fallback_reserve: Duration,
    mut clock: C,
    mut start: S,
    mut recv: R,
    mut wait_busy: B,
) -> Result<CapturedWindow, Miss>
where
    C: FnMut() -> Instant,
    S: FnMut(
        Instant,
        mpsc::SyncSender<FlightResult<CapturedWindow>>,
    ) -> Result<SckWaiter, (Miss, Option<u64>)>,
    R: FnMut(
        mpsc::Receiver<FlightResult<CapturedWindow>>,
        Instant,
    ) -> Option<FlightResult<CapturedWindow>>,
    B: FnMut(Option<u64>, Instant) -> BusyWait,
{
    let started = clock();
    let exec_deadline = if !fallback_reserve.is_zero()
        && deadline.saturating_duration_since(started) > fallback_reserve
    {
        deadline.checked_sub(fallback_reserve).unwrap_or(deadline)
    } else {
        deadline
    };
    let mut retried_after_abort = false;
    loop {
        let (tx, rx) = mpsc::sync_channel(1);
        match start(exec_deadline, tx) {
            Ok(mut waiter) => {
                let downscale_to = waiter.downscale_target();
                match recv(rx, exec_deadline) {
                    Some(Ok(shared)) => {
                        waiter.complete();
                        if shared.image.is_empty() {
                            return Err(Miss::new(
                                AttemptOutcome::Empty,
                                "ScreenCaptureKit returned an empty image",
                            ));
                        }
                        return unpack_captured_window(shared, downscale_to)
                            .map_err(|err| Miss::error(format!("{err:#}")));
                    }
                    Some(Err(err))
                        if err.retry_after_abort
                            && !retried_after_abort
                            && remaining_budget_at(exec_deadline, clock()).is_some() =>
                    {
                        waiter.complete();
                        retried_after_abort = true;
                    }
                    Some(Err(err)) => {
                        waiter.complete();
                        return Err(err.into_miss());
                    }
                    None => {
                        waiter.expire();
                        let waited = clock().saturating_duration_since(started);
                        return Err(Miss::unanswered(
                            "ScreenCaptureKit",
                            Unanswered::TimedOut,
                            waited,
                        ));
                    }
                }
            }
            Err((miss, ticket)) => {
                let now = clock();
                if miss.outcome == AttemptOutcome::Busy && ticket.is_some() {
                    let wait_limit = deadline
                        .checked_sub(fallback_reserve)
                        .filter(|&limit| remaining_budget_at(limit, now).is_some());
                    if let Some(wait_limit) = wait_limit {
                        match wait_busy(ticket, wait_limit) {
                            BusyWait::Stalled => continue,
                            BusyWait::Changed
                                if remaining_budget_at(wait_limit, clock()).is_some() =>
                            {
                                continue;
                            }
                            BusyWait::Changed | BusyWait::TimedOut => {}
                        }
                    }
                    let waited = clock().saturating_duration_since(started);
                    return Err(Miss::new(
                        AttemptOutcome::Busy,
                        format!(
                            "ScreenCaptureKit was busy with another capture for {} ms",
                            waited.as_millis()
                        ),
                    ));
                }
                return Err(miss);
            }
        }
    }
}

pub(super) fn capture_window(
    seen: &WindowDescription,
    cap: u32,
    deadline: Instant,
    fallback_reserve: Duration,
) -> Result<CapturedWindow, Miss> {
    let coordinator = coordinator();
    run_with_busy_wait(
        deadline,
        fallback_reserve,
        Instant::now,
        |full_deadline, tx| {
            coordinator
                .start_or_join_sck_with_ticket(seen.clone(), cap, full_deadline, move |res| {
                    let _ = tx.send(res);
                })
                .map(SckWaiter::Coalesced)
        },
        |rx, until| match remaining_budget_at(until, Instant::now()) {
            Some(wait) => rx.recv_timeout(wait).ok(),
            None => rx.try_recv().ok(),
        },
        |ticket, wait_limit| coordinator.wait_while_busy_until(ticket, wait_limit),
    )
}
