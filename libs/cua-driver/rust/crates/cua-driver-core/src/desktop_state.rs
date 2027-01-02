// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Request-local input policy. The foreground route needs only cancellation
//! and the ordinary input lane. Background work owns its native guards until
//! it drains, even if the caller disappears.

pub mod foreground;
mod loan;
mod machine;
mod undo;
use crate::image_utils::{EncodedScreenshot, RgbaFrame};
use crate::lanes::{DesktopLease, WindowLease};
pub(crate) use loan::acquired;
use loan::Owner;
pub use loan::{
    request, DragHold, FocusCleanupError, Mode, OnDialog, PendingRelease, Release, Worker,
    MAX_BORROW_DURATION, MAX_IDLE_GAP,
};
pub use machine::{
    desktop, Bounds, DesktopSnapshot, DesktopState, Event, OpenWindowsForPid, Ready, Repaint,
    Window,
};
use std::future::Future;
use std::sync::{
    mpsc::{sync_channel, SyncSender},
    Arc, OnceLock,
};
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
type DisplayFrameSlot = Arc<std::sync::Mutex<Option<DisplayFrameHandoff>>>;
type WindowFrameSlot = Arc<std::sync::Mutex<Option<WindowFrameHandoff>>>;

/// A caller-staged display frame for one `get_window_state` request.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayFrameHandoff {
    /// The socket directory the frame must sit beneath.
    pub root: std::path::PathBuf,
    /// The staged frame file.
    pub path: std::path::PathBuf,
    /// Validated metadata captured with the frame, if the caller sent any.
    pub info: Option<crate::display_frame_info::DisplayFrameInfo>,
}

/// A caller-staged single-window frame for one `get_window_state` request.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFrameHandoff {
    /// The socket directory the frame must sit beneath.
    pub root: std::path::PathBuf,
    /// The staged frame file.
    pub path: std::path::PathBuf,
    /// Validated metadata captured with the frame, if the caller sent any.
    pub info: Option<crate::window_frame_info::WindowFrameInfo>,
}

/// One receiver per call. A late native worker cannot reach another call's
/// receiver, and never waits for a cancelled reader.
#[derive(Clone)]
pub(crate) enum FrameSink {
    Window(SyncSender<Arc<RgbaFrame>>),
    Desktop(SyncSender<Arc<RgbaFrame>>),
    Binary(SyncSender<EncodedScreenshot>),
}

/// A retained preview must pass the original reader's publication checks
/// again before a later poll or replay can expose its pixels.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct CaptureCheck(Option<Arc<dyn Fn() -> bool + Send + Sync>>);

impl CaptureCheck {
    pub async fn allows_replay(&self) -> bool {
        let Some(check) = self.0.clone() else {
            return true;
        };
        spawn_blocking(move || check()).await.unwrap_or(false)
    }
}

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
    pub(crate) shared_foreground: Option<Window>,
    pub(crate) observer: bool,
    pub(crate) step_result: Option<Arc<OnceLock<cua_driver_contract::ActionResult>>>,
    pub(crate) previous_open: Option<Window>,
    pub(crate) window_report: Option<Arc<crate::window_observation::WindowReport>>,
    pub(crate) wait: crate::post_action_wait::PostActionWait,
    display_frame: Option<DisplayFrameSlot>,
    window_frame: Option<WindowFrameSlot>,
    frame_sink: Option<FrameSink>,
    replay: Option<Arc<OnceLock<CaptureCheck>>>,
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

    /// An adjacent step borrows this same window. The request's worker owns
    /// the activation and handback, even across blocking-thread hops.
    pub fn shares_foreground(&self, window: Window) -> bool {
        self.mode == DesktopMode::Background && self.shared_foreground == Some(window)
    }

    async fn with_frame_sink<T, F: Future>(
        sink: fn(SyncSender<T>) -> FrameSink,
        read: F,
    ) -> (F::Output, Option<T>) {
        let mut context = Self::current();
        let (tx, rx) = sync_channel(1);
        context.frame_sink = Some(sink(tx));
        let result = context.scope(read).await;
        (result, rx.try_recv().ok())
    }

    /// Request a recheck for a preview retained beyond the native read.
    #[doc(hidden)]
    pub async fn with_capture_check<F: Future>(read: F) -> (F::Output, CaptureCheck) {
        let mut context = Self::current();
        let slot = Arc::new(OnceLock::new());
        context.replay = Some(slot.clone());
        let result = context.scope(read).await;
        (result, slot.get().cloned().unwrap_or_default())
    }

    pub(crate) fn on_replay<F>(make_check: impl FnOnce() -> F)
    where
        F: Fn() -> bool + Send + Sync + 'static,
    {
        let _ = CURRENT.try_with(|d| {
            if let Some(slot) = &d.replay {
                slot.get_or_init(|| CaptureCheck(Some(Arc::new(make_check()))));
            }
        });
    }

    /// Embedded live reads need native pixels for the actor and its film.
    #[doc(hidden)]
    pub async fn with_window_frame<F: Future>(read: F) -> (F::Output, Option<Arc<RgbaFrame>>) {
        Self::with_frame_sink(FrameSink::Window, read).await
    }

    /// The live adapter rejects screen crops in background mode. Ordinary
    /// screenshot callers can still accept a frame marked as composited.
    #[doc(hidden)]
    pub fn background_window_frame() -> bool {
        !DesktopMode::foreground() && matches!(Self::frame_sink(), Some(FrameSink::Window(_)))
    }

    /// The display-only equivalent for a live desktop consumer. A window
    /// frame can never satisfy a desktop request, or the other way around.
    #[doc(hidden)]
    pub async fn with_desktop_frame<F: Future>(read: F) -> (F::Output, Option<Arc<RgbaFrame>>) {
        Self::with_frame_sink(FrameSink::Desktop, read).await
    }

    /// A local registry transport can attach the final encoded bytes to the
    /// existing image block without relaying them through a base64 string.
    #[doc(hidden)]
    pub async fn with_binary_screenshot<F: Future>(
        read: F,
    ) -> (F::Output, Option<EncodedScreenshot>) {
        Self::with_frame_sink(FrameSink::Binary, read).await
    }

    pub(crate) fn frame_sink() -> Option<FrameSink> {
        CURRENT.try_with(|d| d.frame_sink.clone()).ok().flatten()
    }

    /// Attach a single-use display-frame handoff to the current request scope
    /// so a blocking window capture worker spawned via [`spawn_blocking`] can
    /// consume it at most once.
    pub fn with_display_frame<F: Future>(
        handoff: DisplayFrameHandoff,
        future: F,
    ) -> impl Future<Output = F::Output> {
        let mut context = Self::current();
        context.display_frame = Some(Arc::new(std::sync::Mutex::new(Some(handoff))));
        context.scope(future)
    }

    /// Take the single-use display-frame handoff attached to the current
    /// request scope, returning `None` if absent or already consumed.
    pub fn take_display_frame() -> Option<DisplayFrameHandoff> {
        CURRENT
            .try_with(|d| d.display_frame.clone())
            .ok()
            .flatten()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).take())
    }

    /// Attach a single-use window-frame handoff to the current request scope
    /// so a blocking window capture worker spawned via [`spawn_blocking`] can
    /// consume it at most once.
    pub fn with_window_frame_handoff<F: Future>(
        handoff: WindowFrameHandoff,
        future: F,
    ) -> impl Future<Output = F::Output> {
        let mut context = Self::current();
        context.window_frame = Some(Arc::new(std::sync::Mutex::new(Some(handoff))));
        context.scope(future)
    }

    /// Take the single-use window-frame handoff attached to the current
    /// request scope, returning `None` if absent or already consumed.
    pub fn take_window_frame() -> Option<WindowFrameHandoff> {
        CURRENT
            .try_with(|d| d.window_frame.clone())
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
mod frame_tests {
    use super::{spawn_blocking, Dispatch, DisplayFrameHandoff, WindowFrameHandoff};
    use std::path::PathBuf;

    #[tokio::test]
    async fn only_background_live_window_reads_require_window_pixels() {
        use super::DesktopMode;

        let native = || async {
            spawn_blocking(Dispatch::background_window_frame)
                .await
                .unwrap()
        };
        for mode in [DesktopMode::Background, DesktopMode::Foreground] {
            mode.scope(async {
                assert!(!native().await);
                assert!(!Dispatch::with_binary_screenshot(native()).await.0);
                assert_eq!(
                    Dispatch::with_window_frame(native()).await.0,
                    mode == DesktopMode::Background
                );
            })
            .await;
        }
    }

    #[tokio::test]
    async fn overlapping_window_reads_have_private_single_use_result_slots() {
        use super::{Arc, FrameSink, RgbaFrame};
        let read = |byte| {
            Dispatch::with_window_frame(async move {
                let Some(FrameSink::Window(slot)) =
                    spawn_blocking(Dispatch::frame_sink).await.unwrap()
                else {
                    panic!("lost native frame receiver")
                };
                tokio::task::yield_now().await;
                let pixels = Arc::new(RgbaFrame::from_bgra(vec![byte; 4], 1, 1).unwrap());
                slot.try_send(pixels.clone()).unwrap();
                assert!(slot.try_send(pixels.clone()).is_err());
                pixels
            })
        };
        let (a, b) = tokio::join!(read(1), read(2));
        for (sent, received) in [a, b] {
            assert!(Arc::ptr_eq(&sent, &received.unwrap()));
        }
        assert!(Dispatch::frame_sink().is_none());
    }

    #[tokio::test]
    async fn a_late_window_read_cannot_send_to_the_next_caller() {
        use super::{Arc, FrameSink, RgbaFrame};
        let (Some(FrameSink::Window(late)), None) =
            Dispatch::with_window_frame(async { Dispatch::frame_sink() }).await
        else {
            panic!("unexpected result receiver");
        };
        let (_, frame) = Dispatch::with_window_frame(async {
            let pixels = Arc::new(RgbaFrame::from_bgra(vec![1; 4], 1, 1).unwrap());
            assert!(late.try_send(pixels).is_err());
        })
        .await;
        assert!(frame.is_none());
    }

    #[tokio::test]
    async fn display_frame_propagates_to_spawn_blocking_and_is_single_use() {
        assert_eq!(Dispatch::take_display_frame(), None);
        let root = PathBuf::from("/var/tmp/sockdir");
        let path = PathBuf::from("/var/tmp/sockdir/stage/frame.png");
        let handoff = DisplayFrameHandoff {
            root,
            path,
            info: None,
        };
        let (first, second) = Dispatch::with_display_frame(handoff.clone(), async {
            let first = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
            let second = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
            (first, second)
        })
        .await;
        assert_eq!(first, Some(handoff));
        assert_eq!(second, None);
        assert_eq!(Dispatch::take_display_frame(), None);
    }

    #[tokio::test]
    async fn window_frame_handoff_propagates_to_spawn_blocking_and_is_single_use() {
        assert_eq!(Dispatch::take_window_frame(), None);
        let root = PathBuf::from("/var/tmp/sockdir");
        let window_handoff = WindowFrameHandoff {
            root: root.clone(),
            path: PathBuf::from("/var/tmp/sockdir/stage/window.png"),
            info: None,
        };
        let display_handoff = DisplayFrameHandoff {
            root,
            path: PathBuf::from("/var/tmp/sockdir/stage/display.png"),
            info: None,
        };
        let (w1, w2, d1, d2) = Dispatch::with_window_frame_handoff(window_handoff.clone(), async {
            Dispatch::with_display_frame(display_handoff.clone(), async {
                let w1 = spawn_blocking(Dispatch::take_window_frame).await.unwrap();
                let w2 = spawn_blocking(Dispatch::take_window_frame).await.unwrap();
                let d1 = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
                let d2 = spawn_blocking(Dispatch::take_display_frame).await.unwrap();
                (w1, w2, d1, d2)
            })
            .await
        })
        .await;
        assert_eq!(w1, Some(window_handoff));
        assert_eq!(w2, None);
        assert_eq!(d1, Some(display_handoff));
        assert_eq!(d2, None);
        assert_eq!(Dispatch::take_window_frame(), None);
        assert_eq!(Dispatch::take_display_frame(), None);
    }
}
