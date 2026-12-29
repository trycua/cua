// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Thread affinity for the Text Input Sources (TIS/TSM) API.
//!
//! HIToolbox enforces one rule for `TISCopyCurrentKeyboardLayoutInputSource`
//! and the rest of TIS/TSM, in its own words: "If you are a UI application,
//! you must call TIS/TSM API on the main thread. If you are a non-UI
//! application (such as a cmd-line tool or a launchagent that does not run an
//! event loop), you must not call TIS/TSM API from multiple threads
//! concurrently." Breaking it kills the process. macOS 26.4 and 26.6 abort
//! when a worker's call overlaps TSM work on another thread. macOS 26.5
//! asserts the main queue (`_dispatch_assert_queue_fail`, SIGTRAP) whenever
//! HIToolbox has to rebuild its input-source list off the main thread, which
//! a daemon started as a plain child process (by a shell or an MCP client,
//! not by LaunchServices) does on its first lookup.
//!
//! Every TIS call in this crate goes through [`run`]:
//! - in a process whose main thread runs an AppKit event loop (the daemon's
//!   cursor overlay or PiP, the permission panel, an embedding app), the work
//!   is queued on the main dispatch queue and the caller waits for it;
//! - otherwise (CLI, tests, a daemon without overlay) it runs on the calling
//!   thread, serialized by one process-wide lock.
//!
//! A main queue that is not serviced (the main thread is blocked) costs one
//! caller [`MAIN_QUEUE_TIMEOUT`]; later callers get `None` at once until the
//! queue drains, so a stalled main thread never makes every key press wait.
//!
//! [`generation`] changes whenever the selected or enabled keyboard input
//! sources change, so callers can cache what they read (the keyboard layout)
//! and re-read only after a switch. Change notifications only arrive on the
//! main run loop, so it is `None` in a process without one.

use crate::ax::main_thread;
use objc2_foundation::MainThreadMarker;
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, Once,
    },
    time::Duration,
};

/// How long a worker waits for the main queue to run TIS work.
pub const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(1);

/// Serializes TIS calls made off the main queue (non-UI processes), and the
/// switch to main-thread ownership against calls already in flight. Holds
/// whether this process's main thread runs (or is about to run) AppKit.
static MAIN_THREAD_OWNS_TIS: Mutex<bool> = Mutex::new(false);
/// Counts input-source change notifications, from 1 once they are observed.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Declare that the calling (main) thread is about to run an AppKit event
/// loop, so every later TIS call is sent to the main queue. Call it before
/// `+[NSApplication sharedApplication]`: it waits for TIS calls already
/// running on workers, so AppKit's own TSM setup cannot overlap them.
pub fn main_thread_runs_event_loop() {
    main_thread::claim_driver_nsapp();
    *MAIN_THREAD_OWNS_TIS
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = true;
    if MainThreadMarker::new().is_some() {
        observe_changes();
    }
}

/// Changes whenever the selected or enabled keyboard input sources change.
/// `None` until change notifications are observed: a value read through
/// [`run`] may only be cached under a generation.
pub fn generation() -> Option<u64> {
    Some(GENERATION.load(Ordering::Acquire)).filter(|&generation| generation > 0)
}

/// Run TIS/TSM `work` with the thread affinity HIToolbox requires: on the
/// main queue in a UI process, else on this thread under the process-wide
/// lock. `None` when the main queue did not run it within
/// [`MAIN_QUEUE_TIMEOUT`] or is still stalled from an earlier call.
pub fn run<T, F>(work: F) -> Option<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    // An embedding app that created `NSApp` owns TIS without saying so.
    if !main_thread::ns_app_initialized() {
        let owned = MAIN_THREAD_OWNS_TIS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !*owned {
            return Some(work());
        }
    }
    let work = || {
        observe_changes();
        work()
    };
    if MainThreadMarker::new().is_some() {
        return Some(work());
    }
    main_thread::run_on_main_queue(MAIN_QUEUE_TIMEOUT, true, work).ok()
}

/// Register for input-source change notifications. Main thread only: the
/// distributed center delivers on the run loop of the registering thread.
fn observe_changes() {
    static REGISTER: Once = Once::new();
    REGISTER.call_once(|| {
        use core_foundation::base::CFTypeRef;
        use core_foundation::string::CFStringRef;

        type CFNotificationCenterRef = *const c_void;
        type Callback = extern "C" fn(
            CFNotificationCenterRef,
            *const c_void,
            CFStringRef,
            *const c_void,
            CFTypeRef,
        );
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFNotificationCenterGetDistributedCenter() -> CFNotificationCenterRef;
            fn CFNotificationCenterAddObserver(
                center: CFNotificationCenterRef,
                observer: *const c_void,
                callback: Callback,
                name: CFStringRef,
                object: *const c_void,
                suspension_behavior: isize,
            );
        }
        #[link(name = "Carbon", kind = "framework")]
        extern "C" {
            static kTISNotifySelectedKeyboardInputSourceChanged: CFStringRef;
            static kTISNotifyEnabledKeyboardInputSourcesChanged: CFStringRef;
        }
        extern "C" fn changed(
            _: CFNotificationCenterRef,
            _: *const c_void,
            _: CFStringRef,
            _: *const c_void,
            _: CFTypeRef,
        ) {
            GENERATION.fetch_add(1, Ordering::AcqRel);
        }
        const DELIVER_IMMEDIATELY: isize = 4;
        // SAFETY: registered on the main thread with a static callback and
        // no observer context; the observer lives for the process.
        unsafe {
            let center = CFNotificationCenterGetDistributedCenter();
            for name in [
                kTISNotifySelectedKeyboardInputSourceChanged,
                kTISNotifyEnabledKeyboardInputSourcesChanged,
            ] {
                CFNotificationCenterAddObserver(
                    center,
                    std::ptr::null(),
                    changed,
                    name,
                    std::ptr::null(),
                    DELIVER_IMMEDIATELY,
                );
            }
        }
        GENERATION.fetch_add(1, Ordering::AcqRel);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, Arc};

    // The cargo test harness runs tests on worker threads, never creates
    // NSApp and never services the main queue: a non-UI process.

    #[test]
    fn non_ui_workers_run_inline_and_never_overlap() {
        let running = Arc::new(AtomicUsize::new(0));
        let overlaps = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let running = Arc::clone(&running);
                let overlaps = Arc::clone(&overlaps);
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        let running = Arc::clone(&running);
                        let overlaps = Arc::clone(&overlaps);
                        let caller = std::thread::current().id();
                        let ran_on = run(move || {
                            if running.fetch_add(1, Ordering::AcqRel) != 0 {
                                overlaps.fetch_add(1, Ordering::AcqRel);
                            }
                            std::thread::yield_now();
                            running.fetch_sub(1, Ordering::AcqRel);
                            std::thread::current().id()
                        });
                        assert_eq!(ran_on, Some(caller));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(overlaps.load(Ordering::Acquire), 0);
    }

    #[test]
    fn nothing_is_cached_without_change_notifications() {
        assert_eq!(generation(), None);
    }
}
