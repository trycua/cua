// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Out-of-context WinEvents are delivered on the installing thread.

use cua_driver_core::desktop_state::{desktop, Event, Window};
use std::sync::{mpsc, Mutex};
use windows::Win32::{
    Foundation::HWND,
    UI::{
        Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        WindowsAndMessaging::*,
    },
};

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
        EVENT_OBJECT_CREATE | EVENT_OBJECT_DESTROY | EVENT_OBJECT_LOCATIONCHANGE
    ) {
        if object != OBJID_WINDOW.0 || child != 0 {
            return;
        }
        // A child control being created or scrolled is not a new toplevel.
        // Destroy can arrive after the HWND is no longer queryable.
        if kind != EVENT_OBJECT_DESTROY && unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
            return;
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
    let window = Window {
        id,
        pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
    };
    desktop().publish(match kind {
        EVENT_SYSTEM_FOREGROUND => Event::Focus(window),
        EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => Event::Menu(window, true),
        EVENT_SYSTEM_MENUEND | EVENT_SYSTEM_MENUPOPUPEND => Event::Menu(window, false),
        EVENT_OBJECT_LOCATIONCHANGE => Event::Configure(window),
        EVENT_OBJECT_CREATE => Event::Open(window),
        EVENT_OBJECT_DESTROY => Event::Close(window),
        EVENT_SYSTEM_DIALOGSTART => Event::Modal(window),
        _ => return,
    });
}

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
                    (EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY),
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
