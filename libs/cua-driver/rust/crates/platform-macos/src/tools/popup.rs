// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Choosing an option of an `AXPopUpButton`, and refusing the presses that
//! would open its menu over the user's window.
//!
//! AppKit and Chromium popups publish their items only while the menu is open.
//! In the foreground, or when no other app covers the window, the menu is
//! opened, the item pressed and the menu closed. In the background opening it
//! would raise the window, so the item is chosen in the closed popup by typing
//! its title.

use std::cell::OnceCell;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use cua_driver_core::desktop_state::{check_abort, desktop, outside_stop, Dispatch};
use cua_driver_core::pacing::poll_until;
use cua_driver_core::protocol::ToolResult;

use crate::ax::bindings::{
    copy_bool_attr, copy_children, copy_children_checked, copy_string_attr, kAXErrorSuccess,
    perform_action, AXUIElementRef, Ax,
};
use crate::key_focus_guard::menu_would_raise;
use crate::windows::{menu_window_ids, new_menu_windows};

/// How long to wait for a popup's menu to publish its items after AXPress.
const POPUP_OPEN_TIMEOUT: Duration = Duration::from_millis(2500);
/// Consecutive unchanged polls that mean the menu has finished filling in.
const POPUP_STABLE_POLLS: u32 = 3;
/// How long a dismissed menu may take to close before Escape is sent.
const POPUP_CLOSE_TIMEOUT: Duration = Duration::from_millis(300);
/// How long to wait for a popup's menu to finish closing after an option
/// accepts `AXPress`. AppKit returns from both the opening `AXPress` and the
/// menu item's `AXPress` before the selection highlight and fade-out animation
/// finish, and only dispatches `NSPopUpButton`'s target-action once the menu
/// closes.
const POPUP_SELECT_CLOSE_TIMEOUT: Duration = Duration::from_millis(1500);
const POPUP_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// AX messaging timeout while opening the menu. The target app enters its
/// menu-tracking loop inside the AXPress, so the call would otherwise block
/// for the full default timeout (~1.5 s) with the menu already open.
const POPUP_PRESS_TIMEOUT_SECONDS: f32 = 0.5;
/// AX messaging timeout of each read in `popup_has_menu_children`.
const POPUP_CHILD_READ_TIMEOUT_SECONDS: f32 = 0.25;
/// Time budget for all reads in `popup_has_menu_children`.
const POPUP_CHILD_PROBE_BUDGET: Duration = Duration::from_secs(1);
/// A page-drawn dropdown trigger has only a few label and icon children.
const MAX_POPUP_CHILDREN: usize = 128;

/// The option a popup now shows, or was sent.
pub(super) struct PopupChoice {
    pub(super) detail: String,
    /// The popup was read back showing the option.
    pub(super) verified: bool,
    /// The option was typed into the closed popup.
    pub(super) type_select: bool,
}

impl PopupChoice {
    fn sent(detail: String) -> Self {
        Self {
            detail,
            verified: false,
            type_select: false,
        }
    }
}

/// One selectable entry of a popup, with the title and value it reports.
struct PopupOption {
    element: Ax,
    title: String,
    value: String,
}

impl PopupOption {
    fn label(&self) -> &str {
        if self.title.is_empty() {
            &self.value
        } else {
            &self.title
        }
    }
}

/// The popup's options as AX exposes them: its direct children, or, when a
/// child is an `AXMenu` (AppKit `NSPopUpButton`, Chromium `<select>`), that
/// menu's `AXMenuItem` children. Menus without items yield nothing, so an
/// unopened popup reads as empty instead of as one untitled option.
fn popup_options(popup: AXUIElementRef) -> Vec<PopupOption> {
    let read =
        |element: &Ax, name| unsafe { copy_string_attr(**element, name) }.unwrap_or_default();
    unsafe { super::menu_equivalent::semantic_items(popup) }
        .into_iter()
        .map(|element| PopupOption {
            title: read(&element, "AXTitle"),
            value: read(&element, "AXValue"),
            element,
        })
        .filter(|option| !(option.title.is_empty() && option.value.is_empty()))
        .collect()
}

/// Index of the option whose title or value equals `value`, ignoring case and
/// surrounding whitespace.
fn matching_option(options: &[(String, String)], value: &str) -> Option<usize> {
    options.iter().position(|(title, option_value)| {
        shows_item(title, value) || shows_item(option_value, value)
    })
}

fn option_pairs(options: &[PopupOption]) -> Vec<(String, String)> {
    options
        .iter()
        .map(|option| (option.title.clone(), option.value.clone()))
        .collect()
}

fn describe_available(options: &[PopupOption]) -> String {
    options
        .iter()
        .map(|option| format!("\"{}\"", option.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The popup's `AXMenu` children.
fn popup_menus(popup: AXUIElementRef) -> impl Iterator<Item = Ax> {
    unsafe { copy_children(popup) }
        .into_iter()
        .filter(|child| unsafe { copy_string_attr(**child, "AXRole") }.as_deref() == Some("AXMenu"))
}

/// Whether the popup's menu is open right now: an `AXMenu` child that already
/// lists items. A closed AppKit popup has an empty `AXMenu` (or none), and a
/// closed Chromium popup lists only its selected item directly.
pub(super) fn popup_menu_is_open(popup: AXUIElementRef) -> bool {
    popup_menus(popup).any(|menu| unsafe { !copy_children(*menu).is_empty() })
}

/// Close a menu this call opened, without choosing anything. `AXCancel` is
/// enough for AppKit; Chromium's menu ignores it, so fall back to Escape sent
/// to the app (the open menu is what receives it).
fn dismiss_popup_menu(popup: AXUIElementRef, pid: i32) {
    for menu in popup_menus(popup) {
        let _ = unsafe { perform_action(*menu, "AXCancel") };
    }
    let closed = poll_until(POPUP_CLOSE_TIMEOUT, POPUP_POLL_INTERVAL, || {
        (!popup_menu_is_open(popup)).then_some(())
    });
    if closed.is_none() {
        let _ = crate::input::keyboard::press_key(pid, "escape", &[]);
        std::thread::sleep(POPUP_CLOSE_TIMEOUT);
    }
}

/// Wait for a popup's menu to finish closing: no menu window beyond `before`
/// is on screen, then no open `AXMenu` child. The AX read comes last because it
/// makes a round trip through the app's main thread after the menu window left.
/// Never cancels the menu, which could cancel an in-flight selection.
fn popup_menu_closed(popup: AXUIElementRef, pid: i32, before: &[u32], deadline: Instant) -> bool {
    desktop()
        .poll(deadline, POPUP_POLL_INTERVAL, || {
            (new_menu_windows(pid, before) == Some(0) && !popup_menu_is_open(popup)).then_some(())
        })
        .is_some()
}

/// Whether a popup button carries its options as AX children. A `<select>`
/// does, open or closed. A page-drawn dropdown (`<button aria-haspopup>`) is
/// also an `AXPopUpButton` in Chromium but has none: its list is ordinary page
/// content, so opening it raises nothing. Unreadable or oversized child lists,
/// unreadable or empty child roles, and exhausted probe budgets all count as
/// menu children so a `<select>` is never missed.
// shortcut: a <select> with no <option> looks page-drawn here; add a DOM check if that ever matters.
fn popup_has_menu_children(popup: AXUIElementRef) -> bool {
    let deadline = Instant::now() + POPUP_CHILD_PROBE_BUDGET;
    let Some(popup) = (unsafe { Ax::retain(popup) }) else {
        return true;
    };
    popup.set_timeout(POPUP_CHILD_READ_TIMEOUT_SECONDS);
    let children = unsafe { copy_children_checked(*popup) };
    popup.set_timeout(crate::ax::tree::AX_MESSAGING_TIMEOUT_SECONDS);
    let Ok(children) = children else {
        return true;
    };
    children.len() > MAX_POPUP_CHILDREN
        || children.iter().any(|child| {
            child.set_timeout(POPUP_CHILD_READ_TIMEOUT_SECONDS);
            Instant::now() >= deadline
                || counts_as_menu(unsafe { copy_string_attr(**child, "AXRole") }.as_deref())
        })
}

/// Whether a child role belongs to a native menu. A role that could not be
/// read counts too, so a `<select>` never passes as page-drawn.
fn counts_as_menu(role: Option<&str>) -> bool {
    role.is_none_or(|role| matches!(role, "" | "AXMenu" | "AXMenuItem"))
}

/// Whether `element` is an `AXPopUpButton` inside web content of a Chromium or
/// Electron renderer: a `<select>`, or a page-drawn dropdown. The browser's own
/// toolbar popups have no web-area ancestor and do not match.
fn is_chromium_web_popup(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
        && super::type_text::is_chromium_embedder(pid)
        && super::type_text::target_in_web_area(pid, Some(element as usize), Some(window_id))
}

/// Whether `element` is a page-drawn dropdown (`<button aria-haspopup>`) in a
/// Chromium or Electron page: opening it raises no window, by click or by key.
pub(super) fn is_page_drawn_dropdown(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    is_chromium_web_popup(pid, window_id, element) && !popup_has_menu_children(element)
}

/// Refusal for a background press that would open a Chromium `<select>` menu
/// (CUA-1795). Opening it orders the browser window above the user's window
/// for at least a frame, which undoing afterwards cannot hide; `set_value`
/// selects through the page's type-ahead and never opens the menu.
pub(super) fn chromium_select_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
) -> ToolResult {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
    let target = match element_index {
        Some(index) => format!("[{index}] AXPopUpButton \"{title}\""),
        None => format!("the AXPopUpButton \"{title}\" at that point"),
    };
    ToolResult::error(format!(
        "Not opened: {target} is a web dropdown (<select>). In the background, opening its \
         menu brings the browser window above the user's window, so nothing was sent. Its \
         current value is \"{current}\". Choose an option in one call with \
         set_value(element_token, \"<option text>\"): it types the option's text into the \
         closed control and the menu never opens. Open the menu with \
         delivery_mode:\"foreground\" only if the user agreed to the browser coming forward."
    ))
    .with_structured(serde_json::json!({
        "code": "select_menu_would_raise_window",
        "effect": "refused",
        "pid": pid,
        "window_id": window_id,
        "current_value": current,
        "escalation": {
            "recommended": "set_value",
            "reason": "a background <select> is chosen with set_value; opening its menu would raise the browser window",
        },
    }))
}

/// Why a background popup was left unchanged: choosing in it would open its
/// menu, and the menu raises its window over the user's window.
#[derive(Debug)]
pub(super) struct PopupMenuWouldRaise {
    element_index: usize,
    title: String,
    current: String,
    /// Why choosing the item by typing its title did not work, when tried.
    type_select: Option<&'static str>,
}

impl std::fmt::Display for PopupMenuWouldRaise {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "popup menu would raise its window")
    }
}

impl std::error::Error for PopupMenuWouldRaise {}

impl PopupMenuWouldRaise {
    pub(super) fn refusal(&self, pid: i32, window_id: u32, value: &str) -> ToolResult {
        let mut result = super::menu_raise::refusal(
            pid,
            window_id,
            &super::menu_raise::describe(Some(self.element_index), "AXPopUpButton", &self.title),
            super::menu_raise::Menu::Popup,
            &format!("choosing \"{value}\""),
            Some(&self.current),
        );
        if let (Some(code), Some(data)) = (self.type_select, result.structured_content.as_mut()) {
            data["type_select"] = serde_json::json!(code);
        }
        result
    }
}

/// Refusal for a background press or show-menu on `element` when it would
/// open a popup menu that raises the window: a Chromium `<select>` always
/// (its window stays raised), any other popup button while another app's
/// window covers its window. A Chromium page-drawn dropdown is never refused.
pub(super) fn background_popup_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
    windows: &mut crate::windows::OnScreenWindows,
) -> Option<ToolResult> {
    if is_chromium_web_popup(pid, window_id, element) {
        // A page-drawn dropdown opens its list in the page, which raises no
        // window even when another app's window covers the browser.
        return popup_has_menu_children(element)
            .then(|| chromium_select_open_refusal(pid, window_id, element_index, element));
    }
    if popup_menu_is_open(element) || !menu_would_raise(pid, window_id, Some(windows)) {
        return None;
    }
    let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
    Some(super::menu_raise::refusal(
        pid,
        window_id,
        &super::menu_raise::describe(
            element_index,
            "AXPopUpButton",
            &super::menu_raise::label(element),
        ),
        super::menu_raise::Menu::PopupOpen,
        "clicking",
        Some(&current),
    ))
}

/// What a popup shows: its `AXValue` (the selected item's title), or its
/// `AXTitle` when it reports no value.
fn popup_shown_value(popup: AXUIElementRef) -> String {
    match unsafe { copy_string_attr(popup, "AXValue") } {
        Some(value) if !value.is_empty() => value,
        _ => unsafe { copy_string_attr(popup, "AXTitle") }.unwrap_or_default(),
    }
}

/// Whether a popup showing `shown` shows the item `wanted` (case and
/// surrounding whitespace ignored, as `matching_option` compares).
fn shows_item(shown: &str, wanted: &str) -> bool {
    shown.trim().to_lowercase() == wanted.trim().to_lowercase()
}

fn already_selected(wanted: &str, element_index: usize, title: &str) -> String {
    format!(
        "✅ '{wanted}' is already selected in AXPopUpButton [{element_index}] \"{title}\"; \
         nothing was changed."
    )
}

/// AppKit applies a type-select once typing pauses for its type-select
/// interval (about one second); wait this long after the last key.
const TYPE_SELECT_COMMIT: Duration = Duration::from_millis(1800);
const TYPE_SELECT_POLL: Duration = Duration::from_millis(50);

/// The keys that type-select `title` in a closed popup: its characters up to
/// the first whitespace or control character. A space (like Return or an
/// arrow key) opens the menu of a focused popup, and the words before it
/// usually pick the item already. Empty when the title starts with one.
fn type_select_keys(title: &str) -> Vec<char> {
    title
        .trim()
        .chars()
        .take_while(|ch| !ch.is_whitespace() && !ch.is_control())
        .collect()
}

/// Why typing an item's title into a closed popup did not choose it.
#[derive(Debug, PartialEq, Eq)]
enum TypeSelectMiss {
    /// The title begins with a key that would open the menu.
    NoKeys,
    /// AppKit does not count the app as active, so it ignores type-select,
    /// and the in-app activation records did not change that; nothing was
    /// typed.
    AppNotActive,
    /// Another of the app's windows came on screen during the activation, so
    /// it was undone; nothing was typed.
    ActivationShowedWindows,
    /// The popup could not take keyboard focus, or the window could not be
    /// made the app's key window; nothing was typed.
    NotFocused,
    /// Keys were typed but the popup does not show the item. `shown` is what
    /// it shows afterwards.
    NotChosen { shown: String },
}

impl TypeSelectMiss {
    /// The `type_select` field of the refusal.
    fn code(&self) -> &'static str {
        match self {
            Self::NoKeys => "title_starts_with_a_menu_key",
            Self::AppNotActive => "app_not_active",
            Self::ActivationShowedWindows => "activation_showed_windows",
            Self::NotFocused => "popup_not_focused",
            Self::NotChosen { .. } => "item_not_chosen",
        }
    }
}

/// Type `keys` with `press` and wait, reading the popup with `shown`, until it
/// shows `wanted` or `commit` has passed since the last key.
fn run_type_select(
    wanted: &str,
    keys: &[char],
    mut press: impl FnMut(char) -> anyhow::Result<()>,
    mut shown: impl FnMut() -> String,
    commit: Duration,
    poll: Duration,
) -> Result<String, TypeSelectMiss> {
    if keys.is_empty() {
        return Err(TypeSelectMiss::NoKeys);
    }
    for &key in keys {
        if press(key).is_err() {
            return Err(TypeSelectMiss::NotChosen { shown: shown() });
        }
    }
    let mut last = String::new();
    poll_until(commit, poll, || {
        last = shown();
        shows_item(&last, wanted).then(|| last.clone())
    })
    .ok_or(TypeSelectMiss::NotChosen { shown: last })
}

/// How long an app may take to handle the in-app activation records before it
/// reports itself active, or the deactivation record before it reports itself
/// inactive again.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(500);
const ACTIVATION_POLL: Duration = Duration::from_millis(25);
/// Have AppKit count the app as active before anything is typed. An app that
/// already does needs nothing (`Ok(None)`). Otherwise `activate` posts the
/// in-app activation and returns its guard, which undoes the activation when
/// it is dropped: after the typing, or here when the app does not report itself
/// active within `settle` or shows another window. AppKit hides some panels
/// while an app is inactive, and showing one would change the user's screen.
fn ensure_counts_itself_active<G>(
    mut is_active: impl FnMut() -> bool,
    activate: impl FnOnce() -> Option<G>,
    mut on_screen: impl FnMut() -> Vec<u32>,
    settle: Duration,
    poll: Duration,
) -> Result<Option<G>, TypeSelectMiss> {
    if is_active() {
        return Ok(None);
    }
    let before = on_screen();
    let guard = activate().ok_or(TypeSelectMiss::AppNotActive)?;
    poll_until(settle, poll, || is_active().then_some(())).ok_or(TypeSelectMiss::AppNotActive)?;
    if on_screen().iter().any(|id| !before.contains(id)) {
        return Err(TypeSelectMiss::ActivationShowedWindows);
    }
    Ok(Some(guard))
}

/// Whether AppKit counts the app as active (`NSApp.isActive`), which its
/// application element reports as `AXFrontmost`. AppKit applies a popup's
/// type-select only then, when its type-select interval ends. An app in the
/// background normally is not active; one whose own activation (an alert or
/// sheet answered in the background) was handed back to the user's app by
/// re-fronting that app can still count itself active while the user's app
/// is frontmost and keeps the keyboard.
fn app_counts_itself_active(pid: i32) -> bool {
    Ax::app(pid).is_some_and(|app| unsafe { copy_bool_attr(*app, "AXFrontmost") } == Some(true))
}

/// Type one character to `pid`: its own key on the current layout when it has
/// one (type-select reads the key's characters, case-insensitively), its
/// Unicode text otherwise.
fn press_type_select_key(pid: i32, key: char) -> anyhow::Result<()> {
    let name = key.to_lowercase().to_string();
    if key.is_ascii_alphanumeric() {
        if let Ok(()) = crate::input::keyboard::press_key(pid, &name, &[]) {
            return Ok(());
        }
    }
    crate::input::keyboard::type_text(pid, &key.to_string())
}

/// Choose `value` in a closed AppKit popup by typing its title, without
/// opening the menu, so the window order does not change.
///
/// A focused, closed `NSPopUpButton` takes AppKit's type-select: typed
/// characters select the first item whose title starts with them once typing
/// pauses. The popup is focused through accessibility and the keys are posted
/// to the app with its window made the app's key window, the route `press_key`
/// with an `element_token` uses; nothing is raised. The result is read back
/// from the popup. AppKit applies type-select only while it counts the app as
/// active (it ignores the keys otherwise). An app that does not is made to
/// count itself active by AppKit's application-activated record, posted to it
/// alone, for the length of the typing: WindowServer's front process, the
/// window order and the user's key focus do not change. When even that leaves
/// the app inactive, nothing is typed and the caller refuses as before.
fn select_appkit_popup_by_type_select(
    popup: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
) -> Result<PopupChoice, TypeSelectMiss> {
    let wanted = value.trim();
    // An AppKit popup reports no AXTitle; name it by its label.
    let element_title = super::menu_raise::label(popup);
    if shows_item(&popup_shown_value(popup), wanted) {
        return Ok(PopupChoice {
            verified: true,
            ..PopupChoice::sent(already_selected(wanted, element_index, &element_title))
        });
    }
    let keys = type_select_keys(wanted);
    if keys.is_empty() {
        return Err(TypeSelectMiss::NoKeys);
    }
    // AppKit applies type-select only in an app it counts as active. One that
    // does not gets the application-activated record (to it alone; the user's
    // app stays frontmost and keeps the keyboard) and is handed back with the
    // deactivated record once the item is chosen or the attempt ends.
    let on_screen = || -> Vec<u32> {
        crate::windows::pid_on_screen_windows_any_layer(pid)
            .into_iter()
            .map(|window| window.window_id)
            .collect()
    };
    let activation = ensure_counts_itself_active(
        || app_counts_itself_active(pid),
        || crate::input::skylight::InAppActivation::enter(pid, window_id),
        on_screen,
        ACTIVATION_SETTLE,
        ACTIVATION_POLL,
    )?;
    let popup_address = popup as usize;
    let previous_focus = crate::ax::exact_target::focused_element_in_window(pid, window_id);
    let miss = |miss| {
        if let Some(previous) = &previous_focus {
            outside_stop(|| crate::input::ax_actions::focus_element(**previous as usize)).ok();
        }
        miss
    };
    // Keys go to the window's focused element, so the window must be the
    // app's key window (in-app records only; the app is not activated).
    let scope =
        super::key_scope(pid, Some(window_id)).map_err(|_| miss(TypeSelectMiss::NotFocused))?;
    // A background press can leave its app active with no key window. AppKit
    // ignores type-select then, while Accessibility still names the window as
    // focused.
    if activation.is_none() && !scope.as_ref().is_some_and(|scope| scope.posted_records()) {
        crate::input::skylight::post_window_key_records(pid, None, window_id);
    }
    let ms = Duration::from_millis;
    let focused = poll_until(ms(200), ms(10), || {
        let _ = crate::input::ax_actions::focus_element(popup_address);
        crate::input::ax_actions::element_has_keyboard_focus(pid, popup_address).then_some(())
    });
    if focused.is_none() {
        drop(scope);
        return Err(miss(TypeSelectMiss::NotFocused));
    }
    let result = run_type_select(
        wanted,
        &keys,
        |key| press_type_select_key(pid, key),
        || popup_shown_value(popup),
        TYPE_SELECT_COMMIT,
        TYPE_SELECT_POLL,
    );
    drop(scope);
    drop(activation);
    let shown = result.map_err(miss)?;
    Ok(PopupChoice {
        detail: format!(
            "✅ Selected '{shown}' in AXPopUpButton [{element_index}] \"{element_title}\" by \
             typing its title into the closed popup (type-select; the menu was not opened, so \
             the window order did not change)."
        ),
        verified: true,
        type_select: true,
    })
}

/// How long the page may take to apply a type-ahead selection.
const TYPEAHEAD_SETTLE: Duration = Duration::from_millis(800);

/// Select a background Chromium `<select>` without opening its menu.
///
/// Chromium shows a `<select>` menu as a native popup. Opening it orders the
/// whole browser window above the user's window, and the window stays there
/// after the menu closes; re-activating the user's app does not reorder it
/// (Bench v2: WF-02 to WF-08, IR-05, IR-06, MA-02, CDB-G04). A focused closed
/// `<select>` takes the page's own type-ahead instead: typing an option's
/// label selects it and fires `input` and `change`, and the menu never opens.
///
/// Returns `None` when this route does not apply or did not land on `value`;
/// the caller then falls back to opening the menu.
fn select_chromium_popup_by_typeahead(
    popup: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    element_title: &str,
) -> Option<String> {
    let wanted = value.trim();
    if wanted.is_empty()
        || crate::apps::frontmost_pid() == Some(pid)
        || popup_menu_is_open(popup)
        || !super::type_text::is_chromium_embedder(pid)
    {
        return None;
    }
    let selected = || unsafe { copy_string_attr(popup, "AXValue") }.unwrap_or_default();
    if shows_item(&selected(), wanted) {
        return Some(already_selected(wanted, element_index, element_title));
    }
    // Focus moves inside the page only: no activation, no window order change.
    unsafe { crate::ax::bindings::set_bool_attr_true(popup, "AXFocused") };
    std::thread::sleep(POPUP_POLL_INTERVAL);
    if unsafe { copy_bool_attr(popup, "AXFocused") } != Some(true) {
        return None;
    }
    // Keys go to the window's focused element, so the window must be the
    // app's key window (in-app records only; the app is not activated).
    let _scope = super::key_scope(pid, Some(window_id)).ok()?;
    crate::input::keyboard::type_text(pid, wanted).ok()?;
    let current = poll_until(TYPEAHEAD_SETTLE, POPUP_POLL_INTERVAL, || {
        Some(selected()).filter(|current| shows_item(current, wanted))
    });
    if current.is_none() {
        tracing::debug!(
            pid,
            wanted,
            "type-ahead did not select the option; opening the menu"
        );
    }
    current.map(|current| {
        format!(
            "✅ Selected '{current}' in AXPopUpButton [{element_index}] \"{element_title}\" by \
             typing its label into the focused control (the menu was not opened, so the window \
             order did not change)."
        )
    })
}

/// The `AXPress` that opens a popup's menu, on its own thread. Dropping it
/// waits for the press, so no AX call outlives the tool call. The press belongs
/// to the request that asked for it, and is not sent once that is stopped.
struct OpeningPress {
    press: Option<std::thread::JoinHandle<()>>,
    /// The thread's one answer, given right before the press: whether it goes
    /// out.
    admission: mpsc::Receiver<bool>,
    sent: OnceCell<bool>,
}

impl OpeningPress {
    fn start(popup: AXUIElementRef) -> Self {
        let request = Dispatch::current();
        let popup = unsafe { Ax::retain(popup) };
        let admitted = popup.is_some();
        Self::run(
            move || admitted && request.check_abort().is_ok(),
            move || {
                if let Some(popup) = popup {
                    popup.set_timeout(POPUP_PRESS_TIMEOUT_SECONDS);
                    // Admitted just now, and counted as sent from then on.
                    let _ = outside_stop(|| unsafe { perform_action(*popup, "AXPress") });
                    popup.set_timeout(0.0);
                }
            },
        )
    }

    fn run(
        admit: impl FnOnce() -> bool + Send + 'static,
        press: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (answer, admission) = mpsc::channel();
        let press = std::thread::spawn(move || {
            let admitted = admit();
            let _ = answer.send(admitted);
            if admitted {
                press();
            }
        });
        Self {
            press: Some(press),
            admission,
            sent: OnceCell::new(),
        }
    }

    /// Whether the press went out, once the thread has decided. If it did not,
    /// a menu that is open is the person's, not this call's to close.
    fn sent(&self) -> bool {
        *self
            .sent
            .get_or_init(|| self.admission.recv().unwrap_or(false))
    }
}

impl Drop for OpeningPress {
    fn drop(&mut self) {
        if let Some(press) = self.press.take() {
            let _ = press.join();
        }
    }
}

pub(super) fn select_popup_option(
    element: AXUIElementRef,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
) -> anyhow::Result<PopupChoice> {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    let name = format!("AXPopUpButton [{element_index}] \"{title}\"");
    if let Some(detail) =
        select_chromium_popup_by_typeahead(element, element_index, pid, window_id, value, &title)
    {
        return Ok(PopupChoice::sent(detail));
    }
    let already_open = popup_menu_is_open(element);
    let mut options = popup_options(element);
    let listed = matching_option(&option_pairs(&options), value).is_some();
    // Opening the menu of a background app raises the popup's window over the
    // user's window until the guard puts it back, a frame or two later. Choose
    // the item in the closed popup instead, or say why AppKit did not take it.
    if !listed && !already_open && menu_would_raise(pid, window_id, None) {
        let mut type_select = None;
        if !super::type_text::is_chromium_embedder(pid) {
            match select_appkit_popup_by_type_select(element, element_index, pid, window_id, value)
            {
                Ok(choice) => return Ok(choice),
                Err(miss) => {
                    tracing::debug!(pid, value, ?miss, "type-select did not choose the item");
                    type_select = Some(miss.code());
                }
            }
        }
        return Err(anyhow::Error::new(PopupMenuWouldRaise {
            element_index,
            title: super::menu_raise::label(element),
            current: popup_shown_value(element),
            type_select,
        }));
    }

    // A menu left open by an earlier click already shows its items, and
    // pressing again would close it. The press returns only once the app's menu
    // tracking lets it, so it runs on its own thread and the items are read as
    // soon as they appear: the menu, and the key focus it holds, stays open for
    // the shortest time.
    let menus_before = if already_open {
        Vec::new()
    } else {
        menu_window_ids(pid).unwrap_or_default()
    };
    let opening = if listed || already_open {
        None
    } else {
        check_abort()?;
        Some(OpeningPress::start(element))
    };
    let opened_menu = opening.is_some();
    let dismiss = || {
        if opening.as_ref().is_some_and(OpeningPress::sent) {
            outside_stop(|| dismiss_popup_menu(element, pid));
        }
    };
    if !listed {
        await_popup_options(element, value, already_open, &mut options);
        if opening.as_ref().is_some_and(|press| !press.sent()) {
            check_abort()?;
        }
        if options.is_empty() {
            dismiss();
            anyhow::bail!(
                "{name} exposed no options even after its menu was opened, so nothing was \
                 selected. Click the popup, then choose the option with press_key (down, return) \
                 or a pixel click on the item."
            )
        }
    }
    let Some(index) = matching_option(&option_pairs(&options), value) else {
        dismiss();
        anyhow::bail!(
            "No option matching '{value}' in {name}. Available: [{}]",
            describe_available(&options)
        )
    };
    let option = &options[index];
    let err = unsafe { perform_action(*option.element, "AXPress") };
    if err != kAXErrorSuccess {
        dismiss();
        anyhow::bail!("AXPress on menu item failed with error {err}");
    }
    let deadline = Instant::now() + POPUP_SELECT_CLOSE_TIMEOUT;
    // Wait for the opening AXPress (and its timeout reset) before probing the
    // popup for dismissal.
    drop(opening);
    let closed = popup_menu_closed(element, pid, &menus_before, deadline);
    let menu_note = match (opened_menu, closed) {
        (false, _) => "",
        (true, true) => " (the popup's menu was opened for the selection and closed again)",
        (true, false) => {
            " (the popup's menu was opened for the selection; could not confirm that it closed)"
        }
    };
    Ok(PopupChoice::sent(format!(
        "✅ Selected '{}' in {name} via AX menu item AXPress{menu_note}.",
        option.label(),
    )))
}

/// Read an open or opening menu into `options` until it lists `value` or its
/// list stops changing. A closed Chromium popup lists only the selected item,
/// so an opening menu counts once its list differs from that.
fn await_popup_options(
    popup: AXUIElementRef,
    value: &str,
    already_open: bool,
    options: &mut Vec<PopupOption>,
) {
    let closed = if already_open {
        Vec::new()
    } else {
        option_pairs(options)
    };
    let mut last = Vec::new();
    let mut stable_polls = 0;
    poll_until(POPUP_OPEN_TIMEOUT, POPUP_POLL_INTERVAL, || {
        *options = popup_options(popup);
        let seen = option_pairs(options);
        if matching_option(&seen, value).is_some() {
            return Some(());
        }
        if !seen.is_empty() && seen != closed {
            stable_polls = if seen == last { stable_polls + 1 } else { 0 };
        }
        last = seen;
        (stable_polls >= POPUP_STABLE_POLLS).then_some(())
    });
}

#[cfg(test)]
mod tests {
    use super::{
        counts_as_menu, matching_option, run_type_select, type_select_keys, TypeSelectMiss,
    };
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    /// A closed popup that applies type-select the way AppKit does: typed
    /// characters accumulate, and once typing pauses it shows the first item
    /// whose title starts with them, or keeps its item when none does. `active`
    /// false is an app AppKit does not count as active: keys change nothing.
    struct FakePopup {
        items: Vec<&'static str>,
        shown: RefCell<String>,
        typed: RefCell<String>,
        active: bool,
    }

    impl FakePopup {
        fn new(items: &[&'static str], shown: &str, active: bool) -> Self {
            Self {
                items: items.to_vec(),
                shown: RefCell::new(shown.into()),
                typed: RefCell::new(String::new()),
                active,
            }
        }

        fn press(&self, key: char) -> anyhow::Result<()> {
            self.typed.borrow_mut().push(key);
            Ok(())
        }

        fn read(&self) -> String {
            let typed = self.typed.borrow().to_lowercase();
            if self.active && !typed.is_empty() {
                if let Some(item) = self
                    .items
                    .iter()
                    .find(|item| item.to_lowercase().starts_with(&typed))
                {
                    *self.shown.borrow_mut() = item.to_string();
                }
            }
            self.shown.borrow().clone()
        }
    }

    fn choose(popup: &FakePopup, wanted: &str) -> Result<String, TypeSelectMiss> {
        // FakePopup applies all posted keys on its first read.
        run_type_select(
            wanted,
            &type_select_keys(wanted),
            |key| popup.press(key),
            || popup.read(),
            Duration::ZERO,
            Duration::ZERO,
        )
    }

    #[test]
    fn typing_the_title_chooses_the_item() {
        let popup = FakePopup::new(
            &[
                "Choose a team",
                "Design",
                "Finance",
                "Operations",
                "Research",
            ],
            "Choose a team",
            true,
        );
        assert_eq!(choose(&popup, "Operations"), Ok("Operations".into()));
        assert_eq!(*popup.typed.borrow(), "Operations");
    }

    #[test]
    fn a_shared_prefix_is_told_apart_by_the_rest_of_the_title() {
        let popup = FakePopup::new(
            &["Hardware", "Software", "Services", "Travel", "Training"],
            "Hardware",
            true,
        );
        assert_eq!(choose(&popup, "services"), Ok("Services".into()));
    }

    #[test]
    fn typing_stops_before_a_space_which_would_open_the_menu() {
        assert_eq!(
            type_select_keys(" Office Supplies "),
            vec!['O', 'f', 'f', 'i', 'c', 'e']
        );
        assert!(type_select_keys(" ").is_empty());
        let popup = FakePopup::new(&["Hardware", "Office Supplies"], "Hardware", true);
        assert_eq!(
            choose(&popup, "Office Supplies"),
            Ok("Office Supplies".into())
        );
        assert!(!popup.typed.borrow().contains(' '));
    }

    #[test]
    fn a_title_whose_first_word_names_another_item_is_not_chosen() {
        // "High" is a prefix of "High priority" and comes first: the popup
        // shows "High", which is not what was asked for.
        let popup = FakePopup::new(&["Low", "High", "High priority"], "Low", true);
        assert_eq!(
            choose(&popup, "High priority"),
            Err(TypeSelectMiss::NotChosen {
                shown: "High".into()
            })
        );
    }

    #[test]
    fn an_app_that_ignores_type_select_is_a_miss_and_keeps_its_item() {
        let popup = FakePopup::new(&["Low", "Medium", "High"], "Low", false);
        assert_eq!(
            choose(&popup, "High"),
            Err(TypeSelectMiss::NotChosen {
                shown: "Low".into()
            })
        );
    }

    #[test]
    fn a_title_with_no_typeable_start_sends_nothing() {
        let popup = FakePopup::new(&["Low"], "Low", true);
        assert_eq!(choose(&popup, "   "), Err(TypeSelectMiss::NoKeys));
        assert!(popup.typed.borrow().is_empty());
    }

    #[test]
    fn a_failed_key_post_stops_typing() {
        let popup = FakePopup::new(&["Low", "High"], "Low", true);
        let result = run_type_select(
            "High",
            &type_select_keys("High"),
            |_| anyhow::bail!("post failed"),
            || popup.read(),
            Duration::ZERO,
            Duration::ZERO,
        );
        assert_eq!(
            result,
            Err(TypeSelectMiss::NotChosen {
                shown: "Low".into()
            })
        );
    }

    /// A fake app for [`super::ensure_counts_itself_active`]. Once an
    /// activation is posted it counts itself active after `reads_until_active`
    /// reads (never with `None`); dropping the activation makes it inactive
    /// again. `panel` is a window it shows only while active.
    struct FakeApp {
        state: std::rc::Rc<FakeState>,
        reads_until_active: Option<u32>,
        panel: bool,
        posts: bool,
    }

    #[derive(Default)]
    struct FakeState {
        active: Cell<bool>,
        pending: Cell<Option<u32>>,
        posted: Cell<u32>,
        undone: Cell<u32>,
    }

    struct FakeActivation(std::rc::Rc<FakeState>);

    impl Drop for FakeActivation {
        fn drop(&mut self) {
            self.0.undone.set(self.0.undone.get() + 1);
            self.0.pending.set(None);
            self.0.active.set(false);
        }
    }

    impl FakeApp {
        fn new(active: bool, reads_until_active: Option<u32>) -> Self {
            let state = FakeState::default();
            state.active.set(active);
            Self {
                state: std::rc::Rc::new(state),
                reads_until_active,
                panel: false,
                posts: true,
            }
        }

        fn is_active(&self) -> bool {
            match self.state.pending.get() {
                Some(0) => {
                    self.state.pending.set(None);
                    self.state.active.set(true);
                }
                Some(n) => self.state.pending.set(Some(n - 1)),
                None => {}
            }
            self.state.active.get()
        }

        fn ensure(&self, settle: Duration) -> Result<Option<FakeActivation>, TypeSelectMiss> {
            super::ensure_counts_itself_active(
                || self.is_active(),
                || {
                    self.state.posted.set(self.state.posted.get() + 1);
                    self.posts.then(|| {
                        self.state.pending.set(self.reads_until_active);
                        FakeActivation(self.state.clone())
                    })
                },
                || {
                    let panel = self.panel && self.state.active.get();
                    std::iter::once(1).chain(panel.then_some(7)).collect()
                },
                settle,
                Duration::ZERO,
            )
        }
    }

    /// Long enough that only an app that never answers runs it out.
    const SETTLE: Duration = Duration::from_secs(30);

    #[test]
    fn an_app_that_counts_itself_active_gets_no_activation() {
        let app = FakeApp::new(true, None);
        assert!(matches!(app.ensure(SETTLE), Ok(None)));
        assert_eq!(app.state.posted.get(), 0);
        assert_eq!(app.state.undone.get(), 0);
    }

    #[test]
    fn an_inactive_app_is_activated_in_app_and_handed_back_after() {
        let app = FakeApp::new(false, Some(2));
        let guard = app.ensure(SETTLE).expect("activated");
        assert!(guard.is_some());
        assert_eq!(app.state.posted.get(), 1);
        // Still active while the guard (the typing) lasts.
        assert_eq!(app.state.undone.get(), 0);
        drop(guard);
        assert_eq!(app.state.undone.get(), 1);
    }

    #[test]
    fn an_app_that_stays_inactive_is_handed_back_and_refused() {
        let app = FakeApp::new(false, None);
        let result = app.ensure(Duration::ZERO);
        assert!(matches!(result, Err(TypeSelectMiss::AppNotActive)));
        assert_eq!(app.state.posted.get(), 1);
        assert_eq!(app.state.undone.get(), 1);
    }

    #[test]
    fn records_that_cannot_be_posted_are_refused() {
        let mut app = FakeApp::new(false, Some(0));
        app.posts = false;
        let result = app.ensure(SETTLE);
        assert!(matches!(result, Err(TypeSelectMiss::AppNotActive)));
        assert_eq!(app.state.undone.get(), 0);
    }

    #[test]
    fn an_activation_that_shows_a_window_is_undone_at_once() {
        let mut app = FakeApp::new(false, Some(0));
        app.panel = true;
        let result = app.ensure(SETTLE);
        assert!(matches!(
            result,
            Err(TypeSelectMiss::ActivationShowedWindows)
        ));
        assert_eq!(app.state.posted.get(), 1);
        assert_eq!(app.state.undone.get(), 1);
        assert!(!app.state.active.get());
        assert_eq!(
            TypeSelectMiss::ActivationShowedWindows.code(),
            "activation_showed_windows"
        );
    }

    #[test]
    fn a_child_role_that_cannot_be_read_counts_as_a_menu() {
        for role in [None, Some(""), Some("AXMenu"), Some("AXMenuItem")] {
            assert!(counts_as_menu(role), "{role:?}");
        }
        for role in ["AXStaticText", "AXImage", "AXGroup", "AXUnknown"] {
            assert!(!counts_as_menu(Some(role)), "{role}");
        }
    }

    #[test]
    fn a_menu_is_this_calls_to_close_only_once_its_press_was_sent() {
        for admitted in [true, false] {
            let (decide, held) = std::sync::mpsc::channel::<()>();
            let (pressing, pressed) = std::sync::mpsc::channel::<()>();
            let press = super::OpeningPress::run(
                move || held.recv().is_ok() && admitted,
                move || pressing.send(()).unwrap(),
            );
            // While the press is undecided, so is whose menu is open.
            assert!(press.admission.try_recv().is_err());
            decide.send(()).unwrap();
            assert_eq!(press.sent(), admitted);
            drop(press);
            assert_eq!(pressed.try_recv().is_ok(), admitted);
        }
    }

    #[test]
    fn the_popup_close_wait_outlasts_the_open_press() {
        let press = Duration::from_secs_f32(super::POPUP_PRESS_TIMEOUT_SECONDS);
        assert!(super::POPUP_SELECT_CLOSE_TIMEOUT > press);
    }

    fn pairs(titles: &[&str]) -> Vec<(String, String)> {
        titles
            .iter()
            .map(|title| ((*title).to_owned(), String::new()))
            .collect()
    }

    #[test]
    fn matches_title_ignoring_case_and_whitespace() {
        let options = pairs(&["Open", "Duplicate", "Closed"]);
        assert_eq!(matching_option(&options, "duplicate"), Some(1));
        assert_eq!(matching_option(&options, "  Closed "), Some(2));
        assert_eq!(matching_option(&options, "Pending"), None);
    }

    #[test]
    fn matches_value_when_title_differs() {
        let options = vec![("Duplicate of".to_owned(), "dup".to_owned())];
        assert_eq!(matching_option(&options, "DUP"), Some(0));
    }
}
