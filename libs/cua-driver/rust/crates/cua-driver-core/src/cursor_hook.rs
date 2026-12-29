// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cursor hook — a per-process callback fired whenever the agent cursor moves
//! or a press happens, so an embedder (for example a remote-desktop host) can
//! observe where every cursor is without polling or driving the overlay itself.
//!
//! Mirrors the `session` hook idiom: a single registered closure,
//! fired from the platform cursor-state write path. Coordinates are SCREEN
//! points (the space the overlay works in); the embedder maps them to whatever
//! window/target space it needs. No-op until an embedder registers a hook, so
//! there is zero cost in the common (daemon / CLI) case.

use std::sync::OnceLock;

/// One cursor update: the cursor identified by `cursor_id` is at screen point
/// (`x`, `y`), optionally in a pressed state (a click/drag press). Emitted on
/// every commanded move and on press edges.
///
/// Events come from every driver session, including a human-origin one (a
/// trusted host relaying a viewer's input, see
/// [`crate::agent_cursor::InputOrigin`]). An embedder that publishes agent
/// cursors must skip those: check
/// [`crate::agent_cursor::input_origin`]`(&event.cursor_id)`.
#[derive(Debug, Clone)]
pub struct CursorHookEvent {
    pub cursor_id: String,
    pub x: f64,
    pub y: f64,
    pub pressed: bool,
}

type CursorHookFnBox = Box<dyn Fn(CursorHookEvent) + Send + Sync>;
static CURSOR_HOOK_FN: OnceLock<CursorHookFnBox> = OnceLock::new();

/// Register the process-wide cursor observer. Call once at startup.
///
/// Returns `true` if this call installed the observer, `false` if one was
/// already registered — in which case `f` is dropped and the existing observer
/// keeps receiving events.
///
/// Check the result. Registration is one-shot and there is no deregistration,
/// so a second caller silently gets nothing: a host that assumed it had the
/// cursor stream would render no pointers and have no way to find out why. If
/// this returns `false`, something else in the process owns the stream. Two
/// consumers in one process need a fan-out observer registered once, not two
/// calls here.
pub fn set_cursor_hook_fn(f: impl Fn(CursorHookEvent) + Send + Sync + 'static) -> bool {
    CURSOR_HOOK_FN.set(Box::new(f)).is_ok()
}

/// True when an observer is registered (lets hot paths skip building an event).
pub fn cursor_hook_enabled() -> bool {
    CURSOR_HOOK_FN.get().is_some()
}

/// Fire a cursor update. No-op when nothing is registered.
pub fn push_cursor_event(event: CursorHookEvent) {
    if let Some(f) = CURSOR_HOOK_FN.get() {
        f(event);
    }
}
