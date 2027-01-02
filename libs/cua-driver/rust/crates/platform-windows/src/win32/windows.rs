// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Enumerate top-level windows on Windows.
//!
//! Window listing uses Win32 calls only. None of them sends a message to a
//! window in another process, so a hung or slow app cannot stall it. UI
//! Automation's desktop `FindAll` does: it asks every top-level window's
//! provider, so each call waited on the slowest app (up to its 2 s deadline
//! when one was hung, #4906).
//!
//! 1. **`EnumWindows`**, whose iteration order is the window manager's
//!    z-order (top-to-bottom), so the list index doubles as a z_index.
//! 2. **`FindWindowExW` walk**, appended after, for the immersive shell
//!    windows `EnumWindows` skips (an open Start menu or Search flyout).
//!    Only uncloaked, non-minimized ones are kept, since a closed flyout
//!    stays visible and titled but cloaked.
//!
//! Both sources require a visible window. Titled windows from `EnumWindows`
//! remain addressable when minimized, cloaked, owned, or zero-area (reported
//! off-screen). A pid-scoped listing also includes untitled top-level windows
//! when they are on-screen, unowned, non-tool, and not desktop/taskbar shell
//! chrome.

use std::collections::HashSet;
use std::sync::Mutex;
use windows::core::BOOL;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, TRUE};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowExW, GetClassNameW, GetGUIThreadInfo, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, GUITHREADINFO, GUI_INMENUMODE,
    GUI_POPUPMENUMODE, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, WS_CHILD, WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// HWND cast to u64 for serialization.
    pub hwnd: u64,
    /// pid owning the window.
    pub pid: u32,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub is_on_screen: bool,
    pub minimized: bool,
}

#[derive(Clone, Copy)]
enum WindowFilter {
    Process(Option<u32>),
    OwnedBy(u64),
}

impl WindowFilter {
    fn accepts(self, pid: u32, owner: impl FnOnce() -> Option<u64>) -> bool {
        match self {
            Self::Process(filter) => filter.is_none_or(|wanted| wanted == pid),
            // A blocking dialog can live in a different process.
            Self::OwnedBy(hwnd) => owner() == Some(hwnd),
        }
    }

    /// Only a pid-scoped listing admits untitled windows; the unfiltered
    /// desktop listing and owned-window walks stay titled-only.
    fn allows_untitled(self) -> bool {
        matches!(self, Self::Process(Some(_)))
    }
}

struct EnumState {
    filter: WindowFilter,
    windows: Mutex<Vec<WindowInfo>>,
}

/// List top-level visible windows in z-order, front first. If `filter_pid`
/// is Some, only that process's windows.
pub fn list_windows(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    let mut windows = merge_top_level_windows(
        enumerate_via_enum_windows(WindowFilter::Process(filter_pid)),
        top_level_handles(),
        |hwnd| immersive_window_info(hwnd, filter_pid),
    );
    // Recheck the record. An HWND can be recycled after the early filter.
    if let Some(pid) = filter_pid {
        windows.retain(|w| w.pid == pid);
    }
    windows
}

/// Append the `handles` that `enum_windows` skipped and `probe` accepts,
/// keeping the `EnumWindows` order first.
fn merge_top_level_windows(
    enum_windows: Vec<WindowInfo>,
    handles: Vec<u64>,
    probe: impl Fn(u64) -> Option<WindowInfo>,
) -> Vec<WindowInfo> {
    let seen: HashSet<u64> = enum_windows.iter().map(|w| w.hwnd).collect();
    let mut merged = enum_windows;
    merged.extend(
        handles
            .into_iter()
            .filter(|hwnd| !seen.contains(hwnd))
            .filter_map(probe),
    );
    merged
}

/// Every top-level HWND on this desktop, including the immersive windows
/// `EnumWindows` leaves out.
pub(crate) fn top_level_handles() -> Vec<u64> {
    let mut handles = Vec::new();
    let mut after = HWND::default();
    while let Ok(next) = unsafe { FindWindowExW(None, Some(after), PCWSTR::null(), PCWSTR::null()) }
    {
        if next.0.is_null() {
            break;
        }
        handles.push(next.0 as u64);
        after = next;
    }
    handles
}

/// A window `EnumWindows` skipped, kept only while it is actually shown:
/// visible, titled, not minimized and not cloaked.
fn immersive_window_info(hwnd: u64, filter_pid: Option<u32>) -> Option<WindowInfo> {
    let native = HWND(hwnd as *mut _);
    // FindWindowEx also returns invisible helper windows. Don't make a
    // compositor round trip for each one on every live window-set check.
    if !unsafe { IsWindowVisible(native) }.as_bool()
        || filter_pid.is_some_and(|pid| window_owner_pid(hwnd) != Some(pid))
        || unsafe { IsIconic(native) }.as_bool()
        || window_is_cloaked(native) != Some(false)
    {
        return None;
    }
    window_info_with_state(hwnd, false, Some(false), false)
}

/// Immersive flyouts need positive evidence that they are uncloaked.
/// For ordinary windows a failed DWM query leaves visibility unchanged.
pub(crate) fn window_is_cloaked(hwnd: HWND) -> Option<bool> {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .ok()?;
    }
    Some(cloaked != 0)
}

/// Whether a visible top-level window is actually on screen.
///
/// Minimized windows, DWM-cloaked windows (closed UWP shell hosts, suspended
/// frames, windows on another virtual desktop), and zero-area shell hosts
/// remain visible to `IsWindowVisible` but are not painted on screen.
fn window_is_on_screen(minimized: bool, cloaked: Option<bool>, width: i32, height: i32) -> bool {
    !minimized && cloaked != Some(true) && width > 0 && height > 0
}

/// Resolve one exact Win32 window without enumerating the desktop.
pub(crate) fn find_window_by_pid_and_handle(pid: u32, hwnd: u64) -> Option<WindowInfo> {
    exact_window_from_probe(pid, hwnd, window_info_by_handle)
}

/// Outcome of validating a caller-supplied `(pid, window_id)` pair.
#[derive(Debug, Clone)]
pub(crate) enum PidWindowLookup {
    /// The HWND is a listed top-level window owned by `pid`.
    Found(WindowInfo),
    /// The HWND is listed, but under another pid.
    OtherPid(u32),
    /// No listed window has this HWND.
    Missing,
}

/// Validate that `hwnd` is a listed top-level window of `pid`.
///
/// Probes the exact HWND first. Only a miss falls back to the full listing,
/// which resolves immersive windows and names the owning pid of a
/// mismatched HWND.
pub(crate) fn lookup_window_for_pid(pid: u32, hwnd: u64) -> PidWindowLookup {
    lookup_window_for_pid_with(pid, hwnd, find_window_by_pid_and_handle, || {
        list_windows(None)
    })
}

fn lookup_window_for_pid_with(
    pid: u32,
    hwnd: u64,
    exact: impl FnOnce(u32, u64) -> Option<WindowInfo>,
    full: impl FnOnce() -> Vec<WindowInfo>,
) -> PidWindowLookup {
    if let Some(window) = exact(pid, hwnd) {
        return PidWindowLookup::Found(window);
    }
    match full().into_iter().find(|window| window.hwnd == hwnd) {
        Some(window) if window.pid == pid => PidWindowLookup::Found(window),
        Some(window) => PidWindowLookup::OtherPid(window.pid),
        None => PidWindowLookup::Missing,
    }
}

fn exact_window_from_probe(
    pid: u32,
    hwnd: u64,
    probe: impl FnOnce(u64) -> Option<WindowInfo>,
) -> Option<WindowInfo> {
    probe(hwnd).filter(|window| window.pid == pid && window.hwnd == hwnd)
}

/// The effective DPI of the monitor showing `hwnd`'s top-level window.
pub(crate) fn window_monitor_dpi(hwnd: HWND) -> Option<(u32, u32)> {
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
    let (mut x, mut y) = (0, 0);
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        let window = if root.is_invalid() { hwnd } else { root };
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        if monitor.is_invalid() {
            return None;
        }
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).ok()?;
    }
    Some((x, y))
}

pub(crate) fn window_display_scale(hwnd: u64) -> Option<f64> {
    window_monitor_dpi(HWND(hwnd as *mut _)).map(|(x, _)| f64::from(x) / 96.0)
}

/// Return the native owner of one exact HWND without enumerating Win32 or UIA.
pub(crate) fn window_owner_pid(hwnd: u64) -> Option<u32> {
    let hwnd = HWND(hwnd as *mut _);
    if hwnd.0.is_null() || !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return None;
    }
    let mut pid = 0;
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (thread_id != 0 && pid != 0).then_some(pid)
}

#[derive(Clone, Copy, Debug)]
struct PostActionForegroundRelation {
    exact_match: bool,
    target_identity_live: bool,
    target_dismissed: bool,
    actual_live: bool,
    actual_visible: bool,
    same_pid: bool,
    ownership_reaches_target: bool,
    actual_is_prior_owner: bool,
    click_dismissed_unowned_target: bool,
    opened_by_click: bool,
}

fn post_action_foreground_allowed(relation: PostActionForegroundRelation) -> bool {
    relation.click_dismissed_unowned_target
        || (relation.opened_by_click && relation.actual_live && relation.same_pid)
        || (relation.actual_live
            && relation.actual_visible
            && relation.same_pid
            && ((relation.target_identity_live
                && (relation.exact_match || relation.ownership_reaches_target))
                || (relation.target_dismissed && relation.actual_is_prior_owner)))
}

/// A dismissed target is destroyed, or, after a click, is the same window and
/// now hidden: a common dialog hides itself on OK or Save and is destroyed only
/// later.
fn target_dismissed(current_pid: Option<u32>, snapshot_pid: u32, hidden: bool) -> bool {
    match current_pid {
        None => true,
        Some(pid) => pid == snapshot_pid && hidden,
    }
}

fn owner_chain_reaches_target(
    target: u64,
    actual: u64,
    mut owner_of: impl FnMut(u64) -> Option<u64>,
) -> bool {
    let mut current = actual;
    for _ in 0..64 {
        let Some(owner) = owner_of(current) else {
            return false;
        };
        if owner == target {
            return true;
        }
        if owner == current || owner == actual {
            return false;
        }
        current = owner;
    }
    false
}

/// An owner snapshot can include an enabled dialog's own controls. A
/// disabled owner must never make another window a valid input target.
pub(crate) fn in_enabled_owned_dialog(pid: u32, owner: u64, control: u64) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};

    let target = HWND(control as *mut _);
    let root = unsafe { GetAncestor(target, GA_ROOT) };
    let dialog = root.0 as u64;
    dialog != 0
        && dialog != owner
        && window_owner_pid(owner) == Some(pid)
        && window_owner_pid(control) == Some(pid)
        && window_owner_pid(dialog) == Some(pid)
        && unsafe { IsWindowVisible(root) }.as_bool()
        && unsafe { IsWindowEnabled(root) }.as_bool()
        && unsafe { IsWindowEnabled(target) }.as_bool()
        && owner_chain_reaches_target(owner, dialog, window_owner)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ForegroundTarget {
    hwnd: u64,
    pub(crate) pid: u32,
    owner: Option<u64>,
}

/// Snapshot the exact target identity and owner before global input is sent.
pub(crate) fn capture_foreground_target(target: u64) -> Option<ForegroundTarget> {
    let pid = window_owner_pid(target)?;
    let owner = unsafe { GetWindow(HWND(target as *mut _), GW_OWNER) }
        .ok()
        .filter(|owner| !owner.0.is_null())
        .map(|owner| owner.0 as usize as u64);
    Some(ForegroundTarget {
        hwnd: target,
        pid,
        owner,
    })
}

/// Verify the foreground before or after an exact-target global input action.
///
/// The requested HWND must become foreground before input is sent. The action
/// may then legitimately open a same-process owned popup or modal, so the
/// post-action check accepts that transient only when it is still a live,
/// visible HWND and its complete `GW_OWNER` chain reaches the exact target.
/// A dismiss action may instead destroy the requested owned modal; that is
/// accepted only when foreground returns to its snapshotted same-process owner.
/// Unrelated same-process siblings and foreign foreground windows fail closed.
pub(crate) fn foreground_matches_target_or_owned_window(
    target: ForegroundTarget,
    actual: u64,
) -> bool {
    foreground_matches(target, actual, None)
}

/// [`foreground_matches_target_or_owned_window`] after a click, which may also
/// dismiss the owned modal by hiding it. A click that destroys or hides an
/// unowned target leaves no owner for the foreground to return to, so Windows
/// may activate any window; the dismissal is the click's observed effect.
///
/// So is a window of the same process that was not visible before the click,
/// owned or not: a chat's image viewer, an independent form, or the hidden
/// window behind a tray menu (#10297). `visible_before` is what
/// [`visible_windows`] returned right before the click.
pub(crate) fn foreground_after_click_matches(
    target: ForegroundTarget,
    visible_before: &[u64],
    actual: u64,
) -> bool {
    foreground_matches(target, actual, Some(visible_before))
}

/// The visible top-level windows of `pid`, titled or not.
pub(crate) fn visible_windows(pid: u32) -> Vec<u64> {
    let mut found = Vec::new();
    for_each_visible_window(|owner, hwnd| {
        if owner == pid {
            found.push(hwnd.0 as u64);
        }
    });
    found
}

/// Titled top-level window owners, without fetching titles or DWM bounds.
pub(crate) fn visible_app_owners() -> Vec<(u32, u64)> {
    let mut owners = Vec::new();
    for_each_visible_window(|pid, hwnd| {
        if pid != 0 && unsafe { GetWindowTextLengthW(hwnd) } > 0 {
            owners.push((pid, hwnd.0 as u64));
        }
    });
    owners
}

fn for_each_visible_window<F: FnMut(u32, HWND)>(mut callback: F) {
    unsafe extern "system" fn visit<F: FnMut(u32, HWND)>(hwnd: HWND, data: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let callback = &mut *(data.0 as *mut F);
            callback(pid, hwnd);
        }
        TRUE
    }
    // SAFETY: EnumWindows invokes the callback synchronously and serially.
    // The callback and any data it borrows live through the call.
    let _ = unsafe { EnumWindows(Some(visit::<F>), LPARAM(&mut callback as *mut F as isize)) };
}

/// When `thread` (or the foreground thread when `thread == 0`) is actively in
/// menu mode, return the top-level root HWND of its `hwndMenuOwner`.
fn active_menu_owner_root_for_thread(thread: u32) -> Option<u64> {
    use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT, GUI_SYSTEMMENUMODE};
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a writable struct of the declared size.
    unsafe {
        if GetGUIThreadInfo(thread, &mut info).is_err() {
            return None;
        }
        let menu_flags = GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE;
        if (info.flags & menu_flags).0 == 0 || info.hwndMenuOwner.0.is_null() {
            return None;
        }
        let root = GetAncestor(info.hwndMenuOwner, GA_ROOT);
        let resolved = if root.0.is_null() {
            info.hwndMenuOwner
        } else {
            root
        };
        (!resolved.0.is_null()).then_some(resolved.0 as usize as u64)
    }
}

/// When `menu_hwnd`'s GUI thread is actively in menu mode, return the top-level
/// root HWND of its `hwndMenuOwner`.
pub(crate) fn active_menu_owner_root(menu_hwnd: u64) -> Option<u64> {
    let hwnd = HWND(menu_hwnd as *mut _);
    if hwnd.0.is_null() {
        return None;
    }
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    (thread != 0)
        .then(|| active_menu_owner_root_for_thread(thread))
        .flatten()
}

/// Fast check for whether `target`'s UI thread or the foreground thread is
/// currently in menu mode for `target`. Avoids enumerating top-level windows
/// on `get_window_state` when no menu is open.
pub(crate) fn target_has_active_menu(target: u64) -> bool {
    target != 0
        && (active_menu_owner_root(target) == Some(target)
            || active_menu_owner_root_for_thread(0) == Some(target))
}

/// Whether `hwnd` has a direct `SHELLDLL_DefView` child (Explorer's desktop
/// icon view container).
pub(crate) fn has_shell_defview_child(hwnd: u64) -> bool {
    let parent = HWND(hwnd as *mut _);
    if parent.0.is_null() {
        return false;
    }
    // SAFETY: `parent` is non-null and the class name is a null-terminated UTF-16 literal.
    unsafe {
        FindWindowExW(
            Some(parent),
            None,
            windows::core::w!("SHELLDLL_DefView"),
            PCWSTR::null(),
        )
    }
    .is_ok_and(|child| !child.0.is_null())
}

/// Whether `hwnd` is a `WorkerW` window directly hosting `SHELLDLL_DefView`.
pub(crate) fn is_desktop_worker_host(hwnd: u64) -> bool {
    hwnd != 0
        && crate::foreground_hit::is_desktop_worker_class(&window_class_name(HWND(hwnd as *mut _)))
        && has_shell_defview_child(hwnd)
}

/// Whether the thread of `hwnd` is showing a menu.
fn shows_menu(hwnd: HWND) -> bool {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a writable struct of the declared size.
    unsafe {
        let thread = GetWindowThreadProcessId(hwnd, None);
        thread != 0
            && GetGUIThreadInfo(thread, &mut info).is_ok()
            && (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0
    }
}

/// The window that owns `hwnd` (`GW_OWNER`), which is a dialog's main window.
/// `None` for an unowned top-level window or one that no longer exists.
pub(crate) fn window_owner(hwnd: u64) -> Option<u64> {
    let owner = unsafe { GetWindow(HWND(hwnd as *mut _), GW_OWNER) }.ok()?;
    (!owner.0.is_null()).then_some(owner.0 as usize as u64)
}

/// Visible, titled windows `owner` directly owns (its dialogs), as
/// `(window_id, title)`. These are separate `window_id`s in `list_windows`
/// whose UIA elements appear in the owner's tree.
pub(crate) fn owned_windows(owner: u64) -> Vec<(u64, String)> {
    enumerate_via_enum_windows(WindowFilter::OwnedBy(owner))
        .into_iter()
        .filter(|window| window_owner(window.hwnd) == Some(owner))
        .map(|window| (window.hwnd, window.title))
        .collect()
}

/// Whether `hwnd` is destroyed or hidden.
pub(crate) fn window_closed_or_hidden(hwnd: u64) -> bool {
    let native = HWND(hwnd as *mut _);
    !unsafe { IsWindow(Some(native)) }.as_bool() || !unsafe { IsWindowVisible(native) }.as_bool()
}

fn foreground_matches(
    target: ForegroundTarget,
    actual: u64,
    visible_before_click: Option<&[u64]>,
) -> bool {
    let after_click = visible_before_click.is_some();
    let current_target_pid = window_owner_pid(target.hwnd);
    let actual_pid = window_owner_pid(actual);
    let actual_hwnd = HWND(actual as *mut _);
    let actual_visible = actual_pid.is_some() && unsafe { IsWindowVisible(actual_hwnd) }.as_bool();
    let ownership_reaches_target = target.hwnd != actual
        && owner_chain_reaches_target(target.hwnd, actual, |hwnd| {
            let owner = unsafe { GetWindow(HWND(hwnd as *mut _), GW_OWNER) }
                .ok()
                .unwrap_or_default();
            (!owner.0.is_null()).then_some(owner.0 as usize as u64)
        });

    let target_dismissed = target_dismissed(
        current_target_pid,
        target.pid,
        after_click && !unsafe { IsWindowVisible(HWND(target.hwnd as *mut _)) }.as_bool(),
    );

    post_action_foreground_allowed(PostActionForegroundRelation {
        exact_match: target.hwnd == actual,
        target_identity_live: current_target_pid == Some(target.pid),
        target_dismissed,
        actual_live: actual_pid.is_some(),
        actual_visible,
        same_pid: actual_pid == Some(target.pid),
        ownership_reaches_target,
        actual_is_prior_owner: target.owner == Some(actual),
        click_dismissed_unowned_target: after_click && target_dismissed && target.owner.is_none(),
        opened_by_click: visible_before_click.is_some_and(|before| {
            // A tray menu is shown by a window that itself stays hidden.
            !before.contains(&actual) && (actual_visible || shows_menu(actual_hwnd))
        }),
    })
}

fn read_window_title(hwnd: HWND) -> String {
    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (title_len + 1) as usize];
    let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if copied <= 0 {
        return String::new();
    }
    let len = (copied as usize).min(buf.len());
    let len = buf[..len].iter().position(|&c| c == 0).unwrap_or(len);
    let title = String::from_utf16_lossy(&buf[..len]);
    if title.trim().is_empty() {
        String::new()
    } else {
        title
    }
}

fn untitled_window_is_listable(
    has_owner: bool,
    style: u32,
    ex_style: u32,
    class_name: &str,
) -> bool {
    !has_owner
        && (style & WS_CHILD.0) == 0
        && (ex_style & WS_EX_TOOLWINDOW.0) == 0
        && !["WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"]
            .iter()
            .any(|shell| class_name.eq_ignore_ascii_case(shell))
}

fn untitled_hwnd_allowed(hwnd: HWND) -> bool {
    let has_owner = window_owner(hwnd.0 as u64).is_some();
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    untitled_window_is_listable(has_owner, style, ex_style, &window_class_name(hwnd))
}

fn window_info_by_handle(hwnd: u64) -> Option<WindowInfo> {
    let native = HWND(hwnd as *mut _);
    let minimized = unsafe { IsIconic(native) }.as_bool();
    window_info_with_state(hwnd, minimized, window_is_cloaked(native), true)
}

fn window_info_with_state(
    hwnd: u64,
    minimized: bool,
    cloaked: Option<bool>,
    allow_untitled: bool,
) -> Option<WindowInfo> {
    let native = HWND(hwnd as *mut _);
    let pid = window_owner_pid(hwnd)?;
    if !unsafe { IsWindowVisible(native) }.as_bool() {
        return None;
    }
    let title = read_window_title(native);
    if title.is_empty() && (!allow_untitled || minimized || !untitled_hwnd_allowed(native)) {
        return None;
    }
    let (x, y, width, height) = get_window_bounds(native);
    let is_on_screen = window_is_on_screen(minimized, cloaked, width, height);
    if title.is_empty() && !is_on_screen {
        return None;
    }
    Some(WindowInfo {
        hwnd,
        pid,
        title,
        x,
        y,
        width,
        height,
        is_on_screen,
        minimized,
    })
}

pub(crate) fn list_windows_via_win32(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    enumerate_via_enum_windows(WindowFilter::Process(filter_pid))
}

/// Filter before reading titles and DWM bounds. A focused lookup still
/// follows the complete desktop Z order, including minimized windows.
fn enumerate_via_enum_windows(filter: WindowFilter) -> Vec<WindowInfo> {
    let state = EnumState {
        filter,
        windows: Mutex::new(Vec::new()),
    };
    let state_ptr = &state as *const EnumState as isize;
    unsafe {
        let _ = EnumWindows(Some(enum_windows_cb), LPARAM(state_ptr));
    }
    state.windows.into_inner().unwrap()
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &*(lparam.0 as *const EnumState);

    // Invisible helper windows are not user-addressable. Iconic windows are:
    // retain them with explicit state so callers can restore them.
    if IsWindowVisible(hwnd).0 == 0 {
        return TRUE;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if !state.filter.accepts(pid, || window_owner(hwnd.0 as u64)) {
        return TRUE;
    }
    let minimized = IsIconic(hwnd).0 != 0;

    let title = read_window_title(hwnd);
    let allow_untitled = state.filter.allows_untitled();
    if title.is_empty() && (!allow_untitled || minimized || !untitled_hwnd_allowed(hwnd)) {
        return TRUE;
    }

    // Get bounds — prefer DWM extended frame bounds (includes shadow), fallback to GetWindowRect.
    let (x, y, w, h) = get_window_bounds(hwnd);
    let cloaked = window_is_cloaked(hwnd);
    let is_on_screen = window_is_on_screen(minimized, cloaked, w, h);
    if title.is_empty() && !is_on_screen {
        return TRUE;
    }

    state.windows.lock().unwrap().push(WindowInfo {
        hwnd: hwnd.0 as u64,
        pid,
        title,
        x,
        y,
        width: w,
        height: h,
        is_on_screen,
        minimized,
    });

    TRUE
}

fn get_window_bounds(hwnd: HWND) -> (i32, i32, i32, i32) {
    unsafe {
        let mut rect = RECT::default();
        // Try DwmGetWindowAttribute for accurate bounds (excludes drop shadow on W11).
        let ok = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        if ok.is_err() {
            // Fallback to GetWindowRect.
            let _ = GetWindowRect(hwnd, &mut rect);
        }
        (
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        )
    }
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

impl crate::packaged_launch::LaunchWindow for WindowInfo {
    fn hwnd(&self) -> u64 {
        self.hwnd
    }

    fn pid(&self) -> u32 {
        self.pid
    }

    fn is_on_screen(&self) -> bool {
        self.is_on_screen
    }

    fn is_minimized(&self) -> bool {
        self.minimized
    }
}

struct Win32PackagedPollOps;

impl crate::packaged_launch::PackagedPollOps<WindowInfo> for Win32PackagedPollOps {
    fn resolve_host_frame(&mut self, app_pid: u32) -> Option<WindowInfo> {
        resolve_uwp_host_window(app_pid)
    }

    fn list_pid_windows(&mut self, pid: u32) -> Vec<WindowInfo> {
        list_windows(Some(pid))
    }

    fn list_all_windows(&mut self) -> Vec<WindowInfo> {
        list_windows(None)
    }

    fn descendant_pids(&mut self, root_pid: u32) -> Vec<u32> {
        super::apps::list_descendants(root_pid)
    }

    fn window_class(&mut self, hwnd: u64) -> String {
        window_class_name(HWND(hwnd as *mut _))
    }

    fn hosted_app_pid(&mut self, host_pid: u32, frame_hwnd: u64) -> Option<u32> {
        hosted_app_pid(host_pid, frame_hwnd)
    }

    fn process_aumid(&mut self, pid: u32) -> Option<String> {
        super::apps::process_package_identity(pid).app_user_model_id
    }

    fn is_process_exited(&mut self, pid: u32) -> bool {
        super::apps::is_process_exited(pid)
    }

    fn is_window_uncloaked(&mut self, hwnd: u64) -> bool {
        window_is_cloaked(HWND(hwnd as *mut _)) == Some(false)
    }
}

/// Reuse an already-running, OS-attested packaged-app instance matching `aumid`
/// when `policy` permits it; otherwise snapshot pre-launch top-level HWNDs from
/// the same listing and invoke `launch_uwp` (#9430).
pub(crate) fn launch_or_reuse_packaged_app(
    aumid: &str,
    args: &str,
    policy: crate::packaged_launch::PackagedReusePolicy,
) -> windows::core::Result<crate::packaged_launch::PackagedActivation<WindowInfo>> {
    let mut ops = Win32PackagedPollOps;
    crate::packaged_launch::reuse_or_activate_packaged(aumid, policy, &mut ops, || {
        crate::launch_uwp::launch_uwp(aumid, args)
    })
}

/// Run one packaged-app launch poll across hosted frames, directly owned
/// windows, transitive descendants, and OS-attested same-AUMID sibling
/// processes so standalone, framed, and brokered launches stop waiting as soon
/// as their window appears (#9740).
pub(crate) fn probe_packaged_launch_windows(
    activated_pid: u32,
    aumid: &str,
    pre_launch_hwnds: &HashSet<u64>,
) -> crate::packaged_launch::PackagedPollOutcome<WindowInfo> {
    let request = crate::packaged_launch::PackagedPollRequest {
        activated_pid,
        aumid,
        pre_launch_hwnds,
    };
    let mut ops = Win32PackagedPollOps;
    crate::packaged_launch::poll_packaged_launch_once(&request, &mut ops)
}

/// Resolve a packaged-app (UWP) process id to the `ApplicationFrameWindow`
/// that actually hosts it.
///
/// ## Why this exists
///
/// `IApplicationActivationManager::ActivateApplication` (see `launch_uwp`)
/// returns the **real** packaged-app pid — e.g. `CalculatorApp.exe`,
/// `SystemSettings.exe`. But a modern UWP app's *top-level* window is not
/// owned by that process. `ApplicationFrameHost.exe` owns the top-level
/// `ApplicationFrameWindow` (title bar, caption, the HWND a user drags); the
/// app's own process only owns a `Windows.UI.Core.CoreWindow` reparented
/// *inside* that frame as a child. Consequences:
///
/// - `list_windows(Some(app_pid))` is **empty** — the app process owns no
///   top-level window, and the frame's `GetWindowThreadProcessId` reports the
///   AFH pid, not `app_pid`.
/// - One `ApplicationFrameHost.exe` pid hosts **many** unrelated UWP apps, so
///   the AFH pid alone is not an app identity — only the specific frame HWND
///   disambiguates.
///
/// So after a UWP launch, the handles a caller must actually drive are
/// `(frame_hwnd, afh_pid)` — NOT the `(app_pid, …)` pair `launch_app` would
/// otherwise report, which resolves to no window at all.
///
/// ## How the mapping is made
///
/// The stable identity link is process ownership of the hosted child: AFH
/// reparents the app's `CoreWindow` under the frame, and that child window's
/// `GetWindowThreadProcessId` reports the **app** pid (the child stays owned
/// by the app process even though it lives under the AFH frame). We therefore
/// walk every visible, uncloaked top-level `ApplicationFrameWindow` in z-order,
/// verify via [`hosted_app_pid`] that it is owned by the trusted system
/// `ApplicationFrameHost.exe` and hosts a `CoreWindow` child whose process id
/// equals `app_pid` (and differs from the host pid), require a non-empty title,
/// and return the first match. This keys off OS-level window parentage rather
/// than a raw HWND/pid the caller cached, so it stays correct across the HWND
/// churn UWP activations exhibit in the first moments after launch.
///
/// Returns `None` if no hosting frame is found yet (the frame can lag the
/// process by a few hundred ms — callers should retry) or if `app_pid` is 0
/// (brokered activations that report no pid; not resolvable by this path).
pub fn resolve_uwp_host_window(app_pid: u32) -> Option<WindowInfo> {
    if app_pid == 0 {
        return None;
    }

    struct FrameScan {
        /// pid we're hunting for among each frame's hosted `CoreWindow` child.
        target_app_pid: u32,
        /// Populated with the first verified hosting frame's metadata.
        matched_frame: Option<WindowInfo>,
    }

    // Outer pass: every visible, non-iconic, uncloaked `ApplicationFrameWindow`
    // in z-order. Verify `hosted_app_pid` (trusted `<System32>\ApplicationFrameHost.exe`
    // owner + `CoreWindow` child with `child_pid != host_pid`) inside the
    // callback so a spoofed or untitled frame higher in z-order cannot shadow
    // the real frame.
    unsafe extern "system" fn frame_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let scan = &mut *(lparam.0 as *mut FrameScan);

        if IsWindowVisible(hwnd).0 == 0 || IsIconic(hwnd).0 != 0 {
            return TRUE;
        }
        // Only uncloaked ApplicationFrameHost frames host active UWP
        // CoreWindows; skip the rest cheaply before paying for host/child
        // verification (suspended/closed frames remain visible but cloaked).
        if window_class_name(hwnd) != crate::packaged_launch::APPLICATION_FRAME_WINDOW_CLASS
            || window_is_cloaked(hwnd) == Some(true)
        {
            return TRUE;
        }

        let mut afh_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut afh_pid));
        let frame_hwnd = hwnd.0 as u64;
        if afh_pid == 0 || hosted_app_pid(afh_pid, frame_hwnd) != Some(scan.target_app_pid) {
            return TRUE;
        }

        // Build `WindowInfo` via `window_info_with_state` so empty or
        // whitespace-only titles are rejected and `is_on_screen` is computed
        // through `window_is_on_screen(false, Some(false), w, h)`.
        if let Some(info) = window_info_with_state(frame_hwnd, false, Some(false), false)
            .filter(|w| w.pid == afh_pid)
        {
            scan.matched_frame = Some(info);
            return windows::Win32::Foundation::FALSE; // stop enumerating frames
        }
        TRUE
    }

    let mut scan = FrameScan {
        target_app_pid: app_pid,
        matched_frame: None,
    };
    unsafe {
        let _ = EnumWindows(Some(frame_cb), LPARAM(&mut scan as *mut FrameScan as isize));
    }

    scan.matched_frame
}

/// Resolve the real packaged-app process hosted by a specific
/// `ApplicationFrameWindow`.
///
/// An ApplicationFrameHost pid is shared by unrelated apps, so callers must
/// provide the frame HWND as well as the host pid. The hosted CoreWindow child
/// retains ownership by the packaged app process and supplies the identity we
/// need for attribution.
pub fn resolve_uwp_app_pid(host_pid: u32, frame_hwnd: u64) -> Option<u32> {
    let frame = HWND(frame_hwnd as *mut _);
    if unsafe { IsWindow(Some(frame)) }.0 == 0
        || window_class_name(frame) != "ApplicationFrameWindow"
    {
        return None;
    }

    let mut owner_pid = 0;
    unsafe { GetWindowThreadProcessId(frame, Some(&mut owner_pid)) };
    if owner_pid != host_pid {
        return None;
    }

    struct ChildScan {
        host_pid: u32,
        app_pid: Option<u32>,
    }

    unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let scan = &mut *(lparam.0 as *mut ChildScan);
        let mut child_pid = 0;
        GetWindowThreadProcessId(child, Some(&mut child_pid));
        if child_pid != 0
            && child_pid != scan.host_pid
            && window_class_name(child) == "Windows.UI.Core.CoreWindow"
        {
            scan.app_pid = Some(child_pid);
            return windows::Win32::Foundation::FALSE;
        }
        TRUE
    }

    let mut scan = ChildScan {
        host_pid,
        app_pid: None,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(frame),
            Some(child_cb),
            LPARAM(&mut scan as *mut ChildScan as isize),
        );
    }
    scan.app_pid
}

/// The packaged app a frame hosts, for capability-manifest identity.
///
/// Only the system's own `ApplicationFrameHost.exe` is trusted to host apps,
/// so another process cannot borrow an app's identity by giving its own
/// window the frame class and reparenting that app's window under it.
pub(crate) fn hosted_app_pid(host_pid: u32, frame_hwnd: u64) -> Option<u32> {
    let host = super::apps::process_executable_path(host_pid)?;
    let trusted = system_directory()?.join("ApplicationFrameHost.exe");
    if !host.eq_ignore_ascii_case(&trusted.to_string_lossy()) {
        return None;
    }
    resolve_uwp_app_pid(host_pid, frame_hwnd)
}

fn system_directory() -> Option<std::path::PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer outlives the call, which reports the size it needs.
    let length = unsafe {
        windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(&mut buffer))
    };
    let path = buffer
        .get(..length as usize)
        .filter(|path| !path.is_empty())?;
    Some(String::from_utf16_lossy(path).into())
}

fn trusted_windows_directory() -> Option<String> {
    use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

    // Query the shared Windows directory from the OS rather than `SYSTEMROOT`
    // or a per-user Terminal Services override; fail closed on error.
    let mut buffer = vec![0u16; 32_768];
    let length = unsafe { GetSystemWindowsDirectoryW(Some(buffer.as_mut_slice())) } as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let dir = std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..length]));
    let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
    canonical.to_str().map(str::to_owned)
}

/// Only the system's own `<WindowsDir>\explorer.exe` is trusted for a
/// `CabinetWClass` handoff, preventing another process that registers the same
/// window class from being resolved as File Explorer.
fn is_explorer_cabinet_window(hwnd: HWND, expected_pid: Option<u32>, windows_dir: &str) -> bool {
    let class = crate::explorer_handoff::EXPLORER_WINDOW_CLASS;
    if window_class_name(hwnd) != class || window_is_cloaked(hwnd) == Some(true) {
        return false;
    }
    let raw_hwnd = hwnd.0 as usize as u64;
    crate::explorer_handoff::is_verified_explorer_owner_with(
        window_owner_pid(raw_hwnd),
        expected_pid,
        windows_dir,
        super::apps::process_executable_path,
        |pid| window_owner_pid(raw_hwnd) == Some(pid) && window_class_name(hwnd) == class,
    )
}

/// Snapshot visible, uncloaked top-level `CabinetWClass` handles owned by
/// `<WindowsDir>\explorer.exe` before launching `explorer.exe`. Returns `None`
/// if the Windows directory or `EnumWindows` cannot be queried so callers fail
/// closed instead of mistaking a pre-existing window for the new one.
pub(crate) fn snapshot_visible_explorer_windows() -> Option<HashSet<u64>> {
    struct SnapshotState {
        windows_dir: String,
        hwnds: HashSet<u64>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut SnapshotState);
        if IsWindowVisible(hwnd).0 != 0
            && is_explorer_cabinet_window(hwnd, None, &state.windows_dir)
        {
            state.hwnds.insert(hwnd.0 as usize as u64);
        }
        TRUE
    }
    let mut state = SnapshotState {
        windows_dir: trusted_windows_directory()?,
        hwnds: HashSet::new(),
    };
    unsafe { EnumWindows(Some(cb), LPARAM(&mut state as *mut SnapshotState as isize)) }.ok()?;
    Some(state.hwnds)
}

/// Select newly opened File Explorer windows from a front-to-back listing,
/// binding to the frontmost matching window's owning pid.
fn select_new_explorer_windows(
    windows: Vec<WindowInfo>,
    pre_launch_hwnds: &HashSet<u64>,
    mut is_explorer_cabinet: impl FnMut(&WindowInfo) -> bool,
) -> Option<(u32, Vec<WindowInfo>)> {
    let mut new_windows = windows
        .into_iter()
        .filter(|w| !pre_launch_hwnds.contains(&w.hwnd) && is_explorer_cabinet(w));
    let first = new_windows.next()?;
    let owner_pid = first.pid;
    let mut owned = vec![first];
    owned.extend(new_windows.filter(|w| w.pid == owner_pid));
    Some((owner_pid, owned))
}

/// Find newly opened, uncloaked `CabinetWClass` window(s) owned by
/// `<WindowsDir>\explorer.exe` after a delegating `explorer.exe` launch.
pub(crate) fn find_new_explorer_windows(
    pre_launch_hwnds: &HashSet<u64>,
) -> Option<(u32, Vec<WindowInfo>)> {
    let windows_dir = trusted_windows_directory()?;
    select_new_explorer_windows(list_windows_via_win32(None), pre_launch_hwnds, |w| {
        is_explorer_cabinet_window(HWND(w.hwnd as *mut _), Some(w.pid), &windows_dir)
    })
}

#[cfg(test)]
mod exact_window_tests {
    use super::{
        exact_window_from_probe, lookup_window_for_pid_with, merge_top_level_windows,
        owner_chain_reaches_target, post_action_foreground_allowed, select_new_explorer_windows,
        target_dismissed, untitled_window_is_listable, window_is_on_screen, PidWindowLookup,
        PostActionForegroundRelation, WindowFilter, WindowInfo,
    };
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use windows::Win32::UI::WindowsAndMessaging::{WS_CHILD, WS_EX_LAYERED, WS_EX_TOOLWINDOW};

    fn window(pid: u32, hwnd: u64) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid,
            title: "Exact target".into(),
            x: 0,
            y: 0,
            width: 100,
            height: 100,
            is_on_screen: true,
            minimized: false,
        }
    }

    #[test]
    fn explorer_selection_excludes_pre_existing_and_non_explorer_windows() {
        let pre = HashSet::from([0x1001, 0x1002]);
        let listed = vec![
            window(999, 0x3001),
            window(4567, 0x2003),
            window(4567, 0x1001),
            window(4567, 0x1002),
        ];
        let (pid, wins) = select_new_explorer_windows(listed, &pre, |w| w.pid == 4567).unwrap();
        assert_eq!(pid, 4567);
        assert_eq!(
            wins.into_iter().map(|w| w.hwnd).collect::<Vec<_>>(),
            [0x2003]
        );
        assert!(select_new_explorer_windows(
            vec![window(4567, 0x1001), window(999, 0x3001)],
            &pre,
            |w| w.pid == 4567
        )
        .is_none());
    }

    #[test]
    fn explorer_selection_binds_to_frontmost_owner_pid() {
        let pre = HashSet::from([0x1001]);
        let listed = vec![
            window(6789, 0x2004),
            window(4567, 0x2005),
            window(6789, 0x2006),
        ];
        let (pid, wins) =
            select_new_explorer_windows(listed, &pre, |w| matches!(w.pid, 4567 | 6789)).unwrap();
        assert_eq!(pid, 6789);
        assert_eq!(
            wins.into_iter().map(|w| w.hwnd).collect::<Vec<_>>(),
            [0x2004, 0x2006]
        );
    }

    #[test]
    fn pid_window_lookup_skips_full_enumeration_on_exact_hit() {
        let found = lookup_window_for_pid_with(
            42,
            0x1234,
            |pid, hwnd| Some(window(pid, hwnd)),
            || panic!("exact hit must not enumerate the desktop"),
        );
        assert!(matches!(found, PidWindowLookup::Found(w) if w.hwnd == 0x1234 && w.pid == 42));
    }

    #[test]
    fn pid_window_lookup_falls_back_for_a_window_only_the_full_listing_finds() {
        let calls = AtomicUsize::new(0);
        let found = lookup_window_for_pid_with(
            42,
            0x1234,
            |_, _| None,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                vec![window(7, 0x9999), window(42, 0x1234)]
            },
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(found, PidWindowLookup::Found(w) if w.hwnd == 0x1234));
    }

    #[test]
    fn pid_window_lookup_reports_other_pid_and_missing() {
        let other = lookup_window_for_pid_with(42, 0x1234, |_, _| None, || vec![window(7, 0x1234)]);
        assert!(matches!(other, PidWindowLookup::OtherPid(7)));

        let missing = lookup_window_for_pid_with(42, 0x1234, |_, _| None, Vec::new);
        assert!(matches!(missing, PidWindowLookup::Missing));
    }

    #[test]
    fn process_filter_skips_unrelated_windows_but_owner_filter_keeps_foreign_dialogs() {
        use super::WindowFilter::{OwnedBy, Process};
        let unused = || panic!("PID filtering needs no owner lookup");
        assert!(Process(None).accepts(42, unused));
        assert!(Process(Some(42)).accepts(42, unused));
        assert!(!Process(Some(42)).accepts(7, unused));
        assert!(OwnedBy(0x1234).accepts(7, || Some(0x1234)));
        assert!(!OwnedBy(0x1234).accepts(42, || Some(0x4321)));
        assert!(!OwnedBy(0x1234).accepts(42, || None));
    }

    #[test]
    fn skipped_top_level_windows_are_appended_after_enum_windows_order() {
        let merged = merge_top_level_windows(
            vec![window(1, 0x30), window(2, 0x10)],
            vec![0x10, 0x20, 0x30, 0x40, 0x50],
            |hwnd| (hwnd != 0x40).then(|| window(3, hwnd)),
        );
        let order: Vec<_> = merged.iter().map(|w| (w.hwnd, w.pid)).collect();
        assert_eq!(order, [(0x30, 1), (0x10, 2), (0x20, 3), (0x50, 3)]);
    }

    #[test]
    fn exact_lookup_probes_only_the_requested_native_handle() {
        let calls = AtomicUsize::new(0);
        let found = exact_window_from_probe(42, 0x1234, |hwnd| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(hwnd, 0x1234);
            Some(window(42, hwnd))
        });

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(found.map(|window| window.hwnd), Some(0x1234));
    }

    #[test]
    fn exact_lookup_rejects_wrong_pid_or_handle() {
        assert!(exact_window_from_probe(42, 7, |_| Some(window(43, 7))).is_none());
        assert!(exact_window_from_probe(42, 7, |_| Some(window(42, 8))).is_none());
    }

    fn relation(
        exact_match: bool,
        same_pid: bool,
        ownership_reaches_target: bool,
    ) -> PostActionForegroundRelation {
        PostActionForegroundRelation {
            exact_match,
            target_identity_live: true,
            target_dismissed: false,
            actual_live: true,
            actual_visible: true,
            same_pid,
            ownership_reaches_target,
            actual_is_prior_owner: false,
            click_dismissed_unowned_target: false,
            opened_by_click: false,
        }
    }

    /// #10297: `new Form().Show()`, a chat's image viewer or a tray menu.
    #[test]
    fn an_unowned_window_the_click_opened_in_the_same_process_is_allowed() {
        let mut opened = relation(false, true, false);
        assert!(!post_action_foreground_allowed(opened));
        opened.opened_by_click = true;
        assert!(post_action_foreground_allowed(opened));
        // The window behind a tray menu is hidden.
        opened.actual_visible = false;
        assert!(post_action_foreground_allowed(opened));
        // Another process came to the front by itself.
        opened.same_pid = false;
        assert!(!post_action_foreground_allowed(opened));
        opened.same_pid = true;
        opened.actual_live = false;
        assert!(!post_action_foreground_allowed(opened));
    }

    #[test]
    fn exact_or_owned_modal_foreground_is_allowed() {
        assert!(post_action_foreground_allowed(relation(true, true, false)));
        assert!(post_action_foreground_allowed(relation(false, true, true)));
    }

    #[test]
    fn nested_owned_popup_chain_reaches_exact_target() {
        let owners = [(30, 20), (20, 10)];
        assert!(owner_chain_reaches_target(10, 30, |hwnd| {
            owners
                .iter()
                .find_map(|(child, owner)| (*child == hwnd).then_some(*owner))
        }));
    }

    #[test]
    fn unrelated_same_pid_sibling_and_foreign_foreground_are_denied() {
        assert!(!post_action_foreground_allowed(relation(
            false, true, false
        )));
        assert!(!post_action_foreground_allowed(relation(
            false, false, true
        )));
        assert!(!owner_chain_reaches_target(10, 30, |hwnd| {
            (hwnd == 30).then_some(40)
        }));
    }

    #[test]
    fn dismissed_owned_modal_may_return_to_its_snapshotted_owner_only() {
        let mut dismissed = relation(false, true, false);
        dismissed.target_identity_live = false;
        dismissed.target_dismissed = true;
        dismissed.actual_is_prior_owner = true;
        assert!(post_action_foreground_allowed(dismissed));

        dismissed.actual_is_prior_owner = false;
        assert!(!post_action_foreground_allowed(dismissed));

        dismissed.actual_is_prior_owner = true;
        dismissed.same_pid = false;
        assert!(!post_action_foreground_allowed(dismissed));
    }

    #[test]
    fn click_that_dismisses_an_unowned_target_accepts_any_foreground() {
        let mut closed = relation(false, false, false);
        closed.target_identity_live = false;
        closed.target_dismissed = true;
        closed.actual_live = false;
        closed.actual_visible = false;
        assert!(!post_action_foreground_allowed(closed));
        closed.click_dismissed_unowned_target = true;
        assert!(post_action_foreground_allowed(closed));
    }

    #[test]
    fn destroyed_or_hidden_same_target_counts_as_dismissed() {
        assert!(target_dismissed(None, 42, false));
        assert!(target_dismissed(Some(42), 42, true));
        assert!(!target_dismissed(Some(42), 42, false));
        assert!(!target_dismissed(Some(43), 42, true));
    }

    #[test]
    fn stale_reused_invisible_or_cyclic_foreground_is_denied() {
        let mut stale = relation(false, true, true);
        stale.target_identity_live = false;
        assert!(!post_action_foreground_allowed(stale));
        stale.target_identity_live = true;
        stale.actual_live = false;
        assert!(!post_action_foreground_allowed(stale));
        stale.actual_live = true;
        stale.actual_visible = false;
        assert!(!post_action_foreground_allowed(stale));
        assert!(!owner_chain_reaches_target(10, 30, |_| Some(30)));
    }

    #[test]
    fn cloaked_minimized_or_zero_area_windows_are_not_on_screen() {
        assert!(window_is_on_screen(false, Some(false), 1280, 720));
        assert!(window_is_on_screen(false, None, 1280, 720));
        assert!(!window_is_on_screen(true, Some(false), 1280, 720));
        assert!(!window_is_on_screen(false, Some(true), 1920, 1080));
        assert!(!window_is_on_screen(false, Some(false), 396, 0));
        assert!(!window_is_on_screen(false, Some(false), 0, 100));
        assert!(!window_is_on_screen(false, Some(false), -1, 100));
    }

    #[test]
    fn only_pid_scoped_listing_allows_untitled_windows() {
        assert!(WindowFilter::Process(Some(42)).allows_untitled());
        assert!(!WindowFilter::Process(None).allows_untitled());
        assert!(!WindowFilter::OwnedBy(7).allows_untitled());
    }

    #[test]
    fn untitled_filter_accepts_app_windows_and_rejects_noise() {
        assert!(untitled_window_is_listable(
            false,
            0,
            WS_EX_LAYERED.0,
            "HwndWrapper[Ruler;;1]"
        ));
        assert!(!untitled_window_is_listable(
            true,
            0,
            0,
            "HwndWrapper[Ruler;;1]"
        ));
        assert!(!untitled_window_is_listable(
            false,
            WS_CHILD.0,
            0,
            "HwndWrapper[Ruler;;1]"
        ));
        assert!(!untitled_window_is_listable(
            false,
            0,
            WS_EX_TOOLWINDOW.0,
            "HwndWrapper[Ruler;;1]"
        ));
        assert!(!untitled_window_is_listable(false, 0, 0, "workerw"));
        assert!(!untitled_window_is_listable(false, 0, 0, "Shell_TrayWnd"));
    }
}

#[cfg(test)]
mod hung_window_tests {
    use super::list_windows;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, PeekMessageW, RegisterClassW, MSG,
        PM_REMOVE, WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const HOST_ENV: &str = "CUA_TEST_HUNG_WINDOW_HOST";
    const TITLE: &str = "cua list_windows hung window";

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    /// Child-process half of the test below: shows a titled window, then
    /// stops pumping messages so it stays hung until the parent kills it.
    #[test]
    #[ignore = "spawned by list_windows_does_not_wait_on_a_hung_window"]
    fn hung_window_host() {
        if std::env::var_os(HOST_ENV).is_none() {
            return;
        }
        unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("CuaListWindowsHungHost"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class.lpszClassName,
                &windows::core::HSTRING::from(TITLE),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                400,
                300,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create hung window");
            let pumped = Instant::now();
            let mut msg = MSG::default();
            while pumped.elapsed() < Duration::from_millis(500) {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
            println!("hwnd={}", hwnd.0 as u64);
        }
        std::thread::sleep(Duration::from_secs(120));
    }

    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// #4906: listing windows must not wait on another process's window
    /// that has stopped answering messages, and must still list it.
    #[test]
    #[ignore = "shows a window on the interactive desktop; ci-rust-windows.yml selects it"]
    fn list_windows_does_not_wait_on_a_hung_window() {
        let host_test = module_path!()
            .split_once("::")
            .map(|(_, path)| format!("{path}::hung_window_host"))
            .expect("crate-qualified module path");
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args([host_test.as_str(), "--exact", "--ignored", "--nocapture"])
            .env(HOST_ENV, "1")
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn hung window host");
        let stdout = child.stdout.take().expect("host stdout");
        let _host = KillOnDrop(child);

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(hwnd) = line.strip_prefix("hwnd=") {
                    let _ = tx.send(hwnd.trim().parse::<u64>().expect("hwnd"));
                    return;
                }
            }
        });
        let hung = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("host window created");

        let started = Instant::now();
        let windows = list_windows(None);
        let elapsed = started.elapsed();

        let listed = windows
            .iter()
            .find(|w| w.hwnd == hung)
            .expect("the hung window is listed");
        assert_eq!(listed.title, TITLE);
        assert!(
            elapsed < Duration::from_secs(1),
            "list_windows took {elapsed:?} with a hung window on the desktop"
        );
    }

    #[test]
    #[ignore = "shows windows on the interactive desktop"]
    fn untitled_top_level_window_is_listed_and_noise_filtered() {
        use super::{lookup_window_for_pid, owned_windows, PidWindowLookup};
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{
            DestroyWindow, ShowWindow, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_POPUP,
        };

        struct Guard(HWND);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let mk = |ex, title: &str, parent| {
            let h = unsafe {
                let t = HSTRING::from(title);
                CreateWindowExW(
                    ex,
                    w!("STATIC"),
                    &t,
                    WS_POPUP,
                    40,
                    40,
                    240,
                    80,
                    parent,
                    None,
                    None,
                    None,
                )
            }
            .expect("create window");
            let _ = unsafe { ShowWindow(h, SW_SHOWNOACTIVATE) };
            Guard(h)
        };
        let (pid, na) = (std::process::id(), WS_EX_NOACTIVATE);
        let untitled = mk(na, "", None);
        let owned = mk(na, "", Some(untitled.0));
        let tool = mk(na | WS_EX_TOOLWINDOW, "", None);
        let dialog = mk(na, "Save As", Some(untitled.0));

        let wins = list_windows(Some(pid));
        let uid = untitled.0 .0 as u64;
        assert!(wins
            .iter()
            .any(|w| w.hwnd == uid && w.title.is_empty() && w.is_on_screen));
        assert!(
            matches!(lookup_window_for_pid(pid, uid), PidWindowLookup::Found(w) if w.hwnd == uid)
        );
        for id in [owned.0 .0 as u64, tool.0 .0 as u64] {
            assert!(wins.iter().all(|w| w.hwnd != id));
            assert!(matches!(
                lookup_window_for_pid(pid, id),
                PidWindowLookup::Missing
            ));
        }
        assert_eq!(
            owned_windows(uid),
            vec![(dialog.0 .0 as u64, "Save As".into())]
        );
    }
}
