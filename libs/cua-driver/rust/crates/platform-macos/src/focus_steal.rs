// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AppKit activation notifications. A private serial operation queue also
//! works when a one-shot CLI invocation has no main run loop.

use crate::key_focus_guard::KEY_FOCUS;
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::{NSNotification, NSOperationQueue};
use std::ptr::NonNull;
use std::sync::Once;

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
