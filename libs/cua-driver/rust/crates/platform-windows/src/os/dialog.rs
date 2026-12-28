// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A background click on a button of a dialog that never took the focus.

use super::target::native_parent;
use crate::focus::gui_thread_active_and_focus;
use crate::input::delivery::read_class_name;
use crate::uia::snapshot::RetainedElement;
use crate::win32::{window_owner, window_owner_pid};
use cua_driver_core::desktop_state::desktop;
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    UI::{
        Input::KeyboardAndMouse::IsWindowEnabled,
        WindowsAndMessaging::{
            GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, IsWindowVisible,
            PostMessageW, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, BS_TYPEMASK, GWL_STYLE, WM_NEXTDLGCTL,
        },
    },
};

/// A modal shown without activation may leave the input queue empty or
/// pointing at its disabled owner. The first Invoke can then only set focus.
/// Ask the dialog to select the exact pushbutton on its own queue first.
/// Do not request foreground activation, attach input queues, or retry Invoke.
pub(super) fn prepare_button(
    element: &RetainedElement,
    hwnd: u64,
    pid: u32,
    target: u64,
) -> anyhow::Result<()> {
    let Some(owner) = window_owner(hwnd) else {
        return Ok(());
    };
    if element.read_while_minimized
        || element.in_web_content
        || element.cached_native_window_handle() != Some(target)
    {
        return Ok(());
    }
    let dialog = HWND(hwnd as *mut _);
    let button = HWND(target as *mut _);
    let parent = HWND(owner as *mut _);
    let thread = |h| unsafe { GetWindowThreadProcessId(h, None) };
    let tid = thread(dialog);
    let foreground = unsafe { GetForegroundWindow() };
    let eligible = || {
        tid != 0
            && !foreground.0.is_null()
            && thread(foreground) != tid
            && unsafe { GetForegroundWindow() } == foreground
            && thread(dialog) == tid
            && thread(button) == tid
            && thread(parent) == tid
            && window_owner_pid(hwnd) == Some(pid)
            && window_owner(hwnd) == Some(owner)
            && !unsafe { IsWindowEnabled(parent) }.as_bool()
            && unsafe { IsWindowEnabled(dialog) }.as_bool()
            && unsafe { IsWindowEnabled(button) }.as_bool()
            && unsafe { IsWindowVisible(button) }.as_bool()
            && native_parent(target) == hwnd
            && read_class_name(hwnd) == "#32770"
            && read_class_name(target).eq_ignore_ascii_case("Button")
            && matches!(
                unsafe { GetWindowLongW(button, GWL_STYLE) } & BS_TYPEMASK,
                BS_PUSHBUTTON | BS_DEFPUSHBUTTON
            )
            && crate::input::mouse::hits_control(hwnd, target, element.center.0, element.center.1)
    };
    if !eligible()
        || !needs_dialog_focus(
            owner,
            gui_thread_active_and_focus(dialog)
                .map(|(active, focus)| (active.0 as u64, focus.0 as u64)),
        )
    {
        return Ok(());
    }
    // With lParam = TRUE the message names an exact control, never a
    // relative tab stop. Wait for queue state before issuing any click.
    unsafe {
        PostMessageW(
            Some(dialog),
            WM_NEXTDLGCTL,
            WPARAM(target as usize),
            LPARAM(1),
        )?
    };
    let ms = Duration::from_millis;
    // The feed reports the focus change. `Some(false)` ends a wait that can no
    // longer succeed.
    let selected = desktop().await_fact(Instant::now() + ms(150), ms(5), ms(20), || {
        if !eligible() {
            return Some(false);
        }
        (gui_thread_active_and_focus(dialog) == Some((dialog, button))).then_some(true)
    });
    anyhow::ensure!(
        selected == Some(true),
        "the dialog did not select the requested button"
    );
    Ok(())
}

fn needs_dialog_focus(owner: u64, state: Option<(u64, u64)>) -> bool {
    matches!(state, Some((0, 0))) || state.is_some_and(|(active, _)| active == owner)
}

#[cfg(test)]
mod dialog_button_tests {
    #[test]
    fn only_an_idle_or_disabled_owner_queue_needs_dialog_focus() {
        use super::needs_dialog_focus;
        assert!(needs_dialog_focus(9, Some((9, 11))));
        assert!(needs_dialog_focus(9, Some((0, 0))));
        assert!(!needs_dialog_focus(9, Some((0, 11))));
        assert!(!needs_dialog_focus(9, Some((10, 11))));
        assert!(!needs_dialog_focus(9, None));
    }
}
