// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What native code reports, as values. No type here can hold a tool result,
//! a JSON value or the wording of an answer: [`crate::wire`] writes those.

use super::{Pid, WindowId, WindowTarget};
use crate::{accessibility::Frame, image_utils::CapturedImage};
use cua_driver_contract::{AgentOverlayCapture, AppInfo, WindowKind};
use std::time::Duration;

/// What this OS, or the session it runs, is able to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsCapabilities {
    /// A background window drag can run beside other input.
    pub independent_drag: bool,
    /// Pixel input goes to whichever window has the focus, so it reaches no
    /// other one in the background.
    pub pixels_need_focus: bool,
}

/// One top-level window.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowRecord {
    pub id: WindowId,
    /// `None` when the window system does not say.
    pub pid: Option<Pid>,
    pub app: String,
    pub title: String,
    pub frame: Frame,
    pub on_screen: bool,
    /// Higher is closer to the front. `None` when the order is not known.
    pub z_index: Option<usize>,
    pub native: WindowDetail,
}

/// What only one OS says about a window.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowDetail {
    Linux,
    Windows {
        minimized: bool,
    },
    Macos {
        layer: i32,
        /// The Space its display shows.
        current_space: Option<u64>,
        on_current_space: Option<bool>,
        spaces: Option<Vec<u64>>,
        kind: WindowKind,
    },
}

/// The windows of one enumeration, front to back where the OS has an order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WindowInventory {
    pub windows: Vec<WindowRecord>,
    pub current_space: Option<u64>,
    /// Why windows can be missing.
    pub notes: Vec<String>,
}

/// Which windows an enumeration is for.
pub struct WindowScope<'a> {
    pub pid: Option<u32>,
    pub on_screen_only: bool,
    /// Whether the caller wants windows of this process, whose windows carry
    /// this name. Asked before anything costly is read about a window.
    pub wanted: &'a dyn Fn(u32, &str) -> bool,
}

/// Each app with the windows it owns.
pub type AppList = Vec<(AppInfo, Vec<WindowRecord>)>;

/// A process as a caller may name it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppNames {
    pub bundle_id: Option<String>,
    /// Its names beside the one its windows carry.
    pub names: Vec<String>,
}

/// Where the pointer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pointer {
    pub x: i64,
    pub y: i64,
    pub source: PointerSource,
}

/// Who said where the pointer is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerSource {
    /// The one pointer the OS has.
    Os,
    X11,
    /// The compositor, in the desktop frame.
    Compositor,
    /// Nobody: it is where this process last put it.
    LastSent,
}

/// What came of ending a process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Terminated {
    /// The OS took the request. Nothing tells whether the process is gone.
    Requested,
    /// The OS ended the process.
    Ended,
    /// The process was seen to be gone, by this sign.
    Observed(&'static str),
}

/// Why a process was not ended, or not seen to end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KillFault {
    NotFound,
    /// Nothing was sent: a later process that reused the pid could not be told
    /// from this one.
    Unverifiable(String),
    /// The OS refused the request, and says why.
    Rejected(String),
    /// The request was accepted, and the process was still there this long after.
    StillRunning(Duration),
}

/// The desktop a `scope:"desktop"` action aims at.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub width: i64,
    pub height: i64,
    /// What a coordinate counts: `points`, or `pixels` where the two differ.
    pub unit: &'static str,
    pub scale: f64,
    /// The outputs it spans, where the session reports them.
    pub monitors: Option<Monitors>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitors {
    /// The desktop frame's top-left corner in window coordinates. An output
    /// can lie left of or above (0, 0).
    pub origin: (i32, i32),
    /// Every connected output, powered or not.
    pub outputs: Vec<Monitor>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub name: String,
    pub size: Option<(u32, u32)>,
    pub scale: f64,
    pub powered: bool,
    /// Its corner in the desktop frame, which only a powered output is part of.
    pub frame_origin: Option<(i32, i32)>,
}

/// A capture of the primary display.
pub struct RawDesktop {
    pub capture: RawCapture,
    /// The size desktop actions count in.
    pub screen: (u32, u32),
    /// `None` when it is how much denser the capture is than `screen`.
    pub scale: Option<f64>,
    pub overlay: AgentOverlayCapture,
    pub detail: DesktopDetail,
}

pub enum DesktopDetail {
    /// The one display the OS calls main.
    Display,
    /// A frame over every output of a session, delivered in the units of
    /// `screen`.
    Session {
        windows: Vec<WindowRecord>,
        distorted: Option<Distorted>,
        /// The windows of X11 clients only: nothing in this session captures
        /// the others.
        x11_windows_only: bool,
    },
}

/// Outputs whose pixels in a capture are not where the screen shows them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Distorted {
    pub outputs: Vec<String>,
    /// The compositor and version that does it.
    pub by: String,
}

/// The pixels of a window or a display before core resizes and encodes them.
pub struct RawCapture {
    pub image: CapturedImage,
    /// Its size in capture pixels. The image is smaller when the OS already
    /// scaled it.
    pub native: (u32, u32),
}

/// Proof that a window existed and belonged to the process a call named when
/// the OS was last asked. Only [`super::OsBackend::verify_window`] makes one,
/// so a step that takes one cannot run on a window nobody checked.
pub trait Verified: Send + Sync + 'static {
    fn target(&self) -> WindowTarget;

    /// Which run of the process this is, where apps build their tree only
    /// once it is asked for. Their first walk gets longer.
    fn process_instance(&self) -> Option<u64> {
        None
    }
}
