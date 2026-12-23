// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Layer-3 focus-steal preventer — Rust port of Swift's
//! `SystemFocusStealPreventer.swift` plus the PR #1521 4-layer hardening
//! (closure scope, RAII lease, 5s monotonic deadline, 1s janitor).
//!
//! ## What this protects against
//!
//! `NSWorkspace.OpenConfiguration.activates = false` tells LaunchServices
//! "don't activate the target on launch". LaunchServices honors that.
//! What it does NOT do is stop the launched app from calling
//! `NSApp.activate(ignoringOtherApps:)` in its own
//! `applicationDidFinishLaunching`. Chrome, Electron, Safari, Calculator
//! all do exactly that — so a "background" launch flashes the target on
//! top of the user's work for a few frames.
//!
//! The preventer subscribes to
//! `NSWorkspace.didActivateApplicationNotification` and, when an activation
//! matches a registered suppression entry, immediately re-activates the
//! prior frontmost app on a background thread. AppKit's
//! `-[NSRunningApplication activateWithOptions:]` is documented thread-safe
//! — no main-thread hop required.
//!
//! ## Layered design (matches PR #1521)
//!
//! 1. **Closure API** — `with_suppression(target, restore_to, origin, f)`
//!    begins an entry, awaits `f`, ends the entry. Use this when the
//!    suppression scope is a single async block.
//! 2. **RAII API** — `begin_suppression(target, restore_to, origin)`
//!    returns a `SuppressionLease`. `Drop` ends the entry synchronously
//!    (no awaiting). Use this when the caller needs to hold the lease
//!    across multiple branches or when async cancellation may interrupt
//!    the closure path.
//! 3. **5s monotonic deadline** — every entry stamps an
//!    `Instant::now() + 5s`. The observer prunes expired entries before
//!    matching, so a leaked lease can't cause a stale entry to keep
//!    re-activating the prior frontmost app forever.
//! 4. **1s janitor** — a tokio interval task wakes up every second
//!    while the dispatcher is non-empty, prunes expired entries, and
//!    stops when the map drains. Re-starts when the next entry is
//!    added. Coordinated via `tokio::sync::watch`.
//!
//! ## Singleton
//!
//! `FocusStealPreventer::shared()` returns a process-wide
//! `Arc<FocusStealPreventer>`. The observer registration happens inside
//! `OnceLock::get_or_init`, so it's safe to call from any thread without
//! racing on observer install.
//!
//! ## Why a fresh background `NSOperationQueue` (not `mainQueue`)
//!
//! NSWorkspace's block-based observer fires on the queue you give it. If
//! the queue is `nil` (Swift default) or `mainQueue`, the block runs on
//! the main thread — which means it requires a live main run loop.
//! `cua-driver call` (one-shot subcommand) and `--no-overlay` mode don't
//! have one, so the activation observer would never fire. A fresh
//! background `NSOperationQueue` sidesteps that — the block runs on the
//! queue's own thread regardless of run-loop state.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2_app_kit::{
    NSApplicationActivationOptions, NSRunningApplication, NSWorkspace, NSWorkspaceApplicationKey,
    NSWorkspaceDidActivateApplicationNotification,
};
use objc2_foundation::NSOperationQueue;
use uuid::Uuid;

use crate::focus_arbiter::{Decision, UndoWatch};

/// Per-entry deadline. After this much wall-clock time the dispatcher's
/// observer (and the janitor) treats the entry as leaked and prunes it
/// without firing. Mirrors Swift PR #1521.
const ENTRY_DEADLINE: Duration = Duration::from_secs(5);

/// Janitor tick interval. The task wakes up this often while the
/// dispatcher is non-empty and prunes expired entries.
const JANITOR_TICK: Duration = Duration::from_secs(1);

/// Identifier for a suppression. `with_suppression` and `begin_suppression`
/// hand one of these back; `end_suppression` consumes it.
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq)]
pub struct SuppressionHandle(Uuid);

/// Shared flags recorded when a suppression entry matches an activation and
/// when the follow-up activation request to `restore_to` succeeds.
#[derive(Clone, Debug)]
struct SuppressionFlags {
    came_forward: Arc<AtomicBool>,
    restored: Arc<AtomicBool>,
}

/// Dispatcher-internal entry shape.
#[derive(Debug)]
struct Entry {
    /// `Some(pid)` matches only that pid's activations. `None` is a
    /// wildcard — matches any activation whose pid != `restore_to`.
    /// The wildcard variant is used while a launch is in flight and the
    /// real pid isn't known yet.
    target_pid: Option<i32>,
    /// One intentional activation that a wildcard entry must allow through.
    ///
    /// Raw background pixel clicks use the focus-without-raise recipe: the
    /// target must become AppKit-active long enough for its event queue to
    /// accept the click, while activations of every *other* app should still
    /// be suppressed as cross-app side effects.
    allowed_pid: Option<i32>,
    /// Pid to restore focus to when an activation matches this entry.
    restore_to: i32,
    /// Monotonic deadline. After this, the entry is pruned without
    /// firing.
    deadline: Instant,
    /// The action's right to undo; a driver activation since it was armed,
    /// or a user switch, is never undone ([`UndoWatch::decide`]).
    watch: UndoWatch,
    /// Optional observation flags updated when this entry matches and restores.
    observed: Option<SuppressionFlags>,
    /// Provenance for tracing — e.g. `"LaunchAppTool.pre"`.
    #[allow(dead_code)]
    origin: &'static str,
}

/// Singleton focus-steal preventer.
///
/// Constructed lazily on first `shared()` call. Owns the dispatcher state
/// (Sync via the inner Mutex); the NSWorkspace observer + queue are
/// intentionally retained-and-forgotten on install so their lifetime is
/// the whole process and we don't need to thread `!Send` Cocoa handles
/// through this struct.
pub struct FocusStealPreventer {
    dispatcher: Arc<Dispatcher>,
}

impl FocusStealPreventer {
    /// Return (or initialize on first call) the process-wide singleton.
    pub fn shared() -> Arc<Self> {
        static SINGLETON: OnceLock<Arc<FocusStealPreventer>> = OnceLock::new();
        SINGLETON
            .get_or_init(|| {
                let dispatcher = Arc::new(Dispatcher::new());
                install_observer(&dispatcher);
                Arc::new(FocusStealPreventer { dispatcher })
            })
            .clone()
    }

    /// Begin suppressing focus-steals targeting `target_pid` (or any pid
    /// when `None`, the wildcard). Returns a `SuppressionLease` whose
    /// `Drop` ends the entry synchronously.
    ///
    /// `restore_to` is the pid the preventer re-activates if it matches
    /// a notification. `origin` is a static label for tracing.
    pub fn begin_suppression(
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
    ) -> SuppressionLease {
        Self::begin_suppression_for(target_pid, restore_to, origin, UndoWatch::arm())
    }

    /// [`Self::begin_suppression`] under an action's existing `watch`, so a
    /// driver activation since the action began, or a user switch another of
    /// its watchers saw, is not undone.
    pub fn begin_suppression_for(
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        watch: UndoWatch,
    ) -> SuppressionLease {
        Self::begin_suppression_with_flags(target_pid, restore_to, origin, watch, None)
    }

    /// [`Self::begin_suppression_for`] that also sets `came_forward` when an
    /// activation matches and `restored` when re-activating `restore_to`
    /// succeeds.
    pub(crate) fn begin_suppression_for_observed(
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        watch: UndoWatch,
        came_forward: Arc<AtomicBool>,
        restored: Arc<AtomicBool>,
    ) -> SuppressionLease {
        Self::begin_suppression_with_flags(
            target_pid,
            restore_to,
            origin,
            watch,
            Some(SuppressionFlags {
                came_forward,
                restored,
            }),
        )
    }

    fn begin_suppression_with_flags(
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        watch: UndoWatch,
        observed: Option<SuppressionFlags>,
    ) -> SuppressionLease {
        let shared = Self::shared();
        let handle = shared
            .dispatcher
            .add_entry(target_pid, None, restore_to, origin, watch, observed);
        SuppressionLease {
            handle,
            dispatcher: Arc::clone(&shared.dispatcher),
            released: false,
        }
    }

    /// Begin wildcard suppression while allowing one intentional activation.
    ///
    /// This is narrower than disabling suppression altogether: activation of
    /// `allowed_pid` is ignored, but any other pid still restores
    /// `restore_to`.
    pub fn begin_suppression_allowing(
        allowed_pid: i32,
        restore_to: i32,
        origin: &'static str,
    ) -> SuppressionLease {
        let shared = Self::shared();
        let handle = shared.dispatcher.add_entry(
            None,
            Some(allowed_pid),
            restore_to,
            origin,
            UndoWatch::arm(),
            None,
        );
        SuppressionLease {
            handle,
            dispatcher: Arc::clone(&shared.dispatcher),
            released: false,
        }
    }

    /// Run `f` with a suppression entry active. Equivalent to
    /// `begin_suppression(...)` + run `f` + drop the lease — but expressed
    /// as a single async call site.
    pub async fn with_suppression<R, F, Fut>(
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        f: F,
    ) -> R
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = R>,
    {
        let _lease = Self::begin_suppression(target_pid, restore_to, origin);
        f().await
    }
}

/// Begin-suppression convenience that bounces through the singleton.
pub fn begin_suppression(
    target_pid: Option<i32>,
    restore_to: i32,
    origin: &'static str,
) -> SuppressionLease {
    FocusStealPreventer::begin_suppression(target_pid, restore_to, origin)
}

/// Begin wildcard suppression while permitting `allowed_pid` to activate.
pub fn begin_suppression_allowing(
    allowed_pid: i32,
    restore_to: i32,
    origin: &'static str,
) -> SuppressionLease {
    FocusStealPreventer::begin_suppression_allowing(allowed_pid, restore_to, origin)
}

/// RAII lease. `Drop` ends the entry synchronously, so the entry is
/// removed even if a future is cancelled mid-await.
pub struct SuppressionLease {
    handle: SuppressionHandle,
    dispatcher: Arc<Dispatcher>,
    released: bool,
}

impl SuppressionLease {
    /// Native callbacks prune expired entries before deciding to restore.
    /// Shortening an entry never renews it or an earlier undo decision.
    pub(crate) fn limit(&self, deadline: Instant) {
        if let Some(e) = self
            .dispatcher
            .entries
            .lock()
            .unwrap()
            .get_mut(&self.handle.0)
        {
            e.deadline = e.deadline.min(deadline);
        }
    }

    pub(crate) fn expire_after(mut self, grace: Duration) {
        self.limit(Instant::now() + grace);
        self.released = true;
    }

    /// Explicit release. Useful if the caller wants to drop the lease
    /// before its scope ends without taking the `Drop` path.
    pub fn release(mut self) {
        self.dispatcher.remove(self.handle);
        self.released = true;
    }
}

impl Drop for SuppressionLease {
    fn drop(&mut self) {
        if !self.released {
            self.dispatcher.remove(self.handle);
        }
    }
}

// ── Dispatcher ──────────────────────────────────────────────────────────────

/// Holds the suppression entries plus the janitor lifecycle.
///
/// `entries` is a `HashMap<Uuid, Entry>` so add/remove are O(1) by handle.
/// Lookups by `(target_pid, restore_to)` during a notification are O(N) —
/// N is at most a handful of in-flight launches at a time so a linear
/// scan is fine.
pub(crate) struct Dispatcher {
    entries: Mutex<HashMap<Uuid, Entry>>,
    /// `true` while the janitor task should keep running. The janitor
    /// loop watches for transitions to detect when to start/stop.
    janitor_active: tokio::sync::watch::Sender<bool>,
    janitor_started: Mutex<bool>,
}

impl Dispatcher {
    fn new() -> Self {
        let (tx, _rx) = tokio::sync::watch::channel(false);
        Self {
            entries: Mutex::new(HashMap::new()),
            janitor_active: tx,
            janitor_started: Mutex::new(false),
        }
    }

    /// Add an entry, return its handle. Always attempts to start the
    /// janitor task — `kick_janitor()` is idempotent and is the only
    /// reliable path to recover if the very first add happened before
    /// a tokio runtime was ready. Gating the kick on "map was empty"
    /// (as we used to) lost the janitor permanently in that case:
    /// subsequent adds would skip the kick and the janitor never
    /// started, leaving deadline-reaping entirely up to the
    /// `snapshot_matches` reap fallback (only fires on an activation).
    #[cfg(test)]
    fn add(
        self: &Arc<Self>,
        target_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
    ) -> SuppressionHandle {
        self.add_entry(target_pid, None, restore_to, origin, UndoWatch::arm(), None)
    }

    /// Add a wildcard entry that ignores one intentional target activation.
    #[cfg(test)]
    fn add_allowing(
        self: &Arc<Self>,
        allowed_pid: i32,
        restore_to: i32,
        origin: &'static str,
    ) -> SuppressionHandle {
        self.add_entry(
            None,
            Some(allowed_pid),
            restore_to,
            origin,
            UndoWatch::arm(),
            None,
        )
    }

    fn add_entry(
        self: &Arc<Self>,
        target_pid: Option<i32>,
        allowed_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        watch: UndoWatch,
        observed: Option<SuppressionFlags>,
    ) -> SuppressionHandle {
        let id = Uuid::new_v4();
        let entry = Entry {
            target_pid,
            allowed_pid,
            restore_to,
            deadline: Instant::now() + ENTRY_DEADLINE,
            watch,
            observed,
            origin,
        };
        {
            let mut guard = self.entries.lock().unwrap();
            guard.insert(id, entry);
        }
        // Always kick — idempotent if the task is already running.
        self.kick_janitor();
        // Signal the janitor that there's work to do (it will start a
        // fresh tokio interval on the next tick).
        let _ = self.janitor_active.send(true);
        SuppressionHandle(id)
    }

    /// Remove an entry. When the map drains to empty, signals the janitor
    /// to stop until the next add.
    fn remove(&self, handle: SuppressionHandle) {
        let now_empty = {
            let mut guard = self.entries.lock().unwrap();
            guard.remove(&handle.0);
            guard.is_empty()
        };
        if now_empty {
            let _ = self.janitor_active.send(false);
        }
    }

    /// Snapshot matching entries (cloned to a small Vec) — used by the
    /// activation handler to evaluate matches without holding the lock across
    /// the restore call. A matching entry restores only when `may_undo` allows
    /// it for the entry's watch.
    fn snapshot_match_targets(
        &self,
        activated_pid: i32,
        may_undo: impl Fn(&UndoWatch) -> bool,
    ) -> Vec<(i32, Option<SuppressionFlags>)> {
        let mut guard = self.entries.lock().unwrap();
        // Reap expired entries first — keeps the dispatcher honest even
        // if the janitor hasn't ticked yet.
        let now = Instant::now();
        guard.retain(|_, e| e.deadline > now);
        guard
            .values()
            .filter(|e| {
                if e.allowed_pid == Some(activated_pid) {
                    return false;
                }
                let matched = match e.target_pid {
                    Some(p) => p == activated_pid,
                    // Wildcard: match any activation except the restore_to
                    // pid (don't fight ourselves when we re-activate the
                    // prior frontmost).
                    None => activated_pid != e.restore_to,
                };
                if matched {
                    if let Some(flags) = &e.observed {
                        flags.came_forward.store(true, Ordering::SeqCst);
                    }
                }
                matched && may_undo(&e.watch)
            })
            .map(|e| (e.restore_to, e.observed.clone()))
            .collect()
    }

    #[cfg(test)]
    fn snapshot_matches(
        &self,
        activated_pid: i32,
        may_undo: impl Fn(&UndoWatch) -> bool,
    ) -> Vec<i32> {
        self.snapshot_match_targets(activated_pid, may_undo)
            .into_iter()
            .map(|(pid, _)| pid)
            .collect()
    }

    /// Number of entries (for tests).
    fn len(&self) -> usize {
        self.entries.lock().unwrap().len()
    }

    /// Reap entries whose deadline is past. Returns the number reaped.
    fn reap_expired(&self) -> usize {
        let mut guard = self.entries.lock().unwrap();
        let now = Instant::now();
        let before = guard.len();
        guard.retain(|_, e| e.deadline > now);
        let after = guard.len();
        let reaped = before - after;
        if after == 0 && reaped > 0 {
            let _ = self.janitor_active.send(false);
        }
        reaped
    }

    /// Start the janitor task on the current tokio runtime (idempotent).
    ///
    /// Safe to call from `add()` on every entry — returns immediately
    /// when the task is already up. If the spawn cannot proceed (no
    /// tokio runtime available — e.g. the first `add()` raced the
    /// binary's runtime init), the `started` flag is intentionally left
    /// `false` so the next add from a tokio-aware caller retries.
    /// Without that retry path the janitor could go permanently
    /// un-spawned and deadline-reaping would degrade to the
    /// `snapshot_matches` reap fallback (only runs on an activation).
    fn kick_janitor(self: &Arc<Self>) {
        let mut started = self.janitor_started.lock().unwrap();
        if *started {
            return;
        }
        // If there's no tokio runtime available (e.g. the binary is in
        // the middle of an init path that runs before Tokio is up), skip
        // — the next add from a tokio-aware caller will retry. We do NOT
        // set `*started = true` in this branch so the retry actually
        // takes the spawn path.
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        // Mark started ONLY after a successful `tokio::spawn`. The
        // spawn itself is infallible under the current API but we still
        // sequence the flag update after the spawn so any future
        // panic-from-spawn path would leave `started = false` and the
        // next add would retry.
        let weak = Arc::downgrade(self);
        let mut rx = self.janitor_active.subscribe();
        tokio::spawn(async move {
            loop {
                // Block until the dispatcher is non-empty.
                if !*rx.borrow_and_update() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                    continue;
                }
                let mut tick = tokio::time::interval(JANITOR_TICK);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                tick.tick().await; // immediate first tick
                loop {
                    tokio::select! {
                        _ = tick.tick() => {
                            let Some(d) = weak.upgrade() else { return };
                            let _ = d.reap_expired();
                            if d.len() == 0 {
                                // Map drained — break to outer select, wait
                                // for next add.
                                break;
                            }
                        }
                        ch = rx.changed() => {
                            if ch.is_err() { return; }
                            // Active flag may have flipped; loop top will
                            // re-check via `borrow_and_update`.
                            break;
                        }
                    }
                }
            }
        });
        *started = true;
    }
}

// ── Observer registration ────────────────────────────────────────────────────

/// Register the NSWorkspace.didActivateApplicationNotification observer.
///
/// The returned token and the queue are intentionally `mem::forget`-leaked
/// — the singleton is process-lifetime, so we never tear the observer
/// down. Forgetting avoids having to thread `!Send` `Retained<...>`
/// handles through `FocusStealPreventer` (which lives in `Arc<...>` /
/// `OnceLock<...>` and therefore needs to be `Send + Sync`).
fn install_observer(dispatcher: &Arc<Dispatcher>) {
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

    let dispatcher_clone = Arc::clone(dispatcher);
    let block = RcBlock::new(move |note_ptr: NonNull<NSNotification>| {
        // SAFETY: AppKit gives us a borrowed NSNotification for the
        // duration of the block. We don't escape the reference.
        let note = unsafe { note_ptr.as_ref() };
        handle_activation(&dispatcher_clone, note);
    });

    let token = unsafe {
        center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidActivateApplicationNotification),
            None,
            Some(&queue),
            &block,
        )
    };

    // Intentionally leak both — the observer needs to outlive any
    // particular `Arc<FocusStealPreventer>` and the singleton has
    // process lifetime.
    std::mem::forget(token);
    std::mem::forget(queue);
}

/// Match a single activation notification against the dispatcher and,
/// for each matching entry, re-activate the entry's `restore_to` pid.
///
/// Runs on the observer queue's background thread — safe to call
/// blocking system APIs.
fn handle_activation(dispatcher: &Arc<Dispatcher>, note: &objc2_foundation::NSNotification) {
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
    dispatch_matches(
        dispatcher,
        activated_pid,
        |watch| watch.decide() == Decision::Undo,
        restore_focus,
    );
}

fn dispatch_matches(
    dispatcher: &Dispatcher,
    activated_pid: i32,
    may_undo: impl Fn(&UndoWatch) -> bool,
    restore: impl Fn(i32) -> bool,
) {
    for (pid, observed) in dispatcher.snapshot_match_targets(activated_pid, may_undo) {
        let did_restore = restore(pid);
        if let Some(flags) = observed {
            flags.restored.store(did_restore, Ordering::SeqCst);
        }
    }
}

/// Re-activate `pid` if it's still running. Safe to call from any
/// thread — Apple documents `activateWithOptions:` as thread-safe.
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
        FocusStealPreventer::shared();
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

// ── Tests ────────────────────────────────────────────────────────────────────
//
// These tests exercise the pure-Rust dispatcher half — no Cocoa
// observers, no real notifications. They run under `cargo test
// -p platform-macos focus_steal::`.

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Every entry may undo; the epoch rule has its own test.
    const ANY: fn(&UndoWatch) -> bool = |_| true;

    /// An entry armed before a driver activation never restores: the
    /// activation is the driver's own (bring_to_front, foreground delivery).
    #[test]
    fn an_entry_armed_before_a_driver_activation_does_not_restore() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add(Some(42), 7, "test.epoch");
        let armed = crate::focus_arbiter::Epoch::now();
        assert_eq!(d.snapshot_matches(42, |w| w.epoch() == armed), vec![7]);
        assert!(d
            .snapshot_matches(42, |w| w.epoch() == armed.next())
            .is_empty());
    }

    /// An activation record sees only its own pid's activation, keeps it
    /// after the pid loses the front again, and stops recording when dropped.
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

    /// Dispatcher::add returns a handle, the entry is reachable by
    /// match, and remove() drops it.
    #[test]
    fn dispatcher_add_match_remove() {
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(42), 7, "test.add");
        assert_eq!(d.len(), 1);
        let matches = d.snapshot_matches(42, ANY);
        assert_eq!(matches, vec![7]);
        // Non-matching pid: no restore candidates.
        assert!(d.snapshot_matches(99, ANY).is_empty());
        d.remove(h);
        assert_eq!(d.len(), 0);
    }

    /// Wildcard entries (`target_pid = None`) match every activation
    /// except the entry's own restore_to pid.
    #[test]
    fn wildcard_matches_all_but_restore_to() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add(None, 7, "test.wild");
        // pid 99 != restore_to 7 → should match.
        assert_eq!(d.snapshot_matches(99, ANY), vec![7]);
        // pid 7 == restore_to → must NOT match (don't fight ourselves).
        assert!(d.snapshot_matches(7, ANY).is_empty());
    }

    /// A background pixel click intentionally makes its target AppKit-active
    /// without raising it. The wildcard guard must allow that one pid while
    /// continuing to suppress unrelated cross-app activations.
    #[test]
    fn wildcard_can_allow_intentional_target_activation() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add_allowing(42, 7, "test.allow");

        assert!(
            d.snapshot_matches(42, ANY).is_empty(),
            "intentional target activation must not be restored before the click"
        );
        assert_eq!(
            d.snapshot_matches(99, ANY),
            vec![7],
            "unrelated activations must remain suppressed"
        );
        assert!(
            d.snapshot_matches(7, ANY).is_empty(),
            "restoring the original foreground must never recurse"
        );
    }

    /// Lease Drop is the standard remove path.
    #[test]
    fn lease_drop_removes_entry() {
        // Use a private dispatcher to avoid singleton coupling.
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(1), 2, "test.lease");
        let lease = SuppressionLease {
            handle: h,
            dispatcher: Arc::clone(&d),
            released: false,
        };
        assert_eq!(d.len(), 1);
        drop(lease);
        assert_eq!(d.len(), 0);
    }

    /// Explicit release() short-circuits the Drop path.
    #[test]
    fn lease_release_removes_entry() {
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(1), 2, "test.lease");
        let lease = SuppressionLease {
            handle: h,
            dispatcher: Arc::clone(&d),
            released: false,
        };
        lease.release();
        assert_eq!(d.len(), 0);
    }

    /// Force a leaked entry whose deadline is already past, then call
    /// reap_expired and snapshot_matches — both must purge it.
    #[test]
    fn deadline_reaps_leaked_entry() {
        let d = Arc::new(Dispatcher::new());
        // Insert a handle manually with a past deadline.
        let id = Uuid::new_v4();
        {
            let mut guard = d.entries.lock().unwrap();
            guard.insert(
                id,
                Entry {
                    target_pid: Some(42),
                    allowed_pid: None,
                    restore_to: 7,
                    deadline: Instant::now() - Duration::from_secs(1),
                    watch: UndoWatch::arm(),
                    observed: None,
                    origin: "test.leak",
                },
            );
        }
        assert_eq!(d.len(), 1);
        // snapshot_matches reaps expired entries before matching.
        let matches = d.snapshot_matches(42, ANY);
        assert!(matches.is_empty(), "expired entry should not fire");
        assert_eq!(d.len(), 0, "snapshot_matches should purge expired");
    }

    /// Verifies the CodeRabbit #2 fix: `add()` always calls
    /// `kick_janitor()`, regardless of whether the map was empty.
    ///
    /// Scenario: first `add()` happens outside a tokio runtime —
    /// `kick_janitor()` short-circuits via `Handle::try_current()` and
    /// leaves `started = false`. A second `add()` from a tokio-aware
    /// caller (the more common case in practice) must retry the spawn.
    /// The old code skipped the kick because the map was non-empty,
    /// stranding the janitor forever.
    #[test]
    fn add_always_kicks_janitor_after_initial_runtime_miss() {
        let d = Arc::new(Dispatcher::new());
        // Outside any tokio runtime — kick_janitor's `try_current` guard
        // returns Err, the function returns without setting started.
        let h1 = d.add(Some(1), 2, "test.no_runtime");
        assert_eq!(d.len(), 1);
        assert!(
            !*d.janitor_started.lock().unwrap(),
            "kick without a runtime must leave started=false so the next \
             add retries"
        );

        // Now spin up a tokio runtime and add a second entry. The fix
        // is that this *second* add still calls kick_janitor (the old
        // code skipped because the map was already non-empty). Verify
        // by asserting started flips to true.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime");
        let d_in = Arc::clone(&d);
        rt.block_on(async move {
            let _h2 = d_in.add(Some(3), 4, "test.with_runtime");
            assert_eq!(d_in.len(), 2);
            assert!(
                *d_in.janitor_started.lock().unwrap(),
                "second add from inside the runtime must retry the spawn \
                 (regression guard for CodeRabbit #2)"
            );
        });

        // Clean up so the dispatcher doesn't outlive the runtime with
        // a still-armed entry — not strictly needed (Dispatcher is
        // `Send + Sync` and the spawned task holds only a Weak ref),
        // but keeps the test self-contained.
        d.remove(h1);
    }

    /// Snapshot ordering doesn't matter, but the restore pid set
    /// must contain every match. Multiple concurrent suppressions
    /// targeting the same pid should both fire.
    #[test]
    fn multiple_entries_match_independently() {
        let d = Arc::new(Dispatcher::new());
        let _a = d.add(Some(42), 1, "test.m1");
        let _b = d.add(Some(42), 2, "test.m2");
        let matches = d.snapshot_matches(42, ANY);
        assert_eq!(matches.len(), 2);
        // Set equality — order is HashMap-dependent.
        assert!(matches.contains(&1));
        assert!(matches.contains(&2));
    }

    #[test]
    fn observed_suppression_tracks_match_and_restore_outcome() {
        let d = Arc::new(Dispatcher::new());
        let came_forward = Arc::new(AtomicBool::new(false));
        let restored = Arc::new(AtomicBool::new(false));
        let _h = d.add_entry(
            Some(42),
            None,
            7,
            "test.obs",
            UndoWatch::arm(),
            Some(SuppressionFlags {
                came_forward: Arc::clone(&came_forward),
                restored: Arc::clone(&restored),
            }),
        );
        // Unrelated pid leaves both flags false.
        dispatch_matches(&d, 99, ANY, |_| true);
        assert!(!came_forward.load(Ordering::SeqCst));
        assert!(!restored.load(Ordering::SeqCst));

        // Target matched but watch disallowed undo: came_forward is recorded,
        // restored stays false, and restore callback does not run.
        let restore_calls = std::sync::atomic::AtomicUsize::new(0);
        dispatch_matches(
            &d,
            42,
            |_| false,
            |_| {
                restore_calls.fetch_add(1, Ordering::SeqCst);
                true
            },
        );
        assert!(came_forward.load(Ordering::SeqCst));
        assert!(!restored.load(Ordering::SeqCst));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 0);

        // Target matched and restore failed: restored stays false.
        dispatch_matches(&d, 42, ANY, |pid| {
            assert_eq!(pid, 7);
            false
        });
        assert!(!restored.load(Ordering::SeqCst));

        // Target matched and restore succeeded: restored flips true.
        dispatch_matches(&d, 42, ANY, |pid| {
            assert_eq!(pid, 7);
            true
        });
        assert!(restored.load(Ordering::SeqCst));
    }
}
