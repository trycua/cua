// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input provenance for focus restoration. No key codes, text or coordinates
//! are retained. A pass-through session tap observes clicks/modifier changes
//! before they reach applications; driver-generated events do not count.

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub(super) struct Stamp {
    generation: u64,
    available: bool,
}

impl Stamp {
    pub(super) fn invalidates(self, armed: Self) -> bool {
        !self.available || !armed.available || self.generation != armed.generation
    }
}

#[derive(Default)]
struct Activity {
    generation: u64,
    available: bool,
    last: Option<Instant>,
}

impl Activity {
    fn stamp(&self) -> Stamp {
        Stamp {
            generation: self.generation,
            available: self.available,
        }
    }

    fn observe(&mut self, kind: u32, source: i64, own_pid: u32, now: Instant) {
        if matches!(kind, 1 | 3 | 12 | 25) && source != i64::from(own_pid) {
            self.generation = self.generation.wrapping_add(1);
            self.last = Some(now);
        }
    }

    fn lost(&mut self) {
        if self.available {
            self.generation = self.generation.wrapping_add(1);
        }
        self.available = false;
    }
}

static ACTIVITY: Mutex<Activity> = Mutex::new(Activity {
    generation: 0,
    available: false,
    last: None,
});
static PORT: Mutex<usize> = Mutex::new(0);

fn state() -> std::sync::MutexGuard<'static, Activity> {
    ACTIVITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn port() -> std::sync::MutexGuard<'static, usize> {
    PORT.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn observed() -> Stamp {
    state().stamp()
}

pub(super) fn snapshot() -> Stamp {
    // Keep the native port alive while checking health, including a startup
    // timeout racing the observer thread's cleanup.
    let port_guard = port();
    let port = *port_guard;
    if port != 0 && !unsafe { CGEventTapIsEnabled(port as *mut c_void) && AXIsProcessTrusted() } {
        state().lost();
    }
    state().stamp()
}

pub(super) fn recent() -> bool {
    state()
        .last
        .is_some_and(|last| last.elapsed() < Duration::from_secs(1))
}

pub(super) fn start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if !unsafe { AXIsProcessTrusted() } {
            tracing::warn!("focus activity observation needs Accessibility; automatic foreground restoration disabled until driver restart");
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("cua-focus-activity".into())
            .spawn(move || unsafe {
                // Session tap, head insertion, pass-through default tap. Uses
                // the driver's existing Accessibility grant, not a new input
                // monitoring prompt. A synchronous callback records provenance
                // before the click can cause an application activation.
                let mask = (1u64 << 1) | (1u64 << 3) | (1u64 << 12) | (1u64 << 25);
                let port = CGEventTapCreate(1, 0, 0, mask, callback, std::ptr::null_mut());
                if port.is_null() { let _ = tx.send(false); return; }
                let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                if source.is_null() {
                    CFMachPortInvalidate(port); CFRelease(port);
                    let _ = tx.send(false); return;
                }
                *self::port() = port as usize;
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
                CGEventTapEnable(port, true);
                state().available = true;
                // If startup timed out, do not leave an unowned observer.
                if tx.send(true).is_ok() { CFRunLoopRun(); }
                state().lost();
                let mut port_guard = self::port();
                *port_guard = 0;
                CFMachPortInvalidate(port); CFRelease(source); CFRelease(port);
            });
        if spawned.is_err() || rx.recv_timeout(Duration::from_secs(2)) != Ok(true) {
            tracing::warn!("focus activity observation unavailable; automatic foreground restoration disabled until driver restart");
        }
    });
}

extern "C" fn callback(
    _: *mut c_void,
    kind: u32,
    event: *mut c_void,
    _: *mut c_void,
) -> *mut c_void {
    if matches!(kind, 0xffff_fffe | 0xffff_ffff) {
        state().lost();
        let port_guard = port();
        let port = *port_guard;
        if port != 0 {
            unsafe {
                CGEventTapEnable(port as *mut c_void, true);
            }
            state().available = unsafe { CGEventTapIsEnabled(port as *mut c_void) };
        }
    } else if !event.is_null() {
        let source = unsafe { CGEventGetIntegerValueField(event, 41) };
        state().observe(kind, source, std::process::id(), Instant::now());
    }
    // Never consume or modify the user's event, including disabled notices.
    event
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn AXIsProcessTrusted() -> bool;
    fn CGEventTapEnable(tap: *mut c_void, enabled: bool);
    fn CGEventTapIsEnabled(tap: *mut c_void) -> bool;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRelease(value: *const c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    static kCFRunLoopCommonModes: *const c_void;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch_at(stamp: Stamp) -> super::super::UndoWatch {
        super::super::UndoWatch(std::sync::Arc::new(super::super::WatchState {
            armed: super::super::Epoch::now(),
            input: stamp,
            left: Mutex::new(false),
        }))
    }

    #[test]
    fn immediate_and_delayed_user_switches_disarm_all_clones_permanently() {
        use super::super::{Decision, Epoch};
        for delay in [Duration::ZERO, Duration::from_secs(2)] {
            let mut activity = Activity {
                available: true,
                ..Activity::default()
            };
            let watch = watch_at(activity.stamp());
            let cloned = watch.clone();
            assert_eq!(
                watch.decide_with(Epoch::now, || activity.stamp().invalidates(watch.0.input)),
                Decision::Undo
            );
            activity.observe(1, 0, 42, Instant::now() - delay);
            assert_eq!(
                watch.decide_with(Epoch::now, || activity.stamp().invalidates(watch.0.input)),
                Decision::Leave
            );
            assert_eq!(cloned.decide_with(Epoch::now, || false), Decision::Leave);
            assert!(!cloned.is_armed());
        }
    }

    #[test]
    fn user_input_stays_visible_after_the_one_second_window() {
        let now = Instant::now();
        let mut activity = Activity {
            available: true,
            ..Activity::default()
        };
        let armed = activity.stamp();
        activity.observe(1, 0, 42, now - Duration::from_secs(2));
        assert!(activity.stamp().invalidates(armed));
        assert!(activity.last.unwrap().elapsed() >= Duration::from_secs(2));
    }

    #[test]
    fn only_external_switch_inputs_invalidate_a_watch() {
        let mut activity = Activity {
            available: true,
            ..Activity::default()
        };
        let armed = activity.stamp();
        activity.observe(1, 42, 42, Instant::now());
        activity.observe(12, 42, 42, Instant::now());
        activity.observe(5, 0, 42, Instant::now()); // movement is not a switch
        assert!(!activity.stamp().invalidates(armed));
        for kind in [1, 3, 12, 25] {
            let armed = activity.stamp();
            activity.observe(kind, 0, 42, Instant::now());
            assert!(activity.stamp().invalidates(armed));
        }
    }

    #[test]
    fn monitoring_loss_is_sticky_across_recovery() {
        let mut activity = Activity {
            available: true,
            ..Activity::default()
        };
        let armed = activity.stamp();
        activity.lost();
        assert!(activity.stamp().invalidates(armed));
        activity.available = true;
        assert!(activity.stamp().invalidates(armed));
        assert!(!activity.stamp().invalidates(activity.stamp()));
        assert!(Activity::default().stamp().invalidates(armed));
    }
}
