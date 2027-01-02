// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What native code reads of one window, as values. A read has three parts
//! that do not need each other: the accessibility tree, the pixels, and what
//! the window system says of the window. [`crate::engine`] asks for them, and
//! [`crate::wire`] words them.

use super::{RawCapture, Refusal, RefusalCode, WindowId};
use crate::{
    accessibility::{Frame, Node, Projection, TreeText},
    background_input::{BackgroundAction, BackgroundTargetFacts},
    walk_budget::{WalkBudget, WalkOutcome},
    window_target::WindowTargetCandidate,
};
use cua_driver_contract::{AgentOverlayCapture, WindowObservation};
use serde::Serialize;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type BackgroundProbe<W> = fn(&W, Instant) -> Option<(BackgroundTargetFacts, BackgroundAction)>;

/// Optional, independent questions about a verified window. Missing probes
/// never schedule work on the blocking pool.
pub struct WindowProbes<W> {
    /// A process instance whose first tree may have to be built on demand.
    pub process_instance: fn(&W) -> Option<u64>,
    /// Checked only before the first walk of such a process.
    pub web_renderer: fn(&W) -> bool,
    /// Another window whose tree contains this one's elements.
    pub host: Option<fn(&W) -> Option<WindowId>>,
    /// What background input would find before the deadline.
    pub background: Option<BackgroundProbe<W>>,
}

impl<W> WindowProbes<W> {
    pub const NONE: Self = Self {
        process_instance: |_| None,
        web_renderer: |_| false,
        host: None,
        background: None,
    };
}

/// The window a call means when it names only a process.
#[derive(Debug, PartialEq)]
pub enum PidWindow {
    /// The one the session shows to be in use.
    InUse(WindowId),
    /// All it has, when none is known to be in use.
    Listed {
        windows: Vec<WindowTargetCandidate>,
        /// Why a window of it can be missing.
        note: Option<String>,
    },
}

/// How to walk a tree.
#[derive(Clone, Debug)]
pub struct TreeWalk {
    pub query: Option<String>,
    pub max_elements: usize,
    /// `None` for as deep as the walker goes by itself.
    pub max_depth: Option<usize>,
    pub timeout_ms: u64,
    /// Read rows a person could not see too.
    pub every_row: bool,
}

impl TreeWalk {
    pub fn budget(&self) -> WalkBudget {
        WalkBudget::new(self.timeout_ms, self.max_elements)
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms)
    }
}

pub(crate) type FocusProbe = Box<dyn Fn() -> Option<String> + Send>;
type Project = dyn for<'q> FnOnce(
        Option<u32>,
        Option<&'q str>,
        Option<&HashSet<usize>>,
        bool,
    ) -> (Projection<'q>, FocusProbe)
    + Send;

/// Own the native rows until projection. Borrow labels directly and defer
/// asking the app for focus until the caller requests it.
pub struct TreeRows {
    pub(crate) empty: bool,
    pub(crate) actionable: bool,
    pub(crate) names: crate::observations::RowNames,
    pub(crate) project: Box<Project>,
}

impl TreeRows {
    pub fn new<T: Send + 'static>(
        nodes: Vec<T>,
        row: impl Fn(&T) -> Node<'_> + Send + 'static,
        focused: impl Fn(&[T]) -> Option<usize> + Send + 'static,
    ) -> Self {
        Self {
            empty: nodes.is_empty(),
            actionable: nodes.iter().any(|n| row(n).index.is_some()),
            names: nodes
                .iter()
                .map(&row)
                .filter_map(|node| {
                    let element = crate::HostElement {
                        role: Some(node.role.to_owned()),
                        label: node.label.or(node.name).map(str::to_owned),
                    };
                    Some((node.index?, element))
                })
                .collect(),
            project: Box::new(move |snapshot, query, visible, text_only| {
                let rows = nodes.iter().map(&row);
                let projection = Projection::new(rows, snapshot, query, visible, text_only);
                let focus = move || {
                    let index = focused(&nodes)?;
                    let node = nodes.iter().map(&row).find(|n| n.index == Some(index))?;
                    Some(crate::wire::focused_row(&node))
                };
                (projection, Box::new(focus))
            }),
        }
    }
    pub fn fixed(nodes: Vec<Node<'static>>, focused: Option<usize>) -> Self {
        Self::new(nodes, |n| n.clone(), move |_| focused)
    }
}

/// The tree one walk produced.
pub struct RawTree<S> {
    pub nodes: TreeRows,
    /// The rows element tokens resolve to; `None` when nothing proves that
    /// the walk read this window.
    pub snapshot: Option<S>,
    pub text: TreeText,
    pub walk: WalkOutcome,
    /// Whether every row of the window is in the tree.
    pub complete: bool,
    /// A browser has not published its page yet.
    pub page_pending: bool,
    pub source: TreeSource,
}

/// What the tree covers, and what is known of how it was read.
#[derive(Clone, Debug, PartialEq)]
pub enum TreeSource {
    /// The tree of an app, in which the window was looked up.
    App {
        scope: TreeScope,
        /// Spent waiting for an app that was still launching.
        launch_wait: Duration,
    },
    /// The tree of the window itself.
    Window {
        /// Why the provider was not asked.
        barred: Option<IntegrityBar>,
        /// Read through an older interface, which cannot prove a state.
        legacy: bool,
        /// A web engine stops updating the tree of a window nobody can see.
        occluded: bool,
    },
    Process(ProcessTree),
}

/// Whether an app's accessibility tree has the window a call named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeScope {
    Matched,
    /// The window exists, and no accessibility window claims it.
    Unresolved {
        windows: usize,
        /// The code and name of the error that reading the windows gave.
        error: Option<(i32, &'static str)>,
        seen: Option<TreeCount>,
    },
}

/// What an app's accessibility element listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct TreeCount {
    pub children_count: usize,
    pub windows_count: usize,
    pub union_count: usize,
    pub ax_window_count: usize,
    pub mapped_window_count: usize,
}

/// Why this process may not read or control another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntegrityBar {
    /// It runs at a higher integrity level, else its level is not known.
    pub higher: bool,
    pub why: String,
}

/// One tree per process, which a session can lack.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProcessTree {
    /// Read from the accessibility service. A fallback proves nothing.
    pub trusted: bool,
    /// The rows were proven to be of one top-level window.
    pub window_scoped: bool,
    /// The tree was withheld because no window of it could be matched.
    pub withheld: bool,
    pub degraded: Option<String>,
    pub bounds_complete: bool,
    /// Why no row has a frame.
    pub frames_suppressed: Option<String>,
    pub observations: Vec<WindowObservation>,
}

/// How to capture a window.
#[derive(Clone, Copy, Debug)]
pub struct ShotRequest {
    /// The long edge the image will be resized to; 0 for none. The OS may do
    /// it as it captures.
    pub cap: u32,
    pub deadline: Instant,
    /// Nothing else is read, as for a live preview.
    pub image_only: bool,
}

/// The pixels of a window.
pub struct WindowShot {
    pub pixels: RawCapture,
    pub extent: Extent,
    /// Taken from the screen, with what covers the window in it.
    pub composited: bool,
    pub overlay: Option<AgentOverlayCapture>,
}

/// The rectangle of the screen an image shows, in the units row frames count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Extent {
    At(Frame),
    /// It is the window, and the session does not say where that is.
    Unplaced,
    /// It may be more or less than the window.
    Unmatched,
}

/// The reason of an image that is not a coherent 1x or 2x picture of its
/// window's rectangle.
pub const FRAME_MISMATCH: &str = "px_frame_mismatch";

/// The capture pixels per point of an image of a `window` this many points
/// large. Displays are 1x or 2x: any other ratio means that the image is of
/// another surface, and a point mapped with it lands on the wrong one (#2237).
pub fn backing_scale(window: (f64, f64), image: (u32, u32)) -> Result<f64, Refusal> {
    const ROUNDING: f64 = 0.03;
    let scale = (f64::from(image.0) / window.0, f64::from(image.1) / window.1);
    let nearest = if (scale.0 - 1.0).abs() <= (scale.0 - 2.0).abs() {
        1.0
    } else {
        2.0
    };
    let off = |a: f64, b: f64| (a - b).abs() > ROUNDING;
    if scale.0.is_finite()
        && scale.1.is_finite()
        && !off(scale.0, scale.1)
        && !off(scale.0, nearest)
        && !off(scale.1, nearest)
    {
        Ok(nearest)
    } else {
        Err(Refusal::new(
            RefusalCode::CaptureUnavailable,
            format!(
                "the image is {}x{} and the window {:.0}x{:.0}, so it is of another surface",
                image.0, image.1, window.0, window.1
            ),
        )
        .reason(FRAME_MISMATCH))
    }
}

/// One capture, and every backend that was tried for it.
pub struct ShotRead {
    pub shot: Result<WindowShot, Refusal>,
    /// Empty where the OS has one way to capture.
    pub attempts: Vec<ShotAttempt>,
}

impl From<Result<WindowShot, Refusal>> for ShotRead {
    fn from(shot: Result<WindowShot, Refusal>) -> Self {
        let attempts = Vec::new();
        Self { shot, attempts }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShotAttempt {
    /// Its published name.
    pub backend: &'static str,
    pub ms: u64,
    pub outcome: AttemptOutcome,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retake: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    Ok,
    Timeout,
    Error,
    Empty,
    Busy,
    Stalled,
    Disabled,
    /// Declined or ineligible before completing a capture, without consuming
    /// or exhausting the capture deadline (unlike [`Self::SkippedBudget`]).
    Skipped,
    SkippedBudget,
}

#[derive(Clone, Copy, Debug)]
struct ActiveStage {
    backend: &'static str,
    started: Instant,
    retake: bool,
    seq: u64,
}

#[derive(Debug, Default)]
struct ShotLog {
    entered: bool,
    retake: bool,
    pass_started: Option<Instant>,
    next_seq: u64,
    active: Option<ActiveStage>,
    attempts: Vec<ShotAttempt>,
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Incremental log of completed [`ShotAttempt`]s and the currently executing
/// capture stage.
///
/// Shared between the outer timeout wrapper and
/// [`super::Os::capture_window_recording`] so both completed attempts and
/// whichever stage is still in flight remain visible when the outer wait
/// expires.
#[derive(Clone, Debug)]
pub struct ShotRecorder {
    state: Option<Arc<Mutex<ShotLog>>>,
}

impl Default for ShotRecorder {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard marking a capture stage as active on a [`ShotRecorder`].
///
/// Normal drop clears the stage unless [`ShotRecorder::record`] already
/// replaced it or a newer stage began. Dropping during an unwind preserves the
/// stage so a task-failure snapshot still identifies what panicked.
pub struct ActiveShot<'a> {
    recorder: &'a ShotRecorder,
    seq: u64,
}

impl Drop for ActiveShot<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        let Some(state) = &self.recorder.state else {
            return;
        };
        let mut log = state.lock().unwrap_or_else(|e| e.into_inner());
        if log.active.is_some_and(|active| active.seq == self.seq) {
            log.active = None;
        }
    }
}

impl ShotRecorder {
    /// Create an active recorder backed by shared in-memory state.
    pub fn new() -> Self {
        Self {
            state: Some(Arc::new(Mutex::new(ShotLog::default()))),
        }
    }

    /// Create a no-op recorder that discards all events without allocating.
    pub const fn noop() -> Self {
        Self { state: None }
    }

    /// Mark the start of an initial (`retake = false`) or retry
    /// (`retake = true`) capture pass inside the worker thread.
    pub(crate) fn enter_pass(&self, retake: bool) {
        let Some(state) = &self.state else {
            return;
        };
        let mut log = state.lock().unwrap_or_else(|e| e.into_inner());
        log.entered = true;
        log.retake = retake;
        log.pass_started = Some(Instant::now());
        log.active = None;
    }

    /// Mark `backend` as currently executing until [`Self::record`] records its
    /// completion or the returned guard drops.
    #[must_use]
    pub fn begin(&self, backend: &'static str) -> ActiveShot<'_> {
        let Some(state) = &self.state else {
            return ActiveShot {
                recorder: self,
                seq: 0,
            };
        };
        let mut log = state.lock().unwrap_or_else(|e| e.into_inner());
        log.next_seq = log.next_seq.wrapping_add(1);
        let seq = log.next_seq;
        log.active = Some(ActiveStage {
            backend,
            started: Instant::now(),
            retake: log.retake,
            seq,
        });
        ActiveShot {
            recorder: self,
            seq,
        }
    }

    /// Append a completed attempt and atomically clear the matching active
    /// stage so concurrent timeout snapshots never see a gap or duplicate.
    pub fn record(&self, mut attempt: ShotAttempt) {
        let Some(state) = &self.state else {
            return;
        };
        let mut log = state.lock().unwrap_or_else(|e| e.into_inner());
        if log.retake {
            attempt.retake = true;
        }
        if log.active.is_some_and(|active| {
            active.backend == attempt.backend && active.retake == attempt.retake
        }) {
            log.active = None;
        }
        log.attempts.push(attempt);
    }

    /// Name of the stage currently marked in flight, if any.
    pub fn active_backend(&self) -> Option<&'static str> {
        let state = self.state.as_ref()?;
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .map(|active| active.backend)
    }

    /// Return a copy of all attempts recorded so far.
    pub fn attempts(&self) -> Vec<ShotAttempt> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .attempts
            .clone()
    }

    /// Snapshot recorded attempts when the outer capture timeout expires,
    /// appending the in-flight stage (or a fallback marker when the current
    /// pass has no recorded attempt yet) so `capture_attempts` is never empty.
    pub(crate) fn snapshot_on_timeout(
        &self,
        elapsed: Duration,
        limit: Duration,
    ) -> Vec<ShotAttempt> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let log = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = log.attempts.clone();
        let limit_ms = limit.as_millis();
        if let Some(active) = log.active {
            out.push(ShotAttempt {
                backend: active.backend,
                ms: duration_ms(active.started.elapsed()),
                outcome: AttemptOutcome::Timeout,
                retake: active.retake,
                detail: Some(format!(
                    "in flight when outer capture timeout elapsed after {limit_ms} ms"
                )),
            });
        } else if !out.iter().any(|attempt| attempt.retake == log.retake) {
            let (backend, ms, detail) = if log.entered {
                (
                    "capture",
                    duration_ms(log.pass_started.map_or(elapsed, |s| s.elapsed())),
                    format!("in flight when outer capture timeout elapsed after {limit_ms} ms"),
                )
            } else {
                (
                    "capture_queue",
                    duration_ms(elapsed),
                    format!(
                        "capture worker did not start before outer timeout elapsed after {limit_ms} ms"
                    ),
                )
            };
            out.push(ShotAttempt {
                backend,
                ms,
                outcome: AttemptOutcome::Timeout,
                retake: log.retake,
                detail: Some(detail),
            });
        }
        out
    }

    /// Snapshot recorded attempts when the capture task ends unexpectedly,
    /// appending the in-flight stage (or a fallback marker when the current
    /// pass has no recorded attempt yet) so a failed pass is never hidden.
    pub(crate) fn snapshot_on_error(&self, elapsed: Duration, detail: &str) -> Vec<ShotAttempt> {
        let Some(state) = &self.state else {
            return Vec::new();
        };
        let log = state.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = log.attempts.clone();
        if let Some(active) = log.active {
            out.push(ShotAttempt {
                backend: active.backend,
                ms: duration_ms(active.started.elapsed()),
                outcome: AttemptOutcome::Error,
                retake: active.retake,
                detail: Some(format!("in flight when capture task failed: {detail}")),
            });
        } else if !out.iter().any(|attempt| attempt.retake == log.retake) {
            out.push(ShotAttempt {
                backend: if log.entered {
                    "capture"
                } else {
                    "capture_queue"
                },
                ms: duration_ms(log.pass_started.map_or(elapsed, |s| s.elapsed())),
                outcome: AttemptOutcome::Error,
                retake: log.retake,
                detail: Some(detail.to_owned()),
            });
        }
        out
    }
}

/// What the window system says of a window beside its tree and its pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFacts {
    /// Empty when nobody says.
    pub app: String,
    pub title: String,
    /// Where it is on the screen.
    pub frame: Option<Frame>,
    /// The scale of the display it is on.
    pub scale: Option<f64>,
    pub renderer: Renderer,
    pub native: NativeFacts,
}

/// What draws a window. One that draws itself can stop while nobody sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Renderer {
    #[default]
    System,
    Own,
    Web,
}

/// What only one OS says about a window it reads.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeFacts {
    Macos {
        on_current_space: Option<bool>,
    },
    Windows {
        /// Its dialogs, which are windows of their own and rows of its tree.
        owned: Vec<(WindowId, String)>,
        /// A modal dialog disables the window it belongs to.
        enabled: bool,
    },
    Linux {
        /// An override-redirect window, such as an open menu.
        popup: bool,
        /// What is open over it.
        over: Vec<OpenWindow>,
    },
}

/// A dialog or a popup that is open over the window being read.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenWindow {
    pub id: WindowId,
    pub pid: Option<u32>,
    pub title: String,
    pub frame: Frame,
    pub kind: OpenKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenKind {
    Dialog { of: WindowId, modal: bool },
    Popup,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_scales_to_its_window_only_at_one_or_two_pixels_per_point() {
        let scale = |window, image| backing_scale(window, image).ok();
        assert_eq!(scale((500., 400.), (500, 400)), Some(1.0));
        assert_eq!(scale((500., 400.), (1000, 800)), Some(2.0));
        assert_eq!(scale((333.4, 200.), (667, 400)), Some(2.0));
        // The parent of a panel, its shadow, and a window without a size.
        for (window, image) in [
            ((500., 400.), (1100, 880)),
            ((500., 400.), (1000, 400)),
            ((0., 0.), (500, 400)),
        ] {
            let wrong = backing_scale(window, image).unwrap_err();
            assert_eq!(wrong.fault().unwrap().reason, Some(FRAME_MISMATCH));
        }
    }

    #[test]
    fn skipped_attempt_outcome_serializes_distinctly_from_budget_skip() {
        let attempt = ShotAttempt {
            backend: "shared_display",
            ms: 1,
            outcome: AttemptOutcome::Skipped,
            retake: false,
            detail: Some("occluded: dock".to_owned()),
        };
        let encoded = serde_json::to_value(&attempt).unwrap();
        assert_eq!(encoded["backend"], "shared_display");
        assert_eq!(encoded["outcome"], "skipped");
        assert_eq!(encoded["detail"], "occluded: dock");
        assert!(encoded.get("retake").is_none());
        assert_eq!(
            serde_json::to_value(AttemptOutcome::SkippedBudget).unwrap(),
            "skipped_budget"
        );
    }
}
