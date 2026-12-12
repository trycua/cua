// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Passive, process-wide observation. Never request consent or read key data.

use std::ffi::c_void;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use core_foundation::base::{CFRelease, TCFType};
use core_foundation::mach_port::{
    CFMachPort, CFMachPortInvalidate, CFMachPortIsValid, CFMachPortRef,
};
use core_foundation::runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopRunResult};
use core_graphics::event::{
    CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, EventField,
};
use core_graphics::geometry::CGPoint;
use cua_driver_core::user_input::{
    now_ms, InputKind, InputSource, MouseButton, ObservedInput, UserInputLog, UserInputMonitor,
};

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

// Disable notifications can carry a null event, unlike the &CGEvent argument
// of core-graphics 0.24's callback.
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGEventTapCreate(
        location: CGEventTapLocation,
        placement: CGEventTapPlacement,
        options: CGEventTapOptions,
        mask: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        context: *mut c_void,
    ) -> CFMachPortRef;
    fn CGEventTapEnable(port: *mut c_void, enabled: bool);
    fn CGEventTapIsEnabled(port: CFMachPortRef) -> bool;
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

pub(crate) fn can_listen() -> bool {
    unsafe { CGPreflightListenEventAccess() }
}

fn secure() -> bool {
    unsafe { IsSecureEventInputEnabled() != 0 }
}

pub(crate) struct MacMonitor;

impl UserInputMonitor for MacMonitor {
    fn ensure_started(&self, log: &Arc<UserInputLog>) -> Result<(), String> {
        static THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
        let mut thread = THREAD.lock().unwrap_or_else(|e| e.into_inner());
        if !can_listen() {
            log.mark_gap();
            return Err("Allow Input Monitoring in System Settings → Privacy & Security.".into());
        }
        log.set_keyboard_unavailable(secure());
        if thread.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(());
        }
        let (tx, rx) = mpsc::sync_channel(1);
        let log = log.clone();
        let handle = std::thread::Builder::new()
            .name("cua-user-input".into())
            .spawn(move || {
                if let Err(reason) = listen(&log, &tx) {
                    let _ = tx.send(Err(reason));
                }
                log.mark_gap();
            })
            .map_err(|e| e.to_string())?;
        rx.recv().map_err(|e| e.to_string())??;
        *thread = Some(handle);
        Ok(())
    }
}

// Quartz event types. Modifier-only changes have no down/up direction
// without inspecting the key, so do not subscribe to flagsChanged.
fn kind(event: u32) -> Option<InputKind> {
    Some(match event {
        1 | 3 | 25 => InputKind::MouseDown,
        2 | 4 | 26 => InputKind::MouseUp,
        5 | 6 | 7 | 27 => InputKind::MouseMove,
        10 => InputKind::KeyDown,
        11 => InputKind::KeyUp,
        22 => InputKind::Wheel,
        _ => return None,
    })
}

fn listen(log: &UserInputLog, ready: &mpsc::SyncSender<Result<(), String>>) -> Result<(), String> {
    let mask = (0..64)
        .filter(|&n| kind(n).is_some())
        .fold(0u64, |m, n| m | (1 << n));
    // The run loop and port live only on this thread. The caller owns the
    // log until after the port has been invalidated.
    unsafe {
        let raw = CGEventTapCreate(
            CGEventTapLocation::AnnotatedSession,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::ListenOnly,
            mask,
            observe,
            std::ptr::from_ref(log).cast_mut().cast(),
        );
        if raw.is_null() {
            return Err("macOS refused the listen-only session event tap".into());
        }
        let port = CFMachPort::wrap_under_create_rule(raw);
        let source = port
            .create_runloop_source(0)
            .map_err(|_| "Cannot schedule input tap")?;
        let run_loop = CFRunLoop::get_current();
        run_loop.add_source(&source, kCFRunLoopDefaultMode);
        CGEventTapEnable(raw as _, true);
        if !CGEventTapIsEnabled(raw) {
            CFMachPortInvalidate(raw);
            return Err("macOS disabled the input tap".into());
        }
        let _ = ready.send(Ok(()));
        // Sample even in a quiet session: no key events arrive during Secure
        // Event Input. Reads also sample it for an immediate answer.
        while CFMachPortIsValid(raw) != 0 {
            if matches!(
                CFRunLoop::run_in_mode(kCFRunLoopDefaultMode, Duration::from_millis(100), false),
                CFRunLoopRunResult::Finished | CFRunLoopRunResult::Stopped
            ) {
                break;
            }
            log.set_keyboard_unavailable(secure());
            if !CGEventTapIsEnabled(raw) {
                log.mark_gap();
                CGEventTapEnable(raw as _, true);
                if !CGEventTapIsEnabled(raw) {
                    break;
                }
            }
        }
        CFMachPortInvalidate(raw);
    }
    Ok(())
}

fn source(pid: i64, state: i64) -> InputSource {
    if pid == i64::from(std::process::id()) {
        InputSource::Driver
    } else if pid == 0 && state == 1 {
        InputSource::Hardware
    } else {
        InputSource::Injected
    }
}

// Keep a stalled application from holding up the session tap. Only ask
// for the focused window, never the focused control or its value.
fn key_window(pid: i32) -> Option<u32> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_element_attr, AXUIElementCreateApplication,
        AXUIElementSetMessagingTimeout,
    };
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        AXUIElementSetMessagingTimeout(app, 0.025);
        let window = copy_element_attr(app, "AXFocusedWindow");
        CFRelease(app as _);
        let window = window?;
        let id = ax_get_window_id(window);
        CFRelease(window as _);
        id
    }
}

extern "C" fn observe(
    _: *mut c_void,
    ty: u32,
    event: *mut c_void,
    context: *mut c_void,
) -> *mut c_void {
    let log = unsafe { &*context.cast::<UserInputLog>() };
    let Some(kind) = kind(ty) else {
        // Quartz disabled the tap. The run loop will attempt to resume it.
        log.mark_gap();
        return event;
    };
    if event.is_null() {
        return event;
    }
    let time = now_ms();
    let field = |id| unsafe { CGEventGetIntegerValueField(event, id) };
    let source = source(
        field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID),
        field(EventField::EVENT_SOURCE_STATE_ID),
    );
    let target = i32::try_from(field(EventField::EVENT_TARGET_UNIX_PROCESS_ID))
        .ok()
        .filter(|p| *p > 0);
    let mut input = ObservedInput {
        kind,
        source,
        button: None,
        x: None,
        y: None,
        pid: None,
        window_id: None,
    };
    if matches!(kind, InputKind::KeyDown | InputKind::KeyUp) {
        if secure() {
            log.set_keyboard_unavailable(true);
            return event;
        }
        let pid = target.or_else(crate::input::skylight::front_process_pid);
        input.pid = pid.map(|p| p as u32);
        input.window_id = pid.and_then(key_window).map(u64::from);
    } else {
        let point = unsafe { CGEventGetLocation(event) };
        input.x = Some(point.x.round() as i32);
        input.y = Some(point.y.round() as i32);
        if matches!(kind, InputKind::MouseDown | InputKind::MouseUp) {
            input.button = match field(EventField::MOUSE_EVENT_BUTTON_NUMBER) {
                0 => Some(MouseButton::Left),
                1 => Some(MouseButton::Right),
                2 => Some(MouseButton::Middle),
                3 => Some(MouseButton::X1),
                4 => Some(MouseButton::X2),
                _ => None,
            };
        }
        let window = u32::try_from(field(EventField::MOUSE_EVENT_WINDOW_UNDER_MOUSE_POINTER))
            .ok()
            .filter(|w| *w != 0);
        input.window_id = window.map(u64::from);
        input.pid = window
            .and_then(crate::windows::describe_window)
            .map(|w| w.pid)
            .or(target)
            .map(|p| p as u32);
    }
    log.record(input, time);
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quartz_drag_and_key_activity_keep_the_shared_kinds() {
        for event in [5, 6, 7, 27] {
            assert_eq!(kind(event), Some(InputKind::MouseMove));
        }
        assert_eq!(kind(10), Some(InputKind::KeyDown));
        assert_eq!(kind(11), Some(InputKind::KeyUp));
        assert_eq!(kind(12), None);
        assert_eq!(kind(22), Some(InputKind::Wheel));
    }

    #[test]
    fn a_software_sender_takes_precedence_over_hid_state() {
        assert_eq!(source(0, 1), InputSource::Hardware);
        assert_eq!(source(0, -1), InputSource::Injected);
        assert_eq!(
            source(i64::from(std::process::id()), 1),
            InputSource::Driver
        );
        assert_eq!(
            source(i64::from(std::process::id()) + 1, 1),
            InputSource::Injected
        );
    }
}
