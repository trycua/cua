// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AppKit activation notifications. A private serial operation queue also
//! works when a one-shot CLI invocation has no main run loop.

use cua_driver_core::desktop_state::{
    desktop, DesktopMode, Event, SuppressionFlags, SuppressionLease, UndoWatch, Window,
};
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSObject, NSOperationQueue};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};

pub(crate) fn observe() {
    static INSTALL: Once = Once::new();
    // Process-lifetime observer.
    INSTALL.call_once(|| std::mem::forget(Observer::new(handle_activation)));
}

pub(crate) fn suppress(
    target: Option<i32>,
    allowed: Option<i32>,
    prior: i32,
    origin: &'static str,
    watch: UndoWatch,
    observed: Option<SuppressionFlags>,
) -> Option<SuppressionLease> {
    if DesktopMode::foreground() {
        return None;
    }
    observe();
    desktop().suppress(target, allowed, prior, origin, watch, observed)
}

/// Calls its handler with the pid of each app AppKit reports as activated,
/// until dropped.
struct Observer(Retained<NSObject>);

// SAFETY: the notification center takes the token back on any thread, and
// nothing else is done with it.
unsafe impl Send for Observer {}

impl Observer {
    fn new(activated: impl Fn(i32) + Send + 'static) -> Self {
        use block2::RcBlock;
        use objc2_foundation::NSNotification;
        use std::ptr::NonNull;

        // A private queue runs the block on a background thread whatever run
        // loop the binary has up. A nil queue delivers on the posting thread,
        // and the main queue needs a running main run loop. Serial, so two
        // restores keep the order of their activations.
        let queue = unsafe { NSOperationQueue::new() };
        unsafe { queue.setMaxConcurrentOperationCount(1) };
        let block = RcBlock::new(move |note: NonNull<NSNotification>| {
            // SAFETY: AppKit lends the notification for the block's duration.
            if let Some(pid) = activated_pid(unsafe { note.as_ref() }) {
                activated(pid);
            }
        });
        Self(unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    Some(&queue),
                    &block,
                )
        })
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .removeObserver(&self.0);
        }
    }
}

/// The pid in `userInfo[NSWorkspaceApplicationKey]`, an NSRunningApplication.
fn activated_pid(note: &objc2_foundation::NSNotification) -> Option<i32> {
    use objc2::{msg_send, runtime::AnyObject};
    unsafe {
        let info = note.userInfo()?;
        // A raw msg_send avoids Retained generic bookkeeping for the cross-cast.
        let app: *mut AnyObject = msg_send![&*info, objectForKey: NSWorkspaceApplicationKey];
        (!app.is_null()).then(|| msg_send![app, processIdentifier])
    }
}

/// Runs on the observer's background thread, so it may block.
fn handle_activation(pid: i32) {
    desktop().publish(Event::Focus(Window {
        pid: pid as u32,
        id: 0,
    }));
    desktop().activation_changed(
        pid,
        crate::focus_guard::user_switched_recently,
        restore_focus,
    );
}

fn restore_focus(pid: i32) -> bool {
    crate::key_focus_guard::note_activation_undone();
    unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .is_some_and(|app| app.activateWithOptions(NSApplicationActivationOptions(0)))
    }
}

/// While alive, records whether `pid` was activated, from the activation
/// notification itself, so an activation that is undone or switched away from
/// within milliseconds is still seen.
pub struct ActivationRecord {
    seen: Arc<AtomicBool>,
    _observer: Observer,
}

impl ActivationRecord {
    pub fn start(pid: i32) -> Self {
        let seen = Arc::new(AtomicBool::new(false));
        let record = seen.clone();
        Self {
            seen,
            _observer: Observer::new(move |activated| {
                record.fetch_or(activated == pid, Ordering::SeqCst);
            }),
        }
    }

    pub fn seen(&self) -> bool {
        self.seen.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::{class, msg_send, runtime::AnyObject};
    use std::time::{Duration, Instant};

    #[test]
    fn activation_record_keeps_a_brief_activation_of_its_pid() {
        // AppKit's own notification, for this process, which has no windows.
        // `NSProcessInfo` stands in for the application: NSRunningApplication
        // gives this process pid -1 until it connects to the window server.
        let own = std::process::id() as i32;
        let activate = || unsafe {
            let app: *mut AnyObject = msg_send![class!(NSProcessInfo), processInfo];
            let info = objc2_foundation::NSMutableDictionary::<AnyObject, AnyObject>::new();
            let _: () = msg_send![&*info, setObject: app, forKey: NSWorkspaceApplicationKey];
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .postNotificationName_object_userInfo(
                    NSWorkspaceDidActivateApplicationNotification,
                    None,
                    Some(&info),
                );
        };
        let settled = |record: &ActivationRecord| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !record.seen() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            record.seen()
        };
        let record = ActivationRecord::start(own);
        let other = ActivationRecord::start(-4810);
        activate();
        assert!(settled(&record));
        assert!(!other.seen(), "another app's record");
        assert!(!ActivationRecord::start(own).seen(), "a later record");
    }
}
