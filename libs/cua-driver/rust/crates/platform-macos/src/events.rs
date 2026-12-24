// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One AX subscription for the authorized native target. NSWorkspace handles
//! process changes, including activation of an unrelated application. No
//! window contents leave the observer.

use crate::ax::{
    bindings::{self, AXUIElementRef},
    exact_target::AxWindowId,
};
use core_foundation::{
    base::{CFGetTypeID, CFRelease, CFTypeRef, TCFType},
    runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource, CFRunLoopSourceRef},
    string::{CFString, CFStringRef},
};
use cua_driver_core::desktop_state::{desktop, Event, Window};
use std::{
    collections::{HashMap, HashSet},
    ffi::c_void,
    sync::{mpsc, Mutex, OnceLock},
    time::Duration,
};

type RoundedBounds = (i32, i32, i32, i32);

/// Per-call AX messaging timeout on the `cua-ax-events` run loop, in seconds.
/// Matches the short read budgets in `ax::bindings` and `security_prompt` so a
/// stalled app cannot block event delivery for the 2-6 s default timeout.
const AX_READ_TIMEOUT_SECONDS: f32 = 0.2;

#[derive(Default)]
struct FilterState {
    bounds: HashMap<u32, RoundedBounds>,
    known_windows: HashSet<u32>,
    ignored_popups: HashSet<u32>,
}

impl FilterState {
    fn reset(&mut self, initial: impl IntoIterator<Item = (u32, Option<RoundedBounds>)>) {
        self.bounds.clear();
        self.known_windows.clear();
        self.ignored_popups.clear();
        for (id, rect) in initial {
            if id != 0 {
                self.known_windows.insert(id);
                if let Some(rect) = rect {
                    self.bounds.insert(id, rect);
                }
            }
        }
    }

    /// Return `true` only when a window's WindowServer bounds actually changed
    /// since the last observation (filtering spurious AXMoved/AXResized fired by
    /// Chromium/Electron during DOM text reflow or focus changes).
    fn record_geometry(&mut self, id: u32, current: Option<RoundedBounds>) -> bool {
        let Some(rect) = current else {
            return true;
        };
        match self.bounds.insert(id, rect) {
            Some(prev) => prev != rect,
            None => true,
        }
    }

    /// Return `true` only when a newly reported visible window was not already
    /// open for this process (filtering lazy AXWindowCreated emitted for an
    /// existing main window or offscreen/zero-size helper windows).
    fn record_open(&mut self, id: u32, rect: Option<RoundedBounds>) -> bool {
        if id == 0 {
            return false;
        }
        let Some(rect) = rect else {
            return false;
        };
        if rect.2 < 2 || rect.3 < 2 {
            return false;
        }
        self.ignored_popups.remove(&id);
        if !self.known_windows.insert(id) {
            return false;
        }
        self.bounds.insert(id, rect);
        true
    }

    fn is_known(&self, id: u32) -> bool {
        self.known_windows.contains(&id)
    }

    /// Track a newly created passive auxiliary popup whose `Event::Open` was
    /// suppressed, so its matching `AXUIElementDestroyed` does not emit an
    /// orphan `Event::Close`.
    fn record_ignored_popup(&mut self, id: u32) {
        if id != 0 && !self.known_windows.contains(&id) {
            self.ignored_popups.insert(id);
        }
    }

    /// Promote a previously ignored popup back to normal close reporting when
    /// it later becomes the target of focus, modal, or menu activity.
    fn observe_published(&mut self, event: Event) {
        if let Event::Focus(window) | Event::Modal(window) | Event::Menu(window, _) = event {
            if window.id != 0 {
                self.ignored_popups.remove(&(window.id as u32));
            }
        }
    }

    /// Record that `id` closed. Returns `false` when `id` was an ignored
    /// passive popup (dropping its orphan `Event::Close`), and `true` otherwise.
    fn record_close(&mut self, id: u32) -> bool {
        self.known_windows.remove(&id);
        self.bounds.remove(&id);
        !self.ignored_popups.remove(&id)
    }
}

/// Restores an `AXUIElementRef` to the process/system default messaging timeout
/// (`0.0`) on drop so a short probe budget never leaks past this callback.
struct ScopedMessagingTimeout {
    element: AXUIElementRef,
}

impl ScopedMessagingTimeout {
    /// # Safety
    ///
    /// `element` must remain a valid `AXUIElementRef` until the guard drops.
    unsafe fn new(element: AXUIElementRef, timeout_seconds: f32) -> Self {
        let _ = bindings::AXUIElementSetMessagingTimeout(element, timeout_seconds);
        Self { element }
    }
}

impl Drop for ScopedMessagingTimeout {
    fn drop(&mut self) {
        unsafe {
            let _ = bindings::AXUIElementSetMessagingTimeout(self.element, 0.0);
        }
    }
}

/// Result of reading one AX string attribute in a single IPC, keeping an
/// explicitly absent attribute distinct from a read or type failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxStringAttr<T> {
    Present(T),
    Absent,
    Failed,
}

impl AxStringAttr<String> {
    fn as_deref(&self) -> AxStringAttr<&str> {
        match self {
            Self::Present(value) => AxStringAttr::Present(value.as_str()),
            Self::Absent => AxStringAttr::Absent,
            Self::Failed => AxStringAttr::Failed,
        }
    }
}

impl<T: AsRef<str>> AxStringAttr<T> {
    fn is_untitled(&self) -> bool {
        match self {
            Self::Present(title) => title.as_ref().trim().is_empty(),
            Self::Absent => true,
            Self::Failed => false,
        }
    }
}

fn is_absent_ax_error(err: bindings::AXError) -> bool {
    err == bindings::kAXErrorNoValue || err == bindings::kAXErrorAttributeUnsupported
}

/// Read a string AX attribute in one IPC, distinguishing a present string,
/// explicit absence (`kAXErrorNoValue` / `kAXErrorAttributeUnsupported`), and
/// any other error or unexpected value type.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
unsafe fn copy_string_attr_status(
    element: AXUIElementRef,
    attr_name: &str,
) -> AxStringAttr<String> {
    let attr = CFString::new(attr_name);
    let mut value: CFTypeRef = std::ptr::null();
    let err =
        bindings::AXUIElementCopyAttributeValue(element, attr.as_concrete_TypeRef(), &mut value);
    if is_absent_ax_error(err) {
        if !value.is_null() {
            CFRelease(value);
        }
        return AxStringAttr::Absent;
    }
    if err != bindings::kAXErrorSuccess || value.is_null() {
        if !value.is_null() {
            CFRelease(value);
        }
        return AxStringAttr::Failed;
    }
    if CFGetTypeID(value) != CFString::type_id() {
        CFRelease(value);
        return AxStringAttr::Failed;
    }
    AxStringAttr::Present(CFString::wrap_under_create_rule(value as _).to_string())
}

/// Read `pid`'s `AXFocusedWindow` with [`AX_READ_TIMEOUT_SECONDS`] applied to
/// both the application handle and the returned window so a stalled app cannot
/// block `cua-ax-events`.
fn focused_window_id_of_pid_bounded(pid: i32) -> Option<AxWindowId> {
    unsafe {
        let app = bindings::AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let _ = bindings::AXUIElementSetMessagingTimeout(app, AX_READ_TIMEOUT_SECONDS);
        let window = bindings::copy_element_attr(app, "AXFocusedWindow");
        CFRelease(app.cast());
        let window = window?;
        let _ = bindings::AXUIElementSetMessagingTimeout(window, AX_READ_TIMEOUT_SECONDS);
        let window_id = crate::ax::exact_target::owning_window_id(window);
        CFRelease(window.cast());
        window_id
    }
}

/// WindowServer-only metadata plus the already-read `AXModal` flag for a newly
/// created window, checked before any further AX IPCs.
#[derive(Clone, Copy)]
struct WindowCandidate<'a> {
    id: u32,
    pid: i32,
    owner_pid: i32,
    layer: i32,
    cg_title: &'a str,
    ax_modal: Option<bool>,
}

/// Accessibility and WindowServer facts for a newly created window.
#[derive(Clone, Copy)]
struct CreatedWindow<'a> {
    id: u32,
    pid: i32,
    owner_pid: i32,
    layer: i32,
    cg_title: &'a str,
    ax_modal: Option<bool>,
    ax_role: Option<&'a str>,
    ax_subrole: Option<&'a str>,
    ax_title: AxStringAttr<&'a str>,
    ax_main: Option<bool>,
    ax_focused: Option<bool>,
    close_button_absent: bool,
    focused_window: Option<AxWindowId>,
}

fn has_passive_popup_window_info(
    id: u32,
    pid: i32,
    owner_pid: i32,
    layer: i32,
    cg_title: &str,
) -> bool {
    id != 0 && owner_pid == pid && layer == 0 && cg_title.trim().is_empty()
}

fn is_other_focused_window(focused_window: Option<AxWindowId>, window_id: u32) -> bool {
    focused_window.is_some_and(|focused| focused.own != 0 && !focused.is(window_id))
}

/// True only when a newly created window is positively proven to be a
/// non-modal, untitled, chrome-less layer-0 `AXUnknown` popup owned by the
/// observed process (such as Chrome's omnibox suggestion dropdown) while
/// another window of the same process keeps `AXFocusedWindow`.
///
/// Unreadable or missing attributes fail closed (`false`) so real windows,
/// dialogs, sheets, and focus-taking bubbles still publish `Event::Open`.
fn is_passive_auxiliary_popup(window: &CreatedWindow<'_>) -> bool {
    has_passive_popup_window_info(
        window.id,
        window.pid,
        window.owner_pid,
        window.layer,
        window.cg_title,
    ) && window.ax_modal == Some(false)
        && window.ax_role == Some("AXWindow")
        && window.ax_subrole == Some("AXUnknown")
        && window.ax_title.is_untitled()
        && window.ax_main == Some(false)
        && window.ax_focused == Some(false)
        && window.close_button_absent
        && is_other_focused_window(window.focused_window, window.id)
}

trait PopupProbes {
    fn ax_role(&mut self) -> Option<String>;
    fn ax_subrole(&mut self) -> Option<String>;
    fn ax_title(&mut self) -> AxStringAttr<String>;
    fn ax_main(&mut self) -> Option<bool>;
    fn ax_focused(&mut self) -> Option<bool>;
    fn close_button_absent(&mut self) -> bool;
    fn focused_window(&mut self) -> Option<AxWindowId>;
}

/// Evaluate passive-popup classification with strict short-circuiting so each
/// AX IPC runs only when every earlier check succeeded.
fn classify_passive_auxiliary_popup(
    candidate: WindowCandidate<'_>,
    probes: &mut impl PopupProbes,
) -> bool {
    if !has_passive_popup_window_info(
        candidate.id,
        candidate.pid,
        candidate.owner_pid,
        candidate.layer,
        candidate.cg_title,
    ) || candidate.ax_modal != Some(false)
    {
        return false;
    }
    let ax_role = probes.ax_role();
    if ax_role.as_deref() != Some("AXWindow") {
        return false;
    }
    let ax_subrole = probes.ax_subrole();
    if ax_subrole.as_deref() != Some("AXUnknown") {
        return false;
    }
    let ax_title = probes.ax_title();
    if !ax_title.is_untitled() {
        return false;
    }
    let ax_main = probes.ax_main();
    if ax_main != Some(false) {
        return false;
    }
    let ax_focused = probes.ax_focused();
    if ax_focused != Some(false) {
        return false;
    }
    let close_button_absent = probes.close_button_absent();
    if !close_button_absent {
        return false;
    }
    let focused_window = probes.focused_window();
    is_passive_auxiliary_popup(&CreatedWindow {
        id: candidate.id,
        pid: candidate.pid,
        owner_pid: candidate.owner_pid,
        layer: candidate.layer,
        cg_title: candidate.cg_title,
        ax_modal: candidate.ax_modal,
        ax_role: ax_role.as_deref(),
        ax_subrole: ax_subrole.as_deref(),
        ax_title: ax_title.as_deref(),
        ax_main,
        ax_focused,
        close_button_absent,
        focused_window,
    })
}

struct LivePopupProbes {
    element: AXUIElementRef,
    pid: i32,
}

impl PopupProbes for LivePopupProbes {
    fn ax_role(&mut self) -> Option<String> {
        unsafe { bindings::copy_string_attr(self.element, "AXRole") }
    }

    fn ax_subrole(&mut self) -> Option<String> {
        unsafe { bindings::copy_string_attr(self.element, "AXSubrole") }
    }

    fn ax_title(&mut self) -> AxStringAttr<String> {
        unsafe { copy_string_attr_status(self.element, "AXTitle") }
    }

    fn ax_main(&mut self) -> Option<bool> {
        unsafe { bindings::copy_bool_attr(self.element, "AXMain") }
    }

    fn ax_focused(&mut self) -> Option<bool> {
        unsafe { bindings::copy_bool_attr(self.element, "AXFocused") }
    }

    fn close_button_absent(&mut self) -> bool {
        unsafe { bindings::attr_is_absent(self.element, "AXCloseButton") }
    }

    fn focused_window(&mut self) -> Option<AxWindowId> {
        focused_window_id_of_pid_bounded(self.pid)
    }
}

/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the
/// call, with the caller's short messaging timeout already applied.
unsafe fn is_passive_auxiliary_popup_element(
    element: AXUIElementRef,
    pid: i32,
    info: &crate::windows::WindowDescription,
    ax_modal: Option<bool>,
) -> bool {
    let candidate = WindowCandidate {
        id: info.window_id,
        pid,
        owner_pid: info.pid,
        layer: info.layer,
        cg_title: &info.title,
        ax_modal,
    };
    let mut probes = LivePopupProbes { element, pid };
    classify_passive_auxiliary_popup(candidate, &mut probes)
}

fn filter_state() -> &'static Mutex<FilterState> {
    static STATE: OnceLock<Mutex<FilterState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(FilterState::default()))
}

/// Recheck the same facts for window lists as for AXWindowCreated. A popup
/// can predate the event subscription or gain focus while it is open, so
/// neither a cached id nor an empty WindowServer title is sufficient.
pub(crate) fn passive_popup_ids(windows: &[crate::windows::WindowInfo]) -> HashSet<u32> {
    let mut candidates = HashMap::<i32, HashMap<u32, &crate::windows::WindowInfo>>::new();
    for w in windows {
        if w.is_on_screen
            && has_passive_popup_window_info(w.window_id, w.pid, w.pid, w.layer, &w.title)
            && windows.iter().any(|other| {
                other.is_on_screen && other.pid == w.pid && other.window_id != w.window_id
            })
        {
            candidates.entry(w.pid).or_default().insert(w.window_id, w);
        }
    }
    let mut ids = HashSet::new();
    for (pid, candidates) in candidates {
        // SAFETY: the application and each returned AX window are retained
        // for the duration of their reads and released exactly once below.
        unsafe {
            if !bindings::AXIsProcessTrusted() {
                break;
            }
            let app = bindings::AXUIElementCreateApplication(pid);
            if app.is_null() {
                continue;
            }
            let _ = bindings::AXUIElementSetMessagingTimeout(app, AX_READ_TIMEOUT_SECONDS);
            // Some apps expose a window only through AXChildren. Reuse the
            // exact-target lookup, without probing for off-Space windows.
            let (elements, _) = bindings::copy_ax_window_union(app, pid, None);
            CFRelease(app.cast());
            for element in elements {
                let _ = bindings::AXUIElementSetMessagingTimeout(element, AX_READ_TIMEOUT_SECONDS);
                if let Some(w) =
                    bindings::ax_get_window_id(element).and_then(|id| candidates.get(&id))
                {
                    let candidate = WindowCandidate {
                        id: w.window_id,
                        pid,
                        owner_pid: w.pid,
                        layer: w.layer,
                        cg_title: &w.title,
                        ax_modal: bindings::copy_bool_attr(element, "AXModal"),
                    };
                    if classify_passive_auxiliary_popup(
                        candidate,
                        &mut LivePopupProbes { element, pid },
                    ) {
                        ids.insert(w.window_id);
                    }
                }
                CFRelease(element.cast());
            }
        }
    }
    ids
}

fn rounded_bounds(info: &crate::windows::WindowDescription) -> Option<RoundedBounds> {
    if !info.is_on_screen {
        return None;
    }
    Some((
        info.bounds.x.round() as i32,
        info.bounds.y.round() as i32,
        info.bounds.width.round() as i32,
        info.bounds.height.round() as i32,
    ))
}

fn rounded_window_bounds(id: u32) -> Option<RoundedBounds> {
    let info = crate::windows::describe_window(id)?;
    rounded_bounds(&info)
}

type Callback = unsafe extern "C" fn(CFTypeRef, AXUIElementRef, CFStringRef, *mut c_void);
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXObserverCreate(pid: i32, callback: Callback, observer: *mut CFTypeRef) -> i32;
    fn AXObserverAddNotification(
        observer: CFTypeRef,
        app: AXUIElementRef,
        name: CFStringRef,
        context: *mut c_void,
    ) -> i32;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFRunLoopSourceRef;
}

unsafe extern "C" fn changed(
    _: CFTypeRef,
    element: AXUIElementRef,
    name: CFStringRef,
    data: *mut c_void,
) {
    // The refcon is the pid value, never a pointer to a request.
    let pid = data as usize as u32;
    let name = unsafe { CFString::wrap_under_get_rule(name) }.to_string();
    let id = unsafe { bindings::ax_get_window_id(element) }
        .unwrap_or_default()
        .into();
    let window = Window { pid, id };
    let is_window =
        || unsafe { bindings::copy_string_attr(element, "AXRole") }.as_deref() == Some("AXWindow");
    let event = match name.as_str() {
        // A background application can change its key window without
        // acquiring global input. AX sometimes supplies the application
        // object, so resolve its focused window in that case.
        "AXFocusedWindowChanged"
            if crate::input::skylight::front_process_pid() == Some(pid as i32) =>
        {
            let id = if id == 0 {
                bindings::focused_window_id_of_pid(pid as i32).map_or(0, |w| w.own.into())
            } else {
                id
            };
            Event::Focus(Window { pid, id })
        }
        "AXFocusedWindowChanged" | "AXApplicationActivated" | "AXApplicationDeactivated" => {
            Event::Configure(Window { pid, id: 0 })
        }
        // `_AXUIElementGetWindow` maps child controls (e.g. DOM text nodes
        // reflowing while typing in Electron) to their enclosing window id,
        // and Chromium can emit spurious AXMoved/AXResized notifications on
        // the window itself without changing its WindowServer bounds.
        "AXMoved" | "AXResized" if id != 0 && is_window() => {
            let rect = rounded_window_bounds(id as u32);
            let moved = filter_state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_geometry(id as u32, rect);
            if !moved {
                return;
            }
            Event::Configure(window)
        }
        // Ignore offscreen/zero-size helper windows, lazy AXWindowCreated
        // notifications emitted for windows that were already open, and
        // non-focus-taking auxiliary popups (such as Chrome's omnibox
        // suggestion dropdown) while another window of the same app stays
        // focused. Read AXModal once under a short messaging timeout so modal
        // windows still publish Event::Modal and unreadable AXModal fails
        // closed into Event::Open.
        "AXWindowCreated" => {
            let _timeout = unsafe { ScopedMessagingTimeout::new(element, AX_READ_TIMEOUT_SECONDS) };
            let ax_modal = unsafe { bindings::copy_bool_attr(element, "AXModal") };
            if ax_modal == Some(true) {
                Event::Modal(window)
            } else {
                let window_id = id as u32;
                let Some(info) = (window_id != 0)
                    .then(|| crate::windows::describe_window(window_id))
                    .flatten()
                else {
                    return;
                };
                let Some(rect) = rounded_bounds(&info) else {
                    return;
                };
                if rect.2 < 2 || rect.3 < 2 {
                    return;
                }
                if filter_state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_known(window_id)
                {
                    return;
                }
                if has_passive_popup_window_info(
                    info.window_id,
                    pid as i32,
                    info.pid,
                    info.layer,
                    &info.title,
                ) && ax_modal == Some(false)
                    && unsafe {
                        is_passive_auxiliary_popup_element(element, pid as i32, &info, ax_modal)
                    }
                {
                    filter_state()
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .record_ignored_popup(window_id);
                    return;
                }
                let opened = filter_state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_open(window_id, Some(rect));
                if !opened {
                    return;
                }
                Event::Open(window)
            }
        }
        // Destroyed child elements also carry the parent window's id; ignore
        // them while the window itself still exists in WindowServer.
        "AXUIElementDestroyed" => {
            if unsafe { bindings::copy_string_attr(element, "AXRole") }
                .as_deref()
                .is_some_and(|role| role != "AXWindow")
                || (id != 0 && crate::windows::describe_window(id as u32).is_some())
            {
                return;
            }
            if id != 0
                && !filter_state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_close(id as u32)
            {
                return;
            }
            Event::Close(window)
        }
        "AXMenuOpened" => Event::Menu(window, true),
        "AXMenuClosed" => Event::Menu(window, false),
        // Attached sheets (such as NSAlert) can raise their parent window
        // without emitting AXWindowCreated. Publish a stacking/inventory wake
        // so watchers re-read native state promptly without emitting an
        // unpaired Modal/Open (AXUIElementDestroyed drops non-AXWindow roles)
        // or revoking an active focus loan.
        "AXSheetCreated" => Event::WindowList,
        _ => return,
    };
    if matches!(
        event,
        Event::Focus(w) | Event::Modal(w) | Event::Menu(w, _) if w.id != 0
    ) {
        filter_state()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe_published(event);
    }
    desktop().publish(event);
}

pub(crate) fn watch(target: Window) {
    static ACTIVE: Mutex<Option<(u32, CFRunLoop)>> = Mutex::new(None);
    crate::focus_steal::FocusStealPreventer::shared();
    let pid = target.pid;
    if pid == 0 || pid > i32::MAX as u32 || !unsafe { bindings::AXIsProcessTrusted() } {
        return;
    }
    let mut current = ACTIVE.lock().unwrap_or_else(|p| p.into_inner());
    if current.as_ref().is_some_and(|(active, _)| *active == pid) {
        if target.id != 0 {
            let rect = rounded_window_bounds(target.id as u32);
            let mut filter = filter_state().lock().unwrap_or_else(|p| p.into_inner());
            filter.ignored_popups.remove(&(target.id as u32));
            filter.known_windows.insert(target.id as u32);
            if let Some(rect) = rect {
                filter.bounds.entry(target.id as u32).or_insert(rect);
            }
        }
        return;
    }
    if let Some((_, previous)) = current.take() {
        previous.stop();
    }
    {
        let mut initial: Vec<(u32, Option<RoundedBounds>)> = crate::windows::visible_windows()
            .into_iter()
            .filter(|w| w.pid == pid as i32)
            .map(|w| {
                (
                    w.window_id,
                    Some((
                        w.bounds.x.round() as i32,
                        w.bounds.y.round() as i32,
                        w.bounds.width.round() as i32,
                        w.bounds.height.round() as i32,
                    )),
                )
            })
            .collect();
        if target.id != 0 && !initial.iter().any(|(id, _)| *id == target.id as u32) {
            initial.push((target.id as u32, rounded_window_bounds(target.id as u32)));
        }
        filter_state()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset(initial);
    }
    let (ready, started) = mpsc::sync_channel(0);
    let _ = std::thread::Builder::new()
        .name("cua-ax-events".into())
        .spawn(move || {
            // All AX references and the run-loop source stay on their owner
            // thread. Removing the source precedes releasing the observer.
            unsafe {
                let mut observer = std::ptr::null();
                if AXObserverCreate(pid as i32, changed, &mut observer) != 0 {
                    return;
                }
                let app = bindings::AXUIElementCreateApplication(pid as i32);
                if !app.is_null() {
                    let mut subscribed = true;
                    for name in [
                        "AXFocusedWindowChanged",
                        "AXApplicationActivated",
                        "AXApplicationDeactivated",
                        "AXMoved",
                        "AXResized",
                        "AXWindowCreated",
                        "AXSheetCreated",
                        "AXUIElementDestroyed",
                        "AXMenuOpened",
                        "AXMenuClosed",
                    ] {
                        let status = AXObserverAddNotification(
                            observer,
                            app,
                            CFString::new(name).as_concrete_TypeRef(),
                            pid as usize as *mut c_void,
                        );
                        if matches!(
                            name,
                            "AXWindowCreated" | "AXUIElementDestroyed" | "AXFocusedWindowChanged"
                        ) {
                            subscribed &= status == 0;
                        }
                    }
                    let source =
                        CFRunLoopSource::wrap_under_get_rule(AXObserverGetRunLoopSource(observer));
                    let run_loop = CFRunLoop::get_current();
                    run_loop.add_source(&source, kCFRunLoopDefaultMode);
                    if ready.send((run_loop.clone(), subscribed)).is_ok() {
                        CFRunLoop::run_current();
                    }
                    run_loop.remove_source(&source, kCFRunLoopDefaultMode);
                    CFRelease(app.cast());
                }
                CFRelease(observer);
            }
        });
    let source = started.recv_timeout(Duration::from_millis(250)).ok();
    let subscribed = source.as_ref().is_some_and(|(_, ready)| *ready);
    *current = source.map(|(rl, _)| (pid, rl));
    if subscribed != desktop().snapshot().connected {
        desktop().publish(if subscribed {
            Event::Connected
        } else {
            Event::Disconnected
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_passive_auxiliary_popup, is_absent_ax_error, is_passive_auxiliary_popup,
        AxStringAttr, CreatedWindow, FilterState, PopupProbes, WindowCandidate,
    };
    use crate::ax::{bindings, exact_target::AxWindowId};
    use cua_driver_core::desktop_state::{Event, Window};

    fn omnibox_popup() -> CreatedWindow<'static> {
        CreatedWindow {
            id: 50187,
            pid: 4242,
            owner_pid: 4242,
            layer: 0,
            cg_title: "",
            ax_modal: Some(false),
            ax_role: Some("AXWindow"),
            ax_subrole: Some("AXUnknown"),
            ax_title: AxStringAttr::Present(""),
            ax_main: Some(false),
            ax_focused: Some(false),
            close_button_absent: true,
            focused_window: Some(AxWindowId::window(50172)),
        }
    }

    struct RecordingProbes<'a> {
        window: CreatedWindow<'a>,
        log: Vec<&'static str>,
    }

    impl<'a> RecordingProbes<'a> {
        fn new(window: CreatedWindow<'a>) -> Self {
            Self {
                window,
                log: Vec::new(),
            }
        }
    }

    impl PopupProbes for RecordingProbes<'_> {
        fn ax_role(&mut self) -> Option<String> {
            self.log.push("AXRole");
            self.window.ax_role.map(str::to_owned)
        }

        fn ax_subrole(&mut self) -> Option<String> {
            self.log.push("AXSubrole");
            self.window.ax_subrole.map(str::to_owned)
        }

        fn ax_title(&mut self) -> AxStringAttr<String> {
            self.log.push("AXTitle");
            match self.window.ax_title {
                AxStringAttr::Present(title) => AxStringAttr::Present(title.to_owned()),
                AxStringAttr::Absent => AxStringAttr::Absent,
                AxStringAttr::Failed => AxStringAttr::Failed,
            }
        }

        fn ax_main(&mut self) -> Option<bool> {
            self.log.push("AXMain");
            self.window.ax_main
        }

        fn ax_focused(&mut self) -> Option<bool> {
            self.log.push("AXFocused");
            self.window.ax_focused
        }

        fn close_button_absent(&mut self) -> bool {
            self.log.push("AXCloseButton");
            self.window.close_button_absent
        }

        fn focused_window(&mut self) -> Option<AxWindowId> {
            self.log.push("AXFocusedWindow");
            self.window.focused_window
        }
    }

    fn candidate_of<'a>(window: &CreatedWindow<'a>) -> WindowCandidate<'a> {
        WindowCandidate {
            id: window.id,
            pid: window.pid,
            owner_pid: window.owner_pid,
            layer: window.layer,
            cg_title: window.cg_title,
            ax_modal: window.ax_modal,
        }
    }

    #[test]
    fn filter_state_suppresses_non_geometric_moves_and_duplicate_opens() {
        let mut filter = FilterState::default();
        filter.reset([(100, Some((84, 31, 940, 680)))]);

        // Unchanged WindowServer bounds do not publish a Configure invalidation.
        assert!(!filter.record_geometry(100, Some((84, 31, 940, 680))));
        // Actual move or resize publishes Configure and updates cached bounds.
        assert!(filter.record_geometry(100, Some((120, 31, 940, 680))));
        assert!(!filter.record_geometry(100, Some((120, 31, 940, 680))));

        // Lazy AXWindowCreated for an already-known window or offscreen/tiny
        // helper window does not publish Open.
        assert!(!filter.record_open(100, Some((120, 31, 940, 680))));
        assert!(!filter.record_open(0, Some((0, 0, 400, 300))));
        assert!(!filter.record_open(201, None));
        assert!(!filter.record_open(202, Some((0, 0, 1, 1))));

        // A genuinely new visible window publishes Open once, then suppresses duplicates.
        assert!(filter.record_open(203, Some((200, 200, 400, 300))));
        assert!(!filter.record_open(203, Some((200, 200, 400, 300))));

        // Closing removes it so a later window reusing that id publishes Open again.
        assert!(filter.record_close(203));
        assert!(filter.record_open(203, Some((200, 200, 400, 300))));
    }

    #[test]
    fn filter_state_drops_orphan_close_for_ignored_popups_and_promotes_on_activity() {
        let mut filter = FilterState::default();

        // Suppressed popup drops its matching orphan Close exactly once.
        filter.record_ignored_popup(501);
        assert!(!filter.record_close(501));
        assert!(filter.record_close(501));

        // Window id 0 and already-known windows are never placed in ignored_popups.
        filter.record_ignored_popup(0);
        assert!(filter.record_close(0));
        assert!(filter.record_open(502, Some((10, 10, 300, 200))));
        filter.record_ignored_popup(502);
        assert!(filter.record_close(502));

        // Rejected opens do not clear ignored state; an accepted open does.
        filter.record_ignored_popup(503);
        assert!(!filter.record_open(503, None));
        assert!(!filter.record_open(503, Some((0, 0, 1, 1))));
        assert!(filter.record_open(503, Some((10, 10, 300, 200))));
        assert!(filter.record_close(503));

        // Non-promoting events leave ignored_popups intact.
        filter.record_ignored_popup(504);
        filter.observe_published(Event::Configure(Window { pid: 1, id: 504 }));
        filter.observe_published(Event::Focus(Window { pid: 1, id: 0 }));
        filter.observe_published(Event::Focus(Window { pid: 1, id: 999 }));
        assert!(!filter.record_close(504));

        // Focus, modal, and menu events for that id clear ignored_popups so
        // a later Close is published normally.
        for (id, event) in [
            (505_u32, Event::Focus(Window { pid: 1, id: 505 })),
            (506_u32, Event::Modal(Window { pid: 1, id: 506 })),
            (507_u32, Event::Menu(Window { pid: 1, id: 507 }, true)),
            (508_u32, Event::Menu(Window { pid: 1, id: 508 }, false)),
        ] {
            filter.record_ignored_popup(id);
            filter.observe_published(event);
            assert!(filter.record_close(id), "id {id} must publish Close");
        }

        // Switching the watched process clears ignored_popups.
        filter.record_ignored_popup(509);
        filter.reset([]);
        assert!(filter.record_close(509));
    }

    #[test]
    fn passive_auxiliary_popup_matches_chrome_omnibox_dropdown() {
        let popup = omnibox_popup();
        assert!(is_passive_auxiliary_popup(&popup));

        // Whitespace-only titles are untitled.
        assert!(is_passive_auxiliary_popup(&CreatedWindow {
            cg_title: "  \t\n ",
            ax_title: AxStringAttr::Present(" \t "),
            ..popup
        }));

        // An explicitly absent AXTitle (kAXErrorNoValue / Unsupported) is also untitled.
        assert!(is_passive_auxiliary_popup(&CreatedWindow {
            ax_title: AxStringAttr::Absent,
            ..popup
        }));

        // Still passive when another sheet attached to the main window holds focus.
        assert!(is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: Some(AxWindowId::sheet(60000, 50172)),
            ..popup
        }));
    }

    #[test]
    fn passive_auxiliary_popup_never_hides_real_windows_bubbles_or_focus_steals() {
        let popup = omnibox_popup();

        // Standard windows, dialogs, sheets, and floating panels are never skipped.
        for subrole in [
            "AXStandardWindow",
            "AXDialog",
            "AXSystemDialog",
            "AXSheet",
            "AXFloatingWindow",
        ] {
            assert!(
                !is_passive_auxiliary_popup(&CreatedWindow {
                    ax_subrole: Some(subrole),
                    ..popup
                }),
                "subrole {subrole} must still publish Event::Open"
            );
        }

        // Non-window roles (such as an AXSheet) are never skipped.
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_role: Some("AXSheet"),
            ..popup
        }));

        // Modal windows and unreadable AXModal are never skipped.
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_modal: Some(true),
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_modal: None,
            ..popup
        }));

        // Windows owned by a different process fail closed.
        for owner_pid in [0, popup.pid + 1] {
            assert!(!is_passive_auxiliary_popup(&CreatedWindow {
                owner_pid,
                ..popup
            }));
        }

        // Chrome's bookmark bubble (AXUnknown) has a title and takes focus; either
        // fact alone (including whitespace-padded titles) must keep Event::Open.
        for title in ["Bookmark added", "  Bookmark added  "] {
            assert!(!is_passive_auxiliary_popup(&CreatedWindow {
                cg_title: title,
                ..popup
            }));
            assert!(!is_passive_auxiliary_popup(&CreatedWindow {
                ax_title: AxStringAttr::Present(title),
                ..popup
            }));
        }
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: Some(AxWindowId::window(popup.id)),
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: Some(AxWindowId::sheet(60001, popup.id)),
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: Some(AxWindowId::window(0)),
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: Some(AxWindowId::sheet(0, 50172)),
            ..popup
        }));

        // Below-normal and above-normal layers (e.g. desktop windows, modal
        // panels at layer 8, menus at layer 101) and windows with window chrome
        // or main/focused status must publish Open.
        for layer in [i32::MIN, -20, -1, 3, 8, 101] {
            assert!(!is_passive_auxiliary_popup(&CreatedWindow {
                layer,
                ..popup
            }));
        }
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            close_button_absent: false,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_main: Some(true),
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_focused: Some(true),
            ..popup
        }));
    }

    #[test]
    fn passive_auxiliary_popup_fails_closed_when_ax_reads_fail() {
        let popup = omnibox_popup();
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            id: 0,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_modal: None,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_role: None,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_subrole: None,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_title: AxStringAttr::Failed,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_main: None,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            ax_focused: None,
            ..popup
        }));
        assert!(!is_passive_auxiliary_popup(&CreatedWindow {
            focused_window: None,
            ..popup
        }));
    }

    #[test]
    fn only_no_value_and_unsupported_count_as_absent_ax_title() {
        assert!(is_absent_ax_error(bindings::kAXErrorNoValue));
        assert!(is_absent_ax_error(bindings::kAXErrorAttributeUnsupported));
        for err in [
            bindings::kAXErrorSuccess,
            bindings::kAXErrorFailure,
            bindings::kAXErrorCannotComplete,
            bindings::kAXErrorInvalidUIElement,
            bindings::kAXErrorAPIDisabled,
        ] {
            assert!(!is_absent_ax_error(err), "err {err}");
        }
    }

    #[test]
    fn classifier_short_circuits_immediately_and_queries_each_attribute_once() {
        let popup = omnibox_popup();

        let cases: &[(&str, CreatedWindow<'static>, bool, &[&str])] = &[
            ("zero id", CreatedWindow { id: 0, ..popup }, false, &[]),
            (
                "foreign pid",
                CreatedWindow {
                    owner_pid: popup.pid + 1,
                    ..popup
                },
                false,
                &[],
            ),
            (
                "negative layer",
                CreatedWindow { layer: -1, ..popup },
                false,
                &[],
            ),
            (
                "positive layer",
                CreatedWindow { layer: 8, ..popup },
                false,
                &[],
            ),
            (
                "cg title present",
                CreatedWindow {
                    cg_title: "Inbox",
                    ..popup
                },
                false,
                &[],
            ),
            (
                "ax_modal true",
                CreatedWindow {
                    ax_modal: Some(true),
                    ..popup
                },
                false,
                &[],
            ),
            (
                "ax_modal failed",
                CreatedWindow {
                    ax_modal: None,
                    ..popup
                },
                false,
                &[],
            ),
            (
                "role mismatch",
                CreatedWindow {
                    ax_role: Some("AXSheet"),
                    ..popup
                },
                false,
                &["AXRole"],
            ),
            (
                "role failed",
                CreatedWindow {
                    ax_role: None,
                    ..popup
                },
                false,
                &["AXRole"],
            ),
            (
                "subrole mismatch",
                CreatedWindow {
                    ax_subrole: Some("AXStandardWindow"),
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole"],
            ),
            (
                "subrole failed",
                CreatedWindow {
                    ax_subrole: None,
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole"],
            ),
            (
                "title non-empty",
                CreatedWindow {
                    ax_title: AxStringAttr::Present("Bookmark"),
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle"],
            ),
            (
                "title failed",
                CreatedWindow {
                    ax_title: AxStringAttr::Failed,
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle"],
            ),
            (
                "main true",
                CreatedWindow {
                    ax_main: Some(true),
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle", "AXMain"],
            ),
            (
                "main failed",
                CreatedWindow {
                    ax_main: None,
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle", "AXMain"],
            ),
            (
                "focused true",
                CreatedWindow {
                    ax_focused: Some(true),
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle", "AXMain", "AXFocused"],
            ),
            (
                "focused failed",
                CreatedWindow {
                    ax_focused: None,
                    ..popup
                },
                false,
                &["AXRole", "AXSubrole", "AXTitle", "AXMain", "AXFocused"],
            ),
            (
                "close button present",
                CreatedWindow {
                    close_button_absent: false,
                    ..popup
                },
                false,
                &[
                    "AXRole",
                    "AXSubrole",
                    "AXTitle",
                    "AXMain",
                    "AXFocused",
                    "AXCloseButton",
                ],
            ),
            (
                "focused window zero",
                CreatedWindow {
                    focused_window: Some(AxWindowId::window(0)),
                    ..popup
                },
                false,
                &[
                    "AXRole",
                    "AXSubrole",
                    "AXTitle",
                    "AXMain",
                    "AXFocused",
                    "AXCloseButton",
                    "AXFocusedWindow",
                ],
            ),
            (
                "focused window unreadable",
                CreatedWindow {
                    focused_window: None,
                    ..popup
                },
                false,
                &[
                    "AXRole",
                    "AXSubrole",
                    "AXTitle",
                    "AXMain",
                    "AXFocused",
                    "AXCloseButton",
                    "AXFocusedWindow",
                ],
            ),
            (
                "absent title queried once and matches",
                CreatedWindow {
                    ax_title: AxStringAttr::Absent,
                    ..popup
                },
                true,
                &[
                    "AXRole",
                    "AXSubrole",
                    "AXTitle",
                    "AXMain",
                    "AXFocused",
                    "AXCloseButton",
                    "AXFocusedWindow",
                ],
            ),
        ];

        for (label, window, expected, expected_log) in cases {
            let mut probes = RecordingProbes::new(*window);
            let actual = classify_passive_auxiliary_popup(candidate_of(window), &mut probes);
            assert_eq!(actual, *expected, "{label}");
            assert_eq!(probes.log.as_slice(), *expected_log, "{label}");
        }
    }
}
