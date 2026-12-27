// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What is under a point before a press, and what changed after it.

use super::*;

/// The screen point the caller aimed at is covered by another toplevel, so a
/// real pointer press there would land on the covering window, not the
/// target. Refused before any input is sent.
#[derive(Debug, Clone)]
pub struct TargetOccluded {
    pub target_window: u64,
    pub covering_window: u64,
    pub covering_title: String,
    pub covering_pid: Option<u32>,
    pub x: i32,
    pub y: i32,
}

impl std::fmt::Display for TargetOccluded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "screen point ({}, {}) over window {} is covered by window {}{}{}; a real pointer \
             press there would land on the covering window",
            self.x,
            self.y,
            self.target_window,
            self.covering_window,
            if self.covering_title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", self.covering_title)
            },
            self.covering_pid
                .map(|pid| format!(" (pid {pid})"))
                .unwrap_or_default(),
        )
    }
}

impl std::error::Error for TargetOccluded {}

/// A mapped override-redirect toplevel: a popup menu, popover, combo list
/// or tooltip. The WM does not manage it, so it is absent from
/// `list_windows`; the pointer tools name it so a caller can walk it with
/// `get_window_state(pid, window_id=<window>)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PopupWindow {
    pub window: u64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub title: String,
    pub pid: Option<u32>,
}

impl PopupWindow {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "window_id": self.window,
            "bounds": { "x": self.x, "y": self.y, "width": self.width, "height": self.height },
            "title": self.title,
            "pid": self.pid,
        })
    }

    /// `popup window 12345678 "Edit" (220x340 at 410,220)`.
    pub fn describe(&self) -> String {
        format!(
            "popup window {}{} ({}x{} at {},{})",
            self.window,
            if self.title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", self.title)
            },
            self.width,
            self.height,
            self.x,
            self.y
        )
    }
}

/// The caller's window-local point does not lie inside the window: a
/// coordinate-frame mistake (screen pixels passed as window pixels, or the
/// wrong window_id), refused before any input is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PointOutsideWindow {
    pub target_window: u64,
    pub screen_x: i32,
    pub screen_y: i32,
    pub window_x: i32,
    pub window_y: i32,
    /// Screen-space `(x, y, width, height)` of the window.
    pub bounds: (i32, i32, u32, u32),
}

impl std::fmt::Display for PointOutsideWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (bx, by, bw, bh) = self.bounds;
        write!(
            f,
            "window-local point ({}, {}) of window {} resolves to screen ({}, {}), outside \
             the window's bounds (x={bx}, y={by}, {bw}x{bh}); no input was sent",
            self.window_x, self.window_y, self.target_window, self.screen_x, self.screen_y
        )
    }
}

impl std::error::Error for PointOutsideWindow {}

pub(super) fn bounds_contain(bounds: (i32, i32, u32, u32), x: i32, y: i32) -> bool {
    let (bx, by, bw, bh) = bounds;
    x >= bx && y >= by && x < bx.saturating_add(bw as i32) && y < by.saturating_add(bh as i32)
}

/// Order pending virtual-pointer operations before sampling the same
/// desktop with the shared, pipelined x11rb reader.
pub(super) fn probe_after_sync(display: *mut x11::xlib::Display) -> Result<focus_guard::X> {
    unsafe { x11::xlib::XSync(display, 0) };
    focus_guard::X::open()
}

// The direct child is the WM frame or an unmanaged popup.
pub(super) fn root_child_at(probe: &focus_guard::X, x: i32, y: i32) -> Result<Window> {
    Ok(probe
        .conn
        .translate_coordinates(probe.root, probe.root, x.try_into()?, y.try_into()?)?
        .reply()?
        .child)
}

/// The mapped override-redirect popup under the screen point, if any.
pub(crate) fn popup_under_screen_point(x: i32, y: i32) -> Option<PopupWindow> {
    let probe = focus_guard::X::open().ok()?;
    let child = root_child_at(&probe, x, y).ok()?;
    if child == x11rb::NONE {
        return None;
    }
    probe.popup_info(child.into())
}

/// Mapped popups on the screen right now (bottom to top), for a caller that
/// wants "the menu that is open" without a window id.
pub(crate) fn mapped_popup_windows() -> Vec<PopupWindow> {
    focus_guard::X::open()
        .map(|x| x.popup_windows())
        .unwrap_or_default()
}

/// The topmost mapped override-redirect popup that `pid` owns (a Qt combo
/// list or completer, a GTK/VCL menu) — the toolkit behind it holds an
/// active keyboard grab that makes the X server drop core key events from
/// any *other* master keyboard aimed at that client (`IsInterferingGrab`),
/// so the virtual master keyboard route is silently lost while it is up.
/// Tooltips / notifications are not grabs and do not count.
pub(crate) fn popup_of_pid(pid: u32) -> Option<PopupWindow> {
    let x = focus_guard::X::open().ok()?;
    x.popup_windows()
        .into_iter()
        .rev()
        .find(|p| p.pid == Some(pid) && !x.passive_popup(p.window as Window))
}

/// Follow native parents only. A transient relationship does not prove
/// ownership of the window holding a keyboard grab.
pub(crate) fn core_focus_owner_pid() -> Option<u32> {
    let x = focus_guard::X::open().ok()?;
    let focus = x.core_focus().0;
    (focus > 1 && focus != x.root)
        .then(|| x.owning_pid(focus))
        .flatten()
}

/// Delivery path name for keys sent on the core keyboard while the target's
/// own popup holds the keyboard grab.
pub(crate) const XTEST_CORE_GRAB_PATH: &str = "xtest_core_grab";

/// A popup of the target pid holds the keyboard grab and the core focus is
/// not the target's, so no route reaches the target without stealing input
/// from the focused application; refused before any key was sent.
#[derive(Debug, Clone)]
pub(crate) struct PopupKeyboardGrab {
    pub pid: u32,
    pub popup: PopupWindow,
    pub focus_owner: Option<u32>,
}

impl std::fmt::Display for PopupKeyboardGrab {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "pid {} has {} open, which holds a keyboard grab that drops keys from the virtual \
             keyboard, and the core focus belongs to {}; no key was sent",
            self.pid,
            self.popup.describe(),
            match self.focus_owner {
                Some(pid) => format!("pid {pid}"),
                None => "no window".to_owned(),
            }
        )
    }
}

impl std::error::Error for PopupKeyboardGrab {}

/// Keys for a target whose own popup (`popup`) holds the keyboard grab: the
/// X server routes the *core* keyboard to the grab holder, which is the
/// target itself, so XTest on the core keyboard reaches it without any
/// focus change — verified afterwards on the core focus and the active
/// window. Refused (`PopupKeyboardGrab`) when the core focus belongs to
/// another pid: then a missing grab would send the keys elsewhere.
pub(crate) fn send_keys_under_popup_grab(
    pid: u32,
    popup: PopupWindow,
    send: impl FnOnce() -> Result<()>,
) -> Result<KeyboardDeliveryReport> {
    let focus_owner = core_focus_owner_pid();
    if focus_owner != Some(pid) {
        return Err(PopupKeyboardGrab {
            pid,
            popup,
            focus_owner,
        }
        .into());
    }
    let x = focus_guard::X::open()?;
    let saved = x.focus_pair();
    send()?;
    let unchanged = x.focus_pair() == saved;
    Ok(KeyboardDeliveryReport {
        virtual_focus_held: true,
        core_focus_unchanged: unchanged,
        delivery_confirmed: true,
        key_events: 0,
        skipped_characters: Vec::new(),
        focus_guard: None,
        released_stuck: Vec::new(),
        path: XTEST_CORE_GRAB_PATH,
        grab_popup: Some(popup),
    })
}

/// Cheap post-checks a real-pointer action can make without touching the
/// application: whether the WM's active window / core focus stayed put, and
/// whether the screen region around the action point changed.
#[derive(Clone, Debug, Default)]
pub(crate) struct PointerEffect {
    /// `_NET_ACTIVE_WINDOW` and the core input focus were the same after the
    /// action as before it (sampled before the safety-net restore).
    pub focus_unchanged: bool,
    /// Percentage of pixels (0..100) that changed in a bounded region around
    /// the action point, comparing right before the press with ~250 ms after
    /// the release; `None` when the capture failed.
    pub region_diff_pct: Option<f64>,
    /// Real screen point the pointer acted at.
    pub x: i32,
    pub y: i32,
    /// Mapped override-redirect toplevels (menus, popovers, combo lists,
    /// tooltips) that appeared between the press and the post-check. A
    /// context menu opening is a window change the contract accepts as
    /// evidence of a landed click.
    pub popups_appeared: usize,
    /// Background focus-guard outcome when the tool ran the action under
    /// [`focus_guard`]: whether the application moved the desktop focus after
    /// the press (a menu grab, a dialog) and whether it was restored.
    pub focus_guard: Option<FocusGuardReport>,
    /// The point was under another window of the target's own pid (its
    /// dialog over its main window) and the press went to that window.
    pub retargeted_to: Option<SameAppCover>,
    /// The popups behind `popups_appeared`, so the tool can name them.
    pub popups: Vec<PopupWindow>,
    /// The window-local point the caller asked for, when it had one.
    pub window_point: Option<(i32, i32)>,
    /// A toplevel of ANOTHER pid under the action point (a drop target, the
    /// window a drag ended on): what it did during the action.
    pub foreign_window: Option<ForeignWindowEffect>,
}

/// What a toplevel of another pid under the action point did during the
/// action: its title before/after and the windows its pid mapped meanwhile.
/// The focus guard only watches the target pid, so a file dropped onto VLC
/// (auto-played, title changed) would otherwise be invisible.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ForeignWindowEffect {
    pub window: u64,
    pub pid: u32,
    pub title_before: String,
    pub title_after: String,
    pub new_windows: Vec<(u64, String)>,
}

impl ForeignWindowEffect {
    pub fn changed(&self) -> bool {
        self.title_before != self.title_after || !self.new_windows.is_empty()
    }

    /// One sentence for the tool text.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.title_before != self.title_after {
            parts.push(format!(
                "its title changed from \"{}\" to \"{}\"",
                self.title_before, self.title_after
            ));
        }
        if !self.new_windows.is_empty() {
            parts.push(format!(
                "it opened {}",
                self.new_windows
                    .iter()
                    .map(|(id, title)| format!("window {id} \"{title}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        format!(
            "The point was over window {} of another application (pid {}); {}.",
            self.window,
            self.pid,
            if parts.is_empty() {
                "it did not visibly react (title unchanged, no new window)".to_owned()
            } else {
                parts.join(" and ")
            }
        )
    }
}

/// The topmost managed toplevel under the screen point that belongs to a
/// pid other than `target_pid`, with that pid's toplevels at this moment.
pub(super) fn foreign_toplevel_under(
    target_pid: Option<u32>,
    x: i32,
    y: i32,
) -> Option<(crate::x11::WindowInfo, Vec<u64>)> {
    let windows = crate::x11::list_windows(None);
    let hit = windows
        .iter()
        .rev()
        .find(|w| {
            w.is_on_screen
                && w.width > 0
                && w.height > 0
                && x >= w.x
                && y >= w.y
                && x < w.x + w.width as i32
                && y < w.y + w.height as i32
        })?
        .clone();
    let pid = hit.pid?;
    if target_pid == Some(pid) {
        return None;
    }
    let owned = windows
        .iter()
        .filter(|w| w.pid == Some(pid))
        .map(|w| w.xid)
        .collect();
    Some((hit, owned))
}

/// Re-read the foreign toplevel after the action.
pub(super) fn foreign_window_effect(
    before: Option<(crate::x11::WindowInfo, Vec<u64>)>,
) -> Option<ForeignWindowEffect> {
    let (hit, owned) = before?;
    let pid = hit.pid?;
    let title_after = crate::x11::window_info(hit.xid)
        .map(|w| w.title)
        .unwrap_or_default();
    let new_windows = crate::x11::list_windows(Some(pid))
        .into_iter()
        .filter(|w| !owned.contains(&w.xid) && w.is_on_screen)
        .map(|w| (w.xid, w.title))
        .collect();
    Some(ForeignWindowEffect {
        window: hit.xid,
        pid,
        title_before: hit.title,
        title_after,
        new_windows,
    })
}

impl PointerEffect {
    /// A region that changed more than this has plainly reacted to the click
    /// (a menu, a caret, a selection, a pressed button). Below it the click
    /// may still have landed without a visible reaction.
    pub(crate) const LANDED_THRESHOLD_PCT: f64 = 0.4;

    pub fn landed(&self) -> bool {
        self.popups_appeared > 0
            || self
                .region_diff_pct
                .is_some_and(|pct| pct >= Self::LANDED_THRESHOLD_PCT)
    }
}

/// Mapped override-redirect children of the root window: popup menus and
/// popovers, but also tooltips and the agent-cursor overlay, so only the
/// *new* ones across an action are meaningful (see [`mapped_popups`]).
pub(super) fn new_popups(before: &[PopupWindow], after: Vec<PopupWindow>) -> Vec<PopupWindow> {
    after
        .into_iter()
        .filter(|popup| !before.iter().any(|old| old.window == popup.window))
        .collect()
}

/// Half-size of the square screen region compared around the action point.
pub(super) const EFFECT_REGION_HALF: i32 = 120;

/// Half-size of the central square masked out of the comparison: the agent
/// cursor overlay pulses there and would count as a change.
pub(super) const EFFECT_MASK_HALF: i32 = 32;

/// Maximum readback delay for a target without a visible reaction.
pub(super) const EFFECT_LIMIT: Duration = Duration::from_millis(250);

/// Raw ZPixmap bytes of a root-window region (clamped to the screen).
pub(super) fn root_region_pixels(cx: i32, cy: i32) -> Option<(Vec<u8>, usize, usize)> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let screen = &conn.setup().roots[screen_num];
    let sw = i32::from(screen.width_in_pixels);
    let sh = i32::from(screen.height_in_pixels);
    let x0 = (cx - EFFECT_REGION_HALF).clamp(0, sw.max(1) - 1);
    let y0 = (cy - EFFECT_REGION_HALF).clamp(0, sh.max(1) - 1);
    let x1 = (cx + EFFECT_REGION_HALF).clamp(x0 + 1, sw);
    let y1 = (cy + EFFECT_REGION_HALF).clamp(y0 + 1, sh);
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let reply = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            screen.root,
            x0 as i16,
            y0 as i16,
            w as u16,
            h as u16,
            u32::MAX,
        )
        .ok()?
        .reply()
        .ok()?;
    if reply.depth < 24 || reply.data.len() < w * h * 4 {
        return None;
    }
    Some((reply.data, w, h))
}

/// Percentage of pixels outside the central mask whose 8-bit channels differ
/// by more than a small tolerance between two captures of the same region.
pub(crate) fn region_diff_pct(
    before: &(Vec<u8>, usize, usize),
    after: &(Vec<u8>, usize, usize),
) -> Option<f64> {
    let (a, w, h) = before;
    let (b, w2, h2) = after;
    if w != w2 || h != h2 || a.len() != b.len() || *w == 0 || *h == 0 {
        return None;
    }
    let (cx, cy) = (*w as i32 / 2, *h as i32 / 2);
    let mut changed = 0usize;
    let mut counted = 0usize;
    for y in 0..*h {
        for x in 0..*w {
            if (x as i32 - cx).abs() <= EFFECT_MASK_HALF
                && (y as i32 - cy).abs() <= EFFECT_MASK_HALF
            {
                continue;
            }
            counted += 1;
            let i = (y * w + x) * 4;
            let differs = (0..3).any(|c| {
                let pa = i32::from(a[i + c]);
                let pb = i32::from(b[i + c]);
                (pa - pb).abs() > 24
            });
            if differs {
                changed += 1;
            }
        }
    }
    (counted > 0).then(|| 100.0 * changed as f64 / counted as f64)
}

pub(super) fn root_frame(probe: &focus_guard::X, mut id: Window) -> Result<Window> {
    for _ in 0..64 {
        let parent = probe.conn.query_tree(id)?.reply()?.parent;
        if parent == probe.root {
            return Ok(id);
        }
        id = parent;
    }
    bail!("target window has no visible root frame")
}

/// Every virtual press checks the same bounds and covering WM frame.
/// A same-app dialog is reported as a retarget. Foreign frames, missing
/// targets and outside points return errors before pressing the button.
pub(super) fn check_point(
    probe: &focus_guard::X,
    window: u64,
    x: i32,
    y: i32,
) -> Result<Option<SameAppCover>> {
    let target = Window::try_from(window)?;
    let c = &probe.conn;
    let geometry = c.get_geometry(target)?;
    let origin = c.translate_coordinates(target, probe.root, 0, 0)?;
    let attributes = c.get_window_attributes(target)?;
    let g = geometry.reply()?;
    let pos = origin.reply()?;
    if !pos.same_screen || attributes.reply()?.map_state != MapState::VIEWABLE {
        bail!("target window {window} is not mapped on this screen");
    }
    let bounds = (
        pos.dst_x.into(),
        pos.dst_y.into(),
        g.width.into(),
        g.height.into(),
    );
    if !bounds_contain(bounds, x, y) {
        return Err(PointOutsideWindow {
            target_window: window,
            screen_x: x,
            screen_y: y,
            window_x: x.saturating_sub(bounds.0),
            window_y: y.saturating_sub(bounds.1),
            bounds,
        }
        .into());
    }
    let under = root_child_at(probe, x, y)?;
    if under == x11rb::NONE {
        bail!("no window under ({x}, {y}) on this screen");
    }
    if under == root_frame(probe, target)? || crate::overlay::is_x11_overlay_window(under) {
        return Ok(None);
    }
    let child = probe.child_owner(under);
    let covering_pid = probe
        .window_pid(under)
        .or_else(|| child.map(|(_, pid)| pid));
    let target_pid = probe.window_pid(target);
    // An unmanaged menu may hold the grab without publishing an owner.
    // Don't let a known foreign popup masquerade as the target's menu.
    if c.get_window_attributes(under)?.reply()?.override_redirect
        && !matches!((covering_pid, target_pid), (Some(a), Some(b)) if a != b)
    {
        return Ok(None);
    }
    let title = probe.title_or_child(under);
    if covering_pid.is_some() && covering_pid == target_pid {
        return Ok(Some(SameAppCover {
            window: child.map_or(under, |(id, _)| id).into(),
            title,
        }));
    }
    Err(TargetOccluded {
        target_window: window,
        covering_window: under.into(),
        covering_title: title,
        covering_pid,
        x,
        y,
    }
    .into())
}

/// The target application's own window that received a press aimed at a
/// point of another of its windows (its dialog over its main window).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SameAppCover {
    /// Client window id (the `list_windows` id, not the WM frame).
    pub window: u64,
    pub title: String,
}

pub(super) fn before_release() -> Option<cua_driver_core::desktop_state::DesktopSnapshot> {
    use cua_driver_core::desktop_state::{desktop, DesktopMode};
    (!DesktopMode::foreground()).then(|| desktop().snapshot())
}

pub(super) fn wait_for_pointer_effect(
    req: Request<'_>,
    release: Option<cua_driver_core::desktop_state::DesktopSnapshot>,
) {
    use cua_driver_core::desktop_state::{desktop, Dispatch};
    let Some(release) = release else { return };
    let end = req.deadline(EFFECT_LIMIT);
    let target = Dispatch::current().target();
    desktop().until(end, |_| {
        desktop().reaction_since(release, target, end).then_some(())
    });
}

/// A local observation for the pointer result. Only the desktop worker
/// owns the saved focus and can decide to restore it.
pub(super) struct PointerObservation<'a> {
    pub(super) probe: &'a focus_guard::X,
    pub(super) point: (i32, i32),
    pub(super) focus: (Option<Window>, Window),
    pub(super) popups: Vec<PopupWindow>,
    pub(super) foreign: Option<(crate::x11::WindowInfo, Vec<u64>)>,
    pub(super) pixels: Option<(Vec<u8>, usize, usize)>,
}

impl<'a> PointerObservation<'a> {
    pub(super) fn read(
        display: *mut x11::xlib::Display,
        probe: &'a focus_guard::X,
        focus: (Option<Window>, Window),
        target: Option<u64>,
        (x, y): (i32, i32),
    ) -> Self {
        unsafe { x11::xlib::XSync(display, 0) };
        Self {
            probe,
            point: (x, y),
            focus,
            popups: probe.popup_windows(),
            foreign: target.and_then(|id| foreign_toplevel_under(crate::x11::window_pid(id), x, y)),
            pixels: root_region_pixels(x, y),
        }
    }

    pub(super) fn finish(self, display: *mut x11::xlib::Display) -> PointerEffect {
        unsafe { x11::xlib::XSync(display, 0) };
        let (x, y) = self.point;
        let before = self.pixels;
        let after = root_region_pixels(x, y);
        let popups = new_popups(&self.popups, self.probe.popup_windows());
        let foreign_window = foreign_window_effect(self.foreign);
        PointerEffect {
            focus_unchanged: self.focus == self.probe.focus_pair(),
            region_diff_pct: match (before, after) {
                (Some(b), Some(a)) => region_diff_pct(&b, &a),
                _ => None,
            },
            x,
            y,
            popups_appeared: popups.len(),
            focus_guard: None,
            retargeted_to: None,
            popups,
            window_point: None,
            foreign_window,
        }
    }
}
