// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Request-local input policy. The foreground route needs only cancellation
//! and the ordinary input lane. Background work owns its native guards until
//! it drains, even if the caller disappears.

pub mod foreground;
mod loan;
mod machine;
mod undo;
use crate::tool::DesktopLease;
pub(crate) use loan::acquired;
use loan::Owner;
pub use loan::{
    request, FocusCleanupError, Mode, OnDialog, PendingRelease, Release, Worker,
    MAX_BORROW_DURATION, MAX_IDLE_GAP, VALIDATE_LIMIT,
};
pub use machine::{
    desktop, Bounds, DesktopSnapshot, DesktopState, Event, OpenWindowsForPid, Ready, Repaint,
    Window,
};
use std::future::Future;
use std::sync::{Arc, OnceLock};
pub use undo::{UndoWatch, Undone};

/// The host selects the desktop policy once for a request. A per-action
/// foreground fallback on an isolated desktop still borrows and restores
/// focus. An explicitly background action always retains isolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesktopMode {
    Foreground,
    #[default]
    Background,
}

impl DesktopMode {
    /// Read the task-local policy without cloning the caller's desktop lease.
    pub fn current() -> Self {
        CURRENT.try_with(|d| d.mode).unwrap_or_default()
    }

    pub fn foreground() -> bool {
        Self::current() == Self::Foreground
    }

    /// Read prior focus only when the host promises to restore it.
    pub fn prior<T>(read: impl FnOnce() -> Option<T>) -> Option<T> {
        if Self::foreground() {
            None
        } else {
            read()
        }
    }

    /// Host entry point. Nested SDK calls and native workers inherit this
    /// choice. A wire argument cannot turn off isolation for a request.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        let mut dispatch = Dispatch::current();
        dispatch.mode = self;
        dispatch.scope(future)
    }
}

tokio::task_local! {
    static CURRENT: Dispatch;
}

/// The SDK executor and native blocking workers carry this in memory. The
/// outer request alone owns cancellation. Cloning the watch cannot extend it.
#[derive(Clone, Default)]
pub struct Dispatch {
    pub(crate) mode: DesktopMode,
    cursor_requested: bool,
    owner: Option<Arc<Owner>>,
    /// See [`stoppable`].
    aborts_seen: Option<u64>,
    /// Who human preemption counts every call in this scope as.
    preemption_caller: Option<Arc<str>>,
    call: Option<DesktopLease>,
    target: Window,
    pub(crate) step: Option<crate::pacing::StepPacing>,
    pub(crate) observer: bool,
    pub(crate) step_result: Option<Arc<OnceLock<cua_driver_contract::ActionResult>>>,
    pub(crate) previous_open: Option<Window>,
    pub(crate) report_end: Option<Arc<crate::window_observation::ReportEnd>>,
    pub(crate) wait: crate::post_action_wait::PostActionWait,
    /// See [`outside_stop`].
    outside_stop: bool,
}

impl Dispatch {
    pub fn current() -> Self {
        let mut context = CURRENT.try_with(Clone::clone).unwrap_or_default();
        if let Some(lease) = DesktopLease::current() {
            context.call = Some(lease);
        }
        context
    }

    /// Reuse the calling action's lane. Native operations outside the
    /// registry can also take an idle lane without queuing behind a worker.
    pub fn try_lease(&self) -> Option<DesktopLease> {
        self.call.clone().or_else(DesktopLease::try_claim)
    }

    /// Count every call in this scope as one caller for human preemption,
    /// whichever sessions it names: what one is told, all are told.
    pub fn with_preemption_caller(mut self, caller: Arc<str>) -> Self {
        self.preemption_caller = Some(caller);
        self
    }

    pub(crate) fn preemption_caller(&self) -> Option<&str> {
        self.preemption_caller.as_deref()
    }

    pub(crate) fn for_tool(mut self, name: &str, args: &serde_json::Value) -> Self {
        if args["delivery_mode"] == "background" {
            self.mode = DesktopMode::Background;
        }
        if self.mode == DesktopMode::Foreground {
            self.cursor_requested = matches!(name, "set_agent_cursor" | "get_agent_cursor_state")
                || crate::agent_cursor::explicit_cursor(args);
        }
        self
    }

    pub fn draw_cursor() -> bool {
        CURRENT.try_with(Self::cursor_enabled).unwrap_or(true)
    }

    pub(crate) fn cursor_enabled(&self) -> bool {
        self.mode == DesktopMode::Background || self.cursor_requested
    }

    pub(crate) fn start_action(&self, target: Window) {
        if self.mode == DesktopMode::Background {
            desktop().enter();
            desktop().watch(target);
        } else if let Some(desktop) = machine::isolated() {
            desktop.end_era(true);
        }
    }

    /// A foreground read neither starts the native feed nor takes the input lane.
    pub(crate) fn start_view(&self, target: Window) {
        if self.mode == DesktopMode::Background {
            desktop().observe_target(target);
        }
    }

    pub(crate) fn for_target(mut self, target: Window) -> Self {
        self.target = target;
        self
    }

    /// One event from the immediately preceding action by this caller.
    /// Adapters may enrich a matching open from their authorized window
    /// list, separately from evidence for the current action.
    pub fn previous_open(&self) -> Option<Window> {
        self.previous_open
    }

    pub fn target(&self) -> Window {
        self.target
    }

    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        CURRENT.sync_scope(self.clone(), work)
    }
}

/// Like spawn_blocking, retaining request identity and lane ownership.
pub fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let context = Dispatch::current();
    tokio::task::spawn_blocking(move || context.run(work))
}

/// [`Dispatch::check_abort`] for this thread's request, immediately before
/// something is sent that needs no focus loan: an accessibility write, a menu
/// action, an activation, a script or an app launch.
pub fn check_abort() -> anyhow::Result<()> {
    if !crate::preemption::ever_armed() {
        return Ok(());
    }
    CURRENT
        .try_with(Dispatch::check_abort)
        .unwrap_or_else(|_| crate::preemption::admit_send_since(None))
}

/// Run `future` as one piece of work that a double Escape stops for good, also
/// where it never holds an [`Owner`] of its own. Everything nested in it counts
/// as part of it.
pub async fn stoppable<F: Future>(future: F) -> F::Output {
    if crate::preemption::armed().is_none() {
        return future.await;
    }
    let mut context = Dispatch::current();
    if context.began_at().is_none() {
        context.aborts_seen = Some(crate::preemption::aborts_seen());
    }
    context.scope(future).await
}

/// Run `work` although the person stopped the agent: closing what the driver
/// opened, giving focus back, or passing on input a person sends. Keep it
/// around that alone. The checks on the request's focus loan still apply.
pub fn outside_stop<T>(work: impl FnOnce() -> T) -> T {
    if crate::preemption::armed().is_none() {
        return work();
    }
    let mut context = Dispatch::current();
    context.outside_stop = true;
    context.run(work)
}

pub(crate) fn is_outside_stop() -> bool {
    CURRENT.try_with(|d| d.outside_stop).unwrap_or(false)
}
