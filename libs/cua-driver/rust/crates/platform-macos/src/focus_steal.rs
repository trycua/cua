// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AppKit activation notifications. A private serial operation queue also
//! works when a one-shot CLI invocation has no main run loop.

use cua_driver_core::desktop_state::{
    desktop, DesktopMode, SuppressionFlags, SuppressionLease, UndoWatch,
};
use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::NSOperationQueue;
use std::sync::{Arc, Mutex, Once};
use uuid::Uuid;

pub(crate) fn observe() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(install_observer);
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

fn install_observer() {
    use block2::RcBlock;
    use objc2_foundation::NSNotification;
    use std::ptr::NonNull;

    let ws = unsafe { NSWorkspace::sharedWorkspace() };
    let center = unsafe { ws.notificationCenter() };

    // Fresh background NSOperationQueue. Critical: with `nil` queue,
    // AppKit delivers synchronously on the posting thread (typically main);
    // with `mainQueue`, the block requires a running main run loop. A
    // fresh queue runs the block on a private background thread no matter
    // what run loop the binary has up.
    let queue = unsafe { NSOperationQueue::new() };
    // setMaxConcurrentOperationCount: 1 means activations are processed
    // serially — they're cheap so contention isn't a worry, but serial
    // processing keeps the restore order deterministic if two come in
    // back to back.
    unsafe { queue.setMaxConcurrentOperationCount(1) };

    let block = RcBlock::new(move |note_ptr: NonNull<NSNotification>| {
        // SAFETY: AppKit gives us a borrowed NSNotification for the
        // duration of the block. We don't escape the reference.
        let note = unsafe { note_ptr.as_ref() };
        handle_activation(note);
    });

    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidActivateApplicationNotification),
            None,
            Some(&queue),
            &block,
        )
    };

    // Process-lifetime observer. The queue serializes callbacks.
    std::mem::forget(token);
    std::mem::forget(queue);
}

/// Match a single activation notification against the dispatcher and,
/// for each matching entry, re-activate the entry's `restore_to` pid.
///
/// Runs on the observer queue's background thread — safe to call
/// blocking system APIs.
fn handle_activation(note: &objc2_foundation::NSNotification) {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    let activated_pid: i32 = unsafe {
        let info = match note.userInfo() {
            Some(i) => i,
            None => return,
        };
        // userInfo[NSWorkspaceApplicationKey] -> NSRunningApplication*.
        // We go through a raw msg_send to avoid Retained generic
        // bookkeeping for the cross-cast.
        let app_ptr: *mut AnyObject = msg_send![&*info, objectForKey: NSWorkspaceApplicationKey];
        if app_ptr.is_null() {
            return;
        }
        let pid: libc::pid_t = msg_send![app_ptr, processIdentifier];
        pid as i32
    };

    cua_driver_core::desktop_state::desktop().publish(
        cua_driver_core::desktop_state::Event::Focus(cua_driver_core::desktop_state::Window {
            pid: activated_pid as u32,
            id: 0,
        }),
    );
    note_activation(activated_pid);
    desktop().activation_changed(
        activated_pid,
        crate::focus_guard::user_switched_recently,
        restore_focus,
    );
}

/// Activations of a background target undone since the daemon started.
static RESTORES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many activations this observer has undone since the daemon started.
pub fn restores() -> u64 {
    RESTORES.load(std::sync::atomic::Ordering::Relaxed)
}

fn restore_focus(pid: i32) -> bool {
    RESTORES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            .is_some_and(|app| app.activateWithOptions(NSApplicationActivationOptions(0)))
    }
}

// ── Activation records ──────────────────────────────────────────────────────

/// Live [`ActivationRecord`]s: the pid each watches and its seen flag.
static ACTIVATION_RECORDS: Mutex<Vec<(Uuid, i32, Arc<std::sync::atomic::AtomicBool>)>> =
    Mutex::new(Vec::new());

fn activation_records(
) -> std::sync::MutexGuard<'static, Vec<(Uuid, i32, Arc<std::sync::atomic::AtomicBool>)>> {
    ACTIVATION_RECORDS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// While alive, records whether `pid` was activated, from the activation
/// notification itself, so an activation that is undone or switched away from
/// within milliseconds is still seen. `Drop` stops recording.
pub struct ActivationRecord {
    id: Uuid,
    seen: Arc<std::sync::atomic::AtomicBool>,
}

impl ActivationRecord {
    pub fn start(pid: i32) -> Self {
        observe();
        let id = Uuid::new_v4();
        let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        activation_records().push((id, pid, seen.clone()));
        Self { id, seen }
    }

    pub fn seen(&self) -> bool {
        self.seen.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for ActivationRecord {
    fn drop(&mut self) {
        activation_records().retain(|(id, _, _)| *id != self.id);
    }
}

fn note_activation(activated_pid: i32) {
    for (_, pid, seen) in activation_records().iter() {
        if *pid == activated_pid {
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn activation_record_keeps_a_brief_activation_of_its_pid() {
        let record = ActivationRecord::start(-4810);
        note_activation(-4811);
        assert!(!record.seen());
        note_activation(-4810);
        note_activation(-4811);
        assert!(record.seen());
        drop(record);
        let later = ActivationRecord::start(-4810);
        assert!(!later.seen());
        assert!(!activation_records()
            .iter()
            .any(|(_, pid, seen)| *pid == -4810 && seen.load(std::sync::atomic::Ordering::SeqCst)));
    }
}
