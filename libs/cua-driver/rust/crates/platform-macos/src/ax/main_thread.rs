// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Thread affinity for calls AppKit ties to the main thread: AX mutations
//! aimed at this process's own windows, and Text Input Sources.
//!
//! An AX action against another process executes in that process. When an
//! embedded driver targets its own window, AppKit services the action (for
//! `AXRaise`, `NSWindow makeKeyAndOrderFront:`) in this process on the calling
//! thread, and window ordering is main-thread-only. Off the main thread, such
//! a call is queued onto AppKit's main queue and the caller waits for it.

use std::{
    ffi::c_void,
    marker::PhantomData,
    sync::{
        atomic::{fence, AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
        Arc, Mutex,
    },
    time::Duration,
};

/// Set when this driver (rather than an embedding host) initialized `NSApp`.
/// In that case `_dispatch_main_q` is drained only while
/// [`ACTIVE_DRIVER_LOOPS`] is non-zero — not before `NSApp.run()`, after
/// `runModalForWindow:` returns in `--no-overlay` mode, or after an early exit.
static DRIVER_OWNED_NSAPP: AtomicBool = AtomicBool::new(false);
/// Number of active driver-owned run loops (AppKit or `CFRunLoopGetMain()`) on
/// the main thread.
static ACTIVE_DRIVER_LOOPS: AtomicUsize = AtomicUsize::new(0);
/// Number of active driver-owned AppKit `[NSApp run]` event loops on the main
/// thread (excludes bare `CFRunLoopGetMain()` loops and modal panels).
static ACTIVE_APPKIT_LOOPS: AtomicUsize = AtomicUsize::new(0);
/// Count of timed-out queued requests whose callbacks have not yet drained from
/// `_dispatch_main_q`. While non-zero, later callers fail fast without queueing
/// more work behind a stalled main thread.
static STALLED_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

#[link(name = "System", kind = "framework")]
extern "C" {
    static _dispatch_main_q: u8;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    /// `NSApp`: non-nil once `+[NSApplication sharedApplication]` has run.
    static NSApp: *const c_void;
}

/// Whether `+[NSApplication sharedApplication]` has initialized `NSApp`.
pub(crate) fn ns_app_initialized() -> bool {
    // SAFETY: volatile read prevents hoisting/caching of AppKit's global
    // pointer; it is written once during `sharedApplication` on the main thread.
    unsafe { !(&raw const NSApp).read_volatile().is_null() }
}

/// Record that this driver (not an embedding host) is about to initialize
/// `NSApp`. Call on the main thread immediately before
/// `+[NSApplication sharedApplication]`.
pub(crate) fn claim_driver_nsapp() {
    if !ns_app_initialized() {
        DRIVER_OWNED_NSAPP.store(true, Ordering::SeqCst);
    }
}

/// Scope guard marking the main dispatch queue as actively drained while a
/// driver-owned main-thread loop (`NSApp.run`, `runModalForWindow:`, or
/// [`run_main_runloop`]) executes.
pub(crate) struct MainLoopGuard {
    appkit: bool,
    _not_send: PhantomData<*mut ()>,
}

/// Enter a driver-owned main-thread run loop (`CFRunLoopGetMain()` or
/// `runModalForWindow:`). Drop the returned guard as soon as the loop exits so
/// workers stop queueing onto an unpumped main queue.
pub(crate) fn enter_main_loop() -> MainLoopGuard {
    ACTIVE_DRIVER_LOOPS.fetch_add(1, Ordering::AcqRel);
    MainLoopGuard {
        appkit: false,
        _not_send: PhantomData,
    }
}

/// Enter a driver-owned AppKit `[NSApp run]` event loop on the main thread.
///
/// Marks both the main dispatch queue as actively drained and AppKit's event
/// loop as running so AppKit-dispatched notifications such as
/// `NSApplicationDidChangeScreenParametersNotification` are delivered. Bare
/// `CFRunLoopRun` loops and modal panels must use [`enter_main_loop`] instead.
pub(crate) fn enter_appkit_main_loop() -> MainLoopGuard {
    ACTIVE_DRIVER_LOOPS.fetch_add(1, Ordering::AcqRel);
    ACTIVE_APPKIT_LOOPS.fetch_add(1, Ordering::AcqRel);
    MainLoopGuard {
        appkit: true,
        _not_send: PhantomData,
    }
}

impl Drop for MainLoopGuard {
    fn drop(&mut self) {
        if self.appkit {
            ACTIVE_APPKIT_LOOPS.fetch_sub(1, Ordering::AcqRel);
        }
        ACTIVE_DRIVER_LOOPS.fetch_sub(1, Ordering::AcqRel);
    }
}

extern "C" fn keepalive_timer_noop(
    _timer: core_foundation::runloop::CFRunLoopTimerRef,
    _info: *mut c_void,
) {
}

struct MainRunLoopTimerGuard {
    run_loop: core_foundation::runloop::CFRunLoop,
    timer: core_foundation::runloop::CFRunLoopTimer,
}

impl Drop for MainRunLoopTimerGuard {
    fn drop(&mut self) {
        use core_foundation::base::TCFType;
        use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoopTimerInvalidate};
        unsafe {
            self.run_loop
                .remove_timer(&self.timer, kCFRunLoopDefaultMode);
            CFRunLoopTimerInvalidate(self.timer.as_concrete_TypeRef());
        }
    }
}

/// Pump `CFRunLoopGetMain()` and `_dispatch_main_q` on the OS main thread
/// without initializing `NSApplication`.
///
/// Safe in headless, SSH, and `--no-overlay` processes: `NSApp` remains nil so
/// `can_run_appkit_on_main_thread()` stays `false`, while
/// `main_queue_available()` is `true` for the duration of the loop. A
/// distant-future keepalive timer prevents `CFRunLoopRun()` from exiting when
/// no sources are attached; it is removed and invalidated on exit (for example
/// after `CFRunLoopStop(CFRunLoopGetMain())`).
pub fn run_main_runloop() {
    use core_foundation::{
        date::CFAbsoluteTimeGetCurrent,
        runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopTimer},
    };
    const KEEPALIVE_INTERVAL_SECS: f64 = 1e9;
    let _mtm = objc2_foundation::MainThreadMarker::new()
        .expect("run_main_runloop must be called from the main thread");
    let fire_date = unsafe { CFAbsoluteTimeGetCurrent() } + KEEPALIVE_INTERVAL_SECS;
    let timer = CFRunLoopTimer::new(
        fire_date,
        KEEPALIVE_INTERVAL_SECS,
        0,
        0,
        keepalive_timer_noop,
        std::ptr::null_mut(),
    );
    let run_loop = CFRunLoop::get_main();
    unsafe {
        run_loop.add_timer(&timer, kCFRunLoopDefaultMode);
    }
    let _timer_guard = MainRunLoopTimerGuard { run_loop, timer };
    let _main_loop = enter_main_loop();
    CFRunLoop::run_current();
}

/// Stop [`run_main_runloop`] on the OS main thread.
///
/// Safe to call from any thread, including before `CFRunLoop::run_current()`
/// begins waiting: enqueuing `CFRunLoopStop(CFRunLoopGetMain())` onto
/// `_dispatch_main_q` avoids a lost wakeup and lets previously queued
/// main-queue finalizers drain first.
pub fn stop_main_runloop() {
    use core_foundation::runloop::{CFRunLoopGetMain, CFRunLoopStop};
    dispatch_main_uncancellable(|| unsafe {
        CFRunLoopStop(CFRunLoopGetMain());
    });
}

fn main_queue_pumped_for(
    driver_owned_nsapp: bool,
    active_driver_loops: usize,
    ns_app_present: bool,
) -> bool {
    active_driver_loops > 0 || (!driver_owned_nsapp && ns_app_present)
}

/// Whether `_dispatch_main_q` is actively drained by a driver-owned run loop
/// or an embedding host's `NSApp` (independent of whether an earlier queued
/// request is transiently stalled behind thread 0).
pub(crate) fn main_queue_pumped() -> bool {
    let active_loops = ACTIVE_DRIVER_LOOPS.load(Ordering::Acquire);
    if active_loops > 0 {
        return true;
    }
    let ns_app = ns_app_initialized();
    if !ns_app {
        return false;
    }
    // Order the `NSApp` read strictly before `DRIVER_OWNED_NSAPP` so a worker
    // cannot observe a driver-created `NSApp` with `driver_owned == false`.
    fence(Ordering::SeqCst);
    let driver_owned = DRIVER_OWNED_NSAPP.load(Ordering::Acquire);
    main_queue_pumped_for(driver_owned, active_loops, ns_app)
}

/// Whether `_dispatch_main_q` is actively drained and not currently stalled
/// behind an earlier timed-out request.
pub(crate) fn main_queue_available() -> bool {
    STALLED_IN_FLIGHT.load(Ordering::Acquire) == 0 && main_queue_pumped()
}

pub(crate) fn appkit_event_loop_running_for(
    driver_owned_nsapp: bool,
    active_driver_loops: usize,
    active_appkit_loops: usize,
    ns_app_present: bool,
    stalled: usize,
) -> bool {
    if !ns_app_present || stalled > 0 {
        return false;
    }
    if active_appkit_loops > 0 {
        return active_driver_loops == active_appkit_loops;
    }
    !driver_owned_nsapp && active_driver_loops == 0
}

/// Whether an active driver-owned AppKit `[NSApp run]` loop or a host-owned
/// `NSApp` event loop is currently running and the main dispatch queue is not
/// stalled behind an earlier timed-out request.
///
/// Unlike [`main_queue_available`], returns `false` while running a bare
/// `CFRunLoopRun` (`run_main_runloop`, e.g. `--no-overlay`) or a modal panel
/// (`runModalForWindow:`), even when `NSApp` was already initialized.
pub(crate) fn appkit_event_loop_running() -> bool {
    let stalled = STALLED_IN_FLIGHT.load(Ordering::Acquire);
    if stalled > 0 {
        return false;
    }
    let ns_app = ns_app_initialized();
    if !ns_app {
        return false;
    }
    // Order the `NSApp` read strictly before `DRIVER_OWNED_NSAPP` so a worker
    // cannot observe a driver-created `NSApp` with `driver_owned == false`, and
    // read `ACTIVE_APPKIT_LOOPS` before `ACTIVE_DRIVER_LOOPS` to avoid false
    // positives across guard entry/drop.
    fence(Ordering::SeqCst);
    let driver_owned = DRIVER_OWNED_NSAPP.load(Ordering::Acquire);
    let active_appkit = ACTIVE_APPKIT_LOOPS.load(Ordering::Acquire);
    let active_driver = ACTIVE_DRIVER_LOOPS.load(Ordering::Acquire);
    appkit_event_loop_running_for(driver_owned, active_driver, active_appkit, ns_app, stalled)
}

fn can_run_appkit_for(on_main_thread: bool, ns_app_present: bool, queue_available: bool) -> bool {
    ns_app_present && (on_main_thread || queue_available)
}

/// Whether `NSApp` is initialized and AppKit calls can run on the main thread
/// now (either inline on the main thread, or via an active, unstalled main
/// dispatch queue).
pub(crate) fn can_run_appkit_on_main_thread() -> bool {
    let on_main_thread = objc2_foundation::MainThreadMarker::new().is_some();
    can_run_appkit_for(on_main_thread, ns_app_initialized(), main_queue_available())
}

#[cfg(test)]
pub(crate) fn main_queue_stalled() -> bool {
    STALLED_IN_FLIGHT.load(Ordering::Acquire) > 0
}

/// Whether an AX mutation against `pid` must run on the main thread before
/// it may run on `on_main_thread`'s thread.
pub(crate) fn needs_main_queue(pid: i32, on_main_thread: bool) -> bool {
    pid == std::process::id() as i32 && !on_main_thread
}

enum Slot<F, T> {
    Pending { work: F, tx: SyncSender<T> },
    Cancelled,
    Done,
}

struct Request<F, T> {
    slot: Mutex<Slot<F, T>>,
    stalled: &'static AtomicUsize,
}

unsafe extern "C" fn run_request<F, T>(context: *mut c_void)
where
    F: FnOnce() -> T,
{
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let request = unsafe { Arc::from_raw(context.cast::<Request<F, T>>()) };
        let pending = {
            let mut guard = request.slot.lock().unwrap_or_else(|e| e.into_inner());
            match std::mem::replace(&mut *guard, Slot::Done) {
                Slot::Pending { work, tx } => Some((work, tx)),
                Slot::Cancelled => {
                    request.stalled.fetch_sub(1, Ordering::AcqRel);
                    None
                }
                Slot::Done => None,
            }
        };
        if let Some((work, tx)) = pending {
            let _ = tx.send(work());
        }
    }));
}

unsafe extern "C" fn run_uncancellable<F: FnOnce()>(context: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let work = unsafe { Box::from_raw(context.cast::<F>()) };
        work();
    }));
}

fn enqueue_on_main_queue(context: *mut c_void, work: unsafe extern "C" fn(*mut c_void)) {
    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(main_queue, context, work);
    }
}

/// Enqueue `work` directly onto `_dispatch_main_q`, bypassing
/// `STALLED_IN_FLIGHT` and never cancelling on timeout.
///
/// Used for strict FIFO main-thread attach/finalization (such as invalidating
/// and releasing an `AXObserver` on OS thread 0) so `_dispatch_main_q` retains
/// ownership until every prior block on thread 0 has completed. Panics are
/// caught so nothing unwinds across the C dispatch callback boundary.
pub(crate) fn dispatch_main_uncancellable<F>(work: F)
where
    F: FnOnce() + Send + 'static,
{
    let context = Box::into_raw(Box::new(work)).cast::<c_void>();
    enqueue_on_main_queue(context, run_uncancellable::<F>);
}

fn run_queued<F, T>(
    timeout: Duration,
    work: F,
    queue_pumped: bool,
    stalled: &'static AtomicUsize,
    enqueue: impl FnOnce(*mut c_void, unsafe extern "C" fn(*mut c_void)),
) -> Result<T, RecvTimeoutError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    if !queue_pumped || stalled.load(Ordering::Acquire) > 0 {
        return Err(RecvTimeoutError::Timeout);
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let request = Arc::new(Request {
        slot: Mutex::new(Slot::Pending { work, tx }),
        stalled,
    });
    let context = Arc::into_raw(Arc::clone(&request))
        .cast_mut()
        .cast::<c_void>();
    enqueue(context, run_request::<F, T>);
    let result = rx.recv_timeout(timeout);
    if result.is_err() {
        // Reclaim and drop `work` and `tx` on the caller thread so captured
        // payloads are not leaked onto an unpumped queue. Updating `stalled`
        // under the same mutex as `run_request` guarantees a concurrent drain
        // cannot leave the counter stuck above zero.
        let abandoned = {
            let mut guard = request.slot.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*guard, Slot::Pending { .. }) {
                stalled.fetch_add(1, Ordering::AcqRel);
                Some(std::mem::replace(&mut *guard, Slot::Cancelled))
            } else {
                None
            }
        };
        drop(abandoned);
    }
    result
}

/// Run the AX mutation `work` against `pid` with the thread affinity it
/// needs: inline for another process or on the main thread, else on AppKit's
/// main queue, waiting at most `timeout`. When the main queue is not actively
/// drained (or is stalled behind an earlier timed-out request), returns
/// `Err(RecvTimeoutError::Timeout)` immediately without queueing or leaking
/// `work`. On timeout the queued work is cancelled and dropped on the caller
/// thread so a stale window change cannot fire after the caller gave up.
pub(crate) fn run_ax_mutation<F, T>(
    pid: i32,
    timeout: Duration,
    work: F,
) -> Result<T, RecvTimeoutError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let on_main_thread = objc2_foundation::MainThreadMarker::new().is_some();
    if !needs_main_queue(pid, on_main_thread) {
        return Ok(work());
    }
    run_on_main_queue(timeout, main_queue_pumped(), work)
}

/// Run `work` on AppKit's main queue under the rules of [`run_ax_mutation`].
/// `pumped` says whether the main thread drains, or is about to drain, it.
pub(crate) fn run_on_main_queue<F, T>(
    timeout: Duration,
    pumped: bool,
    work: F,
) -> Result<T, RecvTimeoutError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    run_queued(
        timeout,
        work,
        pumped,
        &STALLED_IN_FLIGHT,
        enqueue_on_main_queue,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_main_runloop_requires_main_thread() {
        let result = std::thread::spawn(run_main_runloop).join();
        assert!(result.is_err(), "run_main_runloop must panic off thread 0");
    }

    #[test]
    fn only_own_process_off_main_thread_is_queued() {
        let own = std::process::id() as i32;
        assert!(needs_main_queue(own, false));
        assert!(!needs_main_queue(own, true));
        assert!(!needs_main_queue(own.wrapping_add(1), false));
        assert!(!needs_main_queue(own.wrapping_add(1), true));
    }

    #[test]
    fn other_process_runs_inline_on_the_calling_thread() {
        let caller = std::thread::current().id();
        let ran_on = run_ax_mutation(
            (std::process::id() as i32).wrapping_add(1),
            Duration::ZERO,
            || std::thread::current().id(),
        );
        assert_eq!(ran_on, Ok(caller));
    }

    #[test]
    fn own_process_waits_for_the_main_queue_and_cancels_on_timeout() {
        // The cargo test harness never drains the main queue, so the
        // own-process mutation must not run on this worker thread.
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        let result = std::thread::spawn(move || {
            run_ax_mutation(
                std::process::id() as i32,
                Duration::from_millis(50),
                move || flag.store(true, Ordering::Release),
            )
        })
        .join()
        .unwrap();
        assert_eq!(result, Err(RecvTimeoutError::Timeout));
        assert!(!ran.load(Ordering::Acquire));
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    #[test]
    fn main_queue_pumped_and_appkit_readiness_rules() {
        // Without an active driver loop, only a host-owned NSApp counts as pumped.
        assert!(!main_queue_pumped_for(false, 0, false));
        assert!(main_queue_pumped_for(false, 0, true));
        assert!(!main_queue_pumped_for(true, 0, false));
        assert!(!main_queue_pumped_for(true, 0, true));
        // Any active driver loop (including nested modals and headless CFRunLoop) counts as pumped.
        assert!(main_queue_pumped_for(true, 1, true));
        assert!(main_queue_pumped_for(true, 2, true));
        assert!(main_queue_pumped_for(false, 1, true));
        assert!(main_queue_pumped_for(false, 1, false));
        assert!(main_queue_pumped_for(true, 1, false));

        // NSWindow hit-testing requires NSApp even on the main thread.
        assert!(!can_run_appkit_for(true, false, false));
        assert!(!can_run_appkit_for(true, false, true));
        assert!(can_run_appkit_for(true, true, false));
        assert!(can_run_appkit_for(true, true, true));
        assert!(!can_run_appkit_for(false, false, true));
        assert!(!can_run_appkit_for(false, true, false));
        assert!(can_run_appkit_for(false, true, true));

        // Active AppKit event loop detection distinguishes `[NSApp run]` and
        // host-owned `NSApp` from bare `CFRunLoopRun` and modal loops.
        assert!(!appkit_event_loop_running_for(false, 0, 0, false, 0));
        assert!(!appkit_event_loop_running_for(false, 1, 0, false, 0));
        // `--no-overlay` bare `CFRunLoopRun` after a modal permissions panel initialized `NSApp`.
        assert!(!appkit_event_loop_running_for(true, 1, 0, true, 0));
        // Bare `CFRunLoopRun` even if `NSApp` was initialized without `claim_driver_nsapp`.
        assert!(!appkit_event_loop_running_for(false, 1, 0, true, 0));
        // Driver initialized `NSApp` (e.g. before `run` or after modal exit) with no active loop.
        assert!(!appkit_event_loop_running_for(true, 0, 0, true, 0));
        // Driver-owned `[NSApp run]`.
        assert!(appkit_event_loop_running_for(true, 1, 1, true, 0));
        assert!(!appkit_event_loop_running_for(true, 1, 1, true, 1));
        assert!(!appkit_event_loop_running_for(true, 2, 1, true, 0));
        // Embedding host owns `NSApp` (no driver-owned loop active).
        assert!(appkit_event_loop_running_for(false, 0, 0, true, 0));
        assert!(!appkit_event_loop_running_for(false, 0, 0, true, 1));
    }

    #[test]
    fn own_process_without_main_queue_returns_immediately_and_drops_work() {
        let dropped = Arc::new(AtomicBool::new(false));
        let ran = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&dropped));
        let flag = Arc::clone(&ran);
        let started = std::time::Instant::now();
        let result = std::thread::spawn(move || {
            run_ax_mutation(
                std::process::id() as i32,
                Duration::from_secs(5),
                move || {
                    let _keep = guard;
                    flag.store(true, Ordering::Release);
                },
            )
        })
        .join()
        .unwrap();
        assert_eq!(result, Err(RecvTimeoutError::Timeout));
        assert!(!ran.load(Ordering::Acquire));
        assert!(
            dropped.load(Ordering::Acquire),
            "closure must drop immediately instead of leaking onto an unpumped queue"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "unpumped main queue must not stall for the timeout: {:?}",
            started.elapsed()
        );
        assert!(!main_queue_stalled());
    }

    #[test]
    fn dispatch_timeout_drops_work_and_trips_stall_breaker_until_drained() {
        static STALLED: AtomicUsize = AtomicUsize::new(0);
        let dropped_first = Arc::new(AtomicBool::new(false));
        let ran_first = Arc::new(AtomicBool::new(false));
        let guard = DropFlag(Arc::clone(&dropped_first));
        let flag = Arc::clone(&ran_first);
        let mut queued: Option<(*mut c_void, unsafe extern "C" fn(*mut c_void))> = None;
        let mut dispatches = 0usize;

        let first = run_queued(
            Duration::from_millis(10),
            move || {
                let _keep = guard;
                flag.store(true, Ordering::Release);
                1usize
            },
            true,
            &STALLED,
            |ctx, cb| {
                dispatches += 1;
                queued = Some((ctx, cb));
            },
        );
        assert_eq!(first, Err(RecvTimeoutError::Timeout));
        assert_eq!(dispatches, 1);
        assert!(
            dropped_first.load(Ordering::Acquire),
            "timed-out closure payload must drop before the stalled queue drains"
        );
        assert_eq!(STALLED.load(Ordering::Acquire), 1);

        // While stalled, a second caller fails fast without enqueueing or leaking.
        let dropped_second = Arc::new(AtomicBool::new(false));
        let guard_second = DropFlag(Arc::clone(&dropped_second));
        let started = std::time::Instant::now();
        let second = run_queued(
            Duration::from_secs(5),
            move || {
                let _keep = guard_second;
                2usize
            },
            true,
            &STALLED,
            |_, _| dispatches += 1,
        );
        assert_eq!(second, Err(RecvTimeoutError::Timeout));
        assert_eq!(dispatches, 1);
        assert!(dropped_second.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_millis(500));

        // Draining the cancelled callback skips `work` and clears the breaker.
        let (ctx, cb) = queued.expect("queued callback");
        unsafe { cb(ctx) };
        assert!(!ran_first.load(Ordering::Acquire));
        assert_eq!(STALLED.load(Ordering::Acquire), 0);

        // Subsequent calls dispatch normally once the queue resumes draining.
        let third = run_queued(
            Duration::from_secs(1),
            || 42usize,
            true,
            &STALLED,
            |c, f| {
                dispatches += 1;
                unsafe { f(c) };
            },
        );
        assert_eq!(third, Ok(42));
        assert_eq!(dispatches, 2);
    }

    #[test]
    fn dispatch_timeout_racing_with_drain_does_not_latch_stall_breaker() {
        static STALLED: AtomicUsize = AtomicUsize::new(0);
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let mut handle = None;

        let result = run_queued(
            Duration::from_millis(10),
            move || {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                7usize
            },
            true,
            &STALLED,
            |ctx, cb| {
                let ctx_addr = ctx as usize;
                handle = Some(std::thread::spawn(move || unsafe {
                    cb(ctx_addr as *mut c_void);
                }));
                started_rx.recv().unwrap();
            },
        );
        assert_eq!(result, Err(RecvTimeoutError::Timeout));
        // `run_request` already moved the slot to `Done`, so `STALLED` must stay 0.
        assert_eq!(STALLED.load(Ordering::Acquire), 0);
        release_tx.send(()).unwrap();
        handle.unwrap().join().unwrap();
        assert_eq!(STALLED.load(Ordering::Acquire), 0);
    }

    #[test]
    fn dispatch_callbacks_catch_panics_without_unwinding() {
        static STALLED: AtomicUsize = AtomicUsize::new(0);
        let result: Result<(), RecvTimeoutError> = run_queued(
            Duration::from_secs(1),
            || panic!("simulated main-queue request panic"),
            true,
            &STALLED,
            |ctx, cb| unsafe { cb(ctx) },
        );
        assert_eq!(result, Err(RecvTimeoutError::Disconnected));
        assert_eq!(STALLED.load(Ordering::Acquire), 0);

        fn run_box<F: FnOnce() + Send + 'static>(work: F) {
            let ctx = Box::into_raw(Box::new(work)).cast::<c_void>();
            unsafe { run_uncancellable::<F>(ctx) };
        }
        run_box(|| panic!("simulated uncancellable panic"));
    }
}
