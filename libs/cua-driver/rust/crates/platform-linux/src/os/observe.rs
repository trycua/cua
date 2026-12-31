// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a window read asks of the session. Core orders the questions, bounds
//! them and words the answer.

use crate::{
    atspi::{self, snapshot::AtspiSnapshot},
    desktop::desktop,
    input::{focus_guard::X, PopupWindow},
    proc_fs, wayland,
    x11::{self, WindowInfo},
};
use cua_driver_core::{
    accessibility::Frame,
    os::{
        Extent, NativeFacts, OpenKind, OpenWindow, PidWindow, ProcessTree, RawCapture, RawTree,
        Refusal, RefusalCode, Renderer, ShotRead, ShotRequest, TreeRows, TreeSource, TreeWalk,
        WindowFacts, WindowId, WindowShot, WindowTarget,
    },
    screen_lock::capture_with_lock_preserving_fallback,
    walk_defaults::WalkLimits,
};
use std::borrow::Cow;

/// The AT-SPI walker's own caps, which bound the saved walk defaults. It has
/// no depth cap.
pub(crate) const WALK_LIMITS: WalkLimits = WalkLimits {
    max_elements: 5_000,
    max_depth: None,
};

type Rect = (i32, i32, u32, u32);

/// A window that belonged to its process when the session was asked, with what
/// the same answer said of it. The windows over it decide how it is captured
/// and are named to the caller, so both use one list.
pub(crate) struct Window {
    target: WindowTarget,
    pub(super) instance: Option<u64>,
    info: Option<WindowInfo>,
    /// `None` in a Wayland session.
    x11: Option<X11Window>,
}

struct X11Window {
    popup: bool,
    over: Vec<OpenWindow>,
    covered: bool,
}

impl Window {
    pub(super) fn target(&self) -> WindowTarget {
        self.target
    }
}

/// On KWin the pid's topmost window, else the open popup menu of this pid (a
/// context menu the caller wants to read), else its focused, dialog, active
/// or largest window.
pub(crate) fn window_of(pid: u32) -> PidWindow {
    let in_use = || crate::window_target::fallback(i64::from(pid), false);
    // A KWin handle first: X11's popup and focus reads can't choose among
    // them. Other compositors, and one that doesn't let this executable
    // enumerate, keep the existing choice.
    let kwin = wayland::gate::possible()
        .then(in_use)
        .flatten()
        .filter(|window| wayland::gate::required(*window));
    let menu = || {
        let x = X::open().ok()?;
        let popups = x.popup_windows().into_iter();
        let mut own = popups.rev().filter(|popup| is_popup_of(&x, popup, pid));
        own.next().map(|popup| popup.window)
    };
    if let Some(window) = kwin.or_else(menu).or_else(in_use) {
        return PidWindow::InUse(WindowId(window));
    }
    let windows = crate::window_target::pid_window_target_candidates(i64::from(pid));
    let note = windows
        .is_empty()
        .then(|| atspi::unlisted_window_note(pid))
        .flatten();
    PidWindow::Listed { windows, note }
}

/// Override-redirect windows include unrelated overlays, even unnamed
/// screen-sized ones. The popup may name its owner on a child only, and a
/// sandboxed app names itself by a PID of its own namespace, so a popup that
/// does not name `pid` is looked up via XRes before it counts as another's.
fn is_popup_of(x: &X, popup: &PopupWindow, pid: u32) -> bool {
    popup.pid == Some(pid) || x11::window_belongs_to_pid_on(&x.conn, popup.window, pid)
}

fn refused(pid: u32, id: u64, code: RefusalCode, why: impl Into<Cow<'static, str>>) -> Refusal {
    Refusal::new(code, why).target(pid, id)
}

fn not_found(pid: u32, id: u64) -> Refusal {
    let why = "the process has no such window";
    refused(pid, id, RefusalCode::WindowNotFound, why)
}

pub(crate) fn verify(target: WindowTarget) -> Result<Window, Refusal> {
    let (pid, id) = (target.pid.0, target.window.0);
    if !proc_fs::is_process_live(pid) {
        let why = "no such process";
        return Err(refused(pid, id, RefusalCode::WindowNotFound, why));
    }
    let (info, x11) = if wayland::is_wayland() {
        (listed_toplevel(pid, id)?, None)
    } else {
        let x = X::open().map_err(|error| {
            let why = format!("cannot observe the X11 window: {error}");
            refused(pid, id, RefusalCode::WindowPidMismatch, why)
        })?;
        let popup = x.popup_info(id);
        let owned = x11::window_belongs_to_pid_on(&x.conn, id, pid)
            || popup.as_ref().is_some_and(|popup| popup.pid == Some(pid))
            // An explicit transient (e.g. a GIMP export dialog) can run in
            // another process.
            || x11::list_cross_pid_transient_windows(pid)
                .iter()
                .any(|window| window.xid == id);
        if !owned {
            return Err(not_found(pid, id));
        }
        let (info, over, covered) = inventory(&x, pid, id);
        let popup = popup.is_some();
        (
            info,
            Some(X11Window {
                popup,
                over,
                covered,
            }),
        )
    };
    Ok(Window {
        target,
        instance: proc_fs::process_instance_id(pid),
        info,
        x11,
    })
}

/// The window as the compositor lists it. `None` when it listed it for the
/// process earlier and does not now.
fn listed_toplevel(pid: u32, id: u64) -> Result<Option<WindowInfo>, Refusal> {
    // ext-foreign-toplevel-list-v1 can name a window without its process, so
    // one unfiltered list has to tell that apart from a window that is gone.
    let nameless = wayland::ext_toplevel::identifier_for(id).is_some();
    let listed = wayland::list_windows_dispatch((!nameless).then_some(pid));
    let window = listed.into_iter().find(|window| window.xid == id);
    let owner = window.as_ref().map(|window| window.pid);
    if owner == Some(Some(pid)) || wayland::window_was_listed_for_pid(pid, id) {
        return Ok(window);
    }
    Err(if nameless && owner == Some(None) {
        let why = crate::foreign_toplevel_pid::unattributed_toplevel_message(pid, id);
        refused(pid, id, RefusalCode::WindowPidMismatch, why)
    } else {
        not_found(pid, id)
    })
}

/// The window, the dialogs and popups of its app that are open over it, and
/// whether one of them hides part of it.
fn inventory(x: &X, pid: u32, id: u64) -> (Option<WindowInfo>, Vec<OpenWindow>, bool) {
    let windows = x11::observation_windows(&x.conn, x.root, pid).unwrap_or_default();
    let sized = |window: &&WindowInfo| window.width != 0 && window.height != 0;
    let listed = windows.iter().filter(sized).find(|window| window.xid == id);
    let info = listed.cloned().or_else(|| x11::window_info(id));
    let mut over = Vec::new();
    for window in windows.iter().filter(sized) {
        if window.xid == id || !window.is_on_screen {
            continue;
        }
        let Some(owner) = x11::transient_for(window.xid) else {
            continue;
        };
        over.push(OpenWindow {
            id: WindowId(window.xid),
            pid: window.pid,
            title: window.title.clone(),
            frame: Frame::Pixels(window.x, window.y, window.width, window.height),
            kind: OpenKind::Dialog {
                of: WindowId(owner),
                modal: x11::window_is_modal(window.xid),
            },
        });
    }
    let popups = x.popup_windows().into_iter();
    let popups = popups.filter(|popup| popup.window != id && is_popup_of(x, popup, pid));
    over.extend(popups.map(|popup| OpenWindow {
        id: WindowId(popup.window),
        pid: Some(pid),
        title: popup.title,
        frame: Frame::Pixels(popup.x, popup.y, popup.width, popup.height),
        kind: OpenKind::Popup,
    }));
    let target = info.as_ref().map(rect);
    let covered = target.is_some_and(|target| over.iter().any(|w| intersect(&w.frame, target)));
    (info, over, covered)
}

fn rect(window: &WindowInfo) -> Rect {
    (window.x, window.y, window.width, window.height)
}

fn intersect(frame: &Frame, (x, y, w, h): Rect) -> bool {
    let [fx, fy, fw, fh] = frame.sides();
    let [x, y, w, h] = [x.into(), y.into(), w.into(), h.into()];
    fx < x + w && fx + fw > x && fy < y + h && fy + fh > y
}

pub(crate) fn walk(window: &Window, walk: &TreeWalk) -> RawTree<AtspiSnapshot> {
    let (pid, id) = (window.target.pid.0, window.target.window.0);
    let mut tree = atspi::walk_tree_bounded_within(
        pid,
        id,
        walk.query.as_deref(),
        Some(walk.max_elements),
        walk.max_depth,
        walk.timeout(),
    );
    // Bounds and element indices come from the same captured AT-SPI
    // traversal. Joining two live walks by ordinal mis-associated Chromium
    // controls when its lazy subtree changed between walks.
    let snapshot = atspi::snapshot_binds_window(pid, id, tree.window_scoped, tree.trusted)
        .then(|| AtspiSnapshot::from_nodes_with_bounds(&tree.nodes, &tree.bounds));
    RawTree {
        snapshot,
        walk: tree.outcome(walk.timeout_ms),
        text: std::mem::take(&mut tree.text),
        complete: tree.trusted && !tree.truncated,
        page_pending: tree.web_content_pending,
        source: TreeSource::Process(ProcessTree {
            trusted: tree.trusted,
            window_scoped: tree.window_scoped,
            withheld: tree.withheld().is_some(),
            degraded: tree.degraded_reason.take(),
            bounds_complete: tree.bounds_complete,
            frames_suppressed: tree.frame_suppressed.take(),
            observations: std::mem::take(&mut tree.observations),
        }),
        nodes: {
            let bounds: std::collections::HashMap<_, _> = tree
                .bounds
                .into_iter()
                .map(|(index, x, y, w, h)| (index, (x, y, w, h)))
                .collect();
            TreeRows::new(
                tree.nodes,
                move |node| {
                    let frame = node.element_index.and_then(|index| bounds.get(&index));
                    node.row(frame.copied())
                },
                |_| None,
            )
        },
    }
}

pub(crate) fn capture(window: &Window, request: ShotRequest) -> ShotRead {
    take(window, request)
        .map_err(|error| fault(window, error))
        .into()
}

/// A filtered read cannot fall back to a crop of the unfiltered desktop.
pub(crate) fn isolated(window: &Window, request: ShotRequest) -> Result<WindowShot, Refusal> {
    use cua_driver_core::CaptureFilter;
    let (pid, id) = (window.target.pid.0, window.target.window.0);
    let (pixels, extent) = if desktop() == crate::desktop::Desktop::X11 {
        let filter = CaptureFilter {
            include_window_ids: vec![id],
            ..Default::default()
        };
        let (frame, extent) =
            crate::capture::filtered_x11(&filter, Some((pid, id))).map_err(|error| {
                CaptureFilter::unavailable(format!("Cannot isolate X11 window: {error}"))
            })?;
        (RawCapture::whole(frame)?, Extent::At(extent))
    } else {
        // Only the verified compositor preview binds pixels to a window
        // without an output-crop fallback.
        let capture = wayland::preview_window(id, pid, request.cap).ok_or_else(|| {
            CaptureFilter::unavailable("No isolated Wayland window capture is available")
        })?;
        (capture, Extent::Unplaced)
    };
    Ok(WindowShot {
        pixels,
        extent,
        composited: false,
        overlay: None,
    })
}

fn take(window: &Window, request: ShotRequest) -> anyhow::Result<WindowShot> {
    let (pid, id) = (window.target.pid.0, window.target.window.0);
    // A preview asks the compositor to scale the image down where it can.
    if request.image_only && request.cap > 0 && window.x11.is_none() {
        if let Some(pixels) = wayland::preview_window(id, pid, request.cap) {
            return Ok(WindowShot {
                pixels,
                extent: Extent::Unplaced,
                composited: false,
                overlay: None,
            });
        }
    }
    let own = || desktop().capture_window_image_with_overlay_report(id, Some(pid));
    // The window's own drawable never shows what covers it, so then the
    // screen is captured where the window is.
    let covered = window.x11.as_ref().is_some_and(|x| x.covered);
    let place = window.info.as_ref().map(rect).filter(|_| covered);
    let captured = match place {
        Some((x, y, w, h)) => capture_with_lock_preserving_fallback(
            || {
                crate::capture::screenshot_root_region_image_with_overlay_report(x, y, w, h)
                    .and_then(|(image, report)| Ok((RawCapture::whole(image)?, Some(report))))
            },
            own,
        ),
        None => own(),
    };
    let (pixels, overlay) = captured?;
    // Only X11 says where a window is in the units of its rows.
    let frame = window
        .x11
        .as_ref()
        .and_then(|_| atspi::native::x11_window_geometry(id))
        .map(|(x, y, w, h)| Frame::Pixels(x, y, w.max(0) as u32, h.max(0) as u32));
    Ok(WindowShot {
        pixels,
        extent: frame.map_or(Extent::Unplaced, Extent::At),
        composited: covered,
        overlay,
    })
}

fn fault(window: &Window, error: anyhow::Error) -> Refusal {
    let id = window.target.window.0;
    let code = if wayland::is_surface_identity_unproven(&error) {
        RefusalCode::SurfaceIdentityUnproven
    } else if error.is::<wayland::WindowMinimized>() {
        RefusalCode::WindowMinimized
    } else {
        // The lock screen has a code of its own.
        let why = error.to_string();
        let refusal = Refusal::from(error);
        if !refusal.is(RefusalCode::OperationFailed) {
            return refusal;
        }
        if window.x11.is_some() && !x11::window_exists(id) {
            // It went away while it was read (a document closed by the action
            // being observed): a stale target, not a capture failure.
            let why = "the window closed before it was captured";
            return refused(window.target.pid.0, id, RefusalCode::WindowNotFound, why);
        }
        return Refusal::new(RefusalCode::CaptureUnavailable, why).reason("px_capture_unavailable");
    };
    Refusal::new(code, error.to_string())
}

pub(crate) fn facts(window: &Window) -> WindowFacts {
    let info = window.info.as_ref();
    let named = |name: fn(&WindowInfo) -> &String| info.map(name).cloned().unwrap_or_default();
    let (popup, over) = match &window.x11 {
        Some(x) => (x.popup, x.over.clone()),
        None => (false, Vec::new()),
    };
    WindowFacts {
        app: named(|window| &window.app_name),
        title: named(|window| &window.title),
        frame: info.map(|w| Frame::Pixels(w.x, w.y, w.width, w.height)),
        scale: match window.x11 {
            Some(_) => Some(1.0),
            None => wayland::desktop_layout(false)
                .ok()
                .flatten()
                .map(|layout| layout.frame.scale),
        },
        renderer: Renderer::System,
        native: NativeFacts::Linux { popup, over },
    }
}

pub(crate) fn is_chromium(window: &Window) -> bool {
    let app = window.info.as_ref().map(|window| window.app_name.as_str());
    let app = app.filter(|app| !app.is_empty());
    crate::chromium::is_chromium_process(window.target.pid.0, app)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_that_only_touch_do_not_cover_each_other() {
        let target = (0, 0, 800, 600);
        assert!(intersect(&Frame::Pixels(100, 100, 400, 300), target));
        assert!(!intersect(&Frame::Pixels(800, 0, 10, 10), target));
    }
}
