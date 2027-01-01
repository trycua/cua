// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background keyboard injection via PostMessage.
//!
//! WM_CHAR — posts a character code; simpler and more reliable for text entry.
//! WM_KEYDOWN/WM_KEYUP — used for non-printable keys (Enter, Tab, arrows, F-keys, etc.)
//!
//! All messages are posted async (PostMessageW), so they do NOT steal focus.
//!
//! Modern XAML / WinUI3 / UWP targets reject PostMessage-based keyboard
//! injection because their CoreInput dispatcher only consumes events from
//! the system input queue, not posted messages. This module exposes
//! [`is_xaml_host_hwnd`] so callers (e.g. the `type_text` tool) can route
//! around the PostMessage path for those targets — see CUA-543 and
//! `os::text` for the routing logic. The actual UIA
//! `ValuePattern.SetValue` injection lives in `uia::text` alongside
//! the existing `set_value` tool; this module deliberately stays
//! Win32-only so the unit tests don't depend on UIA initialisation.

use super::refuse_uipi;
use crate::focus::{
    active_thread, foreground_refused, gui_thread_active_and_focus, window_label, Fronted,
};
use anyhow::{bail, Result};
use cua_driver_core::desktop_state::{desktop, DesktopMode, Dispatch};
use cua_driver_core::os::{Effect, Refusal, RefusalCode};
use std::collections::HashSet;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows::core::BOOL;
use windows::Win32::Foundation::{FALSE, HWND, LPARAM, TRUE, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    IsWindowEnabled, MapVirtualKeyW, SendInput, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetAncestor, GetClassNameW, GetGUIThreadInfo, GetParent, GetWindowLongW,
    GetWindowThreadProcessId, IsChild, IsWindow, IsWindowVisible, PostMessageW, GA_PARENT,
    GUITHREADINFO, GWL_STYLE, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

use crate::keyboard_turn::{build_chord, finish_turn, insert_symmetric, Sent};
use crate::unfocused_text::UnfocusedTextProbe;
use crate::win32::edit::{is_edit_class, ES_READONLY};
use cua_driver_core::pacing;

// ── XAML / UWP host detection ────────────────────────────────────────────────
//
// Three routing signals, OR'd:
//   1. Top-level window class name matches a known XAML host class.
//   2. Owning process .exe basename matches an unambiguous XAML-hosted .exe.
//   3. An ambiguous basename (see `AMBIGUOUS_XAML_HOST_EXES`) matches AND
//      independent evidence supports XAML (packaged image path, or a descendant
//      XAML host class).
//
// Cross-session `GetClassNameW` can return nothing, and both Notepads keep the
// legacy `Notepad` class, so the class check alone misses modern Notepad. The
// basename alone is wrong too: Windows 10's `C:\Windows\System32\notepad.exe`
// is classic Win32, while Windows 11 runs a XAML Notepad of the same name from
// `...\WindowsApps\`.

/// Window classes that identify a XAML / WinUI3 / UWP host. Matched against the
/// top-level class first, then (for ambiguous basenames) against descendants.
const XAML_HOST_CLASSES: &[&str] = &[
    "ApplicationFrameWindow",
    "WinUIDesktopWin32WindowClass",
    "Windows.UI.Core.CoreWindow",
    "Microsoft.UI.Content.DesktopChildSiteBridge",
];

/// Exe basenames that are XAML hosts on their own: only a UWP/packaged host
/// process ever owns a window under these names.
const XAML_HOST_EXES: &[&str] = &[
    "calculatorapp.exe",        // UWP Calculator
    "calc.exe",                 // some Win 11 builds expose the stub directly
    "applicationframehost.exe", // generic UWP frame host
    "photos.exe",               // UWP Photos
    "systemsettings.exe",       // modern Settings
];

/// Exe basenames that exist BOTH as a classic Win32 app and as a XAML host
/// depending on the OS version / packaging, so the basename alone must never
/// decide the routing. Corroborated by `exe_path_routes_as_xaml`.
const AMBIGUOUS_XAML_HOST_EXES: &[&str] = &[
    "notepad.exe", // Win 10 classic Win32 Notepad vs Win 11 WinUI3 Notepad (MSIX)
];

fn class_name(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        None
    } else {
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Full image path of the process owning `hwnd`. `None` when the process can't
/// be queried (protected process, dead window, cross-session refusal).
fn owning_exe_path(hwnd: HWND) -> Option<String> {
    let mut pid: u32 = 0;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if tid == 0 || pid == 0 {
        return None;
    }
    crate::win32::apps::process_executable_path(pid)
}

/// Lowercased basename of an image path (`C:\Windows\System32\Notepad.EXE` ->
/// `notepad.exe`).
fn exe_basename_of(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase()
}

pub(crate) fn owning_exe_basename(hwnd: HWND) -> Option<String> {
    owning_exe_path(hwnd).map(|p| exe_basename_of(&p))
}

/// `true` when `path` is a packaged (MSIX / Store) payload. Windows 11's modern
/// Notepad, Calculator, Photos and Settings all run from `...\WindowsApps\...`,
/// while the classic Win32 apps with the same names live in `C:\Windows\System32`.
pub fn is_packaged_exe_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("\\windowsapps\\") || lower.contains("/windowsapps/")
}

/// `true` when `cls` is one of the XAML host window classes.
pub fn is_xaml_host_class(cls: &str) -> bool {
    XAML_HOST_CLASSES.contains(&cls)
}

/// `true` when this exe basename identifies a XAML host on its own. Comparison
/// is case-insensitive so callers can pass a raw image name.
fn exe_basename_is_xaml_host(basename: &str) -> bool {
    XAML_HOST_EXES.contains(&basename.to_ascii_lowercase().as_str())
}

/// `true` when this exe basename is XAML-hosted only on some installs and
/// therefore needs corroboration (`exe_path_routes_as_xaml`).
fn exe_basename_is_ambiguous_xaml_host(basename: &str) -> bool {
    AMBIGUOUS_XAML_HOST_EXES.contains(&basename.to_ascii_lowercase().as_str())
}

/// `true` when a descendant window of `hwnd` carries a XAML host class. WinUI3
/// desktop apps keep a plain Win32 top-level frame and host their XAML tree in a
/// child HWND (`Microsoft.UI.Content.DesktopChildSiteBridge`), so the top-level
/// class check alone cannot see them.
pub fn has_xaml_descendant_window(hwnd: u64) -> bool {
    let parent = HWND(hwnd as *mut _);
    if parent.0.is_null() {
        return false;
    }

    unsafe extern "system" fn find_xaml_class(child: HWND, lparam: LPARAM) -> BOOL {
        let found = &mut *(lparam.0 as *mut bool);
        if let Some(cls) = class_name(child) {
            if is_xaml_host_class(&cls) {
                *found = true;
                return FALSE; // stop the walk: one hit is enough
            }
        }
        TRUE
    }

    let mut found = false;
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(find_xaml_class),
            LPARAM(&mut found as *mut bool as isize),
        );
    }
    found
}

/// `true` when a process with image `path` should take the XAML route. An
/// unambiguous basename decides alone; an ambiguous one also needs a packaged
/// (MSIX) image path or a XAML host class below the window, which
/// `has_xaml_descendant` reports and is only asked for when needed.
pub fn exe_path_routes_as_xaml(path: &str, has_xaml_descendant: impl FnOnce() -> bool) -> bool {
    let exe = exe_basename_of(path);
    exe_basename_is_xaml_host(&exe)
        || (exe_basename_is_ambiguous_xaml_host(&exe)
            && (is_packaged_exe_path(path) || has_xaml_descendant()))
}

/// `true` iff the given HWND should bypass the PostMessage keyboard
/// path and route through UIA patterns (or another non-PostMessage
/// mechanism). See module docs + CUA-543 for the routing rationale.
pub fn is_xaml_host_hwnd(hwnd: u64) -> bool {
    let h = HWND(hwnd as *mut _);
    if class_name(h)
        .as_deref()
        .map(is_xaml_host_class)
        .unwrap_or(false)
    {
        return true;
    }
    owning_exe_path(h)
        .map(|path| exe_path_routes_as_xaml(&path, || has_xaml_descendant_window(hwnd)))
        .unwrap_or(false)
}

pub(crate) const POST_TARGET_ANSWER_MS: u32 = 2000;

/// Maximum descendant HWNDs collected before failing closed (`None`).
const MAX_DESCENDANT_WINDOWS: usize = 4096;

/// Maximum distinct UI threads collected per window before failing closed (`None`).
const MAX_WINDOW_UI_THREADS: usize = 256;

/// Every window below `parent`, at any depth, up to [`MAX_DESCENDANT_WINDOWS`].
/// Returns `None` if the tree exceeds the cap so callers can fail closed
/// instead of walking an unbounded window hierarchy.
fn descendant_windows(parent: HWND) -> Option<Vec<HWND>> {
    struct Collect {
        windows: Vec<HWND>,
        overflowed: bool,
    }

    unsafe extern "system" fn collect(child: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut Collect);
        if state.windows.len() >= MAX_DESCENDANT_WINDOWS {
            state.overflowed = true;
            return FALSE;
        }
        state.windows.push(child);
        TRUE
    }

    let mut state = Collect {
        windows: Vec::new(),
        overflowed: false,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(parent),
            Some(collect),
            LPARAM(&mut state as *mut Collect as isize),
        );
    }
    (!state.overflowed).then_some(state.windows)
}

/// If any UI thread under the target has a focused child window that's a
/// descendant of `parent`, return that child. Otherwise `None`. Used to retarget
/// `PostMessage(WM_CHAR/WM_KEYDOWN)` from the top-level frame to the actual
/// editor control (Scintilla in Notepad++, RichEdit in WordPad, etc.) —
/// top-level WindowProcs don't forward keyboard messages to embedded editors
/// automatically, so without this drill-down `type_text` silently no-ops
/// against any app that puts its text surface in a child HWND.
///
/// Embedded renderers such as WebView2 may put their focused child on a
/// different UI thread from the native top-level frame. Enumerating descendant
/// thread ids is therefore required; checking only the frame thread queues the
/// message successfully but leaves the renderer untouched. More than one of
/// those threads can retain a focused HWND, so choose the deepest focused
/// descendant rather than whichever thread happens to enumerate first.
fn focused_descendant(parent: HWND) -> Option<HWND> {
    if parent.0.is_null() {
        return None;
    }
    let parent_thread = unsafe { GetWindowThreadProcessId(parent, None) };
    if parent_thread == 0 {
        return None;
    }

    let descendants = descendant_windows(parent)?;
    let mut seen_threads = HashSet::from([parent_thread]);
    let mut target_threads = vec![parent_thread];
    for child in descendants {
        let thread = unsafe { GetWindowThreadProcessId(child, None) };
        if thread != 0 && seen_threads.insert(thread) {
            if target_threads.len() >= MAX_WINDOW_UI_THREADS {
                return None;
            }
            target_threads.push(thread);
        }
    }
    let mut best: Option<(usize, HWND)> = None;
    for target_thread in target_threads {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetGUIThreadInfo(target_thread, &mut info) }.is_err() {
            continue;
        }
        let focused = info.hwndFocus;
        if focused.0.is_null()
            || focused == parent
            || !unsafe { IsChild(parent, focused) }.as_bool()
        {
            continue;
        }

        let mut depth = 0usize;
        let mut current = focused;
        while current != parent && depth < 64 {
            let Ok(next) = (unsafe { GetParent(current) }) else {
                break;
            };
            if next.0.is_null() {
                break;
            }
            depth += 1;
            current = next;
        }
        if current == parent && best.as_ref().is_none_or(|(d, _)| depth > *d) {
            best = Some((depth, focused));
        }
    }
    best.map(|(_, focused)| focused)
}

/// RichEdit classes known to insert a posted `WM_CHAR` without having focus.
const RICH_EDIT_CLASSES: &[&str] = &[
    "RichEdit20A",
    "RichEdit20W",
    "RICHEDIT50W",
    "RichEditD2DPT", // packaged Notepad
];

fn is_text_control_class(class: &str) -> bool {
    is_edit_class(class)
        || RICH_EDIT_CLASSES
            .iter()
            .any(|known| class.eq_ignore_ascii_case(known))
}

/// Inspect a window's UI-thread focus state and usable native text controls for
/// untargeted background `type_text`.
///
/// A window shown without activation has no focus HWND, so there is no focused
/// descendant to retarget to and the top-level frame drops the text. Any focus
/// on the frame or a descendant is respected, and an unreadable thread focus
/// returns [`UnfocusedTextProbe::Unknown`] so it is not overridden or refused.
/// When no thread holds focus inside the window, a sole usable descendant text
/// control is returned as [`UnfocusedTextProbe::SoleControl`]; zero or multiple
/// usable controls are distinguished so callers can refuse instead of posting
/// to the frame and dropping the text.
pub(crate) fn probe_unfocused_text_target(hwnd: u64, pid: u32) -> UnfocusedTextProbe {
    let frame = HWND(hwnd as *mut _);
    // A null parent would enumerate the whole desktop.
    if frame.0.is_null() {
        return UnfocusedTextProbe::Unknown;
    }
    let Some(descendants) = descendant_windows(frame) else {
        return UnfocusedTextProbe::Unknown;
    };
    let Some(threads) = window_ui_threads(frame, &descendants) else {
        return UnfocusedTextProbe::Unknown;
    };
    let mut focused_elsewhere = false;
    for thread in threads {
        let Some(focus) = thread_focus_hwnd(thread) else {
            return UnfocusedTextProbe::Unknown;
        };
        if !focus.0.is_null() {
            if focus == frame || unsafe { IsChild(frame, focus) }.as_bool() {
                return UnfocusedTextProbe::FocusedInWindow;
            }
            focused_elsewhere = true;
        }
    }
    if focused_elsewhere {
        return UnfocusedTextProbe::FocusedElsewhereOnThread;
    }
    if is_usable_text_control(frame, frame, pid) {
        return UnfocusedTextProbe::FrameIsTextControl;
    }
    let mut first: Option<u64> = None;
    let mut count = 0usize;
    for &control in &descendants {
        if is_usable_text_control(control, frame, pid) {
            if first.is_none() {
                first = Some(control.0 as u64);
            }
            count += 1;
        }
    }
    match (count, first) {
        (0, _) => UnfocusedTextProbe::NoControl,
        (1, Some(control)) => UnfocusedTextProbe::SoleControl(control),
        (n, _) => UnfocusedTextProbe::MultipleControls(n),
    }
}

fn thread_focus_hwnd(thread: u32) -> Option<HWND> {
    let mut info = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
    Some(info.hwndFocus)
}

fn window_ui_threads(frame: HWND, descendants: &[HWND]) -> Option<Vec<u32>> {
    let mut seen = HashSet::new();
    let mut threads = Vec::new();
    for window in std::iter::once(frame).chain(descendants.iter().copied()) {
        let thread = unsafe { GetWindowThreadProcessId(window, None) };
        if thread == 0 {
            return None;
        }
        if seen.insert(thread) {
            if threads.len() >= MAX_WINDOW_UI_THREADS {
                return None;
            }
            threads.push(thread);
        }
    }
    Some(threads)
}

/// Return `Some(true)` if `target` is a Chromium-family window or sits beneath
/// one before reaching `owner`, `Some(false)` if its ancestry reaches `owner`
/// without hitting a Chromium-family class, and `None` (fail-closed) if any
/// class name or parent link cannot be read or the walk fails to reach `owner`.
pub(crate) fn hwnd_in_chromium_ancestry(target: u64, owner: u64) -> Option<bool> {
    crate::hybrid_chromium::hwnd_in_chromium_subtree(
        target,
        owner,
        |hwnd| class_name(HWND(hwnd as *mut _)),
        |hwnd| unsafe { GetAncestor(HWND(hwnd as *mut _), GA_PARENT) }.0 as usize as u64,
    )
}

/// Classify where keyboard focus sits for a hybrid native/Chromium window by
/// inspecting every UI thread owning `hwnd` or a descendant.
///
/// Inspects both focused HWNDs inside `hwnd` and non-null focused HWNDs outside
/// `hwnd` on those same UI threads (such as owned Chromium/CEF/WebView2 popups,
/// which are not `IsChild` descendants of `hwnd`). Fails closed
/// (`HybridFocus::Unknown`) if any handle, enumeration cap
/// ([`MAX_DESCENDANT_WINDOWS`] / [`MAX_WINDOW_UI_THREADS`]), thread ID,
/// `GetGUIThreadInfo` call, class name, or parent link cannot be read cleanly.
pub(crate) fn probe_hybrid_focus(hwnd: u64) -> crate::hybrid_chromium::HybridFocus {
    let frame = HWND(hwnd as *mut _);
    // A null parent would enumerate the whole desktop.
    if frame.0.is_null() {
        return crate::hybrid_chromium::HybridFocus::Unknown;
    }
    let Some(descendants) = descendant_windows(frame) else {
        return crate::hybrid_chromium::HybridFocus::Unknown;
    };
    let Some(threads) = window_ui_threads(frame, &descendants) else {
        return crate::hybrid_chromium::HybridFocus::Unknown;
    };
    let mut focused_in_owner = Vec::new();
    let mut focused_external = Vec::new();
    for thread in threads {
        let Some(focus) = thread_focus_hwnd(thread) else {
            return crate::hybrid_chromium::HybridFocus::Unknown;
        };
        if focus.0.is_null() {
            continue;
        }
        let raw = focus.0 as usize as u64;
        if focus == frame || unsafe { IsChild(frame, focus) }.as_bool() {
            focused_in_owner.push(raw);
        } else {
            focused_external.push(raw);
        }
    }
    crate::hybrid_chromium::classify_focused_hwnds(
        &focused_in_owner,
        &focused_external,
        hwnd,
        |window| class_name(HWND(window as *mut _)),
        |window| unsafe { GetAncestor(HWND(window as *mut _), GA_PARENT) }.0 as usize as u64,
    )
}

/// Whether the user could type into `control`, a descendant of `frame` (or
/// `frame` itself).
fn is_usable_text_control(control: HWND, frame: HWND, pid: u32) -> bool {
    if !class_name(control).is_some_and(|class| is_text_control_class(&class)) {
        return false;
    }
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(control, Some(&mut owner)) };
    owner != 0
        && owner == pid
        && unsafe { IsWindowVisible(control) }.as_bool()
        && unsafe { GetWindowLongW(control, GWL_STYLE) } & ES_READONLY == 0
        && enabled_up_to(control, frame)
}

/// Whether `window` and its ancestors up to and including `frame` are enabled.
/// A disabled ancestor blocks user input to a child that is itself enabled.
fn enabled_up_to(window: HWND, frame: HWND) -> bool {
    let mut current = window;
    for _ in 0..64 {
        if current.0.is_null() || !unsafe { IsWindowEnabled(current) }.as_bool() {
            return false;
        }
        if current == frame {
            return true;
        }
        current = unsafe { GetAncestor(current, GA_PARENT) };
    }
    false
}

/// Post `\n` (or `\r`, or `\r\n`) as a real Enter keystroke pair —
/// WM_KEYDOWN/WM_KEYUP(VK_RETURN) — to the focused child `h`.
///
/// Why a keystroke and not WM_CHAR(0x0A) or WM_CHAR(0x0D): standard Win32
/// edit controls accept `WM_CHAR(0x0D)` (carriage return) and insert a
/// newline; richer controls (LibreOffice's VCL edit, modern WPF/WinForms,
/// Scintilla) ignore `0x0A` outright and only sometimes accept `0x0D`.
/// A real `WM_KEYDOWN(VK_RETURN)` is the universally-honoured "Enter
/// pressed" signal — it produces a paragraph break in word processors,
/// activates the default button in dialogs, and submits forms in browsers.
/// The previous `WM_CHAR(0x0A)`-as-newline path silently joined every
/// line of multi-line `type_text` input into a single run (visible in the
/// LibreOffice Writer ode-to-a-background-cursor screenshot).
unsafe fn post_enter_keystroke(h: HWND) -> Result<()> {
    post_vk_keystroke(h, windows::Win32::UI::Input::KeyboardAndMouse::VK_RETURN)
}

/// Post `vk` as a WM_KEYDOWN/WM_KEYUP pair to `h`, with the hold gap
/// [`post_enter_keystroke`] explains. Used for the keys `type_text` keeps
/// real: Return and Tab.
unsafe fn post_vk_keystroke(h: HWND, vk: VIRTUAL_KEY) -> Result<()> {
    let scan = MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC);
    let lp_down = 1u32 | (scan << 16);
    let lp_up = lp_down | (1u32 << 30) | (1u32 << 31);
    PostMessageW(
        Some(h),
        WM_KEYDOWN,
        WPARAM(vk.0 as usize),
        LPARAM(lp_down as isize),
    )?;
    // Hold time between KEYDOWN and KEYUP — matches `post_key`'s pattern and
    // gives the target's message loop time to TranslateMessage the KEYDOWN
    // (which synthesizes WM_CHAR(0x0D)) and DispatchMessage the paragraph
    // break before the KEYUP arrives. Without this gap, LibreOffice Writer
    // intermittently produced a double paragraph break AND dropped the
    // next character — visible in the "ABC\nDEF\nGHI" repro as "ABC / DEF /
    // (gap) / HI".
    sleep(pacing::DEFAULT_KEY_GAP);
    PostMessageW(
        Some(h),
        WM_KEYUP,
        WPARAM(vk.0 as usize),
        LPARAM(lp_up as isize),
    )?;
    Ok(())
}

/// Post all characters in `text` as WM_CHAR messages with a configurable
/// inter-character delay (on top of the baseline [`pacing::DEFAULT_KEY_GAP`]).
///
/// Line breaks (`\n`, `\r`, or `\r\n`) are emitted as Enter keystrokes
/// (see [`post_enter_keystroke`]) — see the LibreOffice screenshot in
/// the PR description for the bug this fixes.
pub fn post_type_text_with_delay(hwnd: u64, text: &str, inter_char_ms: u64) -> Result<()> {
    refuse_uipi(hwnd)?;
    let h_parent = HWND(hwnd as *mut _);
    // Resolve focused-child once at entry — re-querying per-character would
    // race with text-insertion side effects on the focus.
    let h = focused_descendant(h_parent).unwrap_or(h_parent);
    post_text_messages(h, text, inter_char_ms)
}

/// Post `text` to an already admitted native control, without retargeting to
/// a focused descendant. When no window in the session is active the target
/// thread has no focused HWND, so the frame route drops element-addressed
/// text; the control's own HWND still receives it (#6104).
pub fn post_type_text_to_hwnd_with_delay(hwnd: u64, text: &str, inter_char_ms: u64) -> Result<()> {
    refuse_uipi(hwnd)?;
    post_text_messages(HWND(hwnd as *mut _), text, inter_char_ms)
}

fn post_text_messages(h: HWND, text: &str, inter_char_ms: u64) -> Result<()> {
    let units = text_units(text);
    let batched = pacing::is_batched(inter_char_ms);
    // Batched: up to BATCH_UNITS posts, then one pump barrier, so the target
    // never holds more than a batch and the call returns with a settled field.
    // Paced: one unit per range, each followed by its pause.
    let ranges = if batched {
        pacing::plan_chunks(&unit_kinds(&units), pacing::BATCH_UNITS)
    } else {
        (0..units.len()).map(|i| i..i + 1).collect()
    };
    let mut since_barrier = 0usize;
    for range in ranges {
        let batch_len = range.len();
        for unit in &units[range] {
            match unit {
                // The Enter keystroke makes the target's TranslateMessage append a
                // WM_CHAR(0x0D) to ITS queue when it dispatches the WM_KEYDOWN.
                // Anything we post before that lands ahead of the Return and the
                // text is reordered. Wait for the target to pump (twice, because a
                // sent message can overtake the posted keydown) before moving on.
                // Tab is the same: a real key press that the target translates.
                TextUnit::Return | TextUnit::Tab => {
                    unsafe {
                        match unit {
                            TextUnit::Tab => post_vk_keystroke(
                                h,
                                windows::Win32::UI::Input::KeyboardAndMouse::VK_TAB,
                            )?,
                            _ => post_enter_keystroke(h)?,
                        }
                    }
                    wait_for_target_pump(h);
                    // Extra settle after Enter: paragraph creation in rich
                    // editors (VCL Writer, Scintilla, RichEdit) is heavier than
                    // a single-character insert.
                    sleep(if batched {
                        pacing::DEFAULT_KEY_GAP
                    } else {
                        pacing::DEFAULT_KEY_GAP + Duration::from_millis(inter_char_ms + 20)
                    });
                    since_barrier = 0;
                }
                // One UTF-16 unit per WM_CHAR. A supplementary scalar (emoji) is a
                // high then a low surrogate; posting the scalar value in a single
                // WM_CHAR is truncated by the target and shows up as garbage.
                TextUnit::Packet(code) => {
                    unsafe {
                        PostMessageW(Some(h), WM_CHAR, WPARAM(*code as usize), LPARAM(1))?;
                    }
                    since_barrier += 1;
                    if !batched {
                        sleep(pacing::DEFAULT_KEY_GAP + Duration::from_millis(inter_char_ms));
                        // Bound the target's backlog so the read-back after the
                        // call sees a settled field, and so a hung target aborts
                        // the call.
                        if since_barrier >= POST_CHUNK_UNITS {
                            wait_for_target_pump(h);
                            since_barrier = 0;
                        }
                    }
                }
            }
        }
        if batched && since_barrier > 0 {
            wait_for_target_pump(h);
            // A pump round trip does not prove the target has dispatched the
            // posted characters: sent messages are serviced ahead of posted
            // ones. Give it time to drain the batch, so the backlog stays
            // bounded to one batch; the caller's read-back repairs the rest.
            sleep(Duration::from_millis(
                BATCH_DRAIN_MS_PER_UNIT * batch_len as u64,
            ));
            since_barrier = 0;
        }
    }
    wait_for_target_pump(h);
    Ok(())
}

/// Drain time per posted unit at the end of a batched `WM_CHAR` batch.
const BATCH_DRAIN_MS_PER_UNIT: u64 = 2;

/// Posted characters between two pump barriers.
const POST_CHUNK_UNITS: usize = 32;

/// Round-trip `WM_NULL` to `h`'s thread twice. Sent messages are serviced
/// whenever the target's message loop next retrieves a message, so this
/// returns once the target has gone around its loop after everything posted
/// so far. Bounded and best effort: a hung target just times out.
fn wait_for_target_pump(h: HWND) {
    for _ in 0..2 {
        crate::focus::answers_within(h, 250);
    }
}

pub(crate) fn post_target_answers(hwnd: u64) -> Result<bool> {
    let h = HWND(hwnd as *mut _);
    if !unsafe { IsWindow(Some(h)) }.as_bool() {
        // Match PostMessageW without letting type_text read desktop focus for a dead target.
        return Err(
            windows::core::Error::from_hresult(windows::core::HRESULT::from_win32(
                windows::Win32::Foundation::ERROR_INVALID_WINDOW_HANDLE.0,
            ))
            .into(),
        );
    }
    refuse_uipi(hwnd)?;
    Ok(crate::focus::answers_within(
        focused_descendant(h).unwrap_or(h),
        POST_TARGET_ANSWER_MS,
    ))
}

/// Press a named key (and optional modifiers) via WM_KEYDOWN/WM_KEYUP.
pub fn post_key(hwnd: u64, key: &str, modifiers: &[String]) -> Result<()> {
    refuse_uipi(hwnd)?;
    let hwnd_win = HWND(hwnd as *mut _);
    // WebView2/Tauri keeps the editable renderer in a focused child HWND.
    // Posting only to the top-level frame reports success but never reaches
    // the renderer; mirror the WM_CHAR path and retarget to that child when
    // the target thread exposes one.
    let target = focused_descendant(hwnd_win).unwrap_or(hwnd_win);
    post_key_messages(target, key, modifiers)
}

/// Post to an already admitted native control, without retargeting to a
/// focused descendant. Element-addressed background keys must not fall back
/// to the frame's previously focused (possibly different) control.
pub fn post_key_to_hwnd(hwnd: u64, key: &str, modifiers: &[String]) -> Result<()> {
    refuse_uipi(hwnd)?;
    post_key_messages(HWND(hwnd as *mut _), key, modifiers)
}

fn post_key_messages(target: HWND, key: &str, modifiers: &[String]) -> Result<()> {
    let (vk, scan) = match resolve_press(target, key, modifiers)? {
        Press::Key { vk, scan } => (vk, scan),
        Press::Text(ch) => return post_text_messages(target, &ch.to_string(), 0),
    };
    let has_alt = modifiers.iter().any(|m| m == "alt" || m == "menu");

    let repeat_lp = |scan: u32, extended: bool, key_up: bool| {
        let mut lp: u32 = 1; // repeat count
        lp |= scan << 16;
        if extended {
            lp |= 1 << 24;
        }
        if key_up {
            lp |= (1 << 30) | (1 << 31);
        }
        LPARAM(lp as isize)
    };

    let (down_msg, up_msg) = if has_alt {
        (WM_SYSKEYDOWN, WM_SYSKEYUP)
    } else {
        (WM_KEYDOWN, WM_KEYUP)
    };

    let mod_vks: Vec<VIRTUAL_KEY> = modifiers.iter().filter_map(|m| modifier_vk(m)).collect();

    unsafe {
        // Press modifiers.
        for mvk in &mod_vks {
            let ms = MapVirtualKeyW(mvk.0 as u32, MAPVK_VK_TO_VSC);
            PostMessageW(
                Some(target),
                down_msg,
                WPARAM(mvk.0 as usize),
                repeat_lp(ms, false, false),
            )?;
        }
        // Press key.
        PostMessageW(
            Some(target),
            down_msg,
            WPARAM(vk.0 as usize),
            repeat_lp(scan, is_extended(vk), false),
        )?;
        sleep(pacing::DEFAULT_KEY_GAP);
        // Release key.
        PostMessageW(
            Some(target),
            up_msg,
            WPARAM(vk.0 as usize),
            repeat_lp(scan, is_extended(vk), true),
        )?;
        // Release modifiers (reverse order).
        for mvk in mod_vks.iter().rev() {
            let ms = MapVirtualKeyW(mvk.0 as u32, MAPVK_VK_TO_VSC);
            PostMessageW(
                Some(target),
                up_msg,
                WPARAM(mvk.0 as usize),
                repeat_lp(ms, false, true),
            )?;
        }
    }
    Ok(())
}

/// Press `key` through the system input queue of the window in front.
///
/// A posted WM_KEYDOWN(VK_CONTROL) does not update the state that apps poll
/// with `GetKeyState`, so for any app whose accelerators go through
/// `TranslateAccelerator` a posted shortcut arrives as plain text. `SendInput`
/// events go through the queue that state is read from.
///
/// `focus` establishes the child focus once the window is confirmed in front:
/// a UIA `SetFocus` before the activation can be overwritten by it. Nothing is
/// sent when it fails.
pub(crate) fn send_key(
    front: &Fronted,
    key: &str,
    modifiers: &[String],
    focus: impl FnOnce() -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let (key_vk, key_scan) = match resolve_press(front.hwnd, key, modifiers)? {
        Press::Key { vk, scan } => (vk, scan),
        Press::Text(ch) => {
            return send_text(front, &ch.to_string(), pacing::DEFAULT_DELAY_MS, focus)
        }
    };
    let events = chord_inputs(modifiers, key_vk, key_scan);
    turn(front, focus, |_, _, sent| insert_all(&events, sent))
}

/// Build the single-batch `SendInput` sequence for a chord: modifiers down in
/// order, `key_vk` down then up, then modifiers up in reverse order. Each event
/// carries the scancode and `KEYEVENTF_EXTENDEDKEY` where applicable so apps
/// reading scancodes work too, and resolving each modifier's scancode once keeps
/// its press and release symmetric.
fn chord_inputs(modifiers: &[String], key_vk: VIRTUAL_KEY, key_scan: u32) -> Vec<INPUT> {
    let mod_keys: Vec<(VIRTUAL_KEY, u32)> = modifiers
        .iter()
        .filter_map(|m| modifier_vk(m))
        .map(|vk| (vk, unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) }))
        .collect();
    build_chord(&mod_keys, (key_vk, key_scan), |(vk, scan), up| {
        scanned_key_input(vk, scan, up)
    })
}

fn insert_all(events: &[INPUT], sent: &mut Sent) -> Result<()> {
    Dispatch::current().admit()?;
    if events.is_empty() {
        return Ok(());
    }
    let send =
        |batch: &[INPUT]| unsafe { SendInput(batch, std::mem::size_of::<INPUT>() as i32) as usize };
    match insert_symmetric(events, send) {
        Ok(()) => {
            *sent = Sent::Unread;
            Ok(())
        }
        Err(inserted) => {
            if inserted > 0 {
                *sent = Sent::Unread;
            }
            Err(blocked(inserted as u32, events.len()).into())
        }
    }
}

/// Windows inserted only some events: the input desktop is locked or shows a
/// secure prompt.
fn blocked(inserted: u32, wanted: usize) -> Refusal {
    let detail = format!("Windows took {inserted} of {wanted} key events");
    match inserted {
        0 => Refusal::failed(detail),
        _ => Refusal::uncertain(detail),
    }
}

/// The target did not read input that Windows took.
fn stalled(front: &Fronted, reason: &'static str, what: impl std::fmt::Display) -> Refusal {
    let detail = format!(
        "the window did not read {what} within {} s",
        READ_LIMIT.as_secs()
    );
    Refusal::new(RefusalCode::AppUnresponsive, detail)
        .effect(Effect::Uncertain)
        .reason(reason)
        .target(front.target.pid, front.hwnd.0 as u64)
}

/// How long the target's thread gets to read one text unit, or the last input.
const READ_LIMIT: Duration = Duration::from_secs(2);

/// Type into the window in front, as Unicode so that every codepoint lands
/// whatever the keyboard layout. The next unit goes out once the target has
/// read the last one; a positive `delay_ms` adds a pause between them.
pub(crate) fn send_text(
    front: &Fronted,
    text: &str,
    delay_ms: u64,
    focus: impl FnOnce() -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    let units = text_units(text);
    let n = units.len();
    if n == 0 {
        return Ok(());
    }
    // Another window in front would get the rest of the text.
    let exact = !DesktopMode::foreground();
    let lost = |confirmed: HWND, read: usize| {
        let actual = unsafe { GetForegroundWindow() };
        let kept = front.is(actual) && (!exact || actual == confirmed);
        (!kept).then(|| {
            let detail = format!(
                "{} took the foreground after {read} of {n} characters",
                window_label(actual)
            );
            let refusal = Refusal::uncertain(detail).reason("foreground_changed");
            refusal.target(front.target.pid, front.hwnd.0 as u64)
        })
    };
    turn(front, focus, |confirmed, queue, sent| {
        let mut sends = foreground_events(&units, queue.is_some())?;
        let Some(queue) = queue else {
            // Without an attachment there is no way to observe a sentinel, and
            // a single unit needs no barrier.
            let only = sends.next().expect("nonempty text");
            return insert_all(&only[..2], sent);
        };
        for (read, events) in sends.enumerate() {
            front.validate(|| {
                lost(confirmed, read).map_or(Ok(()), |refusal| {
                    *sent = Sent::Lost;
                    Err(refusal.into())
                })
            })?;
            Dispatch::current().admit()?;
            match queue.send_and_await_read(&events, READ_LIMIT) {
                UnitRead::Read => *sent = Sent::Read,
                UnitRead::Short(inserted) => {
                    if inserted > 0 {
                        *sent = Sent::Unread;
                    }
                    return Err(blocked(inserted + read as u32 * 4, n * events.len()).into());
                }
                UnitRead::Stalled => {
                    *sent = Sent::Unread;
                    queue.log_stall(front.hwnd);
                    // With another window in front, that window swallowed
                    // the input: name it.
                    let what = format!("character {} of {n}", read + 1);
                    let stall = || stalled(front, "text_delivery_stalled", what);
                    return Err(lost(confirmed, read).unwrap_or_else(stall).into());
                }
            }
            if delay_ms > 0 && read + 1 < n {
                sleep(Duration::from_millis(delay_ms));
            }
        }
        Ok(())
    })
}

/// One turn of system-queue input in the window in front, or in a live visible
/// window it owns. Foreground and child focus are read from Win32 and UIA
/// instead of inferred from API return values or a fixed settle delay. The
/// front stays where it is until the target has read everything `body` sent.
fn turn(
    front: &Fronted,
    focus: impl FnOnce() -> Result<(), Refusal>,
    body: impl FnOnce(HWND, Option<&InputQueueAttachment>, &mut Sent) -> Result<()>,
) -> Result<(), Refusal> {
    let foreground = || unsafe { GetForegroundWindow() };
    let start = foreground();
    // `focus` may click, which needs the exact target confirmed first.
    front.confirm(if front.is(start) { start } else { front.hwnd }, true)?;
    focus()?;
    let deadline = Dispatch::current().limit(Instant::now() + Duration::from_millis(250));
    let actual = desktop()
        .until(deadline, |_| {
            Some(foreground()).filter(|&now| front.is(now))
        })
        .ok_or_else(|| foreground_refused(front.hwnd, "the target lost the front"))?;
    // The focus step may have moved the foreground to an owned window; that
    // window's thread must also have processed its activation before the queue
    // is shared.
    active_thread(actual)?;
    // Attach before inserting anything: attaching resets the shared key state,
    // which must not race with modifiers the body is about to send.
    front.confirm(actual, true)?;
    let queue = InputQueueAttachment::attach(actual);
    let mut sent = Sent::Nothing;
    let result = body(actual, queue.as_ref(), &mut sent);
    // Keep the target's queue attached until it has read every inserted event:
    // detaching resets the shared key state, so an unread chord loses its
    // modifiers in foreground mode too, and restoring earlier in background
    // mode hands the unread tail to another window (#4477, #10691).
    finish_turn(
        queue,
        sent,
        result,
        DesktopMode::foreground(),
        |attached| match attached {
            Some(queue) if queue.wait_for_drain(READ_LIMIT) => Ok(()),
            Some(queue) => {
                queue.log_stall(actual);
                Err(stalled(front, "input_delivery_stalled", "the input"))
            }
            None => {
                sleep(Duration::from_millis(40));
                Ok(())
            }
        },
        |why| front.stay(why),
    )
}

/// Unassigned virtual key used as a harmless input-drain sentinel (the same
/// "mask key" convention AutoHotkey uses): applications do not bind it and it
/// produces no character.
const DRAIN_SENTINEL_VK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

enum UnitRead {
    Read,
    Short(u32),
    Stalled,
}

/// The caller's thread attached to the foreground thread's input queue for
/// the duration of one foreground input transaction; detaches on drop.
///
/// Attaching makes this thread part of the target's input processing: the
/// two threads share one input queue, and Windows processes that queue in
/// order. Anything it queues for this thread (a sent message, or an event
/// for this thread in the shared queue) sits ahead of the target's keys
/// until this thread retrieves it. A thread that
/// holds the attachment and only answers sent messages therefore freezes the
/// target it waits on: the target stays responsive to sent messages but
/// reads no input until the attachment is dropped (release gate run
/// 45363565804). Every wait below goes through [`Self::idle`], which pumps
/// this thread's own queue completely, as `AttachThreadInput` requires of
/// every attached thread. Windows only returns this thread's own messages
/// there; input routed to the target's windows stays with the target. Input
/// routed to this thread instead (it owns no window, so it should never get
/// any) is counted in `misrouted_input` and never reported as read.
///
/// Attach only once the target thread has processed its activation
/// ([`thread_activation_processed`]): a pending activation in the shared
/// queue leaves it without a focus window, so keys and the activation itself
/// wait on this thread, which never reads input.
struct InputQueueAttachment {
    own_thread: u32,
    target_thread: u32,
    /// Messages this thread retrieved from its own queue, from just before
    /// attaching.
    pumped: std::cell::Cell<u32>,
    /// Input messages Windows routed to this thread instead of the target.
    misrouted_input: std::cell::Cell<u32>,
}

/// Retrieve and dispatch every message Windows has for the calling thread,
/// bounded per call. `PeekMessage` with no filter also delivers sent
/// messages and processes the events queued for this thread; it never
/// returns input that belongs to another thread's window. Input it does
/// return was routed to this thread, is not dispatched (this thread has no
/// window that wants it), and is counted in `misrouted_input`.
fn pump_own_queue(pumped: &std::cell::Cell<u32>, misrouted_input: &std::cell::Cell<u32>) {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, MSG, PM_REMOVE, WM_INPUT, WM_KEYFIRST, WM_KEYLAST,
        WM_MOUSEFIRST, WM_MOUSELAST,
    };
    for _ in 0..64 {
        let mut msg = MSG::default();
        if !unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            return;
        }
        pumped.set(pumped.get().saturating_add(1));
        let input = (WM_KEYFIRST..=WM_KEYLAST).contains(&msg.message)
            || (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&msg.message)
            || msg.message == WM_INPUT;
        if input {
            misrouted_input.set(misrouted_input.get().saturating_add(1));
            continue;
        }
        unsafe {
            DispatchMessageW(&msg);
        }
    }
}

impl InputQueueAttachment {
    fn attach(foreground: HWND) -> Option<Self> {
        use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
        let target_thread = unsafe { GetWindowThreadProcessId(foreground, None) };
        let own_thread = unsafe { GetCurrentThreadId() };
        if target_thread == 0 || target_thread == own_thread {
            return None;
        }
        // Retrieve what is already queued for this thread (this thread just
        // shared the previous foreground thread's queue for the handoff in
        // `force_foreground_attached`) before it joins the target's queue.
        let pumped = std::cell::Cell::new(0);
        pump_own_queue(&pumped, &std::cell::Cell::new(0));
        unsafe { AttachThreadInput(own_thread, target_thread, true) }
            .as_bool()
            .then(|| Self {
                own_thread,
                target_thread,
                pumped,
                misrouted_input: std::cell::Cell::new(0),
            })
    }

    /// Whether the target read the inserted sentinel: its toggle bit in the
    /// shared key state flipped, and no input went to this thread instead
    /// (this thread reading the sentinel would flip it too).
    fn read_by_target(&self, toggled: bool) -> bool {
        toggled && self.misrouted_input.get() == 0
    }

    /// One bounded wait step while attached: pump this thread's queue first.
    fn idle(&self, step: Duration) {
        pump_own_queue(&self.pumped, &self.misrouted_input);
        if step.is_zero() {
            std::thread::yield_now();
        } else {
            sleep(step);
        }
    }

    /// Whether the target is busy in its own handler or waits for input it
    /// never gets, and where its focus is.
    fn log_stall(&self, target: HWND) {
        let (active, focus) = gui_thread_active_and_focus(target).unwrap_or_default();
        tracing::warn!(
            target: "input",
            answers = crate::focus::answers_within(target, 200),
            ?active,
            ?focus,
            pumped = self.pumped.get(),
            misrouted = self.misrouted_input.get(),
            "the target did not read foreground input in time"
        );
    }

    /// Block until the foreground thread has retrieved all input inserted so
    /// far, bounded by `timeout`. A sentinel key press is appended behind the
    /// caller's events; while attached, `GetKeyState` reflects the shared
    /// queue's synchronous key state, whose toggle bit flips only when the
    /// target thread reads the sentinel key-down.
    fn wait_for_drain(&self, timeout: Duration) -> bool {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
        let toggled = || unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) } & 1;
        let before = toggled();
        let sentinel = [sentinel_key_input(false), sentinel_key_input(true)];
        let sent = unsafe { SendInput(&sentinel, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != sentinel.len() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        loop {
            if self.read_by_target(toggled() != before) {
                return true;
            }
            if Instant::now() >= deadline {
                tracing::warn!(
                    "foreground input drain: target thread did not consume the sentinel within {} ms",
                    timeout.as_millis()
                );
                return false;
            }
            self.idle(Duration::from_millis(5));
        }
    }

    /// Insert `events`, then yield until the sentinel key-up is read or `timeout`.
    fn send_and_await_read(&self, events: &[INPUT], timeout: Duration) -> UnitRead {
        use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;
        let before = unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) } & 1;
        let sent = unsafe { SendInput(events, std::mem::size_of::<INPUT>() as i32) };
        if (sent as usize) < events.len() {
            return UnitRead::Short(sent);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let state = unsafe { GetKeyState(DRAIN_SENTINEL_VK.0 as i32) };
            if self.read_by_target((state & 1) != before && state >= 0) {
                return UnitRead::Read;
            }
            if Instant::now() >= deadline {
                return UnitRead::Stalled;
            }
            self.idle(Duration::ZERO);
        }
    }
}

impl Drop for InputQueueAttachment {
    fn drop(&mut self) {
        use windows::Win32::System::Threading::AttachThreadInput;
        let _ = unsafe { AttachThreadInput(self.own_thread, self.target_thread, false) };
    }
}

fn sentinel_key_input(up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: DRAIN_SENTINEL_VK,
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

enum TextUnit {
    Packet(u16),
    Return,
    Tab,
}

/// The planner's view of `units`: a high surrogate stays with its low one,
/// and Return and Tab are batch boundaries.
fn unit_kinds(units: &[TextUnit]) -> Vec<pacing::UnitKind> {
    use pacing::UnitKind;
    units
        .iter()
        .map(|unit| match unit {
            TextUnit::Return | TextUnit::Tab => UnitKind::Key,
            TextUnit::Packet(0xD800..=0xDBFF) => UnitKind::Lead,
            TextUnit::Packet(_) => UnitKind::Text,
        })
        .collect()
}

/// One readable VK_PACKET, or one Return. A supplementary scalar is two Packets (high, low).
fn text_units(text: &str) -> Vec<TextUnit> {
    let mut units = Vec::with_capacity(text.len());
    let mut prev_was_cr = false;
    for ch in text.chars() {
        match ch {
            '\n' if prev_was_cr => {
                prev_was_cr = false;
            }
            '\n' | '\r' => {
                units.push(TextUnit::Return);
                prev_was_cr = ch == '\r';
            }
            '\t' => {
                prev_was_cr = false;
                units.push(TextUnit::Tab);
            }
            _ => {
                prev_was_cr = false;
                let mut buf = [0u16; 2];
                for unit in ch.encode_utf16(&mut buf) {
                    units.push(TextUnit::Packet(*unit));
                }
            }
        }
    }
    units
}

/// The unit's key events followed by the drain sentinel, inserted by one SendInput.
fn unit_events(unit: &TextUnit) -> [INPUT; 4] {
    let (d, u) = unit_down_up(unit);
    [d, u, sentinel_key_input(false), sentinel_key_input(true)]
}

fn unit_down_up(unit: &TextUnit) -> (INPUT, INPUT) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RETURN, VK_TAB};
    match unit {
        TextUnit::Packet(c) => (unicode_key_input(*c, false), unicode_key_input(*c, true)),
        TextUnit::Return => (key_input(VK_RETURN, false), key_input(VK_RETURN, true)),
        TextUnit::Tab => (key_input(VK_TAB, false), key_input(VK_TAB, true)),
    }
}

/// Packaged Notepad can read several VK_PACKETs before TranslateMessage,
/// making earlier characters repeat the last packet (#4830, #9078). Keep
/// only one unit in flight even when the caller requests no extra delay.
fn foreground_events(
    units: &[TextUnit],
    attached: bool,
) -> Result<impl Iterator<Item = [INPUT; 4]> + '_> {
    if !attached && units.len() > 1 {
        let detail = "the driver could not attach to the window's input queue to pace the text";
        return Err(Refusal::new(RefusalCode::ForegroundUnavailable, detail).into());
    }
    Ok(units.iter().map(unit_events))
}

/// Build a single Unicode keyboard INPUT struct for one UTF-16 code unit,
/// either down (`up = false`) or up (`up = true`). Used by
/// [`send_text`].
fn unicode_key_input(unit: u16, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_UNICODE;
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Build a single keyboard INPUT struct for `vk`, either down (`up = false`)
/// or up (`up = true`). Uses scancode + EXTENDEDKEY where applicable so the
/// target sees a hardware-like keystroke.
fn key_input(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) };
    scanned_key_input(vk, scan, up)
}

fn scanned_key_input(vk: VIRTUAL_KEY, scan: u32, up: bool) -> INPUT {
    let scan = scan as u16;
    let mut flags: KEYBD_EVENT_FLAGS = KEYBD_EVENT_FLAGS(0);
    // Scancode is more reliable than VK for some apps. EXTENDEDKEY flag
    // makes arrow / nav / right-side modifier keys work correctly.
    if scan != 0 {
        flags |= KEYEVENTF_SCANCODE;
    }
    if is_extended(vk) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: if scan != 0 { VIRTUAL_KEY(0) } else { vk },
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn modifier_vk(name: &str) -> Option<VIRTUAL_KEY> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    match name.to_lowercase().as_str() {
        "ctrl" | "control" => Some(VK_CONTROL),
        "shift" => Some(VK_SHIFT),
        "alt" | "menu" | "option" => Some(VK_MENU),
        "win" | "meta" | "windows" | "cmd" | "command" => Some(VK_LWIN),
        _ => None,
    }
}

/// Build the SendInput `INPUT` events that HOLD the named modifier keys around a
/// pointer action: `(downs, ups)` where `downs` presses each modifier (in order)
/// and `ups` releases them (reverse order). A pointer path emits `downs`, does
/// the click, then emits `ups`. Unknown modifier names are skipped. Empty input
/// → two empty vecs (no-op). Lets the mouse SendInput path hold cmd/shift/alt/
/// ctrl exactly like `send_key` does for keystrokes.
pub(crate) fn modifier_hold_inputs(modifiers: &[String]) -> (Vec<INPUT>, Vec<INPUT>) {
    let mod_vks: Vec<VIRTUAL_KEY> = modifiers.iter().filter_map(|m| modifier_vk(m)).collect();
    let downs: Vec<INPUT> = mod_vks.iter().map(|v| key_input(*v, false)).collect();
    let ups: Vec<INPUT> = mod_vks.iter().rev().map(|v| key_input(*v, true)).collect();
    (downs, ups)
}

fn is_extended(vk: VIRTUAL_KEY) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    matches!(
        vk,
        VK_DELETE
            | VK_INSERT
            | VK_HOME
            | VK_END
            | VK_PRIOR
            | VK_NEXT
            | VK_UP
            | VK_DOWN
            | VK_LEFT
            | VK_RIGHT
            | VK_RCONTROL
            | VK_RMENU
            | VK_LWIN
            | VK_RWIN
            | VK_NUMLOCK
            | VK_SNAPSHOT
    )
}

/// A key press resolved for one target window.
enum Press {
    /// A virtual key and its scan code on the layout that translates it.
    Key { vk: VIRTUAL_KEY, scan: u32 },
    /// A character the target's layout cannot type with one unshifted key;
    /// it goes through `type_text`'s Unicode path instead.
    Text(char),
}

/// A single printable character with no modifiers must type that character,
/// so it is resolved on the target thread's keyboard layout (#6181): on Thai
/// Kedmanee VK_3 types '-', and on AZERTY '3' needs Shift. Chords with ASCII
/// punctuation also use that layout, see [`punctuation_chord_on_layout`].
/// Named keys and other chords such as ctrl+s stay on their virtual keys.
fn resolve_press(target: HWND, key: &str, modifiers: &[String]) -> Result<Press> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, VkKeyScanExW};
    let target_layout = || unsafe { GetKeyboardLayout(GetWindowThreadProcessId(target, None)) };
    let mut chars = key.chars();
    if let (Some(ch), None, true) = (chars.next(), chars.next(), modifiers.is_empty()) {
        if !ch.is_control() {
            // Letter names are case-insensitive, as on the other platforms:
            // "A" types what "a" types and does not add Shift.
            let ch = ch.to_ascii_lowercase();
            let hkl = target_layout();
            let vk = u16::try_from(ch as u32).ok().and_then(|unit| {
                crate::keycodes::unshifted_layout_key(unsafe { VkKeyScanExW(unit, hkl) })
            });
            return Ok(match vk {
                Some(vk) => key_on_layout(vk, hkl),
                None => Press::Text(ch),
            });
        }
    }
    if !modifiers.is_empty() {
        if let Some(press) = punctuation_chord_on_layout(key, target_layout) {
            return Ok(press);
        }
    }
    let vk = key_name_to_vk(key)?;
    let scan = unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) };
    Ok(Press::Key { vk, scan })
}

/// The key to press with modifiers for ASCII punctuation, or `None`, without
/// reading the layout, for any other key.
fn punctuation_chord_on_layout(key: &str, layout: impl FnOnce() -> HKL) -> Option<Press> {
    use windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanExW;
    let us_vk = crate::keycodes::ascii_oem_punctuation_virtual_key_code(key)?;
    let hkl = layout();
    let scan_of = |ch: u8| unsafe { VkKeyScanExW(ch.into(), hkl) };
    let vk = crate::keycodes::punctuation_chord_virtual_key_code(
        us_vk,
        scan_of(key.as_bytes()[0]),
        || scan_of(b'a'),
    );
    Some(key_on_layout(vk, hkl))
}

fn key_on_layout(vk: u16, hkl: HKL) -> Press {
    use windows::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyExW;
    Press::Key {
        vk: VIRTUAL_KEY(vk),
        scan: unsafe { MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC, Some(hkl)) },
    }
}

fn key_name_to_vk(key: &str) -> Result<VIRTUAL_KEY> {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    // Windows reserves the ASCII values themselves as the virtual-key codes
    // for A-Z and 0-9. Resolve the documented alphanumeric vocabulary
    // directly so it does not depend on the daemon thread having a current
    // keyboard layout, which VkKeyScanW requires.
    if let Some(vk) = crate::keycodes::ascii_alphanumeric_virtual_key_code(key) {
        return Ok(VIRTUAL_KEY(vk));
    }

    let vk = match key.to_lowercase().as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "escape" | "esc" => VK_ESCAPE,
        "space" | " " => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" => VK_DELETE,
        "insert" | "ins" => VK_INSERT,
        "home" => VK_HOME,
        "end" => VK_END,
        "pageup" | "pgup" => VK_PRIOR,
        "pagedown" | "pgdn" => VK_NEXT,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "f1" => VK_F1,
        "f2" => VK_F2,
        "f3" => VK_F3,
        "f4" => VK_F4,
        "f5" => VK_F5,
        "f6" => VK_F6,
        "f7" => VK_F7,
        "f8" => VK_F8,
        "f9" => VK_F9,
        "f10" => VK_F10,
        "f11" => VK_F11,
        "f12" => VK_F12,
        "ctrl" | "control" => VK_CONTROL,
        "shift" => VK_SHIFT,
        "alt" => VK_MENU,
        "win" | "windows" | "meta" | "command" | "cmd" => VK_LWIN,
        "capslock" => VK_CAPITAL,
        "numlock" => VK_NUMLOCK,
        _ => {
            // Single printable character.
            let ch = key
                .chars()
                .next()
                .ok_or_else(|| anyhow::anyhow!("Empty key name"))?;
            // VkKeyScanW returns VK in low byte.
            let vk_scan =
                unsafe { windows::Win32::UI::Input::KeyboardAndMouse::VkKeyScanW(ch as u16) };
            if vk_scan == -1i16 as u16 as i16 {
                bail!("Unknown key: {key}");
            }
            VIRTUAL_KEY((vk_scan & 0xFF) as u16)
        }
    };
    Ok(vk)
}

#[cfg(test)]
mod xaml_host_detection_tests {
    use super::*;

    #[test]
    fn notepad_basename_is_ambiguous_not_sufficient() {
        // Windows 10's System32 notepad.exe is a classic Win32 app; Windows 11's
        // packaged notepad.exe is WinUI3. Same basename, so it must never be a
        // sufficient signal on its own.
        assert!(exe_basename_is_ambiguous_xaml_host("notepad.exe"));
        assert!(exe_basename_is_ambiguous_xaml_host("NOTEPAD.EXE"));
        assert!(!exe_basename_is_xaml_host("notepad.exe"));
    }

    #[test]
    fn packaged_paths_are_detected_case_insensitively() {
        assert!(is_packaged_exe_path(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0_x64__8wekyb3d8bbwe\notepad.exe"
        ));
        assert!(is_packaged_exe_path(
            r"c:\program files\windowsapps\microsoft.windowscalculator_11.0_x64__8wekyb3d8bbwe\calculatorapp.exe"
        ));
        assert!(!is_packaged_exe_path(r"C:\Windows\System32\notepad.exe"));
        assert!(!is_packaged_exe_path(
            r"C:\Program Files\Notepad++\notepad++.exe"
        ));
    }

    #[test]
    fn basename_extraction_handles_both_separators_and_case() {
        assert_eq!(
            exe_basename_of(r"C:\Windows\System32\Notepad.EXE"),
            "notepad.exe"
        );
        assert_eq!(
            exe_basename_of("C:/Windows/System32/notepad.exe"),
            "notepad.exe"
        );
        assert_eq!(exe_basename_of("notepad.exe"), "notepad.exe");
    }

    #[test]
    fn notepad_routes_as_xaml_only_with_corroboration() {
        let classic = r"C:\Windows\System32\notepad.exe";
        let packaged = r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0_x64__8wekyb3d8bbwe\Notepad\Notepad.exe";
        assert!(!exe_path_routes_as_xaml(classic, || false));
        assert!(exe_path_routes_as_xaml(classic, || true));
        assert!(exe_path_routes_as_xaml(packaged, || false));
        assert!(exe_path_routes_as_xaml(
            r"C:\Windows\SystemApps\SystemSettings.exe",
            || false
        ));
        assert!(!exe_path_routes_as_xaml(
            r"C:\Windows\System32\mspaint.exe",
            || true
        ));
    }

    #[test]
    fn null_hwnd_has_no_xaml_descendant() {
        assert!(!has_xaml_descendant_window(0));
    }
}

#[cfg(test)]
mod extended_key_tests {
    use super::*;

    #[test]
    fn windows_key_presses_and_releases_carry_the_extended_key_flag() {
        // The left Windows key's scan code is 0xE05B; without the extended
        // flag, Windows treats it as an unrelated key and shortcuts such as
        // Win+S do nothing.
        let (downs, ups) = modifier_hold_inputs(&["win".to_owned()]);
        assert_eq!((downs.len(), ups.len()), (1, 1));
        for input in downs.iter().chain(&ups) {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_ne!(flags.0 & KEYEVENTF_EXTENDEDKEY.0, 0, "{flags:?}");
        }
    }
}

#[cfg(test)]
mod punctuation_chord_layout_tests {
    use super::*;
    use std::hint::black_box;
    use windows::core::HSTRING;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayoutList, LoadKeyboardLayoutW, UnloadKeyboardLayout, KLF_NOTELLSHELL,
    };

    fn loaded_layouts() -> Vec<HKL> {
        let mut layouts = vec![HKL::default(); unsafe { GetKeyboardLayoutList(None) } as usize];
        let count = unsafe { GetKeyboardLayoutList(Some(&mut layouts)) };
        layouts.truncate(count as usize);
        layouts
    }

    /// Loads a layout without activating it and unloads it on drop, unless the
    /// session already had it.
    struct Layout {
        hkl: HKL,
        added: bool,
    }

    impl Layout {
        fn load(klid: &str) -> Self {
            let before = loaded_layouts();
            let hkl = unsafe { LoadKeyboardLayoutW(&HSTRING::from(klid), KLF_NOTELLSHELL) }
                .expect("load keyboard layout");
            let layout = Self {
                hkl,
                added: !before.contains(&hkl),
            };
            // Windows returns the default layout when it cannot load this one.
            let language = u32::from_str_radix(klid, 16).unwrap() as u16;
            assert_eq!(hkl.0 as usize as u16, language, "{klid} was not loaded");
            layout
        }
    }

    impl Drop for Layout {
        fn drop(&mut self) {
            if self.added {
                let _ = unsafe { UnloadKeyboardLayout(self.hkl) };
            }
        }
    }

    #[test]
    #[ignore = "loads keyboard layouts into the session; ci-rust-windows.yml selects it"]
    fn punctuation_chords_resolve_on_real_layouts() {
        for (klid, chords) in [
            // Russian
            (
                "00000419",
                &[
                    ("[", 0xDB),
                    ("]", 0xDD),
                    (";", 0xBA),
                    ("'", 0xDE),
                    ("`", 0xC0),
                    (",", 0xBC),
                    (".", 0xBE),
                    ("/", 0xBF),
                    ("-", 0xBD),
                    ("=", 0xBB),
                ][..],
            ),
            // UK
            (
                "00000809",
                &[("'", 0xC0), ("`", 0xDF), ("[", 0xDB), ("/", 0xBF)],
            ),
            // German
            (
                "00000407",
                &[("/", 0xBF), ("=", 0xBB), ("-", 0xBD), (".", 0xBE)],
            ),
            // French AZERTY
            ("0000040C", &[(";", 0xBE), (",", 0xBC), ("=", 0xBB)]),
        ] {
            let layout = Layout::load(klid);
            for &(key, expected) in chords {
                let Some(Press::Key { vk, scan }) = punctuation_chord_on_layout(key, || layout.hkl)
                else {
                    panic!("{klid} {key}: not resolved as a key");
                };
                assert_eq!(vk.0, expected, "{klid} {key}");
                assert_ne!(scan, 0, "{klid} {key}");
            }
        }

        const CALLS: u32 = 1000;
        let start = Instant::now();
        for _ in 0..CALLS {
            let vk = key_name_to_vk(black_box("/")).expect("resolve '/'");
            black_box(unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC) });
        }
        let without_target = start.elapsed() / CALLS;
        let target = unsafe { GetForegroundWindow() };
        let start = Instant::now();
        for _ in 0..CALLS {
            let _ = black_box(
                resolve_press(target, black_box("/"), &["ctrl".to_owned()]).expect("ctrl+/"),
            );
        }
        let on_target = start.elapsed() / CALLS;
        eprintln!(
            "ctrl+/ mean per call: {without_target:?} on the driver thread's layout, \
             {on_target:?} on the target's layout (target {target:?})"
        );
    }
}

#[cfg(test)]
mod chord_input_tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        VK_A, VK_CONTROL, VK_DELETE, VK_LWIN, VK_SHIFT, VK_Z,
    };

    fn key_fields(input: &INPUT) -> (u16, u16, u32) {
        let ki = unsafe { input.Anonymous.ki };
        (ki.wVk.0, ki.wScan, ki.dwFlags.0)
    }

    #[test]
    fn chord_inputs_preserve_symmetric_order_and_key_flags() {
        let mods: Vec<String> = ["ctrl", "shift"].into_iter().map(str::to_owned).collect();
        let events = chord_inputs(&mods, VK_Z, 0x2C);
        let expected = [
            key_input(VK_CONTROL, false),
            key_input(VK_SHIFT, false),
            scanned_key_input(VK_Z, 0x2C, false),
            scanned_key_input(VK_Z, 0x2C, true),
            key_input(VK_SHIFT, true),
            key_input(VK_CONTROL, true),
        ];
        assert_eq!(
            events.iter().map(key_fields).collect::<Vec<_>>(),
            expected.iter().map(key_fields).collect::<Vec<_>>(),
        );

        let plain = chord_inputs(&[], VK_A, 0x1E);
        assert_eq!(
            plain.iter().map(key_fields).collect::<Vec<_>>(),
            vec![
                key_fields(&scanned_key_input(VK_A, 0x1E, false)),
                key_fields(&scanned_key_input(VK_A, 0x1E, true)),
            ],
        );

        let ctrl_del = chord_inputs(&["ctrl".to_owned(), "unknown".to_owned()], VK_DELETE, 0x53);
        assert_eq!(ctrl_del.len(), 4);
        assert_eq!(key_fields(&ctrl_del[0]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
        assert_ne!(key_fields(&ctrl_del[1]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
        assert_ne!(key_fields(&ctrl_del[2]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
        assert_ne!(key_fields(&ctrl_del[3]).2 & KEYEVENTF_KEYUP.0, 0);

        let win_a = chord_inputs(&["win".to_owned()], VK_A, 0x1E);
        assert_eq!(
            key_fields(&win_a[0]),
            key_fields(&key_input(VK_LWIN, false))
        );
        assert_ne!(key_fields(&win_a[0]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
        assert_ne!(key_fields(&win_a[3]).2 & KEYEVENTF_EXTENDEDKEY.0, 0);
    }
}

#[cfg(test)]
mod text_unit_tests {
    use super::*;

    #[test]
    fn cjk_issue_fixture_is_three_packets() {
        assert!(matches!(
            text_units("二等座").as_slice(),
            [
                TextUnit::Packet(0x4E8C),
                TextUnit::Packet(0x7B49),
                TextUnit::Packet(0x5EA7)
            ]
        ));
    }

    #[test]
    fn emoji_is_two_surrogate_packets() {
        assert!(matches!(
            text_units("🙂").as_slice(),
            [TextUnit::Packet(0xD83D), TextUnit::Packet(0xDE42)]
        ));
    }

    #[test]
    fn crlf_and_lone_breaks_are_one_return_each() {
        assert!(matches!(
            text_units("a\r\nb\rc\nd").as_slice(),
            [
                TextUnit::Packet(0x61),
                TextUnit::Return,
                TextUnit::Packet(0x62),
                TextUnit::Return,
                TextUnit::Packet(0x63),
                TextUnit::Return,
                TextUnit::Packet(0x64),
            ]
        ));
    }

    #[test]
    fn newline_then_cr_is_two_returns() {
        assert!(matches!(
            text_units("\n\r").as_slice(),
            [TextUnit::Return, TextUnit::Return]
        ));
    }

    #[test]
    fn tab_is_a_key_of_its_own() {
        assert!(matches!(
            text_units("a\tb").as_slice(),
            [
                TextUnit::Packet(0x61),
                TextUnit::Tab,
                TextUnit::Packet(0x62)
            ]
        ));
        for input in &unit_events(&TextUnit::Tab)[..2] {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_eq!(flags.0 & KEYEVENTF_UNICODE.0, 0);
        }
    }

    #[test]
    fn background_batches_never_split_a_surrogate_pair_or_cross_a_key() {
        let text = format!(
            "{}\u{1F600}\n{}\t{}",
            "a".repeat(15),
            "b".repeat(40),
            "\u{1F642}".repeat(9)
        );
        let units = text_units(&text);
        let kinds = unit_kinds(&units);
        let mut next = 0;
        for range in pacing::plan_chunks(&kinds, pacing::BATCH_UNITS) {
            assert_eq!(range.start, next);
            next = range.end;
            let batch = &units[range];
            assert!(batch.len() <= pacing::BATCH_UNITS);
            // A batch holds either one key or only packets, and ends on a
            // pair boundary.
            let keys = batch
                .iter()
                .filter(|u| !matches!(u, TextUnit::Packet(_)))
                .count();
            assert!(keys == 0 || batch.len() == 1);
            if let Some(TextUnit::Packet(last)) = batch.last() {
                assert!(!(0xD800..=0xDBFF).contains(last));
            }
        }
        assert_eq!(next, units.len());
    }

    #[test]
    fn foreground_read_ahead_cannot_repeat_the_last_packet() {
        for text in [
            "Send the report to the team today.",
            " demo test 123, x-y.z_1 Hello World!",
            "x-y.z_1🙂",
        ] {
            let units = text_units(text);
            let mut received = Vec::new();
            for events in foreground_events(&units, true).unwrap() {
                // A reader can dequeue all packets before translating the first.
                let keys = events.map(|event| unsafe { event.Anonymous.ki });
                assert_eq!(keys[2].wVk, DRAIN_SENTINEL_VK);
                assert_eq!(keys[3].wVk, DRAIN_SENTINEL_VK);
                received.push(keys[0].wScan);
            }
            assert_eq!(received, text.encode_utf16().collect::<Vec<_>>());
        }
    }

    #[test]
    fn unattached_foreground_refuses_multiple_units_before_sending() {
        assert_eq!(
            foreground_events(&text_units("x"), false).unwrap().count(),
            1
        );
        let units = text_units("xy");
        let err = foreground_events(&units, false).err().expect("must refuse");
        assert!(Refusal::from(err).is(RefusalCode::ForegroundUnavailable));
    }

    #[test]
    fn empty_text_has_no_units() {
        assert!(text_units("").is_empty());
    }

    #[test]
    fn packet_events_are_unicode_then_sentinel() {
        let events = unit_events(&TextUnit::Packet(0x4E8C));
        let keys: Vec<_> = events
            .iter()
            .map(|input| unsafe { input.Anonymous.ki })
            .collect();
        assert_eq!(keys[0].wVk.0, 0);
        assert_eq!(keys[1].wVk.0, 0);
        assert_ne!(keys[0].dwFlags.0 & KEYEVENTF_UNICODE.0, 0);
        assert_ne!(keys[1].dwFlags.0 & KEYEVENTF_UNICODE.0, 0);
        assert_eq!(keys[0].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_ne!(keys[1].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_ne!(keys[3].dwFlags.0 & KEYEVENTF_KEYUP.0, 0);
        assert_eq!(keys[2].wVk.0, 0xE8);
        assert_eq!(keys[3].wVk.0, 0xE8);
    }

    #[test]
    fn return_events_are_not_unicode() {
        let events = unit_events(&TextUnit::Return);
        for input in &events[..2] {
            let flags = unsafe { input.Anonymous.ki.dwFlags };
            assert_eq!(flags.0 & KEYEVENTF_UNICODE.0, 0);
        }
    }
}

/// Correctness check for background `WM_CHAR` text delivery into a real EDIT
/// control. Run on a Windows desktop session:
/// `cargo test -p platform-windows --lib batched_post_keeps_order -- --ignored --nocapture`
#[cfg(test)]
mod type_text_bench {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, GetWindowTextLengthW, GetWindowTextW,
        PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WINDOW_EX_STYLE, WINDOW_STYLE, WS_POPUP,
    };

    /// An EDIT control with its own message pump on a worker thread.
    struct Edit {
        hwnd: HWND,
        stop: Arc<AtomicBool>,
        pump: Option<std::thread::JoinHandle<()>>,
    }

    impl Edit {
        fn new() -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let pump_stop = stop.clone();
            let (tx, rx) = mpsc::channel();
            let pump = std::thread::spawn(move || unsafe {
                let instance = GetModuleHandleW(None).expect("module handle");
                // ES_MULTILINE (0x4) so a long text is not clipped to one line.
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("EDIT"),
                    w!(""),
                    WINDOW_STYLE(WS_POPUP.0 | 0x0004),
                    0,
                    0,
                    400,
                    200,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )
                .expect("create EDIT control");
                tx.send(hwnd.0 as isize).expect("send handle");
                let mut msg = MSG::default();
                while !pump_stop.load(Ordering::Acquire) {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        // Like a real application loop: a posted WM_KEYDOWN
                        // becomes the WM_CHAR the control inserts.
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    } else {
                        std::thread::sleep(Duration::from_micros(200));
                    }
                }
                let _ = DestroyWindow(hwnd);
            });
            let hwnd = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("EDIT control created");
            Self {
                hwnd: HWND(hwnd as *mut _),
                stop,
                pump: Some(pump),
            }
        }

        fn text(&self) -> String {
            unsafe {
                let len = GetWindowTextLengthW(self.hwnd);
                let mut buf = vec![0u16; len as usize + 1];
                let got = GetWindowTextW(self.hwnd, &mut buf);
                String::from_utf16_lossy(&buf[..got as usize])
            }
        }
    }

    impl Drop for Edit {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(pump) = self.pump.take() {
                let _ = pump.join();
            }
        }
    }

    #[test]
    #[ignore = "needs an interactive Windows desktop session"]
    fn batched_post_keeps_order_with_a_tab_between_batches() {
        let edit = Edit::new();
        let text = "alpha beta gamma delta epsilon\tzeta eta theta iota kappa lambda";
        post_type_text_with_delay(edit.hwnd.0 as u64, text, 0).expect("post");
        assert_eq!(edit.text(), text);
    }
}

/// A driver thread attached to the target's input queue must answer messages
/// the target sends it while it waits for the target to read input. Before
/// this, the wait spun without servicing sent messages, so a target that sent
/// one froze until the driver detached, read nothing within 2000 ms and the
/// driver reported `text_delivery_stalled` (WPF harness, run 45020095461: the
/// text appeared right after the stall, with the caret frozen during it).
#[cfg(test)]
mod attached_wait_services_sent_messages {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, SendMessageTimeoutW, MSG,
        PM_REMOVE, SMTO_NORMAL, WINDOW_EX_STYLE, WM_NULL, WS_POPUP,
    };

    fn popup() -> HWND {
        unsafe {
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
        }
    }

    #[test]
    fn attached_wait_answers_a_message_the_target_sends() {
        // The waiting thread owns a window the target can send to.
        let own = popup();
        let own_addr = own.0 as isize;
        let (target_tx, target_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();
        let target = std::thread::spawn(move || unsafe {
            let hwnd = popup();
            target_tx.send(hwnd.0 as isize).expect("send target hwnd");
            go_rx.recv().expect("start signal");
            let started = Instant::now();
            let answered = SendMessageTimeoutW(
                HWND(own_addr as *mut _),
                WM_NULL,
                WPARAM(0),
                LPARAM(0),
                SMTO_NORMAL,
                3000,
                None,
            )
            .0 != 0;
            done_tx
                .send((answered, started.elapsed()))
                .expect("send result");
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        });
        let target_hwnd = HWND(target_rx.recv().expect("target hwnd") as *mut _);
        let attachment = InputQueueAttachment::attach(target_hwnd).expect("attach input queues");
        go_tx.send(()).expect("start target");

        let deadline = Instant::now() + Duration::from_secs(2);
        let result = loop {
            if let Ok(result) = done_rx.try_recv() {
                break Some(result);
            }
            if Instant::now() >= deadline {
                break None;
            }
            attachment.idle(Duration::from_millis(5));
        };
        drop(attachment);
        let (answered, elapsed) = result.unwrap_or_else(|| {
            done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("target finished")
        });
        target.join().expect("target thread");
        unsafe {
            let _ = DestroyWindow(own);
        }
        assert!(answered, "the target's sent message was never answered");
        assert!(
            elapsed < Duration::from_secs(1),
            "the attached wait answered the target's sent message only after {elapsed:?}"
        );
    }
}

/// While attached, the driver thread must take everything Windows queues for
/// it, not only sent messages: whatever it leaves sits in the shared queue
/// ahead of the target's input (release gate run 45363565804: the target
/// answered WM_NULL yet read none of the 16 inserted units until the driver
/// detached). Input it is handed instead of the target never counts as read.
#[cfg(test)]
mod attached_wait_pumps_own_queue {
    use super::*;
    use std::sync::mpsc;
    use windows::core::w;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, PostThreadMessageW, MSG,
        PM_NOREMOVE, PM_REMOVE, WINDOW_EX_STYLE, WM_APP, WS_POPUP,
    };

    fn popup() -> HWND {
        unsafe {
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
        }
    }

    /// A pumping target thread with one window, alive until `stop` is sent.
    fn target_thread() -> (HWND, mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (hwnd_tx, hwnd_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let join = std::thread::spawn(move || unsafe {
            let hwnd = popup();
            hwnd_tx.send(hwnd.0 as isize).expect("send hwnd");
            while stop_rx.try_recv().is_err() {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                sleep(Duration::from_millis(5));
            }
            let _ = DestroyWindow(hwnd);
        });
        let hwnd = HWND(hwnd_rx.recv().expect("target hwnd") as *mut _);
        (hwnd, stop_tx, join)
    }

    #[test]
    fn attached_wait_retrieves_a_message_posted_to_the_driver_thread() {
        let (target, stop, join) = target_thread();
        let attachment = InputQueueAttachment::attach(target).expect("attach input queues");
        let before = attachment.pumped.get();
        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_APP + 7, WPARAM(0), LPARAM(0)) }
            .expect("post to the driver thread");
        attachment.idle(Duration::ZERO);
        let mut msg = MSG::default();
        let left =
            unsafe { PeekMessageW(&mut msg, None, WM_APP + 7, WM_APP + 7, PM_NOREMOVE) }.as_bool();
        let pumped = attachment.pumped.get() - before;
        drop(attachment);
        let _ = stop.send(());
        join.join().expect("target thread");
        assert!(
            !left,
            "the attached wait left a message queued for the driver thread"
        );
        assert!(pumped >= 1, "the attached wait retrieved nothing");
    }

    #[test]
    fn input_handed_to_the_driver_thread_is_never_read_by_the_target() {
        let (target, stop, join) = target_thread();
        let own = popup();
        let attachment = InputQueueAttachment::attach(target).expect("attach input queues");
        assert!(attachment.read_by_target(true));
        unsafe { PostMessageW(Some(own), WM_KEYDOWN, WPARAM(0x41), LPARAM(1)) }
            .expect("post a key to the driver thread's window");
        attachment.idle(Duration::ZERO);
        let misrouted = attachment.misrouted_input.get();
        let read = attachment.read_by_target(true);
        drop(attachment);
        unsafe {
            let _ = DestroyWindow(own);
        }
        let _ = stop.send(());
        join.join().expect("target thread");
        assert_eq!(misrouted, 1);
        assert!(
            !read,
            "a sentinel toggle cannot prove the target read input"
        );
    }
}

/// A target whose UI thread is busy when the driver brings it to the
/// foreground: the activation stays queued until the thread pumps again.
/// Foreground text must still reach it once it does (WPF harness, release
/// gate run 45363565804: 0 of 32 units read while the title bar stayed
/// inactive, then the window activated the moment the driver detached).
#[cfg(test)]
mod busy_target_activation_tests {
    use super::*;
    use crate::focus::{caption_active, thread_activation_processed, wait_for_exact_foreground};
    use cua_driver_core::desktop_state::{request, Event, Window};
    use std::sync::{mpsc, Mutex};
    use windows::core::w;
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        PostQuitMessage, PostThreadMessageW, RegisterClassW, TranslateMessage, MSG,
        WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_QUIT, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        WS_VISIBLE,
    };

    const WM_BUSY: u32 = WM_APP + 1;
    const WM_SELF_ACTIVATE: u32 = WM_APP + 2;
    type OnChar = Box<dyn FnOnce(HWND) + Send>;
    static TYPED: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    static ON_FIRST_CHAR: Mutex<Option<OnChar>> = Mutex::new(None);

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_CHAR => {
                TYPED.lock().unwrap().push(wparam.0 as u16);
                let action = ON_FIRST_CHAR.lock().unwrap().take();
                if let Some(action) = action {
                    action(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn type_abc(window: u64) -> Result<(), Refusal> {
        let front = Fronted::keep(window)?;
        send_text(&front, "abc", pacing::DEFAULT_DELAY_MS, || Ok(()))
    }

    fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: GetModuleHandleW(None).expect("module handle").into(),
                lpszClassName: w!("CuaBusyTargetActivation"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
        });
    }

    /// A top-level window on its own pumping thread. A posted `WM_BUSY`
    /// makes the thread stop pumping until `release` is signalled.
    struct UiThread {
        hwnd: HWND,
        thread_id: u32,
        busy: mpsc::Receiver<()>,
        release: mpsc::Sender<()>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl UiThread {
        fn spawn(x: i32) -> Self {
            register();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (busy_tx, busy_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let join = std::thread::spawn(move || unsafe {
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("CuaBusyTargetActivation"),
                    w!("cua busy target"),
                    WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                    x,
                    100,
                    300,
                    200,
                    None,
                    None,
                    Some(GetModuleHandleW(None).expect("module handle").into()),
                    None,
                )
                .expect("create window");
                ready_tx
                    .send((hwnd.0 as isize, GetCurrentThreadId()))
                    .expect("send hwnd");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    if msg.hwnd.0.is_null() && msg.message == WM_SELF_ACTIVATE {
                        // A window its own thread activates while another
                        // app is foreground: active in its queue only.
                        let _ = SetActiveWindow(hwnd);
                        let _ = SetFocus(Some(hwnd));
                        busy_tx.send(()).expect("self-activated");
                        continue;
                    }
                    if msg.hwnd.0.is_null() && msg.message == WM_BUSY {
                        busy_tx.send(()).expect("busy");
                        let _ = release_rx.recv();
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
            let (hwnd, thread_id) = ready_rx.recv().expect("window ready");
            Self {
                hwnd: HWND(hwnd as *mut _),
                thread_id,
                busy: busy_rx,
                release: release_tx,
                join: Some(join),
            }
        }

        fn block(&self) {
            unsafe { PostThreadMessageW(self.thread_id, WM_BUSY, WPARAM(0), LPARAM(0)) }
                .expect("post busy");
            self.busy
                .recv_timeout(Duration::from_secs(5))
                .expect("ui thread blocked");
        }

        fn activate_itself(&self) {
            unsafe { PostThreadMessageW(self.thread_id, WM_SELF_ACTIVATE, WPARAM(0), LPARAM(0)) }
                .expect("post self-activate");
            self.busy
                .recv_timeout(Duration::from_secs(5))
                .expect("ui thread self-activated");
        }

        fn unblock(&self) {
            let _ = self.release.send(());
        }
    }

    impl Drop for UiThread {
        fn drop(&mut self) {
            self.unblock();
            unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    fn state(label: &str, hwnd: HWND) {
        let (active, focus) = gui_thread_active_and_focus(hwnd).unwrap_or_default();
        let mut fg_info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let _ = unsafe { GetGUIThreadInfo(0, &mut fg_info) };
        eprintln!(
            "[busy-target] {label}: fg={:?} target={:?} queue_active={:?} queue_focus={:?} \
             caption_active={} activation_processed={} fg_thread_active={:?} \
             fg_thread_focus={:?}",
            unsafe { GetForegroundWindow() }.0,
            hwnd.0,
            active.0,
            focus.0,
            caption_active(hwnd),
            thread_activation_processed(hwnd),
            fg_info.hwndActive.0,
            fg_info.hwndFocus.0,
        );
    }

    fn bring_forward(hwnd: HWND) {
        crate::focus::force_foreground_assisted(hwnd);
        assert!(
            wait_for_exact_foreground(hwnd, Duration::from_secs(2)),
            "window did not become foreground"
        );
    }

    fn wait_caption(hwnd: HWND, active: bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if caption_active(hwnd) == active {
                return true;
            }
            sleep(Duration::from_millis(10));
        }
        false
    }

    async fn type_while(
        target: &UiThread,
        on_first_char: impl FnOnce(HWND) + Send + 'static,
    ) -> (Result<(), Refusal>, String) {
        bring_forward(target.hwnd);
        TYPED.lock().unwrap().clear();
        *ON_FIRST_CHAR.lock().unwrap() = Some(Box::new(on_first_char));
        let hwnd = target.hwnd.0 as usize as u64;
        let sent = request(async { type_abc(hwnd) })
            .await
            .expect("focus cleanup");
        (sent, String::from_utf16_lossy(&TYPED.lock().unwrap()))
    }

    #[tokio::test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    async fn foreground_text_continues_when_the_target_opens_a_window_without_taking_focus() {
        let target = UiThread::spawn(100);
        let list = Window {
            pid: std::process::id(),
            id: 1,
        };
        let (sent, typed) =
            type_while(&target, move |_| desktop().publish(Event::Open(list))).await;
        sent.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }

    #[tokio::test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    async fn foreground_text_stops_when_the_target_is_lost_or_opens_a_menu_or_modal() {
        let target = UiThread::spawn(100);
        let own = Window {
            pid: std::process::id(),
            id: target.hwnd.0 as usize as u64,
        };
        let foreign = Window { pid: 1, id: 1 };
        for (event, reason) in [
            (Event::Menu(own, true), "target opened a menu"),
            (Event::Modal(own), "target opened a modal window"),
            (Event::Focus(foreign), "focus moved away"),
            (Event::Close(own), "target closed"),
            (Event::Disconnected, "event stream disconnected"),
        ] {
            let (sent, typed) = type_while(&target, move |_| desktop().publish(event)).await;
            let error = sent.expect_err("typing must stop").to_string();
            assert!(error.contains(reason), "{event:?}: {error}");
            assert_eq!(typed, "a", "{event:?}");
        }
    }

    #[tokio::test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    async fn foreground_text_stops_when_an_owned_window_takes_the_foreground() {
        let target = UiThread::spawn(100);
        let (sent, typed) = type_while(&target, |owner| unsafe {
            let owned = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("CuaBusyTargetActivation"),
                w!("cua owned window"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                150,
                150,
                200,
                100,
                Some(owner),
                None,
                Some(GetModuleHandleW(None).expect("module handle").into()),
                None,
            )
            .expect("create owned window");
            assert_eq!(GetForegroundWindow(), owned, "owned window is in front");
            desktop().publish(Event::Open(Window {
                pid: std::process::id(),
                id: owned.0 as usize as u64,
            }));
        })
        .await;
        assert_eq!(typed, "a", "{sent:?}");
        let error = sent.expect_err("typing must stop").to_string();
        assert!(error.contains("took the foreground"), "{error}");
    }

    /// A target that activated itself while in the background (as WPF does
    /// on `Window.Activate`) has an active and focused window in its own
    /// queue before the driver brings it forward, so that queue state does
    /// not prove the foreground activation was processed.
    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_that_activated_itself_in_the_background() {
        self_activated_case(true);
    }

    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_an_idle_target_that_activated_itself_in_the_background() {
        self_activated_case(false);
    }

    fn self_activated_case(busy: bool) {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        target.activate_itself();
        state("target self-activated in background", target.hwnd);

        if busy {
            target.block();
        }
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let typing = std::thread::spawn(move || type_abc(hwnd));
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            state("self-activated, activation pending", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        target.unblock();
        let result = typing.join().expect("typing thread");
        state("self-activated, after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] self-activated result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }

    /// The target's queue already names it active, so only its frame tells
    /// that the thread has handled this activation.
    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn an_activation_settles_only_once_a_busy_target_has_handled_it() {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        target.activate_itself();
        target.block();
        bring_forward(target.hwnd);

        let started = Instant::now();
        crate::focus::settle_activation(target.hwnd, Duration::from_millis(100));
        assert!(started.elapsed() >= Duration::from_millis(100));
        assert!(!caption_active(target.hwnd), "the target is still busy");

        let release = target.release.clone();
        let releasing = std::thread::spawn(move || {
            sleep(Duration::from_millis(100));
            let released_at = Instant::now();
            let _ = release.send(());
            released_at
        });
        let started = Instant::now();
        crate::focus::settle_activation(target.hwnd, Duration::from_secs(5));
        let settled_at = Instant::now();
        assert!(caption_active(target.hwnd));
        assert!(settled_at >= releasing.join().expect("releasing thread"));
        assert!(settled_at - started < Duration::from_secs(5));
    }

    /// The window the driver takes the foreground from belongs to a thread
    /// that is busy (not reading its queue) during the switch.
    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_when_the_previous_foreground_is_busy() {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        other.block();
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let started = Instant::now();
        let typing = std::thread::spawn(move || type_abc(hwnd));
        while started.elapsed() < Duration::from_millis(300) {
            state("previous busy, typing", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        other.unblock();
        let result = typing.join().expect("typing thread");
        state("previous busy, after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] previous busy result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }

    #[test]
    #[ignore = "activates windows on the interactive desktop; ci-rust-windows.yml selects it"]
    fn foreground_text_reaches_a_target_busy_when_activated() {
        let target = UiThread::spawn(100);
        let other = UiThread::spawn(500);

        // The target has been active before, then lost the foreground: its
        // queue still remembers an active window.
        bring_forward(target.hwnd);
        assert!(wait_caption(target.hwnd, true), "target never activated");
        state("target active", target.hwnd);
        bring_forward(other.hwnd);
        assert!(wait_caption(target.hwnd, false), "target never deactivated");
        state("target in background", target.hwnd);

        // The target's UI thread is busy when the driver activates it.
        target.block();
        TYPED.lock().unwrap().clear();
        let hwnd = target.hwnd.0 as usize as u64;
        let typing = std::thread::spawn(move || type_abc(hwnd));
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            state("activation pending", target.hwnd);
            sleep(Duration::from_millis(50));
        }
        target.unblock();
        let result = typing.join().expect("typing thread");
        state("after typing", target.hwnd);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && TYPED.lock().unwrap().len() < 3 {
            sleep(Duration::from_millis(10));
        }
        let typed = String::from_utf16_lossy(&TYPED.lock().unwrap());
        eprintln!(
            "[busy-target] result={:?} typed={typed:?} after {:?}",
            result.as_ref().map_err(|e| e.to_string()),
            started.elapsed()
        );
        drop(other);
        drop(target);
        result.expect("foreground text delivery");
        assert_eq!(typed, "abc");
    }
}

/// Untargeted text for a window shown without activation, whose UI thread has
/// no focus HWND. The windows are never activated, so these need no
/// interactive desktop.
#[cfg(test)]
mod unfocused_text_control_tests {
    use super::*;
    use std::sync::mpsc;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::LRESULT;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetWindowTextW, PostQuitMessage, PostThreadMessageW, RegisterClassW, SetWindowPos,
        TranslateMessage, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WNDCLASSW, WS_CHILD, WS_DISABLED,
        WS_EX_NOACTIVATE, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };

    const WAIT: Duration = Duration::from_secs(5);
    const WM_RUN_JOB: u32 = WM_APP + 1;
    const USABLE: u32 = WS_VISIBLE.0;

    type Job = Box<dyn FnOnce() + Send>;

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn register() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: GetModuleHandleW(None).expect("module handle").into(),
                lpszClassName: w!("CuaUnfocusedTextFrame"),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&class), 0, "register window class");
        });
    }

    fn child(parent: HWND, class: PCWSTR, style: u32) -> HWND {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!(""),
                WINDOW_STYLE(WS_CHILD.0 | style),
                0,
                0,
                100,
                40,
                Some(parent),
                None,
                Some(GetModuleHandleW(None).expect("module handle").into()),
                None,
            )
            .expect("create child window")
        }
    }

    /// A frame on its own pumping thread, shown the way a background launch
    /// shows one.
    struct Frame {
        hwnd: u64,
        controls: Vec<u64>,
        thread_id: u32,
        jobs: mpsc::Sender<Job>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Frame {
        /// `build` creates the frame's children and returns those of interest.
        fn show(build: fn(HWND) -> Vec<HWND>) -> Self {
            register();
            let (ready_tx, ready_rx) = mpsc::channel();
            let (jobs, job_rx) = mpsc::channel::<Job>();
            let join = std::thread::spawn(move || unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("CuaUnfocusedTextFrame"),
                    w!("cua unfocused text"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    300,
                    200,
                    None,
                    None,
                    Some(GetModuleHandleW(None).expect("module handle").into()),
                    None,
                )
                .expect("create frame");
                let controls: Vec<u64> = build(hwnd).iter().map(|c| c.0 as u64).collect();
                ready_tx
                    .send((hwnd.0 as u64, controls, GetCurrentThreadId()))
                    .expect("send frame");
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    if msg.hwnd.0.is_null() && msg.message == WM_RUN_JOB {
                        if let Ok(job) = job_rx.try_recv() {
                            job();
                        }
                        continue;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
            let (hwnd, controls, thread_id) = ready_rx.recv_timeout(WAIT).expect("frame ready");
            let frame = Self {
                hwnd,
                controls,
                thread_id,
                jobs,
                join: Some(join),
            };
            frame.assert_no_focus();
            frame.on_ui_thread(move || {
                unsafe {
                    SetWindowPos(
                        HWND(hwnd as *mut _),
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                    )
                }
                .expect("show frame");
            });
            frame.assert_no_focus();
            frame
        }

        /// Queue `job` behind everything posted so far; its result arrives
        /// once the thread gets there.
        fn queue<R: Send + 'static>(
            &self,
            job: impl FnOnce() -> R + Send + 'static,
        ) -> mpsc::Receiver<R> {
            let (tx, rx) = mpsc::channel();
            let _ = self.jobs.send(Box::new(move || {
                let _ = tx.send(job());
            }));
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_RUN_JOB, WPARAM(0), LPARAM(0));
            }
            rx
        }

        fn on_ui_thread<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static) -> R {
            self.queue(job).recv_timeout(WAIT).expect("ui thread ran")
        }

        /// Wait until every posted message was dispatched. A sent `WM_NULL`
        /// can overtake posted ones, a posted job cannot. The second round
        /// covers characters translated from keys during the first.
        fn drain(&self) {
            self.on_ui_thread(|| ());
            self.on_ui_thread(|| ());
        }

        fn text(&self, control: u64) -> String {
            self.drain();
            self.on_ui_thread(move || {
                let mut buf = [0u16; 256];
                let n = unsafe { GetWindowTextW(HWND(control as *mut _), &mut buf) };
                String::from_utf16_lossy(&buf[..n.max(0) as usize])
            })
        }

        fn focus(&self) -> HWND {
            let (_, focus) =
                gui_thread_active_and_focus(HWND(self.hwnd as *mut _)).expect("thread focus");
            focus
        }

        fn assert_no_focus(&self) {
            assert!(self.focus().0.is_null(), "the frame's thread has focus");
        }

        fn inferred(&self) -> Option<u64> {
            match self.probe() {
                UnfocusedTextProbe::SoleControl(control) => Some(control),
                _ => None,
            }
        }

        fn probe(&self) -> UnfocusedTextProbe {
            probe_unfocused_text_target(self.hwnd, std::process::id())
        }
    }

    impl Drop for Frame {
        fn drop(&mut self) {
            let hwnd = self.hwnd;
            let closed = self.queue(move || unsafe {
                let _ = DestroyWindow(HWND(hwnd as *mut _));
                PostQuitMessage(0);
            });
            // Join only a thread known to be leaving its loop.
            if closed.recv_timeout(WAIT).is_ok() {
                if let Some(join) = self.join.take() {
                    let _ = join.join();
                }
            }
        }
    }

    #[test]
    fn text_lands_in_the_only_edit_and_not_through_the_frame() {
        let frame = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE)]);
        let edit = frame.controls[0];

        post_type_text_with_delay(frame.hwnd, "lost", 0).expect("post to the frame");
        assert_eq!(frame.text(edit), "", "the frame forwarded its text");

        let target = frame.inferred();
        assert_eq!(target, Some(edit));
        post_type_text_to_hwnd_with_delay(edit, "hello", 0).expect("post to the edit");
        assert_eq!(frame.text(edit), "hello");
        frame.assert_no_focus();
    }

    #[test]
    fn a_window_of_another_process_is_not_inferred() {
        let frame = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE)]);
        assert_eq!(
            probe_unfocused_text_target(frame.hwnd, std::process::id().wrapping_add(1)),
            UnfocusedTextProbe::NoControl
        );
    }

    #[test]
    fn two_usable_edits_are_ambiguous() {
        let frame =
            Frame::show(|f| vec![child(f, w!("EDIT"), USABLE), child(f, w!("EDIT"), USABLE)]);
        assert_eq!(frame.inferred(), None);
        frame.assert_no_focus();
    }

    #[test]
    fn an_edit_the_user_could_not_type_into_is_not_inferred() {
        let read_only = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE | ES_READONLY as u32)]);
        assert_eq!(read_only.inferred(), None, "read-only");
        let disabled = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE | WS_DISABLED.0)]);
        assert_eq!(disabled.inferred(), None, "disabled");
        let hidden = Frame::show(|f| vec![child(f, w!("EDIT"), 0)]);
        assert_eq!(hidden.inferred(), None, "hidden");
    }

    #[test]
    fn a_disabled_frame_disables_its_edit() {
        let frame = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE)]);
        assert_eq!(frame.inferred(), Some(frame.controls[0]));
        let hwnd = frame.hwnd;
        frame.on_ui_thread(move || unsafe {
            let _ = EnableWindow(HWND(hwnd as *mut _), false);
        });
        assert_eq!(frame.inferred(), None);
        frame.assert_no_focus();
    }

    #[test]
    fn a_nested_rich_edit_is_found() {
        let frame = Frame::show(|f| {
            unsafe { LoadLibraryW(w!("Msftedit.dll")) }.expect("load the RichEdit library");
            let panel = child(f, w!("STATIC"), USABLE);
            vec![child(panel, w!("RICHEDIT50W"), USABLE)]
        });
        assert_eq!(frame.inferred(), Some(frame.controls[0]));
        frame.assert_no_focus();
    }

    /// `SetFocus` on the thread that owns the frame makes it active in that
    /// thread's own input queue; it needs no foreground activation.
    #[test]
    fn focus_on_the_frame_itself_is_respected() {
        let frame = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE)]);
        assert_eq!(frame.inferred(), Some(frame.controls[0]));
        let hwnd = frame.hwnd;
        frame.on_ui_thread(move || unsafe {
            let _ = SetFocus(Some(HWND(hwnd as *mut _)));
        });
        assert_eq!(frame.focus().0 as u64, frame.hwnd, "the frame took focus");
        assert_eq!(frame.inferred(), None);
    }

    #[test]
    fn text_control_classes_are_edits_and_known_rich_edits() {
        for class in [
            "Edit",
            "WindowsForms10.EDIT.app.0.141b42a_r6_ad1",
            "RichEdit20A",
            "RICHEDIT20W",
            "RichEdit50W",
            "RichEditD2DPT",
        ] {
            assert!(is_text_control_class(class), "{class}");
        }
        for class in ["NotepadTextBox", "Scintilla", "Static", "ComboBox", ""] {
            assert!(!is_text_control_class(class), "{class}");
        }
    }

    #[test]
    fn probe_distinguishes_zero_sole_and_multiple_usable_controls() {
        let empty = Frame::show(|_| Vec::new());
        assert_eq!(empty.probe(), UnfocusedTextProbe::NoControl);

        let mixed = Frame::show(|f| {
            vec![
                child(f, w!("EDIT"), USABLE),
                child(f, w!("EDIT"), USABLE | ES_READONLY as u32),
                child(f, w!("EDIT"), USABLE | WS_DISABLED.0),
                child(f, w!("EDIT"), 0),
                child(f, w!("STATIC"), USABLE),
            ]
        });
        assert_eq!(
            mixed.probe(),
            UnfocusedTextProbe::SoleControl(mixed.controls[0])
        );

        let two = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE), child(f, w!("EDIT"), USABLE)]);
        assert_eq!(two.probe(), UnfocusedTextProbe::MultipleControls(2));
        assert_eq!(
            probe_unfocused_text_target(two.hwnd, std::process::id().wrapping_add(1)),
            UnfocusedTextProbe::NoControl
        );
        assert_eq!(
            probe_unfocused_text_target(two.hwnd, 0),
            UnfocusedTextProbe::NoControl
        );
        assert_eq!(
            probe_unfocused_text_target(0, std::process::id()),
            UnfocusedTextProbe::Unknown
        );
    }

    #[test]
    fn probe_recognizes_a_standalone_edit_frame() {
        let host = Frame::show(|_| Vec::new());
        let create_top_edit = |style: u32| {
            host.on_ui_thread(move || unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE,
                    w!("EDIT"),
                    w!(""),
                    WINDOW_STYLE(WS_OVERLAPPEDWINDOW.0 | style),
                    0,
                    0,
                    200,
                    80,
                    None,
                    None,
                    Some(GetModuleHandleW(None).expect("module handle").into()),
                    None,
                )
                .expect("create top-level edit");
                SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                )
                .expect("show top-level edit");
                hwnd.0 as u64
            })
        };
        let writable = create_top_edit(0);
        let read_only = create_top_edit(ES_READONLY as u32);
        let pid = std::process::id();
        assert_eq!(
            probe_unfocused_text_target(writable, pid),
            UnfocusedTextProbe::FrameIsTextControl
        );
        assert_eq!(
            probe_unfocused_text_target(read_only, pid),
            UnfocusedTextProbe::NoControl
        );
        host.on_ui_thread(move || unsafe {
            let _ = DestroyWindow(HWND(writable as *mut _));
            let _ = DestroyWindow(HWND(read_only as *mut _));
        });
    }

    #[test]
    fn probe_distinguishes_in_window_focus_from_sibling_focus() {
        let frame = Frame::show(|f| vec![child(f, w!("EDIT"), USABLE)]);
        let edit = frame.controls[0];
        let hwnd = frame.hwnd;

        frame.on_ui_thread(move || unsafe {
            let _ = SetFocus(Some(HWND(hwnd as *mut _)));
        });
        assert_eq!(frame.probe(), UnfocusedTextProbe::FocusedInWindow);

        frame.on_ui_thread(move || unsafe {
            let _ = SetFocus(Some(HWND(edit as *mut _)));
        });
        assert_eq!(frame.probe(), UnfocusedTextProbe::FocusedInWindow);

        let sibling = frame.on_ui_thread(move || unsafe {
            let other = CreateWindowExW(
                WS_EX_NOACTIVATE,
                w!("CuaUnfocusedTextFrame"),
                w!("sibling"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                100,
                None,
                None,
                Some(GetModuleHandleW(None).expect("module handle").into()),
                None,
            )
            .expect("create sibling frame");
            SetWindowPos(
                other,
                None,
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
            )
            .expect("show sibling frame");
            let _ = SetFocus(Some(other));
            other.0 as u64
        });
        assert_eq!(frame.focus().0 as u64, sibling, "the sibling took focus");
        assert_eq!(frame.probe(), UnfocusedTextProbe::FocusedElsewhereOnThread);
        assert_eq!(frame.inferred(), None);

        frame.on_ui_thread(move || unsafe {
            let _ = DestroyWindow(HWND(sibling as *mut _));
        });
    }
}
