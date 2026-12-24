// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! FocusGuard — Rust port of Swift's `FocusGuard.withFocusSuppressed`
//! (`libs/cua-driver/Sources/CuaDriverCore/Focus/FocusGuard.swift`).
//!
//! ## What this does
//!
//! Wraps an individual AX-action call (the inside of a click / type /
//! set_value / drag dispatch) with a **targeted** focus-steal suppression
//! lease. Catches the case where dispatching an AX attribute write
//! triggers a reflexive self-activation in the target app — Safari /
//! WebKit will sometimes pull itself to the front when an
//! `AXSelectedText` write hits a focused input, even when the AX call
//! itself doesn't go through `NSApp.activate(…)`.
//!
//! ## Layering relative to Swift
//!
//! Swift's `FocusGuard.withFocusSuppressed` does three things:
//!
//! 1. **Enablement** — set `AXManualAccessibility` /
//!    `AXEnhancedUserInterface` on the app root so Chromium/Electron
//!    targets respond to attribute-level dispatch.
//! 2. **Synthetic focus** — write `AXFocused` / `AXMain` on the
//!    enclosing window + element before the action, restore after.
//!    Makes AppKit behave as if the action came from a focused
//!    process, preventing reflex activations.
//! 3. **Reactive** — arm `SystemFocusStealPreventer` with a targeted
//!    entry. If the target self-activates anyway, re-activates the
//!    prior frontmost.
//!
//! This Rust port only ships **layer 3** (the reactive suppressor).
//! Layers 1+2 require AX assertion + AX attribute write/restore machinery
//! that isn't yet ported — and empirically the layer-3 reactive guard
//! catches the majority of side-effects when combined with
//! `WindowChangeDetector`'s wildcard lease at the snapshot→detect
//! boundary. This gap is a known, intentional limitation.
//!
//! ## Why this is a separate module
//!
//! `focus_steal::with_suppression` already exists as a thin closure
//! API around the dispatcher. `focus_guard::with_focus_suppressed`
//! wraps it with:
//!
//! 1. A "is target already frontmost?" check so we don't arm a useless
//!    self→self suppressor (matches Swift's `isTargetFrontmost` guard).
//! 2. A 50 ms grace period for delayed activations. The suppressor
//!    expires on the desktop clock without holding up the result.
//! 3. A static `origin` label for tracing — call sites pass a short
//!    string like `"click.AXPress"` so leaked leases / late-firing
//!    observers can be traced back to the caller.

use std::time::Duration;

use crate::apps;
use crate::focus_steal;

/// Protection stays on the same blocking worker as a synchronous action.
/// Dropping an unfinished guard releases both leases immediately.
#[derive(Default)]
pub(crate) struct FocusGuard {
    lease: Option<focus_steal::SuppressionLease>,
    key_focus: Option<crate::key_focus_guard::Lease>,
}

impl FocusGuard {
    fn arm(target: i32, prior: Option<i32>, origin: &'static str) -> Self {
        Self {
            lease: prior.map(|pid| focus_steal::begin_suppression(Some(target), pid, origin)),
            key_focus: None,
        }
    }

    pub(crate) fn protect(target: i32, prior: Option<i32>, origin: &'static str) -> Self {
        if prior == Some(target) {
            return Self::default();
        }
        let mut guard = Self::arm(target, prior, origin);
        guard.key_focus = crate::key_focus_guard::protect(target);
        guard
    }

    pub(crate) fn finish(self) {
        if let Some(lease) = self.lease {
            lease.expire_after(Duration::from_millis(50));
        }
    }
}

/// Wrap an async closure `f` with a targeted focus-steal suppressor.
///
/// - `target_pid` — the pid the action is dispatched to. `Some(pid)` is
///   the standard case; `None` skips the targeted entry entirely
///   (caller relies on the surrounding `WindowChangeDetector` wildcard
///   lease).
/// - `prior_frontmost` — the pid to restore focus to if the target
///   activates. Typically captured from `apps::frontmost_pid()` before
///   the snapshot.
/// - `origin` — short static label for tracing, e.g. `"click.AXPress"`.
/// - `f` — the action to run with suppression armed.
///
/// Returns whatever `f` returns. The observer expires 50ms after `f`
/// resolves so any in-flight reflex activation is observed before
/// suppression ends.
///
/// If `target_pid` is already the frontmost app (no point fighting
/// ourselves) or `prior_frontmost` is `None` (no app to restore to),
/// the function still runs `f` — just without the lease. This keeps
/// the call sites simple (no per-tool `if frontmost == target` ladders).
pub async fn with_focus_suppressed<F, Fut, R>(
    target_pid: Option<i32>,
    prior_frontmost: Option<i32>,
    origin: &'static str,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    let guard = match target_pid {
        Some(tp) if prior_frontmost != Some(tp) => {
            let mut guard = FocusGuard::arm(tp, prior_frontmost, origin);
            guard.key_focus =
                tokio::task::spawn_blocking(move || crate::key_focus_guard::protect(tp))
                    .await
                    .ok()
                    .flatten();
            guard
        }
        _ => FocusGuard::default(),
    };
    let result = f().await;
    guard.finish();
    result
}

/// Convenience wrapper that captures the current frontmost via
/// `apps::frontmost_pid()` at call time. Use when the caller doesn't
/// already have a `prior_frontmost` from a surrounding snapshot —
/// e.g. tools that only opt into the layer-3 guard without the
/// snapshot/detect cycle.
///
/// Most action tools should prefer `with_focus_suppressed` with an
/// explicit `prior_frontmost` captured *before* the snapshot, so the
/// wildcard lease + targeted lease both restore to the same pid.
pub async fn with_focus_suppressed_now<F, Fut, R>(
    target_pid: Option<i32>,
    origin: &'static str,
    f: F,
) -> R
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = R>,
{
    let prior = apps::frontmost_pid();
    with_focus_suppressed(target_pid, prior, origin, f).await
}
