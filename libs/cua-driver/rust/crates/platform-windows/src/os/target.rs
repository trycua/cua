// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the pointer and keyboard adapters share: which window, control and
//! pixel a call names, whether they can take input, and where the agent cursor
//! is drawn.

use super::blocking;
use super::{Native, State};
use crate::{
    focus::{foreground_refused, Front, Fronted, Purpose},
    input::{
        self,
        keyboard::{post_target_answers, POST_TARGET_ANSWER_MS},
        mouse, NoActivateGuard,
    },
    uia::{snapshot::RetainedElement, windows_enum},
};
use cua_driver_core::{
    command::Call,
    desktop_state::{desktop, spawn_blocking},
    element_token::ResolvedElement,
    os::{Effect, Input, Refusal, RefusalCode},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::{
        Input::KeyboardAndMouse::IsWindowEnabled,
        WindowsAndMessaging::{
            GetAncestor, GetCursorPos, GetWindowRect, GetWindowThreadProcessId, IsChild, GA_PARENT,
            GA_ROOT,
        },
    },
};

/// Why input that nothing confirmed offers the foreground.
pub(super) const UNCONFIRMED: &str = "retry with delivery_mode:\"foreground\" once a fresh read \
                                      shows that the input did not land";

/// The window a call names, or else the front one of its process.
pub(super) async fn window_of(pid: u32, named: Option<u64>) -> Result<u64, Refusal> {
    if let Some(window) = named {
        return Ok(window);
    }
    let windows = spawn_blocking(move || crate::win32::list_windows(Some(pid))).await;
    let front = windows
        .unwrap_or_default()
        .first()
        .map(|window| window.hwnd);
    front.ok_or_else(|| {
        let detail = format!("pid {pid} has no window");
        Refusal::new(RefusalCode::WindowNotFound, detail).target(pid, None)
    })
}

/// The window a call names, and the element in it if it names one.
#[derive(Clone)]
pub(super) struct Target {
    pub pid: u32,
    pub hwnd: u64,
    /// The element, by its index in the snapshot.
    pub element: Option<(usize, RetainedElement)>,
}

impl Target {
    pub(super) async fn of<T>(input: &Input<Native, T>) -> Result<Self, Refusal> {
        let pid = input.pid;
        let hwnd = window_of(pid, input.window_id).await?;
        let element = match &input.element {
            ResolvedElement::Element {
                element,
                element_index,
                ..
            } => Some((*element_index, element.clone())),
            ResolvedElement::None => None,
        };
        Ok(Self { pid, hwnd, element })
    }

    pub(super) fn element(&self) -> Option<&RetainedElement> {
        self.element.as_ref().map(|(_, element)| element)
    }

    /// This window in front, to send input to.
    pub(super) fn front(&self, purpose: Purpose) -> Option<Front> {
        Some(Front {
            window: self.hwnd,
            purpose,
        })
    }

    pub(super) fn refusal(
        &self,
        code: RefusalCode,
        detail: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Refusal {
        Refusal::new(code, detail).target(self.pid, self.hwnd)
    }

    fn name(&self) -> String {
        match self.element {
            Some((index, _)) => format!("element [{index}]"),
            None => "the window".to_owned(),
        }
    }

    pub(super) fn silent(&self, what: &str) -> Refusal {
        let detail = format!("{} did not {what} in time", self.name());
        self.refusal(RefusalCode::AppUnresponsive, detail)
    }

    /// Re-read `IsEnabled` before any cursor or input work: the snapshot's
    /// `enabled` can be stale. An element whose state cannot be read is left
    /// to the action; one whose app does not answer in time is refused.
    pub(super) async fn refuse_unready(&self, disabled_too: bool) -> Result<(), Refusal> {
        let Some(element) = self.element().cloned() else {
            return Ok(());
        };
        let pid = self.pid;
        let read = move || windows_enum::element_is_enabled_bounded(pid, &element);
        let read = spawn_blocking(read).await.unwrap_or(Ok(None));
        self.refuse_enabled_read(read, disabled_too)
    }

    pub(super) fn refuse_enabled_read(
        &self,
        read: Result<Option<bool>, ()>,
        disabled_too: bool,
    ) -> Result<(), Refusal> {
        match read {
            Err(()) => Err(self.silent("say whether it is enabled")),
            Ok(Some(false)) if disabled_too => Err(self.disabled()),
            Ok(_) => Ok(()),
        }
    }

    fn disabled(&self) -> Refusal {
        self.refusal(
            RefusalCode::ElementDisabled,
            "the element or its window is disabled",
        )
    }

    /// The app can disable the owner during a cursor glide. UIA may still
    /// report its child enabled, and a window message can still mutate it.
    /// An admitted native control on an enabled owned dialog remains valid.
    pub(super) fn refuse_blocked(&self) -> Result<(), Refusal> {
        let control = self
            .element()
            .and_then(RetainedElement::cached_native_window_handle);
        let in_dialog =
            |control| crate::win32::windows::in_enabled_owned_dialog(self.pid, self.hwnd, control);
        self.refuse_blocked_window()
            .or_else(|refusal| match control {
                Some(control) if in_dialog(control) => Ok(()),
                _ => Err(refusal),
            })
    }

    /// The same for the window alone, once an earlier call to the app may have
    /// outlived the state its element was admitted in.
    pub(super) fn refuse_blocked_window(&self) -> Result<(), Refusal> {
        if unsafe { IsWindowEnabled(HWND(self.hwnd as *mut _)) }.as_bool() {
            return Ok(());
        }
        Err(self.disabled())
    }

    /// A minimized window's elements all report the iconic position
    /// `(-32000, -32000)`, which no display covers. `GetWindowRect` mirrors it,
    /// so a containment check can't catch it (#2015).
    pub(super) fn refuse_minimized(&self) -> Result<(), Refusal> {
        if !input::window_is_iconic(self.hwnd) {
            return Ok(());
        }
        let detail = format!("{} is in a minimized window", self.name());
        Err(self.refusal(RefusalCode::WindowMinimized, detail))
    }

    pub(super) fn out_of_view(&self, (x, y): (i32, i32)) -> Refusal {
        let detail = format!("{} is not visible at ({x}, {y})", self.name());
        self.refusal(RefusalCode::ElementNotVisible, detail)
    }

    /// UIA IsOffscreen does not detect a sibling covering a native control.
    /// Check after the cursor glide, immediately before a foreground gesture.
    /// Semantic Invoke and windowless provider elements have no such hit test.
    pub(super) fn refuse_covered(&self, at @ (x, y): (i32, i32)) -> Result<(), Refusal> {
        let control = self
            .element()
            .and_then(RetainedElement::cached_native_window_handle);
        if control.is_none_or(|control| mouse::hits_control(self.hwnd, control, x, y)) {
            return Ok(());
        }
        Err(self.out_of_view(at))
    }

    /// The new center of the element once it scrolled itself into view, which
    /// `ScrollItemPattern` does without raising or activating the window.
    pub(super) fn scroll_into_view(&self) -> Result<Option<(i32, i32)>, Refusal> {
        let Some(element) = self.element().filter(|element| element.is_uia()) else {
            return Ok(None);
        };
        windows_enum::scroll_into_view_bounded(self.hwnd, element)
            .map_err(|()| self.silent("scroll into view"))
    }

    /// The point a coordinate action on the element uses, scrolling it into
    /// view first when its center from the snapshot is off-screen: on a short
    /// display a raw tap there would land on the taskbar or another window.
    pub(super) fn onscreen(&self, at: (i32, i32)) -> Result<(i32, i32), Refusal> {
        self.refuse_minimized()?;
        let hwnd = self.hwnd;
        let inside = input::point_in_window_bounds(hwnd, at.0, at.1);
        if inside && !input::point_on_virtual_desktop(at.0, at.1) {
            return Err(self.out_of_view(at));
        }
        let element = self.element();
        // Geometry read while minimized is stale even when it happens to land
        // inside the restored window rect.
        let trusted = inside && !element.is_some_and(|element| element.read_while_minimized);
        let Some(element) = element.filter(|element| element.is_uia()) else {
            return trusted.then_some(at).ok_or_else(|| self.out_of_view(at));
        };
        // A center can be clipped by a ScrollViewer or a docked sibling while
        // it is inside the window. UIA's IsOffscreen is authoritative there.
        let offscreen = windows_enum::element_is_offscreen_bounded(hwnd, element)
            .map_err(|()| self.silent("say whether it is on screen"))?;
        if trusted && offscreen != Some(true) {
            return Ok(at);
        }
        self.scroll_into_view()?
            .filter(|&(x, y)| input::point_in_window_bounds(hwnd, x, y))
            .ok_or_else(|| self.out_of_view(at))
    }

    /// Give the element the keyboard focus, in a window that is in front.
    /// Chromium providers sometimes reject UIA `SetFocus`, and then a real
    /// click at `click` is the bounded fallback. Both need the focus read back
    /// before any key may leave the Driver.
    ///
    /// `fg_bypass` is for background calls alone: it disables the window, which
    /// would make a foreground one lose the front.
    pub(super) fn focus(&self, front: &Fronted, click: Option<(i32, i32)>) -> Result<(), Refusal> {
        let Some(element) = self.element() else {
            return Ok(());
        };
        let has_focus = element.element_has_keyboard_focus();
        self.focus_retained(front, element, has_focus, click)
    }

    /// Move keyboard focus to the element via UIA `SetFocus` (without clicking),
    /// skipping the call when it is already focused or explicitly non-focusable.
    pub(super) fn focus_without_click(&self, front: &Fronted) -> Result<(), Refusal> {
        let Some(element) = self.element() else {
            return Ok(());
        };
        let has_focus = element.element_has_keyboard_focus();
        crate::value_focus::decide_post_write_focus(
            has_focus,
            || element.element_is_keyboard_focusable(),
            || {
                let detail = format!("{} is not keyboard-focusable", self.name());
                self.refusal(RefusalCode::ForegroundUnavailable, detail)
            },
            || self.focus_retained(front, element, has_focus, None),
        )
    }

    fn focus_retained(
        &self,
        front: &Fronted,
        element: &RetainedElement,
        has_focus: Option<bool>,
        click: Option<(i32, i32)>,
    ) -> Result<(), Refusal> {
        let press = mouse::Press {
            button: "left",
            count: 1,
            modifiers: &[],
        };
        focus_with(
            || has_focus,
            || element.focus_element(),
            |timeout| {
                let ms = Duration::from_millis;
                let focused = || element.element_has_keyboard_focus()?.then_some(());
                desktop()
                    .await_fact(Instant::now() + timeout, ms(10), ms(50), focused)
                    .is_some()
            },
            click.map(|at| move || mouse::click(front, at, press)),
            |detail| {
                let detail = format!("{} did not take the keyboard focus{detail}", self.name());
                foreground_refused(front.hwnd, detail)
            },
        )
    }

    /// Keep the window from activating while background input is sent to it.
    /// Waits only for a pending Task View registration.
    pub(super) async fn hold_inactive(&self) -> Result<NoActivateGuard, Refusal> {
        NoActivateGuard::for_action(self.hwnd)
            .await
            .map_err(|cause| Refusal::background(cause.to_string()).target(self.pid, self.hwnd))
    }

    pub(super) async fn refuse_if_window_unanswered(&self) -> Result<(), Refusal> {
        let hwnd = self.hwnd;
        let answers = blocking(move || post_target_answers(hwnd));
        if answers.await?? {
            return Ok(());
        }
        let detail = format!("the window did not answer within {POST_TARGET_ANSWER_MS} ms");
        Err(self.refusal(RefusalCode::AppUnresponsive, detail))
    }

    /// Whether `native` is this window or one of its children, in its process.
    pub(super) fn holds(&self, native: u64) -> bool {
        let handle = HWND(native as *mut _);
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
        let owner = HWND(self.hwnd as *mut _);
        thread != 0
            && pid == self.pid
            && (native == self.hwnd || unsafe { IsChild(owner, handle) }.as_bool())
    }

    /// Whether an element whose nearest HWND is `native` is web content.
    pub(super) fn in_embedded_webview(&self, native: Option<u64>) -> bool {
        element_in_embedded_webview(
            native,
            self.hwnd,
            input::is_chromium_target_window,
            native_parent,
        )
    }
}

/// The focus decision behind [`Target::focus`], with the UIA read-back,
/// `SetFocus`, focus wait, fallback click and refusal passed in. An element
/// that already has the focus is left alone: in Chromium/CEF apps a repeated
/// `SetFocus` on the focused control can collapse transient UI such as an
/// expanding search box (#8722).
fn focus_with(
    has_focus: impl FnOnce() -> Option<bool>,
    set_focus: impl FnOnce() -> anyhow::Result<()>,
    wait_for_focus: impl Fn(Duration) -> bool,
    click: Option<impl FnOnce() -> anyhow::Result<()>>,
    refused: impl FnOnce(String) -> Refusal,
) -> Result<(), Refusal> {
    if has_focus() == Some(true) {
        return Ok(());
    }
    let set = set_focus();
    if set.is_ok() && wait_for_focus(Duration::from_millis(180)) {
        return Ok(());
    }
    let clicked = click.is_some();
    if let Some(click) = click {
        click()?;
        if wait_for_focus(Duration::from_millis(500)) {
            return Ok(());
        }
    }
    let cause = set.err().map(|error| format!(" (UIA SetFocus: {error})"));
    let refusal = refused(cause.unwrap_or_default());
    Err(if clicked {
        refusal.effect(Effect::Uncertain)
    } else {
        refusal
    })
}

/// The control that takes a click at a screen point.
#[derive(Clone, Copy)]
pub(super) struct PixelTarget {
    pub at: (i32, i32),
    receiver: u64,
}

impl PixelTarget {
    /// A coordinate has no retained element. Bind it to the native recipient
    /// before gliding, so a new child window that appears during motion cannot
    /// silently receive the click. This does not identify windowless controls.
    pub(super) fn bind(target: &Target, at: (i32, i32)) -> Result<Self, Refusal> {
        let receiver = mouse::child_at(target.hwnd, at.0, at.1);
        if !mouse::ClickAnchor::matches(target.pid, target.hwnd, at, receiver) {
            target.refuse_blocked_window()?;
            return Err(replaced(target, at));
        }
        Ok(Self { at, receiver })
    }

    /// The same control is still there, and its window takes input.
    pub(super) fn recheck(self, target: &Target) -> Result<(), Refusal> {
        target.refuse_blocked_window()?;
        let Self { at, receiver } = self;
        if mouse::child_at(target.hwnd, at.0, at.1) != receiver {
            return Err(replaced(target, at));
        }
        Ok(())
    }
}

fn replaced(target: &Target, (x, y): (i32, i32)) -> Refusal {
    let detail = format!("another control took the place of the one at ({x}, {y})");
    target.refusal(RefusalCode::ElementNotVisible, detail)
}

/// Convert a pixel of the captured window bitmap to screen coordinates.
///
/// The capture path (`crate::capture::screenshot_window`) takes the
/// PrintWindow buffer (sized to `GetWindowRect`) and crops it to
/// `DWMWA_EXTENDED_FRAME_BOUNDS` with a 1-pixel inset on each side
/// (`DWM_CROP_INSET_PX`). So the bitmap's top-left in screen coords is
/// `(dwm_frame.left + 1, dwm_frame.top + 1)`, not the client area's: with
/// `ClientToScreen` a click landed about a title bar too low (#1697).
pub(super) fn bitmap_to_screen(hwnd: u64, px: i32, py: i32) -> (i32, i32) {
    let (left, top) = crate::capture::window_capture_origin(hwnd).unwrap_or((0, 0));
    (left + px, top + py)
}

impl Native {
    /// Button presses and overlay-only hovers share the capture bitmap frame.
    pub(super) fn window_point<T>(
        &self,
        input: &Input<Self, T>,
        hwnd: u64,
    ) -> Result<(i32, i32), Refusal> {
        let (x, y) = self.bitmap_point(input, hwnd)?;
        Ok(bitmap_to_screen(hwnd, x, y))
    }

    /// The pixel of the caller's screenshot in the native window bitmap.
    pub(super) fn bitmap_point<T>(
        &self,
        input: &Input<Self, T>,
        hwnd: u64,
    ) -> Result<(i32, i32), Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        let ratio = self.screenshot_scale(input, Some(hwnd))?;
        Ok(((x * ratio) as i32, (y * ratio) as i32))
    }

    pub(super) fn screenshot_scale<T>(
        &self,
        input: &Input<Self, T>,
        window: Option<u64>,
    ) -> Result<f64, Refusal> {
        let snapshots = &self.state.snapshots;
        Ok(snapshots.screenshot_scale(input.pid as i32, window, &input.call)?)
    }

    /// Pin the agent-cursor overlay above `hwnd` in the z-order.
    ///
    /// For UWP / packaged apps the inner `Windows.UI.Core.CoreWindow` is hosted
    /// inside `ApplicationFrameHost.exe` — UIA targets the inner window but only
    /// the host appears in the z-order. `GA_ROOT` normalises both to the host,
    /// so the overlay sits at z+1 of whatever is actually painted on screen.
    /// The 80 ms z-order tick keeps it there for the rest of the action.
    pub(super) fn pin(&self, call: &Call, hwnd: u64) {
        let root = unsafe { GetAncestor(HWND(hwnd as *mut _), GA_ROOT) }.0 as u64;
        let above = if root == 0 { hwnd } else { root };
        OVERLAY.send(&cursor_key(call), OverlayCommand::PinAbove(above));
    }

    pub(super) fn glide(&self, call: &Call, (x, y): (i32, i32)) {
        let cursors = &self.state.cursor_registry;
        cursors.aim(&cursor_key(call), x.into(), y.into());
    }

    pub(super) fn pulse(&self, call: &Call, (x, y): (i32, i32)) {
        let cursors = &self.state.cursor_registry;
        cursors.click(&cursor_key(call), x.into(), y.into());
    }

    /// Place and reveal a named session's cursor before keyboard or text input.
    ///
    /// `explicit` is the targeted element's screen centre when the action has
    /// one. Without it the cursor reuses its remembered position, then falls back
    /// to the target window's centre, so the first keyboard action of a session
    /// is visible, and last to the hardware pointer. Geometry and overlay
    /// failures never affect the input result.
    pub(super) fn show_keys(&self, call: &Call, hwnd: u64, explicit: Option<(i32, i32)>) {
        let Some(key) = call.named_cursor() else {
            return;
        };
        let explicit = explicit.map(|(x, y)| (x.into(), y.into()));
        let remembered = self.state.cursor_registry.position(key);
        let known = cursor_overlay::keyboard_cursor_target(explicit, remembered, None, None);
        let Some((x, y)) = known
            .or_else(|| window_center(hwnd))
            .or_else(pointer_position)
        else {
            return;
        };
        self.pin(call, hwnd);
        self.state.cursor_registry.aim(key, x, y);
    }
}

fn pointer_position() -> Option<(f64, f64)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((f64::from(point.x), f64::from(point.y)))
}

fn window_center(hwnd: u64) -> Option<(f64, f64)> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }.ok()?;
    (rect.right > rect.left && rect.bottom > rect.top).then(|| {
        (
            f64::from(rect.left + rect.right) / 2.0,
            f64::from(rect.top + rect.bottom) / 2.0,
        )
    })
}

/// Clamp a screen point into `[left, right - 1] × [top, bottom - 1]`.
pub(super) fn clamp_point_to_rect(
    (x, y): (i32, i32),
    (left, top, right, bottom): (i32, i32, i32, i32),
) -> (i32, i32) {
    (x.clamp(left, right - 1), y.clamp(top, bottom - 1))
}

/// A point for the visual agent cursor that is inside the target window.
///
/// When an element reports a center that is scrolled below the window, the
/// cursor overlay would snap there in zero frames under reduced motion,
/// never rendering on screen and never calling `stack_above`. This clamps
/// the visual point into the window's bounds so the overlay always appears.
///
/// `has_rect` is false when UIA reported no bounding box and `point` is a
/// synthetic sentinel; in that case the window center is returned.
pub(super) fn cursor_point_in_window(hwnd: u64, point: (i32, i32), has_rect: bool) -> (i32, i32) {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(HWND(hwnd as *mut _), &mut rect) }.is_err()
        || rect.right <= rect.left
        || rect.bottom <= rect.top
    {
        return point;
    }
    if !has_rect {
        return ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
    }
    clamp_point_to_rect(point, (rect.left, rect.top, rect.right, rect.bottom))
}

/// The cursor this call moves.
pub(crate) fn cursor_key(call: &Call) -> String {
    call.cursor_key(cua_driver_contract::Platform::Windows)
}

pub(super) fn cursor_controls(state: &State) -> cursor_overlay::tools::SessionCursors {
    cursor_overlay::tools::SessionCursors {
        disabled: (!state.cursor_overlay_enabled)
            .then_some(cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost),
        platform: cua_driver_contract::Platform::Windows,
        registry: state.cursor_registry.clone(),
    }
}

/// Whether a background element key belongs to an embedded WebView rather
/// than a native control beside it. `native` is the element's nearest HWND:
/// its own, or a windowless element's nearest windowed ancestor. Only an HWND
/// inside a Chromium window proves WebView content; anything else, including
/// no HWND at all, keeps the exact-HWND route, which refuses what it cannot
/// address instead of focus-clicking a native control.
fn element_in_embedded_webview(
    native: Option<u64>,
    owner: u64,
    is_chromium: impl Fn(u64) -> bool,
    parent: impl Fn(u64) -> u64,
) -> bool {
    let Some(mut current) = native else {
        return false;
    };
    for _ in 0..64 {
        if current == 0 {
            return false;
        }
        if is_chromium(current) {
            return true;
        }
        if current == owner {
            return false;
        }
        current = parent(current);
    }
    false
}

pub(super) fn native_parent(hwnd: u64) -> u64 {
    unsafe { GetAncestor(HWND(hwnd as *mut _), GA_PARENT) }.0 as usize as u64
}

#[cfg(test)]
impl Target {
    fn own(hwnd: u64) -> Self {
        Self {
            pid: std::process::id(),
            hwnd,
            element: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{observations::SnapshotPayload, protocol::ToolResult, wire::Operation};
    use serde_json::{json, Value};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use windows::core::w;
    use windows::Win32::{
        Foundation::ERROR_INVALID_WINDOW_HANDLE,
        UI::{
            Input::KeyboardAndMouse::EnableWindow,
            WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, MoveWindow, PeekMessageW, MSG,
                PM_REMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CHAR, WM_KEYDOWN, WM_SYSKEYDOWN,
                WS_CHILD, WS_POPUP, WS_VISIBLE,
            },
        },
    };

    #[test]
    fn an_unanswered_read_is_refused_and_a_disabled_one_only_where_it_matters() {
        let read = |read, disabled_too| {
            let refused = Target::own(1).refuse_enabled_read(read, disabled_too).err();
            refused.map(|refusal| refusal.code().to_owned())
        };
        for disabled_too in [true, false] {
            assert_eq!(read(Err(()), disabled_too).unwrap(), "app_unresponsive");
            assert_eq!(read(Ok(None), disabled_too), None);
            assert_eq!(read(Ok(Some(true)), disabled_too), None);
        }
        assert_eq!(read(Ok(Some(false)), true).unwrap(), "element_disabled");
        assert_eq!(read(Ok(Some(false)), false), None);
    }

    #[tokio::test]
    #[ignore = "needs a live UIA root (interactive desktop); drives the per-process gate"]
    async fn a_busy_is_enabled_read_refuses_before_any_input() {
        let element = super::super::live_uia_root_snapshot().retain(0);
        let target = Target {
            pid: u32::MAX - 4,
            hwnd: 1,
            element: Some((0, element.unwrap())),
        };
        let release = windows_enum::hold_process_gate(target.pid);
        let refused = target.refuse_unready(true).await.unwrap_err();
        release.send(()).unwrap();
        assert!(refused.is(RefusalCode::AppUnresponsive), "{refused}");
    }

    #[test]
    fn only_an_element_in_a_chromium_window_is_webview_content() {
        const OWNER: u64 = 0x100;
        const EDIT: u64 = 0x200;
        const WEBVIEW_HOST: u64 = 0x300;
        const RENDERER: u64 = 0x400;
        let web = |native, chromium: u64| {
            element_in_embedded_webview(
                native,
                OWNER,
                |hwnd| hwnd == chromium,
                |hwnd| match hwnd {
                    EDIT | WEBVIEW_HOST => OWNER,
                    RENDERER => WEBVIEW_HOST,
                    _ => 0,
                },
            )
        };
        assert!(!web(Some(EDIT), WEBVIEW_HOST));
        // A windowless native control's nearest HWND is the owner itself.
        assert!(!web(Some(OWNER), WEBVIEW_HOST));
        assert!(!web(None, WEBVIEW_HOST));
        assert!(web(Some(OWNER), OWNER));
        assert!(web(Some(WEBVIEW_HOST), WEBVIEW_HOST));
        assert!(web(Some(RENDERER), WEBVIEW_HOST));
    }

    /// #8722: an element that already has the focus must not be focused again,
    /// because Chromium/CEF treats the repeated `SetFocus` as a real focus
    /// change and collapses transient UI.
    #[test]
    fn only_an_element_without_the_focus_is_focused_and_clicked_as_a_last_resort() {
        for (has, set_ok, lands, click, sets, clicks, refused) in [
            (Some(true), true, false, true, 0, 0, None),
            (Some(false), true, true, true, 1, 0, None),
            (None, true, true, false, 1, 0, None),
            (
                Some(false),
                false,
                false,
                false,
                1,
                0,
                Some(Effect::Refused),
            ),
            (
                Some(false),
                false,
                false,
                true,
                1,
                1,
                Some(Effect::Uncertain),
            ),
        ] {
            let (set, clicked) = (Cell::new(0), Cell::new(0));
            let result = focus_with(
                || has,
                || {
                    set.set(set.get() + 1);
                    anyhow::ensure!(set_ok, "provider refused");
                    Ok(())
                },
                |_| lands,
                click.then_some(|| -> anyhow::Result<()> {
                    clicked.set(clicked.get() + 1);
                    Ok(())
                }),
                |cause| Refusal::new(RefusalCode::ForegroundUnavailable, cause),
            );
            assert_eq!((set.get(), clicked.get()), (sets, clicks), "{has:?}");
            let refusal = result.err();
            let fault = refusal.as_ref().and_then(Refusal::fault);
            assert_eq!(fault.map(|fault| fault.effect), refused);
            assert!(fault.is_none_or(|fault| fault.detail.contains("provider refused")));
        }
    }

    // Hidden windows: no focus change or input is needed.
    fn window(parent: Option<HWND>, style: WINDOW_STYLE, size: i32) -> HWND {
        let ex = WINDOW_EX_STYLE(0);
        let class = w!("STATIC");
        unsafe {
            CreateWindowExW(
                ex, class, None, style, 0, 0, size, size, parent, None, None, None,
            )
        }
        .unwrap()
    }

    async fn call(native: &Native, operation: Operation, args: Value) -> (ToolResult, Duration) {
        let started = Instant::now();
        let mut args = args;
        args["pid"] = json!(std::process::id());
        (native.tool(operation).invoke(args).await, started.elapsed())
    }

    #[tokio::test]
    async fn window_hover_uses_the_same_bitmap_origin_as_a_click() {
        let window = window(None, WS_POPUP, 100);
        unsafe { MoveWindow(window, 120, 80, 100, 100, false).unwrap() };
        let hwnd = window.0 as u64;
        let (x, y) = bitmap_to_screen(hwnd, 12, 15);
        let native = Native::for_test();
        let args = json!({
            "pid": std::process::id(), "window_id": hwnd, "session": "hover-test",
            "x": 12, "y": 15
        });
        let result = native
            .tool(Operation::Hover)
            .invoke_typed(
                args,
                Default::default(),
                cua_driver_core::command::Pixels::Native,
            )
            .await;
        unsafe { DestroyWindow(window).unwrap() };
        assert_ne!((x, y), (12, 15));
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let cursor = native.state.cursor_registry.position("hover-test");
        assert_eq!(cursor, Some((x.into(), y.into())));
    }

    #[test]
    fn a_new_child_at_the_click_point_refuses_only_the_covered_point() {
        let parent = window(None, WS_POPUP, 100);
        let target = Target::own(parent.0 as u64);
        let covered = PixelTarget::bind(&target, (5, 5)).unwrap();
        let clear = PixelTarget::bind(&target, (50, 50)).unwrap();
        assert_eq!(covered.receiver, target.hwnd);
        assert!(covered.recheck(&target).is_ok());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refusal = covered.recheck(&target).unwrap_err();
        assert!(refusal.is(RefusalCode::ElementNotVisible), "{refusal}");
        assert!(clear.recheck(&target).is_ok());
        unsafe { DestroyWindow(child) }.unwrap();
        assert!(covered.recheck(&target).is_ok());
        unsafe { DestroyWindow(parent) }.unwrap();
    }

    #[tokio::test]
    async fn a_planned_point_cannot_follow_a_replacement_before_the_glide() {
        use mouse::ClickAnchor;
        let parent = window(None, WS_POPUP, 100);
        let target = Target::own(parent.0 as u64);
        let bounds = cua_driver_contract::WindowBounds {
            x: -2.0,
            y: -2.0,
            width: 150.0,
            height: 150.0,
        };
        let bind = |pid| ClickAnchor::bind(pid, target.hwnd, &bounds, 100, [5, 5]);
        let changed = bind(target.pid + 1).err().unwrap();
        assert_eq!(changed.to_string(), "click target window changed");
        let anchor = bind(target.pid).unwrap();
        let check = || async { PixelTarget::bind(&target, (5, 5)) };
        assert!(ClickAnchor::scope(Some(anchor), check()).await.is_ok());
        let child = window(Some(parent), WS_CHILD | WS_VISIBLE, 30);
        let refused = ClickAnchor::scope(Some(anchor), check()).await;
        assert!(refused.err().unwrap().is(RefusalCode::ElementNotVisible));
        // A subsequent dispatch is independent of the earlier plan.
        assert!(check().await.is_ok());
        unsafe { DestroyWindow(child) }.unwrap();
        unsafe { DestroyWindow(parent) }.unwrap();
    }

    #[test]
    fn disabling_the_owner_during_motion_refuses_only_the_owner() {
        let owner = window(None, WS_POPUP, 10);
        let dialog = window(Some(owner), WS_POPUP, 10);
        let check = |window: HWND| Target::own(window.0 as u64).refuse_blocked_window();
        assert!(check(owner).is_ok());
        let _ = unsafe { EnableWindow(owner, false) };
        let refusal = check(owner).unwrap_err();
        assert!(refusal.is(RefusalCode::ElementDisabled), "{refusal}");
        assert!(check(dialog).is_ok());
        let _ = unsafe { EnableWindow(owner, true) };
        assert!(check(owner).is_ok());
        unsafe { DestroyWindow(owner) }.unwrap();
    }

    /// Every route that posts keys, to a window by itself.
    async fn post_keys(native: &Native, hwnd: u64) -> [(ToolResult, Duration); 3] {
        let args = |name: &str, value: &str| json!({ "window_id": hwnd, name: value });
        [
            call(native, Operation::PressKey, args("key", "a")).await,
            call(native, Operation::PressKey, args("key", "f5")).await,
            call(native, Operation::TypeText, args("text", "hi")).await,
        ]
    }

    #[tokio::test]
    async fn a_hung_window_refuses_every_posted_key_and_receives_nothing() {
        const HANG: Duration = Duration::from_secs(10);
        let wait_until = |deadline: Duration, done: &dyn Fn() -> bool| {
            let started = Instant::now();
            while !done() && started.elapsed() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let keys = Arc::new(AtomicUsize::new(0));
        let awake = Arc::new(AtomicBool::new(false));
        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (read, woke) = (keys.clone(), awake.clone());
        let target = std::thread::spawn(move || {
            let hwnd = window(None, WS_POPUP, 10);
            hwnd_tx.send(hwnd.0 as u64).unwrap();
            std::thread::sleep(HANG);
            while matches!(stop_rx.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                let mut msg = MSG::default();
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN | WM_CHAR) {
                        read.fetch_add(1, Ordering::SeqCst);
                    }
                    unsafe { DispatchMessageW(&msg) };
                }
                woke.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = unsafe { DestroyWindow(hwnd) };
        });
        let hwnd = hwnd_rx.recv().unwrap();
        let native = Native::for_test();

        let hung = post_keys(&native, hwnd).await;
        wait_until(HANG * 2, &|| awake.load(Ordering::SeqCst));
        let received_while_hung = keys.load(Ordering::SeqCst);
        let key = json!({ "window_id": hwnd, "key": "a" });
        let (answered, _) = call(&native, Operation::PressKey, key).await;
        wait_until(Duration::from_secs(2), &|| keys.load(Ordering::SeqCst) > 0);
        let received_after_wake = keys.load(Ordering::SeqCst);
        let _ = stop_tx.send(());
        target.join().unwrap();

        for (result, elapsed) in &hung {
            let structured = result.structured_content.as_ref().expect("refusal");
            assert_eq!(structured["code"], "app_unresponsive", "{result:?}");
            assert_eq!(structured["effect"], "refused", "{result:?}");
            assert!(elapsed < &Duration::from_secs(3), "after {elapsed:?}");
        }
        assert_eq!(received_while_hung, 0, "a refused call posted input");
        assert_ne!(answered.is_error, Some(true), "{answered:?}");
        assert_eq!(received_after_wake, 1, "the awake target got one key");
    }

    #[tokio::test]
    async fn a_destroyed_window_is_not_refused_as_unresponsive() {
        let window = window(None, WS_POPUP, 10);
        unsafe { DestroyWindow(window) }.unwrap();
        let expected = windows::core::Error::from(ERROR_INVALID_WINDOW_HANDLE);
        for (result, _) in post_keys(&Native::for_test(), window.0 as u64).await {
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let said = serde_json::to_string(&result).unwrap();
            assert!(said.contains(&expected.message()), "{said}");
        }
    }

    #[test]
    fn clamp_keeps_inside_points_and_clamps_outside_ones() {
        let rect = (10, 20, 110, 220);
        assert_eq!(clamp_point_to_rect((50, 100), rect), (50, 100));
        assert_eq!(clamp_point_to_rect((10, 20), rect), (10, 20));
        assert_eq!(clamp_point_to_rect((109, 219), rect), (109, 219));
        assert_eq!(clamp_point_to_rect((50, 1050), rect), (50, 219));
        assert_eq!(clamp_point_to_rect((50, -100), rect), (50, 20));
        assert_eq!(clamp_point_to_rect((-5, 100), rect), (10, 100));
        assert_eq!(clamp_point_to_rect((200, 100), rect), (109, 100));
    }

    #[test]
    fn cursor_point_clamps_into_a_window_and_centers_without_a_rect() {
        let parent = window(None, WS_POPUP, 100);
        unsafe { MoveWindow(parent, 50, 60, 200, 300, false).unwrap() };
        let hwnd = parent.0 as u64;
        let inside = cursor_point_in_window(hwnd, (100, 150), true);
        assert_eq!(inside, (100, 150));
        let below = cursor_point_in_window(hwnd, (100, 2000), true);
        assert!(below.1 < 2000, "y should be clamped: {below:?}");
        let no_rect = cursor_point_in_window(hwnd, (0, 0), false);
        assert!(
            no_rect.0 > 50 && no_rect.1 > 60,
            "should be window center: {no_rect:?}"
        );
        unsafe { DestroyWindow(parent) }.unwrap();
        let destroyed = cursor_point_in_window(hwnd, (7, 8), true);
        assert_eq!(destroyed, (7, 8));
    }
}
