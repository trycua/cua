// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the user's key window while a background target opens a menu.
//!
//! When an app that is not active opens a menu (a popup button, a `<select>`,
//! a context menu), AppKit's menu tracking calls
//! `SLPSStealKeyFocusReturningID`. WindowServer then tells the app that holds
//! key focus, normally the user's frontmost app, that it lost key focus, and
//! routes the keyboard to the menu until it closes. The user's window resigns
//! key and their typing stops landing in it, even though no app was activated
//! and no window was raised.
//!
//! While the driver acts on a background target, this module holds a
//! per-process event tap on the user's frontmost app. When that app is told it
//! lost key focus to a guarded target (a type-21 event, subtype `0x4000`, whose
//! field 73 is the thief's pid), the tap releases the theft by id with
//! `SLPSReleaseKeyFocusWithID` and drops the event. The user's app never sees
//! the loss; the menu stays open and is still operable through accessibility.
//!
//! Opening a menu also makes WindowServer order the menu's window group to the
//! front, which lifts the target's parent window above the user's window. No
//! client can stop that ordering or reorder another app's windows, so the
//! guard restores the order right after: once the menu window is on screen
//! (and again when the action ends), if a target window sits above the user's
//! front window, the already-active front app is re-activated with all its
//! windows. Key status does not move and the menu stays open; the raise is
//! visible for at most a frame or two.
//!
//! Theft ids come from one session-wide counter that only the thief learns.
//! The guard learns the target's id only after the tap has seen the theft:
//! it steals and releases key focus on the driver's own connection, which
//! takes the next id, and then releases the newest live theft below it. By
//! then the target's menu already holds the keyboard, so the round trip costs
//! the user nothing. Arming the guard never moves key focus: a steal on every
//! action used to route a user keystroke that arrived in that instant to the
//! driver, which dropped it.
//!
//! The driver's steal tells the current key-focus holder, the target whose
//! menu is open, that it lost key focus, and AppKit ends menu tracking on that
//! notice. So the guard also taps each guarded target and drops the notices
//! whose thief is the driver itself; the menu stays open through the lookup.

use cua_driver_core::desktop_state::{desktop, Decision, FocusOps, OrderWatch, UndoWatch};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::input::skylight;

/// How long a guarded target's tap hides the driver's own theft after an id
/// lookup starts. Outside that window the notice passes: the target may be the
/// frontmost app by then, and dropping a key-focus change there leaves AppKit
/// with a stale key window.
const LOOKUP_WINDOW: Duration = Duration::from_millis(500);
/// Older ids tried after the newest one when another app stole in between.
const ID_SLACK: i32 = 3;
/// Longest wait for the thief's menu window before releasing the theft.
const MENU_WAIT: Duration = Duration::from_millis(150);
/// CGWindowLevel of popup menus (`kCGPopUpMenuWindowLevel`).
const POPUP_MENU_LAYER: i32 = 101;

/// Whether a normal-level window of `target` sits above the frontmost
/// normal-level window of `front` in the on-screen order.
pub fn target_window_above_front(target: i32, front: i32) -> bool {
    // Every layer, without the Space queries of `visible_windows`: this runs
    // while the raise is on screen, so it has to be quick. On-screen windows
    // only: the all-windows list did not show a Chromium raise.
    target_above_front_descriptions(&crate::windows::on_screen_descriptions(), target, front)
}

/// Same ordering check as [`target_above_front_in`] over a front-to-back
/// on-screen [`crate::windows::WindowDescription`] slice (smaller index is
/// frontmost).
pub(crate) fn target_above_front_descriptions(
    windows: &[crate::windows::WindowDescription],
    target: i32,
    front: i32,
) -> bool {
    let top = |pid: i32| {
        windows.iter().position(|w| {
            w.pid == pid
                && w.layer == 0
                && w.is_on_screen
                && w.bounds.width > 1.0
                && w.bounds.height > 1.0
        })
    };
    match (top(target), top(front)) {
        (Some(t), Some(f)) => t < f,
        _ => false,
    }
}

#[cfg(test)]
fn target_above_front_in(windows: &[crate::windows::WindowInfo], target: i32, front: i32) -> bool {
    let top = |pid: i32| {
        windows
            .iter()
            .filter(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
            .filter(|w| w.bounds.width > 1.0 && w.bounds.height > 1.0)
            .map(|w| w.z_index)
            .max()
    };
    match (top(target), top(front)) {
        (Some(t), Some(f)) => t > f,
        _ => false,
    }
}

/// Put the user's window back above a background target that raised its
/// window (AppKit orders a popup menu's window group to the front, which
/// lifts its parent window). The user's app raises its own focused window,
/// which restores the order without an activation or a key change; the
/// target's menu stays open. Only if that fails, re-activate the user's app
/// with all its windows, a request the system may ignore.
pub fn restore_order_now(target: i32, front: i32, watch: &UndoWatch) -> bool {
    // NSWorkspace's frontmost reading can lag inside the daemon; the caller
    // has already checked WindowServer's front process. Each step rechecks
    // `watch`, so a driver activation meanwhile is not undone.
    if !target_window_above_front(target, front) || !watch.is_armed() {
        return false;
    }
    let raise_watch = watch.clone();
    crate::ax::bindings::raise_focused_window_of_pid_if(front, move || raise_watch.is_armed())
        || (watch.is_armed() && activate_with_all_windows(front))
}

fn activate(pid: i32, options: NSApplicationActivationOptions) -> bool {
    unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }
        .is_some_and(|app| unsafe { app.activateWithOptions(options) })
}

fn activate_with_all_windows(front: i32) -> bool {
    activate(
        front,
        NSApplicationActivationOptions::NSApplicationActivateAllWindows,
    )
}

/// Whether opening a menu in `window_id` of the background app `pid` would
/// raise that window over another app's window.
///
/// A menu that opens in an app that is not frontmost (a popup button, a
/// `<select>`) makes WindowServer order the menu's window group to the front,
/// and that group includes the window the menu belongs to. [`restore_order_now`]
/// puts the user's window back about 20 ms later, but the raise is on screen
/// for a frame or two first, so a background action must not open such a
/// menu. Nothing is raised when the app is frontmost or when no other app's
/// window sits above `window_id`.
pub fn menu_open_would_raise(pid: i32, window_id: u32) -> bool {
    menu_open_would_raise_with_windows(pid, window_id, None)
}

/// Like [`menu_open_would_raise`], reusing or populating `windows` when a
/// WindowServer snapshot is needed.
pub(crate) fn menu_open_would_raise_with_windows(
    pid: i32,
    window_id: u32,
    windows: Option<&mut crate::windows::OnScreenWindows>,
) -> bool {
    if crate::apps::frontmost_pid() == Some(pid) {
        return false;
    }
    match windows {
        Some(cache) => {
            window_below_another_app_descriptions(cache.get_or_capture(), pid, window_id)
        }
        None => window_below_another_app_descriptions(
            &crate::windows::on_screen_descriptions(),
            pid,
            window_id,
        ),
    }
}

/// Same stacking check as [`window_below_another_app`] over a front-to-back
/// on-screen [`crate::windows::WindowDescription`] slice (earlier entries are
/// in front).
pub(crate) fn window_below_another_app_descriptions(
    windows: &[crate::windows::WindowDescription],
    pid: i32,
    window_id: u32,
) -> bool {
    let Some(target_pos) = windows
        .iter()
        .position(|w| w.window_id == window_id && w.pid == pid && w.is_on_screen)
    else {
        return false;
    };
    windows[..target_pos].iter().any(|w| {
        w.pid != pid
            && w.layer == 0
            && w.is_on_screen
            && w.bounds.width > 1.0
            && w.bounds.height > 1.0
    })
}

#[cfg(test)]
fn window_below_another_app(
    windows: &[crate::windows::WindowInfo],
    pid: i32,
    window_id: u32,
) -> bool {
    let Some(target) = windows
        .iter()
        .find(|w| w.window_id == window_id && w.pid == pid && w.is_on_screen)
    else {
        return false;
    };
    windows.iter().any(|w| {
        w.pid != pid
            && w.layer == 0
            && w.is_on_screen
            && w.bounds.width > 1.0
            && w.bounds.height > 1.0
            && w.z_index > target.z_index
    })
}

/// How often the guard has undone a background target's raise or
/// self-activation since the daemon started. An action compares these before
/// and after to tell the caller that the user's window was disturbed and put
/// back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Undone {
    /// The target's window was raised over the user's window and put back.
    pub raises: u64,
    /// The target activated itself and the user's app was made active again.
    pub activations: u64,
}

pub fn undone() -> Undone {
    lock().undone
}

pub(crate) fn note_activation_undone() {
    lock().undone.activations += 1;
}

fn restore_front_if_raised(target: i32, front: i32) -> bool {
    if crate::apps::frontmost_pid() != Some(front) || !target_window_above_front(target, front) {
        return false;
    }
    let restored =
        crate::ax::bindings::raise_focused_window_of_pid(front) || activate_with_all_windows(front);
    if restored {
        crate::cursor::overlay::request_repin();
    }
    lock().undone.raises += 1;
    tracing::debug!(
        target,
        front,
        restored,
        "restored the user's window above a background target"
    );
    true
}

/// Whether WindowServer's front process is the background target: it
/// activated itself (`activateIgnoringOtherApps:`) in answer to the action,
/// such as Chrome focusing its omnibox on cmd+L or GnuCash opening a register
/// on a double-click. No client can stop an app from activating itself.
fn target_self_activated(front_process: Option<i32>, target: i32, front: i32) -> bool {
    target != front && front_process == Some(target)
}

/// Undo a background target's self-activation: re-activate the user's app
/// and hand key focus back to its window. Reads WindowServer's front process
/// directly; `NSWorkspace` only learns of the activation once the daemon's run
/// loop processes the notice, which took about a second in Bench v2 CDB-G04.
///
/// `watch` says whether the activation is the target's own to undo.
pub fn revert_now(target: i32, front: i32, watch: &UndoWatch) -> bool {
    if !target_self_activated(skylight::front_process_pid(), target, front) {
        return false;
    }
    // The driver activated an app since `watch` was armed, or the user may
    // have switched to the target themselves (a click on its window, or
    // Cmd-Tab).
    if watch.decide(crate::focus_guard::user_switched_recently) == Decision::Leave {
        return false;
    }
    let started = Instant::now();
    // Make the user's key window frontmost and key again, the way the
    // foreground tools front an exact window (a user-generated front request
    // plus the make-key records). `NSRunningApplication.activate` from the
    // daemon is only a request under cooperative activation and can be
    // ignored, so it is the fallback.
    let restored = skylight::key_window_of_pid(front)
        .is_some_and(|wid| skylight::return_key_to(front, wid))
        && skylight::front_process_pid() == Some(front);
    if !restored {
        activate(front, NSApplicationActivationOptions(0));
    }
    note_activation_undone();
    tracing::debug!(
        target,
        front,
        restored,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "reverted a background target's self-activation"
    );
    true
}

fn wait_for_menu_window(pid: i32, budget: Duration) {
    let deadline = Instant::now() + budget;
    loop {
        // A menu is above the layer-zero windows in the regular list.
        if crate::windows::all_windows_any_layer()
            .iter()
            .any(|w| w.pid == pid && w.layer >= POPUP_MENU_LAYER && w.is_on_screen)
        {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let epoch = desktop().snapshot().epoch;
        let next = deadline.min(now + Duration::from_millis(5));
        desktop().until(next, |s| (s.epoch != epoch).then_some(()));
    }
}

/// CGEvent type of the WindowServer focus notices an app receives.
const FOCUS_NOTICE_TYPE: u32 = 21;
/// Field holding the notice subtype.
const FIELD_SUBTYPE: u32 = 64;
/// Field holding the pid of the process that took key focus.
const FIELD_THIEF_PID: u32 = 73;
/// Subtype: "you lost key focus".
const SUBTYPE_LOST_KEY_FOCUS: i64 = 0x4000;

const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreateForPid(
        pid: i32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopDefaultMode: *const c_void;
}

#[derive(Default)]
struct State {
    /// Tapped process -> its tap's mach port. A tap sits on the app that holds
    /// key focus and on each guarded target; its own thread removes it once
    /// neither applies (see [`keep_tap`]).
    taps: HashMap<i32, usize>,
    /// The app that held key focus when a target was last guarded.
    front: Option<i32>,
    /// End of the window in which taps drop the driver's own theft notice
    /// (see [`release_target_theft`]).
    lookup_until: Option<Instant>,
    undone: Undone,
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// While alive and shortly after, key-focus thefts by the guarded pid are handed
/// back to the user's frontmost app and the window order is watched.
pub type Lease = OrderWatch;

/// Guard the user's key focus while the driver acts on `target_pid` in the
/// background. Returns `None` (no guard) when the target is the frontmost app,
/// when there is no other frontmost app, or when the SPIs or the event tap are
/// unavailable; the action then runs exactly as before.
pub fn protect(target_pid: i32) -> Option<Lease> {
    protect_with_windows(target_pid, None)
}

/// Choose the initial `FocusOps::raised` probe for `guard_order`.
///
/// When `windows` is already populated from an earlier check in the same
/// pre-action preamble, reuse it without querying WindowServer again. When
/// `None`, pass [`target_window_above_front`] so `guard_order` still skips the
/// WindowServer read whenever it is already restoring `(target_pid, front)`.
fn raised_probe(
    windows: Option<&[crate::windows::WindowDescription]>,
    target_pid: i32,
    front: i32,
) -> fn(i32, i32) -> bool {
    fn already_raised(_: i32, _: i32) -> bool {
        true
    }
    fn not_raised(_: i32, _: i32) -> bool {
        false
    }
    match windows {
        Some(snapshot) if target_above_front_descriptions(snapshot, target_pid, front) => {
            already_raised
        }
        Some(_) => not_raised,
        None => target_window_above_front,
    }
}

/// Like [`protect`], reusing an already-captured front-to-back on-screen
/// snapshot for the initial stacking-order check.
pub(crate) fn protect_with_windows(
    target_pid: i32,
    windows: Option<&[crate::windows::WindowDescription]>,
) -> Option<Lease> {
    if cua_driver_core::desktop_state::DesktopMode::foreground()
        || std::env::var_os("CUA_DRIVER_DISABLE_KEY_FOCUS_GUARD").is_some()
    {
        return None;
    }
    let own = std::process::id() as i32;
    if !skylight::key_focus_theft_available() {
        return None;
    }
    // Tap the process that holds key focus now. That is the one WindowServer
    // tells when a menu steals it, and it may be a non-activating panel
    // rather than the frontmost app. Only guard when it is the frontmost app:
    // otherwise a launcher-style panel would see the calibration theft.
    let front = crate::apps::frontmost_pid()?;
    let holder = skylight::key_focus_pid().unwrap_or(front);
    if holder != front || front == target_pid || front == own {
        return None;
    }
    lock().front = Some(front);
    // Watch first, so an idle tap cannot stop right after ensure_tap. If an
    // active watch is already restoring `(target_pid, front)` in this epoch,
    // its ordering is preserved, so a transient raise from an earlier step is
    // not mistaken for the user's resting window order.
    let lease = desktop().guard_order(
        target_pid,
        front,
        UndoWatch::arm(),
        FocusOps {
            raised: raised_probe(windows, target_pid, front),
            revert: revert_now,
            restore: restore_front_if_raised,
        },
    )?;
    if !ensure_tap(front) {
        return None;
    }
    // Arming this tap does not move key focus either. Without it, the
    // driver's id lookup would close the target's menu.
    ensure_tap(target_pid);
    Some(lease)
}

/// Whether key-focus thefts by `pid` are background menu thefts to release.
/// Not once the driver itself has activated an app since the guard was armed
/// (bring_to_front, launch_app, foreground delivery): the target taking key
/// focus then is that activation, and releasing it would leave the target
/// active without a key window (0.35.4 gate: bring_to_front within the tail
/// of a refused background invoke_menu, then the foreground invoke_menu found
/// its key-window-gated item disabled).
fn is_guarded(pid: i32) -> bool {
    desktop().guards(Some(pid))
}

/// Release the theft a guarded target just made. Only called once the tap
/// has seen that theft, so the target's menu holds the keyboard already: a
/// steal on the driver's own connection takes the next id, and the target's
/// theft is the newest live one below it.
fn release_target_theft() -> bool {
    lock().lookup_until = Some(Instant::now() + LOOKUP_WINDOW);
    let Some(own) = skylight::steal_key_focus() else {
        return false;
    };
    skylight::release_key_focus(own);
    release_newest_theft_below(own, skylight::release_key_focus).is_some()
}

/// Release the newest live theft older than `own`, trying [`ID_SLACK`] older
/// ids too in case another app stole in between. `release` returns 0 when the
/// id was live. Pure apart from `release`, for tests.
fn release_newest_theft_below(own: i32, mut release: impl FnMut(i32) -> i32) -> Option<i32> {
    (1..=ID_SLACK + 1)
        .map(|back| own.wrapping_sub(back))
        .find(|&id| id != 0 && release(id) == 0)
}

/// What the tap does with one focus notice. Pure, for tests.
#[derive(Debug, PartialEq, Eq)]
enum NoticeAction {
    Pass,
    /// The driver's own theft while it looks up a target's id: swallow it.
    DropOwn,
    /// A guarded target stole key focus: release it, then swallow the notice.
    ReleaseAndDrop,
}

fn classify_notice(
    event_type: u32,
    subtype: i64,
    thief_pid: i64,
    own_pid: i32,
    guarded: impl Fn(i32) -> bool,
) -> NoticeAction {
    if event_type != FOCUS_NOTICE_TYPE || subtype != SUBTYPE_LOST_KEY_FOCUS {
        return NoticeAction::Pass;
    }
    let Ok(thief) = i32::try_from(thief_pid) else {
        return NoticeAction::Pass;
    };
    if thief == own_pid {
        NoticeAction::DropOwn
    } else if guarded(thief) {
        NoticeAction::ReleaseAndDrop
    } else {
        NoticeAction::Pass
    }
}

/// The tap on `tapped` (its `user_info`), the front app or a guarded target.
///
/// Either may be told that the driver's id lookup took key focus: drop that
/// notice. AppKit ends menu tracking on it, which closed popups and context
/// menus the action had just opened. The driver's key-focus changes outside a
/// lookup pass: the tap outlives the action by the tail, and a foreground
/// action that follows (bring_to_front, then invoke_menu) needs AppKit to see
/// them, or its menu items validate against a stale key window (0.35.4 gate,
/// harness_appkit_invoke_menu_live_path).
extern "C" fn on_notice(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    tapped: *mut c_void,
) -> *mut c_void {
    let tapped = tapped as isize as i32;
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
        if let Some(port) = lock().taps.get(&tapped) {
            unsafe { CGEventTapEnable(*port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null() {
        return event;
    }
    let (subtype, thief) = unsafe {
        (
            CGEventGetIntegerValueField(event, FIELD_SUBTYPE),
            CGEventGetIntegerValueField(event, FIELD_THIEF_PID),
        )
    };
    let own = std::process::id() as i32;
    let drop_notice = match classify_notice(event_type, subtype, thief, own, is_guarded) {
        NoticeAction::Pass => false,
        NoticeAction::DropOwn => lock()
            .lookup_until
            .is_some_and(|until| Instant::now() < until),
        // Swallow the notice now, so the user's window never resigns key,
        // but release the theft only once the menu window is on screen.
        // Released earlier, AppKit orders the menu's window group to the
        // front, which raises the target's window over the user's.
        NoticeAction::ReleaseAndDrop => {
            let thief = thief as i32;
            lock().front == Some(tapped)
                && std::thread::Builder::new()
                    .name("cua-key-focus-release".into())
                    .spawn(move || {
                        wait_for_menu_window(thief, MENU_WAIT);
                        restore_front_if_raised(thief, tapped);
                        let released = release_target_theft();
                        tracing::debug!(thief, released, "background key-focus theft");
                    })
                    .is_ok()
        }
    };
    if drop_notice {
        std::ptr::null_mut()
    } else {
        event
    }
}

/// Make sure `pid` has a focus-notice tap, on its own run-loop thread.
fn ensure_tap(pid: i32) -> bool {
    /// `kCFRunLoopRunFinished`: the tap's port died, with its process.
    const FINISHED: i32 = 1;
    if lock().taps.contains_key(&pid) {
        return true;
    }
    let (ready, tapped) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("cua-key-focus-guard".into())
        .spawn(move || unsafe {
            let mask = 1u64 << FOCUS_NOTICE_TYPE;
            // kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0.
            let port =
                CGEventTapCreateForPid(pid, 0, 0, mask, on_notice, pid as isize as *mut c_void);
            if port.is_null() {
                return;
            }
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            if !source.is_null() {
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
                CGEventTapEnable(port, true);
                lock().taps.insert(pid, port as usize);
                let _ = ready.send(());
                while keep_tap(pid, port as usize)
                    && CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0, 0) != FINISHED
                {
                }
                lock().taps.retain(|_, live| *live != port as usize);
                CFRelease(source);
            }
            CFMachPortInvalidate(port);
            CFRelease(port);
        });
    let up = spawned.is_ok() && tapped.recv_timeout(Duration::from_secs(2)).is_ok();
    if !up {
        tracing::warn!(pid, "key-focus guard: event tap unavailable");
    }
    up
}

/// Whether the tap on `pid` is still wanted, so the driver keeps no tap on
/// the user's app between tasks. Forgets it when it is not.
fn keep_tap(pid: i32, port: usize) -> bool {
    let mut st = lock();
    let wanted = is_guarded(pid) || (st.front == Some(pid) && desktop().guards(None));
    if st.taps.get(&pid) != Some(&port) {
        return false;
    }
    if !wanted {
        st.taps.remove(&pid);
    }
    wanted
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: i32 = 100;

    #[test]
    fn a_guarded_target_theft_is_released_and_swallowed() {
        let action = classify_notice(21, 0x4000, 42, OWN, |pid| pid == 42);
        assert_eq!(action, NoticeAction::ReleaseAndDrop);
    }

    fn win(pid: i32, layer: i32, z_index: usize) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id: z_index as u32,
            pid,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn only_the_targets_own_activation_is_reverted() {
        // The target is WindowServer's front process: it activated itself.
        assert!(super::target_self_activated(Some(7), 7, OWN));
        // The user's app is still in front, or a third app took it (not ours
        // to undo), or nothing is known.
        assert!(!super::target_self_activated(Some(OWN), 7, OWN));
        assert!(!super::target_self_activated(Some(9), 7, OWN));
        assert!(!super::target_self_activated(None, 7, OWN));
        // A target that is the user's app is never reverted.
        assert!(!super::target_self_activated(Some(7), 7, 7));
    }

    #[test]
    fn a_target_window_above_the_users_window_is_detected() {
        // z_index: higher is closer to the front.
        let raised = [win(7, 0, 3), win(42, 0, 5), win(7, 0, 4)];
        assert!(target_above_front_in(&raised, 42, 7));
        let below = [win(7, 0, 5), win(42, 0, 3)];
        assert!(!target_above_front_in(&below, 42, 7));
        // A menu-level window does not count; only normal windows are raised.
        let menu_only = [win(7, 0, 4), win(42, 101, 9), win(42, 0, 2)];
        assert!(!target_above_front_in(&menu_only, 42, 7));
        // Without a window of either app there is nothing to restore.
        assert!(!target_above_front_in(&[win(42, 0, 9)], 42, 7));
    }

    #[test]
    fn a_menu_would_raise_a_window_that_another_app_covers() {
        // The target's window 3 sits under the user's window 5.
        let covered = [win(42, 0, 3), win(7, 0, 5)];
        assert!(window_below_another_app(&covered, 42, 3));
        // Already in front of every other app's window: nothing moves.
        let on_top = [win(7, 0, 3), win(42, 0, 5)];
        assert!(!window_below_another_app(&on_top, 42, 5));
        // The target's own windows, menus and the menu bar do not count.
        let own_and_menus = [win(42, 0, 3), win(42, 0, 4), win(7, 101, 6), win(7, 25, 7)];
        assert!(!window_below_another_app(&own_and_menus, 42, 3));
        // A window that is not on screen is not judged here.
        assert!(!window_below_another_app(&covered, 42, 99));
    }

    /// The taps hide only the driver's own id lookup: AppKit closes an open
    /// menu when its app is told it lost key focus (0.35.3 release gate: popup
    /// click, popup set_value and context menu all closed).
    #[test]
    fn only_the_drivers_own_theft_notice_counts_as_its_lookup() {
        let own = |kind, subtype, thief| {
            classify_notice(kind, subtype, thief, OWN, |_| false) == NoticeAction::DropOwn
        };
        assert!(own(21, 0x4000, OWN as i64));
        // Another app taking key focus still closes the menu, as it should.
        assert!(!own(21, 0x4000, 42));
        // Other notices and event types pass.
        assert!(!own(21, 0x2000, OWN as i64));
        assert!(!own(10, 0x4000, OWN as i64));
    }

    /// A tap lives as long as a guarded target needs it, and a newer tap on
    /// the same process retires the older one.
    #[test]
    fn a_tap_ends_with_the_last_guarded_target() {
        const FRONT: i32 = -71;
        const TARGET: i32 = -72;
        const DONE: i32 = -73;
        let untouched = FocusOps {
            raised: |_, _| false,
            revert: |_, _, _| false,
            restore: |_, _| false,
        };
        let guard = desktop().guard_order(TARGET, FRONT, UndoWatch::arm(), untouched);
        {
            let mut st = lock();
            st.front = Some(FRONT);
            st.taps.extend([(FRONT, 1), (TARGET, 2), (DONE, 3)]);
        }
        assert!(keep_tap(FRONT, 1) && keep_tap(TARGET, 2), "a live lease");
        assert!(!keep_tap(TARGET, 4), "not the registered tap");
        drop(guard);
        assert!(keep_tap(TARGET, 2), "the tail after the lease");
        assert!(!keep_tap(DONE, 3), "nothing acts on it");
        let mut st = lock();
        assert!(!st.taps.contains_key(&DONE));
        st.taps.clear();
        st.front = None;
    }

    #[test]
    fn other_apps_and_other_notices_pass_through() {
        // An app the driver is not acting on keeps normal macOS behaviour.
        assert_eq!(
            classify_notice(21, 0x4000, 7, OWN, |pid| pid == 42),
            NoticeAction::Pass
        );
        // "Key focus returned" and other subtypes are never touched.
        assert_eq!(
            classify_notice(21, 0x8000, 42, OWN, |_| true),
            NoticeAction::Pass
        );
        // Other event types are never touched.
        assert_eq!(
            classify_notice(13, 0x4000, 42, OWN, |_| true),
            NoticeAction::Pass
        );
        // A malformed pid passes.
        assert_eq!(
            classify_notice(21, 0x4000, i64::MAX, OWN, |_| true),
            NoticeAction::Pass
        );
    }

    #[test]
    fn the_targets_theft_is_the_newest_live_one_below_the_drivers() {
        // The target stole id 41 and the driver's lookup took 42.
        let mut tried = Vec::new();
        let released = release_newest_theft_below(42, |id| {
            tried.push(id);
            if id == 41 {
                0
            } else {
                1010
            }
        });
        assert_eq!(released, Some(41));
        assert_eq!(tried, vec![41]);

        // Another app stole in between and already let go: skip its id.
        assert_eq!(
            release_newest_theft_below(42, |id| if id == 40 { 0 } else { 1010 }),
            Some(40)
        );

        // Nothing live within reach: nothing is released, and the search
        // never goes further back than the slack allows.
        let mut tried = Vec::new();
        let released = release_newest_theft_below(42, |id| {
            tried.push(id);
            1010
        });
        assert_eq!(released, None);
        assert_eq!(tried, vec![41, 40, 39, 38]);

        // Id 0 means "no theft" and is never released.
        let mut tried = Vec::new();
        release_newest_theft_below(2, |id| {
            tried.push(id);
            1010
        });
        assert!(!tried.contains(&0));
    }

    /// Arming the guard runs before every background action, while the user
    /// may be typing. It must not steal key focus: a key event that reached
    /// WindowServer in that instant went to the driver and was lost (0.35.2,
    /// one keystroke in about 600 to 2500 during an agent run).
    #[test]
    fn arming_the_guard_never_steals_key_focus() {
        let source = include_str!("key_focus_guard.rs");
        let body = |name: &str| {
            let start = source
                .find(&format!("pub fn {name}("))
                .unwrap_or_else(|| panic!("{name} not found"));
            let end = source[start..].find("\n}\n").expect("end of fn") + start;
            &source[start..end]
        };
        let protect = body("protect");
        let protect_with_start = source
            .find("pub(crate) fn protect_with_windows(")
            .expect("protect_with_windows not found");
        let protect_with_end = source[protect_with_start..]
            .find("\n}\n")
            .expect("end of protect_with_windows")
            + protect_with_start;
        let protect_with = &source[protect_with_start..protect_with_end];
        for (name, fn_body) in [("protect", protect), ("protect_with_windows", protect_with)] {
            for call in ["steal_key_focus", "calibrate", "release_target_theft"] {
                assert!(!fn_body.contains(call), "{name}() must not call {call}");
            }
        }
    }

    fn desc(
        window_id: u32,
        pid: i32,
        layer: i32,
        size: f64,
        is_on_screen: bool,
    ) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: size,
                height: size,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn description_ordering_matches_front_to_back_stacking() {
        // Front-to-back order (index 0 is frontmost).
        let raised = [
            desc(1, 42, 0, 400.0, true),
            desc(2, 7, 0, 400.0, true),
            desc(3, 7, 0, 400.0, true),
        ];
        assert!(target_above_front_descriptions(&raised, 42, 7));
        assert!(!window_below_another_app_descriptions(&raised, 42, 1));

        let below = [desc(2, 7, 0, 400.0, true), desc(1, 42, 0, 400.0, true)];
        assert!(!target_above_front_descriptions(&below, 42, 7));
        assert!(window_below_another_app_descriptions(&below, 42, 1));

        // Menus, 1x1 helpers, and off-screen windows do not count.
        let ignored = [
            desc(9, 42, 101, 200.0, true),
            desc(8, 42, 0, 1.0, true),
            desc(7, 42, 0, 400.0, false),
            desc(4, 7, 25, 400.0, true),
            desc(5, 7, 0, 400.0, true),
            desc(6, 42, 0, 400.0, true),
        ];
        assert!(!target_above_front_descriptions(&ignored, 42, 7));
        assert!(window_below_another_app_descriptions(&ignored, 42, 6));
        assert!(!window_below_another_app_descriptions(&ignored, 42, 99));

        // raised_probe returns precomputed fn when snapshot is present, and
        // falls back to target_window_above_front when None.
        assert!((raised_probe(Some(&raised), 42, 7))(42, 7));
        assert!(!(raised_probe(Some(&below), 42, 7))(42, 7));
        assert!(std::ptr::fn_addr_eq(
            raised_probe(None, 42, 7),
            target_window_above_front as fn(i32, i32) -> bool
        ));
    }
}
