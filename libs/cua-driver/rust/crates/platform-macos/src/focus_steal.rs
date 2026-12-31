// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AppKit activation notifications. A private serial operation queue also
//! works when a one-shot CLI invocation has no main run loop.

use crate::{key_focus_guard::KEY_FOCUS, windows};
use objc2_app_kit::{
    NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSNotification, NSOperationQueue};
use std::ptr::NonNull;
use std::sync::Once;

/// WindowServer can report a floating non-activating panel as frontmost.
/// Keep that observation for input validation, but never activate the HUD
/// as a side effect of handing back focus.
pub(crate) fn can_restore(pid: i32, window: Option<u32>) -> bool {
    let Some(app) = (unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) })
    else {
        return false;
    };
    let policy = unsafe { app.activationPolicy() };
    let eligible = |rows: &[windows::WindowDescription]| safe_prior(policy, pid, rows);
    match window {
        Some(id) => eligible(windows::describe_window(id).as_slice()),
        None => eligible(&windows::on_screen_descriptions_shared()),
    }
}

fn safe_prior(
    policy: NSApplicationActivationPolicy,
    pid: i32,
    rows: &[windows::WindowDescription],
) -> bool {
    policy == NSApplicationActivationPolicy::Regular
        && windows::has_listed_on_screen_window(rows, pid)
}

/// Report each app AppKit says was activated to the shared guard, for the
/// life of the process.
pub(crate) fn observe() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let serial_queue = || unsafe {
            let queue = NSOperationQueue::new();
            queue.setMaxConcurrentOperationCount(1);
            queue
        };
        let queue = serial_queue();
        let restores = serial_queue();
        let block = block2::RcBlock::new(move |note: NonNull<NSNotification>| {
            crate::apps::invalidate_frontmost_pid_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            // SAFETY: AppKit lends the notification for the block's duration.
            if let Some(restore) =
                activated_pid(unsafe { note.as_ref() }).and_then(|pid| KEY_FOCUS.activated(pid))
            {
                unsafe { restores.addOperationWithBlock(&block2::RcBlock::new(restore)) };
            }
        });
        std::mem::forget(unsafe {
            NSWorkspace::sharedWorkspace()
                .notificationCenter()
                .addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    Some(&queue),
                    &block,
                )
        });
    });
}

/// The pid in `userInfo[NSWorkspaceApplicationKey]`, an NSRunningApplication.
fn activated_pid(note: &NSNotification) -> Option<i32> {
    use objc2::{msg_send, runtime::AnyObject};
    unsafe {
        let info = note.userInfo()?;
        // A raw msg_send avoids Retained generic bookkeeping for the cross-cast.
        let app: *mut AnyObject = msg_send![&*info, objectForKey: NSWorkspaceApplicationKey];
        (!app.is_null()).then(|| msg_send![app, processIdentifier])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handback_requires_a_regular_app_and_a_user_window() {
        use NSApplicationActivationPolicy as Policy;
        // BenchSentinel is a regular app with a titled, layer-zero 360x140 window.
        let frame = [0., 0., 360., 140.];
        let sentinel = windows::fixture(7, 42, 0, frame);
        let hud = windows::fixture(8, 43, 3, frame);
        let rows = [hud, sentinel];
        assert!(safe_prior(Policy::Regular, 42, &rows));
        assert!(!safe_prior(Policy::Accessory, 42, &rows));
        assert!(!safe_prior(Policy::Prohibited, 42, &rows));
        assert!(!safe_prior(Policy::Regular, 43, &rows));
        assert!(!safe_prior(Policy::Regular, 42, &rows[..1]));
    }
}
