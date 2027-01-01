// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Choose an option of an `AXPopUpButton`. Its items exist only while the menu is open, which in
//! the background would raise the window: there the title is typed into the closed popup.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    os::{notes, DeliveryOutcome, Refusal, RefusalCode},
};

use super::{
    key_scope::key_scope,
    menu::{equivalent::semantic_items, raise},
    text,
    value::Field,
};
use crate::ax::bindings::{
    copy_bool_attr, copy_children_checked, copy_string_attr, AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::input::ax_actions::{
    choose_popup_item, dismiss_popup_menu, popup_menu_is_open, popup_shown_value, shows_item,
    wait_for_ax, watch_window, AfterPress, MenuCommit, OpeningPress, MENU_LEFT_OPEN,
};
use crate::key_focus_guard::menu_would_raise;
use crate::windows::{menu_window_ids, OnScreenWindows};

/// How long to wait for a popup's menu to publish its items after AXPress.
const POPUP_OPEN_TIMEOUT: Duration = Duration::from_millis(2500);
/// How long the menu's list must stay the same to count as filled in.
const POPUP_STABLE: Duration = Duration::from_millis(150);
/// AX messaging timeout of each read in `popup_has_menu_children`.
const POPUP_CHILD_READ_TIMEOUT_SECONDS: f32 = 0.25;
/// Time budget for all reads in `popup_has_menu_children`.
const POPUP_CHILD_PROBE_BUDGET: Duration = Duration::from_secs(1);
/// A page-drawn dropdown trigger has only a few label and icon children.
const MAX_POPUP_CHILDREN: usize = 128;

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

/// The popup's options: its children, or those of its `AXMenu` child. An unopened popup is empty.
fn popup_options(popup: AXUIElementRef) -> Vec<PopupOption> {
    let read =
        |element: &Ax, name| unsafe { copy_string_attr(**element, name) }.unwrap_or_default();
    unsafe { semantic_items(popup) }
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

/// A `<select>` has its options as AX children, open or closed; a page-drawn dropdown has none and
/// raises nothing. What can't be read counts as children.
// shortcut: a <select> with no <option> looks page-drawn here; add a DOM check if that ever matters.
fn popup_has_menu_children(popup: AXUIElementRef) -> bool {
    popup_has_menu_children_within(popup, None, None)
}

fn popup_has_menu_children_within(
    popup: AXUIElementRef,
    caller_deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> bool {
    use crate::ax::responsiveness::{apply_messaging_timeout, ElementTimeoutReset};

    let cancelled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if cancelled() {
        return true;
    }
    let now = Instant::now();
    let default_deadline = now + POPUP_CHILD_PROBE_BUDGET;
    let deadline = caller_deadline.map_or(default_deadline, |d| d.min(default_deadline));
    if now >= deadline {
        return true;
    }
    let Some(popup) = (unsafe { Ax::retain(popup) }) else {
        return true;
    };
    if unsafe { apply_messaging_timeout(*popup, Some(deadline), POPUP_CHILD_READ_TIMEOUT_SECONDS) }
        .is_none()
    {
        return true;
    }
    let _reset = ElementTimeoutReset::new(&popup);
    let Ok(children) = (unsafe { copy_children_checked(*popup) }) else {
        return true;
    };
    if cancelled() {
        return true;
    }
    children.len() > MAX_POPUP_CHILDREN
        || children.iter().any(|child| {
            if cancelled()
                || unsafe {
                    apply_messaging_timeout(
                        **child,
                        Some(deadline),
                        POPUP_CHILD_READ_TIMEOUT_SECONDS,
                    )
                }
                .is_none()
            {
                return true;
            }
            let _child_reset = ElementTimeoutReset::new(child);
            counts_as_menu(unsafe { copy_string_attr(**child, "AXRole") }.as_deref())
        })
}

/// Whether a child role belongs to a native menu. A role that could not be
/// read counts too, so a `<select>` never passes as page-drawn.
fn counts_as_menu(role: Option<&str>) -> bool {
    role.is_none_or(|role| matches!(role, "" | "AXMenu" | "AXMenuItem"))
}

/// Whether `element` is a popup button of a Chromium page rather than of the browser's toolbar.
fn is_chromium_web_popup(pid: i32, window_id: u32, element: AXUIElementRef) -> bool {
    unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXPopUpButton")
        && text::is_chromium_embedder(pid)
        && text::target_in_web_area(pid, Some(element as usize), Some(window_id))
}

/// Whether `element` is a page-drawn dropdown (`<button aria-haspopup>`) in a
/// Chromium or Electron page: opening it raises no window, by click or by key.
/// Assumes the caller already confirmed `AXRole == "AXPopUpButton"` and bounds
/// both the `AXWebArea` walk and child probe by `deadline` and `cancel`,
/// failing closed to `false` on stop, cancellation, or expiry so a `<select>`
/// is never missed.
pub(super) fn is_page_drawn_dropdown_within(
    pid: i32,
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> bool {
    if cancel.is_some_and(|c| c.load(Ordering::Acquire))
        || deadline.is_some_and(|d| Instant::now() >= d)
    {
        return false;
    }
    text::is_chromium_embedder(pid)
        && unsafe { text::target_in_web_area_within(element, deadline, cancel) }
        && !popup_has_menu_children_within(element, deadline, cancel)
}

/// Refusal for a background press that would open a Chromium `<select>`: it raises the browser
/// window for good (CUA-1795).
pub(super) fn chromium_select_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
) -> Refusal {
    let title = unsafe { copy_string_attr(element, "AXTitle") }.unwrap_or_default();
    let current = unsafe { copy_string_attr(element, "AXValue") }.unwrap_or_default();
    let target = raise::describe(element_index, "AXPopUpButton", &title);
    Refusal::background(format!(
        "opening {target}, which reads \"{current}\", raises the browser window; set_value \
         chooses without opening it"
    ))
    .reason("select_menu_would_raise_window")
    .target(pid as u32, u64::from(window_id))
}

/// Refusal for a background press that would open a menu and raise the window: a Chromium
/// `<select>` always, any other popup while its window is covered.
pub(super) fn background_popup_open_refusal(
    pid: i32,
    window_id: u32,
    element_index: Option<usize>,
    element: AXUIElementRef,
    windows: &mut OnScreenWindows,
) -> Option<Refusal> {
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
    let target = raise::describe(element_index, "AXPopUpButton", &raise::label(element));
    let doing = format!("clicking {target}");
    Some(raise::popup_refusal((pid, window_id), &doing, &current))
}

const ALREADY_SHOWN: &str = "it already showed that item, so nothing was sent";

/// AppKit applies a type-select once typing pauses for its type-select
/// interval (about one second); wait this long after the last key.
const TYPE_SELECT_COMMIT: Duration = Duration::from_millis(1800);

/// The keys that type-select `title`: up to its first whitespace, since a space opens the menu.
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
    /// AppKit does not count the app as active and ignores type-select; nothing was typed.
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
    fn why(&self) -> &'static str {
        match self {
            Self::NoKeys => "its title starts with a key that opens the menu",
            Self::AppNotActive => "the app does not count itself active",
            Self::ActivationShowedWindows => "activating the app showed another window",
            Self::NotFocused => "the popup did not take the keyboard focus",
            Self::NotChosen { .. } => "typing its title did not choose it",
        }
    }
}

/// Type `keys` and wait until the popup shows `wanted` or `commit` has passed since the last key.
fn run_type_select(
    wanted: &str,
    keys: &[char],
    mut press: impl FnMut(char) -> anyhow::Result<()>,
    mut shown: impl FnMut() -> String,
    wait: &AxWait,
    commit: Duration,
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
    wait.until(commit, |_| {
        last = shown();
        shows_item(&last, wanted).then(|| last.clone())
    })
    .ok_or(TypeSelectMiss::NotChosen { shown: last })
}

/// How long an app may take to handle the activation or deactivation record.
const ACTIVATION_SETTLE: Duration = Duration::from_millis(500);
/// Have AppKit count the app as active before anything is typed; `Ok(None)` when it already does.
/// The guard `activate` returns undoes it. An app that does not follow, or shows a panel it hides
/// while inactive, is undone here.
fn ensure_counts_itself_active<G>(
    mut is_active: impl FnMut() -> bool,
    activate: impl FnOnce() -> Option<G>,
    mut on_screen: impl FnMut() -> Vec<u32>,
    settle: Duration,
) -> Result<Option<G>, TypeSelectMiss> {
    if is_active() {
        return Ok(None);
    }
    let before = on_screen();
    let guard = activate().ok_or(TypeSelectMiss::AppNotActive)?;
    wait_for_ax(Instant::now() + settle, || is_active().then_some(()))
        .ok_or(TypeSelectMiss::AppNotActive)?;
    if on_screen().iter().any(|id| !before.contains(id)) {
        return Err(TypeSelectMiss::ActivationShowedWindows);
    }
    Ok(Some(guard))
}

/// Whether AppKit counts the app as active (`AXFrontmost`): type-select applies only then. An app
/// can do so while the user's app is frontmost.
pub(super) fn app_counts_itself_active(pid: i32) -> bool {
    Ax::app(pid).is_some_and(|app| unsafe { copy_bool_attr(*app, "AXFrontmost") } == Some(true))
}

/// Type one character: its own key on the current layout, or its Unicode text.
fn press_type_select_key(pid: i32, key: char) -> anyhow::Result<()> {
    let name = key.to_lowercase().to_string();
    if key.is_ascii_alphanumeric() {
        if let Ok(()) = crate::input::keyboard::press_key(pid, &name, &[]) {
            return Ok(());
        }
    }
    crate::input::keyboard::type_text(pid, &key.to_string())
}

/// Choose `value` in a closed AppKit popup by typing its title, so the window order does not
/// change. The popup is focused through AX and its window made key. AppKit ignores the keys in an
/// app it counts as inactive, so that one is told it is active while they are typed.
fn select_appkit_popup_by_type_select(
    field: &Field,
    value: &str,
) -> Result<DeliveryOutcome, TypeSelectMiss> {
    let (popup, pid, window_id) = (field.ax(), field.pid, field.window);
    let wanted = value.trim();
    let chosen = |seen| field.shown(chosen_by("type-select in the closed popup"), seen);
    if shows_item(&popup_shown_value(popup), wanted) {
        return Ok(chosen(ALREADY_SHOWN));
    }
    let keys = type_select_keys(wanted);
    if keys.is_empty() {
        return Err(TypeSelectMiss::NoKeys);
    }
    // The user's app stays frontmost and keeps the keyboard meanwhile.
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
    )?;
    let popup_address = popup as usize;
    let previous_focus = crate::ax::exact_target::focused_element_in_window(pid, window_id);
    let miss = |miss| {
        if let Some(previous) = &previous_focus {
            let _ = crate::input::ax_actions::focus_element(**previous as usize);
        }
        miss
    };
    // Keys go to the window's focused element, so the window must be the
    // app's key window (in-app records only; the app is not activated).
    let scope = key_scope(pid, Some(window_id)).map_err(|_| miss(TypeSelectMiss::NotFocused))?;
    // A background press can leave its app active with no key window, and AppKit ignores
    // type-select then.
    if activation.is_none() && !scope.as_ref().is_some_and(|scope| scope.posted_records()) {
        crate::input::skylight::post_window_key_records(pid, None, window_id);
    }
    let focused = wait_for_ax(Instant::now() + Duration::from_millis(200), || {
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
        &AxWait::arm(pid, &[AxSignal::ValueChanged]),
        TYPE_SELECT_COMMIT,
    );
    drop(scope);
    drop(activation);
    result.map_err(miss)?;
    Ok(chosen("the popup shows the item"))
}

/// How long the page may take to move its focus to the control.
const TYPEAHEAD_FOCUS: Duration = Duration::from_millis(50);
/// How long the page may take to apply a type-ahead selection.
const TYPEAHEAD_SETTLE: Duration = Duration::from_millis(800);

/// Choose an option of a Chromium `<select>` by the page's own type-ahead. Opening its menu raises
/// the browser window for good. `None`: this route does not apply or did not land.
fn select_chromium_popup_by_typeahead(
    popup: AXUIElementRef,
    pid: i32,
    window_id: u32,
    value: &str,
) -> Option<DeliveryOutcome> {
    let wanted = value.trim();
    if wanted.is_empty()
        || crate::apps::frontmost_pid() == Some(pid)
        || popup_menu_is_open(popup)
        || !text::is_chromium_embedder(pid)
    {
        return None;
    }
    let typed_ahead =
        |shown: String| chosen_by("the page's type-ahead").note(notes::reads_back(&shown));
    let selected = || unsafe { copy_string_attr(popup, "AXValue") }.unwrap_or_default();
    if shows_item(&selected(), wanted) {
        return Some(typed_ahead(selected()));
    }
    // Focus moves inside the page only: no activation, no window order change.
    unsafe { crate::ax::bindings::set_bool_attr_true(popup, "AXFocused") };
    wait_for_ax(Instant::now() + TYPEAHEAD_FOCUS, || {
        (unsafe { copy_bool_attr(popup, "AXFocused") } == Some(true)).then_some(())
    })?;
    // Keys go to the window's focused element, so the window must be the
    // app's key window (in-app records only; the app is not activated).
    let _scope = key_scope(pid, Some(window_id)).ok()?;
    let wait = AxWait::arm(pid, &[AxSignal::ValueChanged]);
    crate::input::keyboard::type_text(pid, wanted).ok()?;
    let current = wait.until(TYPEAHEAD_SETTLE, |_| {
        Some(selected()).filter(|current| shows_item(current, wanted))
    });
    if current.is_none() {
        tracing::debug!(
            pid,
            wanted,
            "type-ahead did not select the option; opening the menu"
        );
    }
    current.map(typed_ahead)
}

fn chosen_by(route: &str) -> DeliveryOutcome {
    DeliveryOutcome::sent(ActionTransport::MacosAxValue, ActualDelivery::Background).by(route)
}

fn no_such_option(value: &str, titles: &[&str]) -> Refusal {
    let detail = if titles.is_empty() {
        "the popup lists no options, even with its menu open".to_owned()
    } else {
        format!("no option is called \"{value}\"; the options are {titles:?}")
    };
    Refusal::new(RefusalCode::InvalidArguments, detail).reason("option_not_found")
}

pub(super) fn select_popup_option(field: &Field, value: &str) -> Result<DeliveryOutcome, Refusal> {
    let (element, pid, window_id) = (field.ax(), field.pid, field.window);
    watch_window(pid, window_id);
    if let Some(chosen) = select_chromium_popup_by_typeahead(element, pid, window_id, value) {
        return Ok(chosen);
    }
    let not_found = |options: &[PopupOption]| {
        let titles: Vec<_> = options.iter().map(PopupOption::label).collect();
        no_such_option(value, &titles)
    };
    let already_open = popup_menu_is_open(element);
    let mut options = popup_options(element);
    let listed = matching_option(&option_pairs(&options), value).is_some();
    // Opening the menu would raise the window for a frame or two, so type into the closed popup.
    if !listed && !already_open && menu_would_raise(pid, window_id, None) {
        let mut why = String::new();
        if !text::is_chromium_embedder(pid) {
            match select_appkit_popup_by_type_select(field, value) {
                Ok(choice) => return Ok(choice),
                Err(miss) => {
                    tracing::debug!(pid, value, ?miss, "type-select did not choose the item");
                    why = format!(" ({})", miss.why());
                }
            }
        }
        let target = raise::describe(Some(field.index), "AXPopUpButton", &field.label);
        let doing = format!("choosing \"{value}\"{why} in {target}");
        let shown = popup_shown_value(element);
        return Err(raise::popup_refusal((pid, window_id), &doing, &shown));
    }

    let button = unsafe { Ax::retain(element) }
        .ok_or_else(|| super::value::no_route("the popup is no longer available"))?;
    let commit = choose_popup_item(
        already_open,
        listed,
        || {
            (
                menu_window_ids(pid).unwrap_or_default(),
                OpeningPress::start(button.clone()),
            )
        },
        |before, opening| {
            if !listed {
                await_popup_options(element, value, opening.is_some(), &mut options);
            }
            let index = matching_option(&option_pairs(&options), value)
                .ok_or_else(|| not_found(&options))?;
            let option = &options[index];
            AfterPress::Popup {
                owner: button.clone(),
                title: option.label().to_owned(),
                before,
                opening,
            }
            .press(pid, &option.element, "AXPress")
            .map_err(|err| {
                Refusal::uncertain(format!("pressing the menu item failed with AX error {err}"))
            })
        },
        |before| dismiss_popup_menu(element, pid, before),
    )?;
    if commit == MenuCommit::LeftOpen {
        return Err(menu_left_open(value));
    }
    let sent = chosen_by("AXPress on its menu item");
    Ok(match commit {
        MenuCommit::Selected => field.shown(sent, "the popup shows the chosen item"),
        MenuCommit::Unconfirmed => sent.note("The popup's selection could not be confirmed."),
        MenuCommit::Opened | MenuCommit::Closed | MenuCommit::LeftOpen => sent,
    })
}

fn menu_left_open(option: &str) -> Refusal {
    Refusal::uncertain(format!("chose \"{option}\", but {MENU_LEFT_OPEN}"))
        .reason("popup_menu_left_open")
}

/// Read an opening menu into `options` until it lists `value` or stops changing. A closed Chromium
/// popup lists only the selected item.
fn await_popup_options(
    popup: AXUIElementRef,
    value: &str,
    opened_menu: bool,
    options: &mut Vec<PopupOption>,
) {
    let closed = if !opened_menu {
        Vec::new()
    } else {
        option_pairs(options)
    };
    let mut last = Vec::new();
    let mut unchanged_since = Instant::now();
    let deadline = unchanged_since + POPUP_OPEN_TIMEOUT;
    wait_for_ax(deadline, || {
        *options = popup_options(popup);
        let seen = option_pairs(options);
        if matching_option(&seen, value).is_some() {
            return Some(());
        }
        let filled = !seen.is_empty() && seen != closed;
        if seen != last {
            unchanged_since = Instant::now();
            last = seen;
        }
        (filled && unchanged_since.elapsed() >= POPUP_STABLE).then_some(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::protocol::ToolResult;
    use std::cell::{Cell, RefCell};

    /// A wait for an app that never sends a notice.
    fn silent() -> AxWait<'static> {
        AxWait::arm(0, &[])
    }

    #[test]
    fn an_unknown_option_is_a_bad_argument_that_names_the_options() {
        for (titles, said) in [
            (&["Low", "High"][..], r#"the options are ["Low", "High"]"#),
            (&[][..], "lists no options"),
        ] {
            let refusal = serde_json::to_value(ToolResult::from(no_such_option("Mid", titles)));
            let refusal = refusal.unwrap();
            let facts = &refusal["structuredContent"];
            assert_eq!(facts["code"], "invalid_arguments");
            assert_eq!(facts["reason"], "option_not_found");
            let text = refusal["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(said), "{text}");
        }
    }

    #[test]
    fn a_menu_that_will_not_close_is_an_uncertain_choice() {
        let refusal = serde_json::to_value(ToolResult::from(menu_left_open("plus"))).unwrap();
        assert_eq!(
            refusal["structuredContent"]["reason"],
            "popup_menu_left_open"
        );
        let text = refusal["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("chose \"plus\""), "{text}");
        assert!(text.contains("menu is still open"), "{text}");
    }

    #[test]
    fn typing_the_title_chooses_the_first_item_that_starts_with_it() {
        let items = ["Low", "High", "High priority", "Office Supplies"];
        // An inactive app ignores type-select.
        for (active, posts, wanted, shown) in [
            (true, true, "office supplies", Ok("Office Supplies")),
            // Typing stops before a space, which would open the menu.
            (true, true, "High priority", Err("High")),
            (false, true, "High", Err("Low")),
            (true, false, "High", Err("Low")),
        ] {
            let typed = RefCell::new(String::new());
            let press = |key| {
                anyhow::ensure!(posts, "post failed");
                typed.borrow_mut().push(key);
                Ok(())
            };
            let read = || {
                let typed = typed.borrow().to_lowercase();
                let starts = |item: &&&str| item.to_lowercase().starts_with(&typed);
                let chosen = items.iter().find(starts).filter(|_| active);
                chosen.unwrap_or(&"Low").to_string()
            };
            let keys = type_select_keys(wanted);
            let result = run_type_select(wanted, &keys, press, read, &silent(), Duration::ZERO);
            let expected = shown.map(str::to_owned).map_err(|shown| {
                let shown = shown.into();
                TypeSelectMiss::NotChosen { shown }
            });
            assert_eq!(result, expected);
            assert!(!typed.borrow().contains(' '));
        }
        assert!(type_select_keys("   ").is_empty());
    }

    /// The app is told it is active only when it does not count itself so, and
    /// what was told is undone when it does not follow or shows a window.
    #[test]
    fn an_inactive_app_is_activated_for_the_typing_only() {
        struct Undo<'a>(&'a Cell<u32>);
        impl Drop for Undo<'_> {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        // Active already, what an activation does (`None`: not posted) and
        // whether the app then shows a panel.
        let run = |active, follows: Option<bool>, panel| {
            let (told, undone) = (Cell::new(false), Cell::new(0));
            let now = || active || (told.get() && follows == Some(true));
            let guard = ensure_counts_itself_active(
                now,
                || {
                    told.set(true);
                    follows.map(|_| Undo(&undone))
                },
                || vec![1, if panel && now() { 7 } else { 1 }],
                Duration::ZERO,
            );
            let held = guard.map(|guard| (guard.is_some(), undone.get()));
            (held, told.get(), undone.get())
        };
        assert_eq!(run(true, None, false), (Ok((false, 0)), false, 0));
        // Held while the guard lasts.
        assert_eq!(run(false, Some(true), false), (Ok((true, 0)), true, 1));
        let refused = |miss, undone| (Err(miss), true, undone);
        let inactive = TypeSelectMiss::AppNotActive;
        assert_eq!(run(false, Some(false), false), refused(inactive, 1));
        let inactive = TypeSelectMiss::AppNotActive;
        assert_eq!(run(false, None, false), refused(inactive, 0));
        let panel = TypeSelectMiss::ActivationShowedWindows;
        assert_eq!(run(false, Some(true), true), refused(panel, 1));
    }

    #[test]
    fn a_child_role_that_cannot_be_read_counts_as_a_menu() {
        for role in [None, Some(""), Some("AXMenu"), Some("AXMenuItem")] {
            assert!(counts_as_menu(role), "{role:?}");
        }
        assert!(!counts_as_menu(Some("AXStaticText")));
    }

    #[test]
    fn an_option_matches_by_title_or_value_ignoring_case_and_space() {
        let options = [("Closed", ""), ("Duplicate of", "dup")];
        let options = options.map(|(title, value)| (title.into(), value.into()));
        assert_eq!(matching_option(&options, "  closed "), Some(0));
        assert_eq!(matching_option(&options, "DUP"), Some(1));
        assert_eq!(matching_option(&options, "Pending"), None);
    }

    #[test]
    fn page_drawn_dropdown_and_child_probe_short_circuit_on_cancel_or_deadline() {
        let pid = std::process::id() as i32;
        let app = Ax::app(pid).expect("self AXUIElement");
        let cancelled = AtomicBool::new(true);
        let active = AtomicBool::new(false);
        let expired = Instant::now() - Duration::from_millis(10);
        let future = Instant::now() + Duration::from_secs(5);

        assert!(popup_has_menu_children_within(
            *app,
            Some(future),
            Some(&cancelled)
        ));
        assert!(popup_has_menu_children_within(
            *app,
            Some(expired),
            Some(&active)
        ));
        assert!(!is_page_drawn_dropdown_within(
            pid,
            *app,
            Some(future),
            Some(&cancelled)
        ));
        assert!(!is_page_drawn_dropdown_within(
            pid,
            *app,
            Some(expired),
            Some(&active)
        ));
    }
}
