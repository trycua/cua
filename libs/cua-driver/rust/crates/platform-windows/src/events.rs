// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Out-of-context WinEvents are delivered on the installing thread.

use cua_driver_core::desktop_state::{desktop, Bounds, Event, Window};
use std::time::Duration;
use windows::Win32::{
    Foundation::{HWND, RECT},
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        WindowsAndMessaging::*,
    },
};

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
fn is_client_descendant_menu(object: i32, child: i32) -> bool {
    object == OBJID_CLIENT.0 && child < 0
}

fn raw_window_bounds(hwnd: HWND) -> Option<Bounds> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some((
        rect.left,
        rect.top,
        rect.right.saturating_sub(rect.left),
        rect.bottom.saturating_sub(rect.top),
    ))
}

fn visible_window_bounds(hwnd: HWND) -> Option<Bounds> {
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return None;
    }
    if crate::win32::windows::window_is_cloaked(hwnd) == Some(true) {
        return None;
    }
    raw_window_bounds(hwnd).filter(|&(_, _, w, h)| w >= 2 && h >= 2)
}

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
    let mut bounds = None;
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
        if kind == EVENT_OBJECT_HIDE {
            return desktop().forget(hwnd.0 as u64);
        }
        // A child control being created, shown, or scrolled is not a new toplevel.
        // Destroy can arrive after the HWND is no longer queryable.
        if kind != EVENT_OBJECT_DESTROY {
            if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
                return;
            }
            bounds = if kind == EVENT_OBJECT_LOCATIONCHANGE {
                if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    return;
                }
                raw_window_bounds(hwnd)
            } else {
                visible_window_bounds(hwnd)
            };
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
    if is_client_descendant_menu(object, child) {
        // Never gate an end on menu mode: Win32 clears it as a menu closes.
        if kind == EVENT_SYSTEM_MENUSTART && !thread_in_menu_mode(hwnd) {
            return desktop().mute_menu(id, child);
        }
        if kind == EVENT_SYSTEM_MENUEND && desktop().unmute_menu(id, child) {
            return;
        }
    }
    let window = Window {
        id,
        pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
    };
    let event = match kind {
        EVENT_SYSTEM_FOREGROUND => Event::Focus(window),
        EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => Event::Menu(window, true),
        EVENT_SYSTEM_MENUEND | EVENT_SYSTEM_MENUPOPUPEND => Event::Menu(window, false),
        EVENT_OBJECT_LOCATIONCHANGE => Event::Configure(window),
        EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW => Event::Open(window),
        EVENT_OBJECT_DESTROY => Event::Close(window),
        EVENT_SYSTEM_DIALOGSTART => Event::Modal(window),
        _ => return,
    };
    desktop().notice(event, bounds);
}

pub(crate) fn watch(_: Window) {
    desktop().feed("cua-win-events", 0, Duration::from_millis(250), |ready| {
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
            desktop().seed(crate::win32::list_windows(None).into_iter().map(|w| {
                let window = Window {
                    pid: w.pid,
                    id: w.hwnd,
                };
                (window, Some((w.x, w.y, w.width, w.height)))
            }));
            if hooks.iter().all(|hook| !hook.0.is_null()) && ready.up(true, || {}) {
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = DispatchMessageW(&message);
                }
            }
            for hook in hooks.into_iter().filter(|hook| !hook.0.is_null()) {
                let _ = UnhookWinEvent(hook);
            }
        }
    });
}
