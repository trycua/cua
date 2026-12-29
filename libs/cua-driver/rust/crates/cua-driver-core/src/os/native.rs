// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What native code reports, as values. No type here can hold a tool result,
//! a JSON value or the wording of an answer: [`crate::wire`] writes those.

use super::{Pid, WindowId};
use crate::{accessibility::Frame, image_utils::CapturedImage};
use cua_driver_contract::{AgentOverlayCapture, AppInfo, WindowKind};
use std::time::Duration;

/// What this OS, or the session it runs, is able to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsCapabilities {
    /// `check_permissions` can raise a prompt of the OS for the user.
    pub prompts_for_permissions: bool,
    /// A background window drag can run beside other input.
    pub independent_drag: bool,
    #[cfg(test)]
    pub(crate) batch_probe: bool,
    /// Pixel input goes to whichever window has the focus, so it reaches no
    /// other one in the background.
    pub pixels_need_focus: bool,
    /// An element token alone names the process.
    pub token_names_pid: bool,
    /// Keys may name a window without its process.
    pub windows_without_pid: bool,
    /// `drag` acts on one exact window only.
    pub drag_needs_window: bool,
    /// `scroll` takes an element or a point, not both.
    pub scroll_takes_one_target: bool,
    /// A bare point names a display in the refusal of a click.
    pub click_names_display: bool,
    /// More than one press needs a plain left click.
    pub strict_click_count: bool,
    /// A focus click in the background can place the focus without a press.
    pub focus_without_press: bool,
    /// `hover` on a window can move the real pointer in the foreground.
    pub foreground_hover: bool,
    /// The largest pid and window id the OS has, 0 for no limit.
    pub largest_pid: u32,
    pub largest_window: u64,
    /// What names an app to launch.
    pub launch_by: LaunchBy,
    /// How long a window capture may take. `None` lets the caller say.
    pub capture_timeout: Option<Duration>,
    /// A walk can wait as long again for the app or its page to answer first.
    pub walks_wait_for_apps: bool,
    /// A walk that never returned ends a read that has no image either.
    pub silent_walk_fails: bool,
    /// The accessibility tree leaves out rows that are scrolled away.
    pub hides_scrolled_rows: bool,
    /// `get_window_state` finds the window of a process by itself.
    pub finds_window: bool,
    /// The driver's own windows are targets like any other.
    pub lists_own_windows: bool,
    /// Windows are measured in points, which their images have to match.
    pub points: bool,
    /// A window image can be a smaller preview the compositor made.
    pub previews: bool,
    /// Desktop actions take pixels of the capture, not of the screen.
    pub desktop_pixels_of_capture: bool,
}

/// A zero long edge preserves the native dimensions.
#[derive(Clone, Copy, Debug, Default)]
pub struct ImageLimits {
    pub window: u32,
    pub desktop: u32,
}

/// A background window action without an element token, a focus click, or a
/// persistent pointer hold, candidate for leaving the shared desktop lane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInput {
    Click { window_id: u64 },
    Key { window_id: u64, has_modifiers: bool },
    Text { window_id: u64 },
}

/// What a launch goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchBy {
    /// Anything a call can name.
    Any,
    /// A command or an app name. A bundle id is only a file name.
    Command,
    /// A bundle id or an app name; files to open have to exist.
    Bundle,
}

/// What each OS is like. An adapter starts from its own and adds what depends
/// on the session.
impl OsCapabilities {
    pub(crate) const NONE: Self = Self {
        prompts_for_permissions: false,
        independent_drag: false,
        #[cfg(test)]
        batch_probe: false,
        pixels_need_focus: false,
        token_names_pid: false,
        windows_without_pid: false,
        drag_needs_window: false,
        scroll_takes_one_target: false,
        click_names_display: false,
        strict_click_count: false,
        focus_without_press: false,
        foreground_hover: false,
        largest_pid: 0,
        largest_window: 0,
        launch_by: LaunchBy::Any,
        capture_timeout: None,
        walks_wait_for_apps: false,
        silent_walk_fails: false,
        hides_scrolled_rows: false,
        finds_window: false,
        lists_own_windows: false,
        points: false,
        previews: false,
        desktop_pixels_of_capture: false,
    };
    pub const LINUX: Self = Self {
        windows_without_pid: true,
        drag_needs_window: true,
        scroll_takes_one_target: true,
        largest_pid: i32::MAX as u32,
        launch_by: LaunchBy::Command,
        capture_timeout: Some(Duration::from_secs(30)),
        walks_wait_for_apps: true,
        silent_walk_fails: true,
        finds_window: true,
        lists_own_windows: true,
        previews: true,
        ..Self::NONE
    };
    pub const MACOS: Self = Self {
        token_names_pid: true,
        click_names_display: true,
        strict_click_count: true,
        focus_without_press: true,
        foreground_hover: true,
        largest_pid: i32::MAX as u32,
        largest_window: u32::MAX as u64,
        launch_by: LaunchBy::Bundle,
        walks_wait_for_apps: true,
        silent_walk_fails: true,
        points: true,
        ..Self::NONE
    };
    pub const WINDOWS: Self = Self {
        capture_timeout: Some(Duration::from_secs(4)),
        hides_scrolled_rows: true,
        desktop_pixels_of_capture: true,
        ..Self::NONE
    };

    #[cfg(test)]
    pub(crate) fn of(platform: cua_driver_contract::Platform) -> Self {
        use cua_driver_contract::Platform::*;
        match platform {
            Linux => Self::LINUX,
            Macos => Self::MACOS,
            Windows => Self::WINDOWS,
        }
    }

    pub(crate) fn independent_input(self, name: &str) -> bool {
        #[cfg(test)]
        if self.batch_probe {
            return true;
        }
        name == "drag" && self.independent_drag
    }

    /// Whether the OS could have such a process and window.
    pub fn addresses(&self, pid: u32, window: u64) -> bool {
        let within = |id: u64, largest: u64| largest == 0 || id <= largest;
        within(pid.into(), self.largest_pid.into()) && within(window, self.largest_window)
    }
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
pub type AppList = Vec<(AppInfo, Option<Vec<WindowRecord>>)>;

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
        legacy_windows_only: bool,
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
    /// scaled it, and larger when it holds the output pixels of a scaled
    /// window, which core then delivers no larger than this.
    pub native: (u32, u32),
}

impl RawCapture {
    /// An image whose pixels are the capture pixels.
    pub fn whole(image: CapturedImage) -> anyhow::Result<Self> {
        let native = image.dimensions()?;
        Ok(Self { image, native })
    }
}
