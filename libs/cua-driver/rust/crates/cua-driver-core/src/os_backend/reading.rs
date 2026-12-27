// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What native code reads of one window, as values. A read has three parts
//! that do not need each other: the accessibility tree, the pixels, and what
//! the window system says of the window. [`crate::engine`] asks for them, and
//! [`crate::wire`] words them.

use super::{Pid, RawCapture, WindowId};
use crate::{
    accessibility::{Frame, Node},
    walk_budget::{WalkBudget, WalkOutcome},
    window_target::WindowTargetCandidate,
};
use cua_driver_contract::{AgentOverlayCapture, WindowObservation};
use serde::Serialize;
use std::time::{Duration, Instant};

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

/// Why a window can't be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowFault {
    NotFound {
        pid_alive: bool,
    },
    OwnedBy {
        pid: Pid,
        app: Option<String>,
    },
    /// The window system does not say whose it is.
    Unattributed(String),
    /// The call named only a process, and it has several windows.
    Ambiguous(Vec<WindowTargetCandidate>),
    /// The call named only a process, and it has no window.
    NoWindow(Option<String>),
    /// The window system did not answer for this long.
    Unanswered(Duration),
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

/// The rows of a walk, with the native handles they borrow from.
pub trait NativeTree: Send + 'static {
    /// The rows in walk order.
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_>;

    /// The index of the row that has the keyboard focus now.
    fn focused(&self) -> Option<usize> {
        None
    }
}

/// The tree one walk produced.
pub struct RawTree<S> {
    pub nodes: Box<dyn NativeTree>,
    /// The rows element tokens resolve to; `None` when nothing proves that
    /// the walk read this window.
    pub snapshot: Option<S>,
    pub markdown: String,
    pub walk: WalkOutcome,
    /// Whether every row of the window is in the tree.
    pub complete: bool,
    /// A browser has not published its page yet.
    pub page_pending: bool,
    pub source: TreeSource,
}

/// What each accessibility API says about the tree it gave.
#[derive(Clone, Debug, PartialEq)]
pub enum TreeSource {
    Ax {
        scope: AxScope,
        /// Spent waiting for an app that was still launching.
        launch_wait: Duration,
    },
    Uia {
        /// Why the provider was not asked.
        barred: Option<IntegrityBar>,
        /// Read through the older MSAA, which cannot prove a state.
        msaa: bool,
        /// Chromium stops updating the tree of a window nobody can see.
        occluded: bool,
    },
    Atspi(AtspiSource),
}

/// Whether an app's accessibility tree has the window a call named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxScope {
    Matched,
    /// The window exists, and no accessibility window claims it.
    Unresolved {
        windows: usize,
        /// The code and name of the error that reading the windows gave.
        error: Option<(i32, &'static str)>,
        seen: Option<AxEnumeration>,
    },
}

/// What an app's accessibility element listed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct AxEnumeration {
    pub children_count: usize,
    pub windows_count: usize,
    pub union_count: usize,
    pub ax_window_count: usize,
    pub mapped_window_count: usize,
}

/// A process this one may not read or control.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntegrityBar {
    /// It runs at a higher integrity level.
    Higher(String),
    Unknown(String),
}

/// AT-SPI publishes one tree per process, and a session can have no bridge.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AtspiSource {
    /// Read from AT-SPI. The X11 property fallback proves nothing.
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

/// Why a window has no image.
#[derive(Clone, Debug, PartialEq)]
pub enum ShotFault {
    Gone,
    /// The image and the window's rectangle are not of one surface.
    Mismatch(FrameMismatch),
    Minimized(String),
    /// Nothing proves which window the pixels are of.
    Unidentified(String),
    Locked(String),
    TimedOut(Duration),
    Failed(String),
}

impl From<anyhow::Error> for ShotFault {
    fn from(error: anyhow::Error) -> Self {
        if crate::screen_lock::is_screen_locked_error(&error) {
            Self::Locked(error.to_string())
        } else {
            Self::Failed(error.to_string())
        }
    }
}

/// An image that is not a coherent 1x or 2x picture of a window's rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameMismatch {
    pub window: (f64, f64),
    pub image: (u32, u32),
    pub scale: (f64, f64),
}

/// The capture pixels per point of an image of a `window` this many points
/// large. Displays are 1x or 2x: any other ratio means that the image is of
/// another surface, and a point mapped with it lands on the wrong one (#2237).
pub fn backing_scale(window: (f64, f64), image: (u32, u32)) -> Result<f64, FrameMismatch> {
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
        Err(FrameMismatch {
            window,
            image,
            scale,
        })
    }
}

/// One capture, and every backend that was tried for it.
pub struct ShotRead {
    pub shot: Result<WindowShot, ShotFault>,
    /// Empty where the OS has one way to capture.
    pub attempts: Vec<ShotAttempt>,
}

impl From<Result<WindowShot, ShotFault>> for ShotRead {
    fn from(shot: Result<WindowShot, ShotFault>) -> Self {
        let attempts = Vec::new();
        Self { shot, attempts }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShotAttempt {
    pub backend: ShotBackend,
    pub ms: u64,
    pub outcome: AttemptOutcome,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub retake: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShotBackend {
    Screencapturekit,
    Screencapture,
    Skylight,
    Consent,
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
    SkippedBudget,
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
    Chromium,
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
        assert_eq!(backing_scale((500., 400.), (500, 400)), Ok(1.0));
        assert_eq!(backing_scale((500., 400.), (1000, 800)), Ok(2.0));
        assert_eq!(backing_scale((333.4, 200.), (667, 400)), Ok(2.0));
        // The parent of a panel, its shadow, and a window without a size.
        for (window, image) in [
            ((500., 400.), (1100, 880)),
            ((500., 400.), (1000, 400)),
            ((0., 0.), (500, 400)),
        ] {
            let wrong = backing_scale(window, image).unwrap_err();
            assert_eq!((wrong.window, wrong.image), (window, image));
        }
    }
}
