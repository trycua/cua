// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Out-of-context WinEvents are delivered on the installing thread.

use cua_driver_core::desktop_state::{desktop, Event, Window};
use std::sync::{mpsc, Once};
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
    if hwnd.0.is_null() || object != OBJID_WINDOW.0 || child != 0 {
        return;
    }
    let id = hwnd.0 as u64;
    let window = Window {
        id,
        pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
    };
    desktop().publish(match kind {
        EVENT_SYSTEM_FOREGROUND => Event::Focus(window),
        EVENT_SYSTEM_MENUSTART | EVENT_SYSTEM_MENUPOPUPSTART => Event::Menu(window, true),
        EVENT_SYSTEM_MENUEND | EVENT_SYSTEM_MENUPOPUPEND => Event::Menu(window, false),
        EVENT_OBJECT_CREATE => Event::Open(window),
        EVENT_OBJECT_DESTROY => Event::Close(window),
        EVENT_SYSTEM_DIALOGSTART => Event::Modal(window),
        _ => return,
    });
}

pub(crate) fn watch(_: Window) {
    static START: Once = Once::new();
    START.call_once(|| {
        let (ready, started) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("cua-win-events".into())
            .spawn(move || {
                // SAFETY: static callback, no process injection. Handles and
                // message pump belong to this thread until it unhooks them.
                unsafe {
                    let hooks = [
                        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MENUPOPUPEND),
                        (EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY),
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
                    let _ = ready.send(());
                    let mut message = MSG::default();
                    while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                        let _ = DispatchMessageW(&message);
                    }
                    for hook in hooks {
                        let _ = UnhookWinEvent(hook);
                    }
                }
                desktop().publish(Event::Disconnected);
            });
        let _ = started.recv_timeout(std::time::Duration::from_millis(250));
    });
}
