// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window read asks of Win32 and UI Automation. Core orders the
//! questions, bounds them and words the answer.

use crate::{
    capture, input,
    uia::{
        self,
        snapshot::{SnapshotKind, UiaSnapshot},
        UiaNode,
    },
    win32::{self, PidWindowLookup, WindowInfo},
};
use cua_driver_core::{
    accessibility::Frame,
    os::{
        windows_target::is_chromium, Extent, NativeFacts, RawCapture, RawTree, Refusal,
        RefusalCode, Renderer, TreeRows, TreeSource, TreeWalk, WindowFacts, WindowId, WindowShot,
        WindowTarget,
    },
    walk_defaults::WalkLimits,
};
use windows::Win32::{Foundation::HWND, UI::Input::KeyboardAndMouse::IsWindowEnabled};

/// The UIA walker's own caps, which bound the saved walk defaults.
pub(crate) const WALK_LIMITS: WalkLimits = WalkLimits {
    max_elements: uia::DEFAULT_MAX_TOTAL_ELEMENTS,
    max_depth: Some(uia::DEFAULT_MAX_DEPTH),
};

/// A window that Win32 or UIA listed for its process, as it was listed.
pub(crate) struct Window {
    target: WindowTarget,
    info: WindowInfo,
}

impl Window {
    pub(super) fn target(&self) -> WindowTarget {
        self.target
    }
}

/// The HWND is looked up through Win32 first; the desktop-wide UIA union (2 s
/// deadline) is consulted only on a miss (#4416).
pub(crate) fn verify(target: WindowTarget) -> Result<Window, Refusal> {
    let pid = target.pid.0;
    match win32::lookup_window_for_pid(pid, target.window.0) {
        PidWindowLookup::Found(info) => Ok(Window { target, info }),
        PidWindowLookup::OtherPid(owner) => Err(not_of(pid, target.window.0, Some(owner))),
        PidWindowLookup::Missing => Err(not_of(pid, target.window.0, None)),
    }
}

/// The window belongs to `owner`, or to nobody any more.
pub(super) fn not_of(pid: u32, window: u64, owner: Option<u32>) -> Refusal {
    let (code, detail) = match owner {
        Some(owner) => (
            RefusalCode::WindowPidMismatch,
            format!("window_id {window} belongs to pid {owner}, not to pid {pid}"),
        ),
        None if win32::apps::process_name_and_path(pid).is_none() => (
            RefusalCode::WindowNotFound,
            format!("pid {pid} is not running"),
        ),
        None => (
            RefusalCode::WindowNotFound,
            format!("pid {pid} has no window_id {window}"),
        ),
    };
    Refusal::new(code, detail).target(pid, window)
}

pub(crate) fn walk(window: &Window, walk: &TreeWalk) -> RawTree<UiaSnapshot> {
    let (pid, hwnd) = (window.target.pid.0, window.target.window.0);
    let mut budget = walk.budget();
    let iconic_before = input::window_is_iconic(hwnd);
    let window_rect_before = uia::snapshot::read_window_rect(hwnd);
    let occluded = input::delivery::chromium_window_is_occluded(hwnd);
    let depth = walk.max_depth.unwrap_or(uia::DEFAULT_MAX_DEPTH);
    let query = walk.query.as_deref();
    let mut tree = uia::walk_window_state(pid, hwnd, query, depth, &mut budget);
    let msaa = tree.nodes.iter().any(|node| node.msaa_role.is_some());
    let kind = if msaa {
        SnapshotKind::Msaa
    } else {
        SnapshotKind::Uia
    };
    let minimized = iconic_before || input::window_is_iconic(hwnd);
    // Mark plain buttons eligible for Qt native posted clicks only when the
    // window stayed unminimized with unchanged geometry across the entire walk
    // and is a native (non-Chromium) `Qt*QWindowIcon` top-level window.
    let stable_window_rect = (!minimized)
        .then_some(window_rect_before)
        .flatten()
        .filter(|rect| Some(*rect) == uia::snapshot::read_window_rect(hwnd));
    let is_qt_window = stable_window_rect.is_some() && input::delivery::is_qt_native_window(hwnd);
    RawTree {
        snapshot: Some(
            UiaSnapshot::from_nodes_with_qt_context(
                &mut tree.nodes,
                kind,
                is_qt_window,
                stable_window_rect,
            )
            .with_read_while_minimized(minimized),
        ),
        text: tree.text,
        walk: budget.outcome(),
        complete: tree.elements_complete,
        page_pending: false,
        source: TreeSource::Window {
            barred: tree.barred,
            legacy: msaa,
            occluded,
        },
        nodes: TreeRows::new(tree.nodes, UiaNode::row, |_| None),
    }
}

/// A minimized window has nothing to capture, and the error says so: the
/// caller restores it instead of retrying (#1973).
pub(crate) fn capture(window: &Window) -> Result<WindowShot, Refusal> {
    let hwnd = window.target.window.0;
    let read = capture::screenshot_window_image_with_source(hwnd);
    let (image, source, crop) = read.map_err(|error| {
        let code = if input::window_is_iconic(hwnd) {
            RefusalCode::WindowMinimized
        } else {
            RefusalCode::CaptureUnavailable
        };
        Refusal::new(code, error.to_string()).target(window.target.pid.0, hwnd)
    })?;
    let native = image.dimensions()?;
    // The exact crop of the source: DWM can inset both edges, and another
    // read of the window can race a resize.
    let exact = |side: i32, pixels| u32::try_from(side) == Ok(pixels);
    let crop = crop.filter(|crop| exact(crop.width, native.0) && exact(crop.height, native.1));
    let frame = crop.map(|crop| Frame::Pixels(crop.left, crop.top, native.0, native.1));
    Ok(WindowShot {
        pixels: RawCapture { image, native },
        extent: frame.map_or(Extent::Unmatched, Extent::At),
        composited: source.composited(),
        overlay: None,
    })
}

pub(crate) fn facts(window: &Window) -> WindowFacts {
    let (pid, hwnd) = (window.target.pid.0, window.target.window.0);
    let info = &window.info;
    let size = |side: i32| u32::try_from(side).unwrap_or_default();
    let app = win32::apps::process_name_and_path(pid).map(|(name, _)| name);
    let app = app.unwrap_or_default();
    let owned = win32::owned_windows(hwnd).into_iter();
    WindowFacts {
        title: info.title.clone(),
        frame: Some(Frame::Pixels(
            info.x,
            info.y,
            size(info.width),
            size(info.height),
        )),
        scale: win32::window_display_scale(hwnd),
        renderer: if is_chromium(&app) {
            Renderer::Web
        } else {
            Renderer::System
        },
        app,
        native: NativeFacts::Windows {
            owned: owned.map(|(id, title)| (WindowId(id), title)).collect(),
            enabled: unsafe { IsWindowEnabled(HWND(hwnd as *mut _)) }.as_bool(),
        },
    }
}
