// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Request-local input policy. The foreground route needs only cancellation
//! and the ordinary input lane. Background work owns its native guards until
//! it drains, even if the caller disappears.

pub mod foreground;
mod loan;
mod machine;
mod undo;
use crate::lanes::{DesktopLease, WindowLease};
pub(crate) use loan::acquired;
use loan::Owner;
pub use loan::{
    request, FocusCleanupError, Mode, OnDialog, PendingRelease, Release, Worker,
    MAX_BORROW_DURATION, MAX_IDLE_GAP,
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
type DisplayFrameSlot = Arc<std::sync::Mutex<Option<(std::path::PathBuf, std::path::PathBuf)>>>;

#[derive(Clone, Default)]
pub struct Dispatch {
    pub(crate) mode: DesktopMode,
    cursor_requested: bool,
    owner: Option<Arc<Owner>>,
    call: Option<DesktopLease>,
    // Held for its drop only.
    _window: Option<WindowLease>,
    target: Window,
    pub(crate) step: Option<crate::pacing::StepPacing>,
    pub(crate) observer: bool,
    pub(crate) step_result: Option<Arc<OnceLock<cua_driver_contract::ActionResult>>>,
    pub(crate) previous_open: Option<Window>,
    pub(crate) window_report: Option<Arc<crate::window_observation::WindowReport>>,
    pub(crate) wait: crate::post_action_wait::PostActionWait,
    display_frame: Option<DisplayFrameSlot>,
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

    pub(crate) fn for_session_tool(
        mut self,
        name: &str,
        delivery: Option<crate::action_record::RequestedDelivery>,
        key: &str,
    ) -> Self {
        if delivery == Some(crate::action_record::RequestedDelivery::Background) {
            self.mode = DesktopMode::Background;
        }
        if self.mode == DesktopMode::Foreground {
            self.cursor_requested = matches!(name, "set_agent_cursor" | "get_agent_cursor_state")
                || crate::agent_cursor::explicit_for(key);
        }
        self
    }
    /// Workers of this action keep its window until they stop.
    pub(crate) fn holding(mut self, window: Option<WindowLease>) -> Self {
        self._window = window;
        self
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

    /// Attach a single-use `(socket_dir, frame_path)` display-frame handoff to
    /// the current request scope so a blocking window capture worker spawned
    /// via [`spawn_blocking`] can consume it at most once.
    pub fn with_display_frame<F: Future>(
        root: std::path::PathBuf,
        path: std::path::PathBuf,
        future: F,
    ) -> impl Future<Output = F::Output> {
        let mut context = Self::current();
        context.display_frame = Some(Arc::new(std::sync::Mutex::new(Some((root, path)))));
        context.scope(future)
    }

    /// Take the single-use `(socket_dir, frame_path)` attached to the current
    /// request scope, returning `None` if absent or already consumed.
    pub fn take_display_frame() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        CURRENT
            .try_with(|d| d.display_frame.clone())
            .ok()
            .flatten()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take())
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

#[cfg(test)]
mod display_frame_tests {
    use super::{spawn_blocking, Dispatch};
    use std::path::PathBuf;

    #[tokio::test]
    async fn display_frame_propagates_to_spawn_blocking_and_is_single_use() {
        assert_eq!(Dispatch::take_display_frame(), None);
        let root = PathBuf::from("/var/tmp/sockdir");
        let path = PathBuf::from("/var/tmp/sockdir/stage/frame.png");
        let (first, second) = Dispatch::with_display_frame(root.clone(), path.clone(), async {
            let first = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
            let second = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
            (first, second)
        })
        .await;
        assert_eq!(first, Some((root, path)));
        assert_eq!(second, None);
        assert_eq!(Dispatch::take_display_frame(), None);
    }
}
