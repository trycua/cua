// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who has the foreground, and the one guard that takes it for an action.
//!
//! Unlike a launch, a gesture has an exact target HWND. A sibling window or a
//! popup in the same process may legitimately take focus (#8813).

use crate::input::refuse_uipi;
use crate::win32::{
    capture_foreground_target, foreground_matches_target_or_owned_window, windows::ForegroundTarget,
};
use cua_driver_core::{
    desktop_state::{desktop, DesktopMode, Dispatch, Mode, Release, Window, Worker},
    os::{Refusal, RefusalCode},
};
use std::sync::{Mutex, PoisonError};
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::Threading::{AttachThreadInput, GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::{
            keybd_event, GetLastInputInfo, IsWindowEnabled, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP,
            LASTINPUTINFO,
        },
        WindowsAndMessaging::*,
    },
};

/// How long the foreground window's thread gets to answer before a foreground
/// swap skips attaching to it.
const FOREGROUND_ANSWER_MS: u32 = 250;
/// How long Windows and the target's thread each get to confirm the swap.
const CONFIRM: Duration = Duration::from_millis(500);
/// The longest a window that just came forward may take to update its menu.
const MENU_SETTLE: Duration = Duration::from_millis(100);

/// What a window is brought to the front for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Pointer,
    /// The target's own input queue must be active too, not just the
    /// foreground pointer.
    Keys,
    /// A window refreshes its menu bar while it handles the activation.
    Menu,
}

/// The window an action needs in front.
pub(crate) struct Front {
    pub window: u64,
    pub purpose: Purpose,
}

/// That window in front. Dropping it gives the front back as its loan allows.
pub(crate) struct Fronted {
    worker: Worker,
    /// The exact window and its owner, as they were before any input.
    pub target: ForegroundTarget,
    pub hwnd: HWND,
    /// When a window that just came forward has had its time to settle.
    pub settled_by: Instant,
}

impl Fronted {
    pub(crate) fn acquire(front: Front) -> Result<Self, Refusal> {
        let Front { window, purpose } = front;
        refuse_uipi(window)?;
        let hwnd = HWND(window as *mut _);
        let previous = unsafe { GetForegroundWindow() };
        let worker = begin(hwnd, previous, true)?;
        let took = worker.first && previous != hwnd;
        if took {
            force_foreground_assisted(hwnd);
        }
        let mut settled_by = Instant::now();
        if !wait_for_exact_foreground(hwnd, CONFIRM) {
            return Err(foreground_refused(
                hwnd,
                "Windows kept another window in front",
            ));
        }
        match purpose {
            Purpose::Pointer => {}
            // Focus and input both need the target's queue to be active.
            // Confirm it without attaching.
            Purpose::Keys => active_thread(hwnd)?,
            Purpose::Menu if took => {
                settled_by = Instant::now() + MENU_SETTLE;
                settle_activation(hwnd, MENU_SETTLE);
            }
            Purpose::Menu => {}
        }
        let Some(target) = capture_foreground_target(window) else {
            return Err(foreground_refused(hwnd, "the window closed"));
        };
        let guard = Self {
            worker,
            target,
            hwnd,
            settled_by,
        };
        guard.confirm(hwnd, purpose == Purpose::Keys)?;
        Ok(guard)
    }

    /// The window that is in front already, held there for keys.
    pub(crate) fn keep(window: u64) -> Result<Self, Refusal> {
        let purpose = Purpose::Keys;
        Self::acquire(Front { window, purpose })
    }

    /// Whether the target, or a window it owns, is `actual`.
    pub(crate) fn is(&self, actual: HWND) -> bool {
        foreground_matches_target_or_owned_window(self.target, actual.0 as u64)
    }

    /// Admit the next input: `actual` is in front, and with `active` its
    /// thread has processed the activation.
    pub(crate) fn confirm(&self, actual: HWND, active: bool) -> Result<(), Refusal> {
        let read = || {
            let ready = unsafe { GetForegroundWindow() } == actual
                && self.is(actual)
                && (!active || thread_activation_processed(actual));
            if !ready {
                return Err(foreground_refused(self.hwnd, "the target lost the front").into());
            }
            Ok(())
        };
        Ok(self.worker.validate(read)?)
    }

    pub(crate) fn validate(&self, read: impl FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
        self.worker.validate(read)
    }

    /// Input may still be on its way to the target: handing the front back
    /// would send the unread rest to another window (#4477).
    pub(crate) fn stay(&self, why: &'static str) {
        self.worker.leave_focus(why);
    }
}

/// Windows did not put the target in front, or not for long enough.
pub(crate) fn foreground_refused(target: HWND, detail: impl Into<String>) -> Refusal {
    let actual = unsafe { GetForegroundWindow() };
    let mut detail = detail.into();
    if actual != target {
        detail += &format!(" (in front: {})", window_label(actual));
    }
    Refusal::new(RefusalCode::ForegroundUnavailable, detail).target(None, target.0 as u64)
}

/// The thread of the foreground window has processed its activation.
pub(crate) fn active_thread(foreground: HWND) -> Result<(), Refusal> {
    if wait_for_thread_activation(foreground, CONFIRM) {
        return Ok(());
    }
    let detail = "the window is in front, but its thread did not process the activation";
    Err(foreground_refused(foreground, detail).reason("activation_pending"))
}

/// Keeps the front where it is while background input goes to `target`, and
/// says who has it.
pub(crate) fn behind(target: HWND) -> anyhow::Result<(Worker, HWND)> {
    let previous = unsafe { GetForegroundWindow() };
    let worker = begin(target, previous, false)?;
    worker.validate(|| {
        if unsafe { GetForegroundWindow() } != previous {
            return Err(foreground_refused(target, "the front changed before the input").into());
        }
        Ok(())
    })?;
    Ok((worker, previous))
}

/// The loan of one action. Its last worker gives the front back, unless the
/// user, an owned window or a menu has it by then.
fn begin(target: HWND, previous: HWND, activate: bool) -> anyhow::Result<Worker> {
    if DesktopMode::foreground() {
        return Worker::direct();
    }
    let identify = |hwnd: HWND| {
        let id = hwnd.0 as u64;
        Window {
            id,
            pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
        }
    };
    let prior = identify(previous);
    let target = identify(target);
    anyhow::ensure!(target.pid != 0, "target HWND disappeared");
    let mode = if !activate {
        Mode::Background
    } else if prior.id == 0 || prior.id == target.id {
        Mode::Active
    } else {
        Mode::Borrowed
    };
    let activity = (!activate).then(last_input).flatten();
    Worker::begin(target, prior, mode, move |release| {
        // No HWND alone authorizes a restore after reuse. Leave an owned
        // popup, a disabled parent or a third party's activation untouched.
        let prior_hwnd = HWND(prior.id as *mut _);
        let before = desktop().snapshot();
        unsafe {
            let current = GetForegroundWindow();
            let now = identify(current);
            if !target.can_restore(prior, now)
                || identify(prior_hwnd) != prior
                || !IsWindowEnabled(prior_hwnd).as_bool()
            {
                return Ok(());
            }
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let tid = GetWindowThreadProcessId(current, None);
            if tid == 0
                || GetGUIThreadInfo(tid, &mut info).is_err()
                || (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0
                || (release == Release::LateReaction
                    && (activity.is_none() || last_input() != activity))
                || GetForegroundWindow() != current
            {
                return Ok(());
            }
            let _ = SetForegroundWindow(prior_hwnd);
            anyhow::ensure!(
                desktop().confirm_focus(
                    before,
                    prior,
                    Instant::now() + Duration::from_millis(100),
                    || identify(GetForegroundWindow()) == prior
                ),
                "Windows did not confirm the previous foreground window"
            );
        }
        Ok(())
    })
}

// A user may select the background target itself while a delayed
// activation is in flight. Only compare a per-session time stamp. Unknown
// activity cannot authorize changing focus on a passive reaction.
pub(crate) fn last_input() -> Option<u32> {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

/// Bring `target` to the foreground using the AttachThreadInput trick, which
/// inherits the current foreground thread's FG-lock token so the swap is
/// honored even on a foreground-locked session without UIAccess (mirrors the
/// `bring_to_front` tool). Single attach, no retry loop — bounded. A
/// foreground window whose thread does not answer within
/// `FOREGROUND_ANSWER_MS` is not attached to, since attaching to a hung thread
/// waits until it pumps again. Returns whether `target` actually became
/// foreground.
pub(crate) fn force_foreground_attached(target: HWND) -> bool {
    unsafe {
        let current = GetForegroundWindow();
        if current == target {
            return true;
        }
        let own = GetCurrentThreadId();
        let thread = GetWindowThreadProcessId(current, None);
        let attached =
            thread != 0 && thread != own && answers_within(current, FOREGROUND_ANSWER_MS);
        if attached {
            let _ = AttachThreadInput(own, thread, true);
        }
        let _ = SetForegroundWindow(target);
        if attached {
            let _ = AttachThreadInput(own, thread, false);
        }
        GetForegroundWindow() == target
    }
}

pub(crate) fn answers_within(window: HWND, timeout_ms: u32) -> bool {
    let sent = unsafe {
        SendMessageTimeoutW(
            window,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            timeout_ms,
            None,
        )
    };
    sent.0 != 0
}

/// Retry an explicit visible foreground transition after a reserved no-name
/// key grants this process the most-recent-input token. The key has no
/// application meaning; the retry count keeps the transition bounded.
pub(crate) fn force_foreground_assisted(target: HWND) {
    const VK_NONAME: u8 = 0xFC;
    let dispatch = Dispatch::current();
    let stopped = || dispatch.check().is_err();
    if stopped() || force_foreground_attached(target) || stopped() {
        return;
    }
    unsafe {
        keybd_event(VK_NONAME, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_NONAME, 0, KEYEVENTF_KEYUP, 0);
    }
    for _ in 0..3 {
        if stopped()
            || force_foreground_attached(target)
            || wait_for_exact_foreground(target, Duration::from_millis(25))
        {
            return;
        }
    }
}

pub(crate) fn wait_for_exact_foreground(target: HWND, timeout: Duration) -> bool {
    desktop().confirm(
        Dispatch::current().limit(Instant::now() + timeout),
        || unsafe { GetForegroundWindow() == target },
    )
}

/// The active and focus HWNDs of `hwnd`'s GUI thread, as that thread's own
/// input queue records them. Read without attaching.
pub(crate) fn gui_thread_active_and_focus(hwnd: HWND) -> Option<(HWND, HWND)> {
    let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if thread == 0 {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some((info.hwndActive, info.hwndFocus))
}

/// Whether `foreground`'s thread has processed its own activation.
///
/// `GetForegroundWindow` changes the moment `SetForegroundWindow` succeeds,
/// but the target thread only becomes active when it reads the activation
/// event Windows queued for it; until then its queue has no active or focus
/// window. Attaching to the queue in that interval hands the pending
/// activation, and every key routed by it, to the attached driver thread,
/// which never reads input: the target stays inactive and reads nothing
/// until the attachment is dropped (cua#8543). The queue's own active window
/// is the observable proof that activation was processed.
pub(crate) fn thread_activation_processed(foreground: HWND) -> bool {
    gui_thread_active_and_focus(foreground).is_some_and(|(active, _)| active == foreground)
}

fn wait_for_thread_activation(foreground: HWND, timeout: Duration) -> bool {
    desktop().confirm(Dispatch::current().limit(Instant::now() + timeout), || {
        thread_activation_processed(foreground)
    })
}

/// Wait until `target` has handled an activation that already made it the
/// foreground window, for at most `cap`. An answered message alone proves
/// nothing, since it can overtake the activation. One answered after the
/// frame turned active comes from a thread that is done with it. The queue's
/// own active window may predate the activation (see
/// `busy_target_activation_tests`).
pub(crate) fn settle_activation(target: HWND, cap: Duration) {
    let until = Instant::now() + cap;
    let left = || until.saturating_duration_since(Instant::now());
    // The frame turns active just before the thread gives a child the focus,
    // which the feed reports.
    let frame_active = || {
        let ms = Duration::from_millis;
        let active = || caption_active(target).then_some(());
        desktop().await_fact(until, ms(5), ms(20), active).is_some()
    };
    let handled = wait_for_exact_foreground(target, left())
        && frame_active()
        && answers_within(target, left().as_millis() as u32);
    if !handled {
        sleep(left());
    }
}

/// Whether `hwnd`'s frame is drawn active: set when its thread handles
/// `WM_NCACTIVATE(TRUE)` for a foreground activation.
pub(crate) fn caption_active(hwnd: HWND) -> bool {
    let mut info = WINDOWINFO {
        cbSize: std::mem::size_of::<WINDOWINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowInfo(hwnd, &mut info) }.is_ok() && info.dwWindowStatus & 1 != 0
}

/// Names a window as `<title> (<process>)` so a refusal says which foreign
/// window, such as a system modal, holds the foreground.
pub(crate) fn window_label(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return "no window".to_string();
    }
    let mut title = [0u16; 256];
    let n = unsafe { GetWindowTextW(hwnd, &mut title) };
    let title = String::from_utf16_lossy(&title[..n.max(0) as usize]);
    let exe = crate::input::keyboard::owning_exe_basename(hwnd)
        .unwrap_or_else(|| "unknown process".to_string());
    format!("{title} ({exe})")
}

/// The holds on the one foreground lock a session has. Windows does not count
/// them, and background launches overlap.
static FOREGROUND_HOLDS: Mutex<usize> = Mutex::new(0);

/// While any is alive, no other process can take the foreground.
pub(crate) struct ForegroundHold(());

fn lock_foreground(lock: bool) -> bool {
    let done = unsafe { LockSetForegroundWindow(if lock { LSFW_LOCK } else { LSFW_UNLOCK }) };
    tracing::debug!(target: "launch_app.focus_lock", lock, ?done, "background launch");
    done.is_ok()
}

/// Prevent other processes from taking the foreground during a background
/// launch. Windows clears this lock itself on genuine user input.
pub(crate) fn hold_foreground() -> Option<ForegroundHold> {
    let mut holds = FOREGROUND_HOLDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if *holds == 0 && !lock_foreground(true) {
        return None;
    }
    *holds += 1;
    Some(ForegroundHold(()))
}

impl Drop for ForegroundHold {
    fn drop(&mut self) {
        let mut holds = FOREGROUND_HOLDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *holds -= 1;
        if *holds == 0 {
            lock_foreground(false);
        }
    }
}

#[cfg(test)]
mod thread_activation_tests {
    use super::*;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };

    #[test]
    fn a_window_its_thread_has_not_activated_is_not_ready_for_attachment() {
        // GetForegroundWindow can already name a window whose thread has not
        // read its activation; only the thread's own active HWND proves it.
        // A fresh, never-activated window is that state.
        let hwnd = unsafe {
            let instance = GetModuleHandleW(None).expect("module handle");
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!(""),
                WS_POPUP,
                0,
                0,
                10,
                10,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .expect("create popup")
        };
        let ready = thread_activation_processed(hwnd);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        assert!(!ready);
        assert!(!thread_activation_processed(HWND(std::ptr::null_mut())));
    }
}
