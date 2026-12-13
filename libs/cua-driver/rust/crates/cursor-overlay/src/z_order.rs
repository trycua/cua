// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform contract for keeping the agent-cursor overlay at z+1 of
//! the application under test.
//!
//! Each platform crate owns a concrete [`ZOrderEnforcer`] that holds the
//! overlay's native window handle and is driven by the platform's existing
//! tick cadence (Win32 `WM_TIMER`, macOS render frame, X11 render thread).
//! `reassert` is the single named seam where a future OS-event-driven
//! observer (`SetWinEventHook(EVENT_OBJECT_REORDER)`, AppKit
//! `NSWindowDidChangeOcclusionState`, X11 `SubstructureNotifyMask`) can
//! replace the polling implementation without touching the render loops.
//!
//! ## Contract
//!
//! - `target = Some(wid)` — the overlay must sit **one stacking position
//!   above** the native window identified by `wid` (HWND root on Windows,
//!   `CGWindowID` on macOS, X11 XID on Linux). If a third window is
//!   currently above the target, the overlay must appear **below** it so
//!   the user's foreground keeps rendering on top of the synthetic cursor.
//!   A popup the target's own app opened above it (context menu, dropdown)
//!   is part of the application under test, not a third window: the overlay
//!   sits one position above that popup instead. Windows matches the band
//!   of the selected window, including a topmost target. For unowned menus,
//!   Windows requires a topmost popup on the target UI thread that touches
//!   or overlaps the target. Other platforms still pin to the target itself.
//!
//! - `target = None` — the overlay must reliably sit at the top of the
//!   **non-topmost** band. It must never remain persistently promoted into the
//!   OS "always-on-top" band. A platform may use a non-activating transient
//!   transition through that band when required to defeat a foreground lock,
//!   provided the operation ends in the ordinary band.
//!
//! - `wid` no longer maps to a live on-screen window (the action closed or
//!   hid it): keep the overlay's current stacking for this tick, because the
//!   `None` behaviour would lift the cursor above the user's foreground
//!   windows. Do not error; the next tick may have a new target.
//!   Platform limitation: only macOS does this today. Windows and X11 still
//!   fall back to the `None` behaviour for a destroyed target, so on those
//!   platforms a closed target raises the overlay to the top of the normal
//!   band on each reassertion until an action names a new target. They treat
//!   a hidden but still existing target as live and keep pinning above it.
//!
//! - Implementations must be cheap and idempotent. `reassert` is called
//!   on every render tick; doing redundant work is acceptable, but
//!   side effects (focus changes, activations, animations) are not.

/// Keeps the overlay window at z+1 of `target`.
///
/// See the [module-level docs](self) for the full behavioural contract.
///
/// The trait is deliberately not `Send + 'static` — each platform's
/// enforcer is owned by exactly one thread (the overlay render thread)
/// and can borrow platform handles (e.g. the X11 `Connection`) that
/// aren't easily made `'static`. Cross-thread setup is handled by each
/// platform's own static / `OnceLock`.
pub trait ZOrderEnforcer {
    /// Re-pin the overlay so it sits just above `target` (or at the top
    /// of the non-topmost band when `target` is `None`).
    ///
    /// Called from the platform render thread on every tick.
    fn reassert(&self, target: Option<u64>);
}
