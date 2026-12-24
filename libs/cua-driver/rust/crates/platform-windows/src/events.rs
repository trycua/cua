// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Out-of-context WinEvents are delivered on the installing thread.

use std::collections::{HashMap, HashSet, VecDeque};
#[cfg(target_os = "windows")]
use std::sync::{mpsc, Mutex, OnceLock};

#[cfg(target_os = "windows")]
use cua_driver_core::desktop_state::{desktop, Event, Window};
#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        WindowsAndMessaging::*,
    },
};

type RectBounds = (i32, i32, i32, i32);

/// Win32 `OBJID_CLIENT` (`-4`), kept target-independent so `FilterState` unit
/// tests run on non-Windows hosts.
const CLIENT_OBJECT_ID: i32 = -4;
/// Bound the unpaired suppressed-menu ledger if a client emits
/// `EVENT_SYSTEM_MENUSTART` without a matching `EVENT_SYSTEM_MENUEND`.
const MAX_SUPPRESSED_CLIENT_MENUS: usize = 64;

#[cfg(target_os = "windows")]
const _: () = assert!(CLIENT_OBJECT_ID == OBJID_CLIENT.0);

/// Whether a WinEvent targets a client-area MSAA/IAccessible2 descendant
/// (`OBJID_CLIENT` with a negative unique child ID).
///
/// Chromium and Electron emit these via `AXPlatformNodeWin` using
/// `-GetUniqueId()`. Electron's `AutofillPopupView` fires
/// `EVENT_SYSTEM_MENUSTART` followed synchronously by `EVENT_SYSTEM_MENUEND`
/// on an empty suggestion list whenever text is appended at the end of a field
/// or an already-focused `<input>` is clicked, even though no menu enters menu
/// mode and no popup remains open.
///
/// Native Win32 menus use `OBJID_MENU`, `OBJID_SYSMENU`, or `OBJID_WINDOW`
/// with `CHILDID_SELF` (`0`) and set `GUI_INMENUMODE` / `GUI_POPUPMENUMODE` /
/// `GUI_SYSTEMMENUMODE`. Real Chromium Views menus and ARIA menus still emit
/// `EVENT_SYSTEM_MENUPOPUPSTART` / `EVENT_SYSTEM_MENUPOPUPEND`, which are
/// never filtered here.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn is_client_descendant_menu(object: i32, child: i32) -> bool {
    object == CLIENT_OBJECT_ID && child < 0
}

#[derive(Default)]
struct FilterState {
    bounds: HashMap<u64, RectBounds>,
    known_visible: HashSet<u64>,
    suppressed_client_menus: VecDeque<(u64, i32)>,
}

impl FilterState {
    fn seed(&mut self, initial: impl IntoIterator<Item = (u64, Option<RectBounds>)>) {
        self.bounds.clear();
        self.known_visible.clear();
        self.suppressed_client_menus.clear();
        for (id, rect) in initial {
            if id != 0 {
                self.known_visible.insert(id);
                if let Some(rect) = rect {
                    self.bounds.insert(id, rect);
                }
            }
        }
    }

    /// Return `true` only when a newly visible top-level window was not already
    /// tracked as visible. Filters hidden IME/XAML/message-only helper HWNDs
    /// (`CreateWindowEx` without `WS_VISIBLE`), zero/1px helper windows,
    /// DWM-cloaked windows, and duplicate `CREATE`+`SHOW` notifications.
    fn record_open(&mut self, id: u64, rect: Option<RectBounds>) -> bool {
        if id == 0 {
            return false;
        }
        let Some(rect) = rect else {
            return false;
        };
        if rect.2 < 2 || rect.3 < 2 {
            return false;
        }
        if !self.known_visible.insert(id) {
            return false;
        }
        self.bounds.insert(id, rect);
        true
    }

    fn record_hide(&mut self, id: u64) {
        self.known_visible.remove(&id);
        self.bounds.remove(&id);
        self.suppressed_client_menus.retain(|&(win, _)| win != id);
    }

    /// Return `true` only when an `EVENT_SYSTEM_MENUSTART` should be published.
    /// Suppresses client-area MSAA descendant notifications (`OBJID_CLIENT`,
    /// `child < 0`) while the thread is not in Win32 menu mode, and remembers
    /// `(id, child)` so its matching `EVENT_SYSTEM_MENUEND` is dropped too.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn record_menu_start(&mut self, id: u64, object: i32, child: i32, in_menu_mode: bool) -> bool {
        if is_client_descendant_menu(object, child) && !in_menu_mode {
            if self.suppressed_client_menus.len() >= MAX_SUPPRESSED_CLIENT_MENUS {
                self.suppressed_client_menus.pop_front();
            }
            self.suppressed_client_menus.push_back((id, child));
            return false;
        }
        true
    }

    /// Return `true` only when an `EVENT_SYSTEM_MENUEND` should be published.
    /// Drops only ends paired with a suppressed start; never gates on
    /// `GetGUIThreadInfo`, because Win32 clears menu mode as a menu closes.
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn record_menu_end(&mut self, id: u64, object: i32, child: i32) -> bool {
        if is_client_descendant_menu(object, child) {
            if let Some(pos) = self
                .suppressed_client_menus
                .iter()
                .rposition(|&entry| entry == (id, child))
            {
                self.suppressed_client_menus.remove(pos);
                return false;
            }
        }
        true
    }

    /// Return `true` only when a visible window's bounding rectangle changed
    /// since the last observation (filtering non-geometric `LOCATIONCHANGE`
    /// notifications fired during focus or text-layout updates).
    fn record_geometry(&mut self, id: u64, current: Option<RectBounds>) -> bool {
        let Some(rect) = current else {
            return true;
        };
        match self.bounds.insert(id, rect) {
            Some(prev) => prev != rect,
            None => true,
        }
    }
}

#[cfg(target_os = "windows")]
fn filter_state() -> &'static Mutex<FilterState> {
    static STATE: OnceLock<Mutex<FilterState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(FilterState::default()))
}

#[cfg(target_os = "windows")]
fn raw_window_bounds(hwnd: HWND) -> Option<RectBounds> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some((
        rect.left,
        rect.top,
        rect.right.saturating_sub(rect.left),
        rect.bottom.saturating_sub(rect.top),
    ))
}

#[cfg(target_os = "windows")]
fn visible_window_bounds(hwnd: HWND) -> Option<RectBounds> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }
    if crate::win32::windows::window_is_cloaked(hwnd) == Some(true) {
        return None;
    }
    raw_window_bounds(hwnd).filter(|&(_, _, w, h)| w >= 2 && h >= 2)
}

#[cfg(target_os = "windows")]
fn thread_in_menu_mode(hwnd: HWND) -> bool {
    let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if tid == 0 {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(tid, &mut info) }.is_ok()
        && (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE | GUI_SYSTEMMENUMODE)).0 != 0
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn changed(
    _: HWINEVENTHOOK,
    kind: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if hwnd.0.is_null() {
        return;
    }
    if kind == EVENT_OBJECT_FOCUS {
        desktop().publish(Event::Configure(Window::default()));
        return;
    }
    if matches!(
        kind,
        EVENT_OBJECT_CREATE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_LOCATIONCHANGE
    ) {
        if object != OBJID_WINDOW.0 || child != 0 {
            return;
        }
        let id = hwnd.0 as u64;
        if kind == EVENT_OBJECT_HIDE {
            filter_state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_hide(id);
            return;
        }
        if kind == EVENT_OBJECT_DESTROY {
            filter_state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_hide(id);
        } else {
            // A child control being created, shown, or scrolled is not a new toplevel.
            // Destroy can arrive after the HWND is no longer queryable.
            if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
                return;
            }
            if matches!(kind, EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW) {
                let rect = visible_window_bounds(hwnd);
                let mut state = filter_state().lock().unwrap_or_else(|p| p.into_inner());
                if !state.record_open(id, rect) {
                    return;
                }
            } else if kind == EVENT_OBJECT_LOCATIONCHANGE {
                if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    return;
                }
                let rect = raw_window_bounds(hwnd);
                let mut state = filter_state().lock().unwrap_or_else(|p| p.into_inner());
                if !state.record_geometry(id, rect) {
                    return;
                }
            }
        }
    }
    // WinEvent hooks can deliver `EVENT_SYSTEM_FOREGROUND` on a child HWND
    // (e.g. Chromium/Electron `Chrome_RenderWidgetHostHWND` during UIA
    // `SetFocus`). Normalize to the top-level root HWND so it matches the
    // guarded window returned by `GetForegroundWindow()`.
    let hwnd = if kind == EVENT_SYSTEM_FOREGROUND {
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if root.0.is_null() {
            hwnd
        } else {
            root
        }
    } else {
        hwnd
    };
    let id = hwnd.0 as u64;
    if kind == EVENT_SYSTEM_MENUSTART {
        let in_menu_mode = is_client_descendant_menu(object, child) && thread_in_menu_mode(hwnd);
        let mut state = filter_state().lock().unwrap_or_else(|p| p.into_inner());
        if !state.record_menu_start(id, object, child, in_menu_mode) {
            return;
        }
    } else if kind == EVENT_SYSTEM_MENUEND {
        let mut state = filter_state().lock().unwrap_or_else(|p| p.into_inner());
        if !state.record_menu_end(id, object, child) {
            return;
        }
    }
    let window = Window {
        id,
        pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
    };
    desktop().publish(match kind {
        EVENT_SYSTEM_FOREGROUND => Event::Focus(window),
        EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => Event::Menu(window, true),
        EVENT_SYSTEM_MENUEND | EVENT_SYSTEM_MENUPOPUPEND => Event::Menu(window, false),
        EVENT_OBJECT_LOCATIONCHANGE => Event::Configure(window),
        EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW => Event::Open(window),
        EVENT_OBJECT_DESTROY => Event::Close(window),
        EVENT_SYSTEM_DIALOGSTART => Event::Modal(window),
        _ => return,
    });
}

#[cfg(target_os = "windows")]
pub(crate) fn watch(_: Window) {
    static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
    let mut slot = THREAD.lock().unwrap_or_else(|p| p.into_inner());
    if slot.as_ref().is_some_and(|t| !t.is_finished()) {
        return;
    }
    let (ready, started) = mpsc::channel();
    *slot = std::thread::Builder::new()
        .name("cua-win-events".into())
        .spawn(move || {
            // SAFETY: static callback, no process injection. Handles and
            // message pump belong to this thread until it unhooks them.
            unsafe {
                let hooks = [
                    (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND),
                    (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
                    (EVENT_OBJECT_FOCUS, EVENT_OBJECT_FOCUS),
                    (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
                    (EVENT_SYSTEM_DIALOGSTART, EVENT_SYSTEM_DIALOGSTART),
                ]
                .map(|(start, end)| {
                    SetWinEventHook(
                        start,
                        end,
                        None,
                        Some(changed),
                        0,
                        0,
                        WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                    )
                });
                let initial = crate::win32::list_windows(None)
                    .into_iter()
                    .map(|w| (w.hwnd, Some((w.x, w.y, w.width, w.height))));
                filter_state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .seed(initial);
                if hooks.iter().all(|hook| !hook.0.is_null()) && ready.send(()).is_ok() {
                    desktop().publish(Event::Connected);
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = DispatchMessageW(&message);
                    }
                }
                for hook in hooks.into_iter().filter(|hook| !hook.0.is_null()) {
                    let _ = UnhookWinEvent(hook);
                }
            }
            desktop().publish(Event::Disconnected);
        })
        .ok();
    if started
        .recv_timeout(std::time::Duration::from_millis(250))
        .is_err()
    {
        tracing::warn!("could not subscribe to WinEvents");
    }
}

#[cfg(test)]
mod tests {
    use super::{FilterState, CLIENT_OBJECT_ID, MAX_SUPPRESSED_CLIENT_MENUS};

    #[test]
    fn filter_state_suppresses_hidden_tiny_duplicate_opens_and_non_geometric_moves() {
        let mut state = FilterState::default();
        state.seed([(10, Some((100, 100, 800, 600)))]);

        // Pre-existing window re-showing or reporting unchanged bounds is suppressed.
        assert!(!state.record_open(10, Some((100, 100, 800, 600))));
        assert!(!state.record_geometry(10, Some((100, 100, 800, 600))));
        // Genuine geometry change passes once, then stays suppressed at the new rect.
        assert!(state.record_geometry(10, Some((120, 100, 800, 600))));
        assert!(!state.record_geometry(10, Some((120, 100, 800, 600))));

        // Hidden, cloaked, or zero/1px helper windows (e.g. WinUI 3 IME/XAML helpers) are ignored.
        assert!(!state.record_open(20, None));
        assert!(!state.record_open(21, Some((0, 0, 0, 0))));
        assert!(!state.record_open(22, Some((0, 0, 1, 1))));

        // A genuinely visible new top-level window emits once across CREATE + SHOW.
        assert!(state.record_open(30, Some((200, 200, 400, 300))));
        assert!(!state.record_open(30, Some((200, 200, 400, 300))));

        // Hiding/destroying clears tracking so a later show emits again.
        state.record_hide(30);
        assert!(state.record_open(30, Some((200, 200, 400, 300))));
    }

    #[test]
    fn filter_state_suppresses_non_menu_mode_client_descendant_menu_events() {
        let mut state = FilterState::default();
        const OBJID_WINDOW: i32 = 0;
        const OBJID_SYSMENU: i32 = -1;
        const OBJID_MENU: i32 = -3;

        // Native Win32 menu-bar, system-menu, and popup-menu notifications
        // pass regardless of cached thread menu-mode flags.
        for object in [OBJID_WINDOW, OBJID_SYSMENU, OBJID_MENU] {
            assert!(state.record_menu_start(100, object, 0, false));
            assert!(state.record_menu_end(100, object, 0));
        }

        // Non-negative child IDs on OBJID_CLIENT also pass through.
        for child in [0, 1] {
            assert!(state.record_menu_start(100, CLIENT_OBJECT_ID, child, false));
            assert!(state.record_menu_end(100, CLIENT_OBJECT_ID, child));
        }

        // Chromium/Electron client-area MSAA descendant events (negative IA2
        // child ID) outside Win32 menu mode are suppressed as matched pairs.
        assert!(!state.record_menu_start(100, CLIENT_OBJECT_ID, -42, false));
        assert!(!state.record_menu_end(100, CLIENT_OBJECT_ID, -42));
        // Once the suppressed pair is consumed, an unrelated later end passes.
        assert!(state.record_menu_end(100, CLIENT_OBJECT_ID, -42));

        // Nested/repeated starts with the same (hwnd, child) pair one-for-one.
        assert!(!state.record_menu_start(100, CLIENT_OBJECT_ID, -9, false));
        assert!(!state.record_menu_start(100, CLIENT_OBJECT_ID, -9, false));
        assert!(!state.record_menu_end(100, CLIENT_OBJECT_ID, -9));
        assert!(!state.record_menu_end(100, CLIENT_OBJECT_ID, -9));
        assert!(state.record_menu_end(100, CLIENT_OBJECT_ID, -9));

        // When the thread is genuinely in Win32 menu mode, both start and the
        // closing end (after Win32 clears menu mode) are published.
        assert!(state.record_menu_start(100, CLIENT_OBJECT_ID, -7, true));
        assert!(state.record_menu_end(100, CLIENT_OBJECT_ID, -7));

        // Hiding a window discards only that window's pending suppressed menu.
        assert!(!state.record_menu_start(100, CLIENT_OBJECT_ID, -11, false));
        assert!(!state.record_menu_start(200, CLIENT_OBJECT_ID, -11, false));
        state.record_hide(100);
        assert!(state.record_menu_end(100, CLIENT_OBJECT_ID, -11));
        assert!(!state.record_menu_end(200, CLIENT_OBJECT_ID, -11));

        // Ledger is bounded: overflowing evicts the oldest entry and keeps the newest.
        for i in 1..=(MAX_SUPPRESSED_CLIENT_MENUS as i32 + 5) {
            assert!(!state.record_menu_start(300, CLIENT_OBJECT_ID, -i, false));
        }
        assert!(state.record_menu_end(300, CLIENT_OBJECT_ID, -1));
        assert!(!state.record_menu_end(
            300,
            CLIENT_OBJECT_ID,
            -(MAX_SUPPRESSED_CLIENT_MENUS as i32 + 5),
        ));
    }
}
