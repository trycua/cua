// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    desktop_state::{spawn_blocking, DesktopMode, Dispatch},
    os::{Attempt, DeliveryOutcome, Effect, Menu, Refusal, RefusalCode},
};

use cua_driver_core::os::{act, Sent};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

pub(crate) mod equivalent;
pub(crate) mod raise;

use super::{
    foreground::{Front, Guard},
    key_scope,
    refuse::windowserver_connection_refusal,
    Native,
};
use crate::ax::bindings::{
    ax_get_window_id, copy_action_names, copy_bool_attr, copy_children, copy_element_attr,
    copy_string_attr, listed_window, perform_action, set_bool_attr_true, window_of_app, AXError,
    AXUIElementRef, Ax,
};
use crate::ax::exact_target::{owning_window_id_with_timeout, AxWindowId};
use crate::ax::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS;
use crate::events::AxWait;
use crate::input::ax_actions::{
    settle_opened_menu, wait_for_ax, wait_for_focus, wait_for_new_menus_closed, watch_window,
    AfterPress, MENU_SETTLE,
};
use crate::input::skylight::ACTIVATION_SIGNALS;
use equivalent::{copy_cmd_modifiers, item_matches_combo, semantic_items, Combo, MAX_ITEMS};

/// The path can't be followed.
fn refusal(detail: impl Into<std::borrow::Cow<'static, str>>) -> Refusal {
    Refusal::new(RefusalCode::MenuPathUnavailable, detail)
}

/// macOS keeps the item disabled while its app is in the background.
const MENU_ITEM_DISABLED: &str = "menu_item_disabled";

const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// `element` with the walker's messaging timeout, so an app that stops
/// answering cannot hold a menu read for the system default.
fn bounded(element: Ax) -> Ax {
    element.set_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
    element
}

fn app_element(pid: i32) -> Result<Ax, Refusal> {
    Ax::app(pid)
        .map(bounded)
        .ok_or_else(|| refusal("the app does not answer accessibility requests"))
}

/// A menu title as paths compare it: trimmed, with three periods read as macOS's ellipsis.
fn menu_title_key(title: &str) -> String {
    title.trim().replace("...", "\u{2026}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleMatch {
    One(usize),
    Ambiguous,
    None,
}

/// Find a path segment among the titles of one level: exact first, then ignoring case. A looser
/// guess would run a different command.
fn pick_title(titles: &[String], segment: &str) -> TitleMatch {
    let wanted = menu_title_key(segment);
    let pick = |same: &dyn Fn(&str) -> bool| {
        let mut hits = titles
            .iter()
            .enumerate()
            .filter(|(_, title)| same(&menu_title_key(title)))
            .map(|(index, _)| index);
        match (hits.next(), hits.next()) {
            (Some(index), None) => TitleMatch::One(index),
            (Some(_), Some(_)) => TitleMatch::Ambiguous,
            _ => TitleMatch::None,
        }
    };
    match pick(&|title| title == wanted) {
        TitleMatch::None => {
            let wanted = wanted.to_lowercase();
            pick(&|title| title.to_lowercase() == wanted)
        }
        found => found,
    }
}

/// Most items a missed segment lists, so a long menu cannot flood the reply.
const MAX_LISTED_TITLES: usize = 40;

/// Lists the items that are there, so the next call can use the real title without a tree read.
fn missing_segment(depth: usize, prefix: &[String], titles: &[String]) -> Refusal {
    let wanted = &prefix[depth];
    let location = if depth == 0 {
        "in the menu bar".to_owned()
    } else {
        format!("under \"{}\"", prefix[..depth].join(" > "))
    };
    let mut items: Vec<&str> = titles
        .iter()
        .map(|title| title.trim())
        .filter(|title| !title.is_empty())
        .collect();
    items.dedup();
    if items.is_empty() {
        return refusal(format!(
            "\"{wanted}\" was not found {location}, which lists no titled items while it is closed"
        ));
    }
    let more = items.len().saturating_sub(MAX_LISTED_TITLES);
    let listed = items
        .iter()
        .take(MAX_LISTED_TITLES)
        .map(|title| format!("\"{title}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    refusal(format!(
        "\"{wanted}\" was not found {location}. Items there: {listed}{more}"
    ))
}

#[derive(Clone)]
struct Shortcut {
    combo: Combo,
    original: Ax,
}

// AppKit validates a closed menu after focus changes. A different item can take the
// shortcut, so only follow a dynamic title on the original item, or an added ellipsis.
fn pick_shortcut(
    titles: &[String],
    segment: &str,
    matches: impl Fn(usize) -> Option<bool>,
    same_item: impl Fn(usize) -> bool,
) -> TitleMatch {
    let mut hit = None;
    let mut uncertain = false;
    for index in 0..titles.len() {
        match matches(index) {
            Some(true) if hit.is_some() || uncertain => return TitleMatch::Ambiguous,
            Some(true) => hit = Some(index),
            Some(false) => {}
            None if hit.is_some() => return TitleMatch::Ambiguous,
            None => uncertain = true,
        }
    }
    match hit {
        Some(index)
            if adds_ellipsis(segment, &titles[index])
                || (same_item(index) && !titles[index].trim().is_empty()) =>
        {
            TitleMatch::One(index)
        }
        _ => TitleMatch::None,
    }
}

fn adds_ellipsis(previous: &str, current: &str) -> bool {
    let previous = menu_title_key(previous);
    !previous.is_empty()
        && !previous.ends_with('…')
        && menu_title_key(current).strip_suffix('…') == Some(previous.as_str())
}

/// The item at `prefix` in the live menu bar of `app`. Every hop resolves from
/// the app root again, because opening a menu can replace its AX objects.
unsafe fn resolve_prefix(
    app: &Ax,
    prefix: &[String],
    shortcut: Option<&Shortcut>,
) -> Result<Ax, Refusal> {
    if prefix.is_empty() {
        return Err(refusal("the path is empty"));
    }
    let mut current = copy_element_attr(**app, "AXMenuBar")
        .map(bounded)
        .ok_or_else(|| refusal("the app has no menu bar"))?;
    for (depth, segment) in prefix.iter().enumerate() {
        let mut children = semantic_items(*current);
        let titles: Vec<String> = children
            .iter()
            .map(|child| copy_string_attr(**child, "AXTitle").unwrap_or_default())
            .collect();
        let picked = match (pick_title(&titles, segment), shortcut) {
            (TitleMatch::None, Some(shortcut))
                if depth + 1 == prefix.len() && children.len() <= MAX_ITEMS =>
            {
                pick_shortcut(
                    &titles,
                    segment,
                    |i| {
                        children[i].set_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
                        item_matches_combo(*children[i], &shortcut.combo)
                    },
                    |i| children[i] == shortcut.original,
                )
            }
            (picked, _) => picked,
        };
        current = match picked {
            TitleMatch::One(index) => children.swap_remove(index),
            TitleMatch::Ambiguous => {
                return Err(refusal(format!("several items are called \"{segment}\"")))
            }
            TitleMatch::None => return Err(missing_segment(depth, prefix, &titles)),
        };
    }
    Ok(bounded(current))
}

/// What the last menu press of a path can still do to the menus on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuPress {
    /// Its menu was given time to open.
    Settled,
    /// It opens a menu and reported an error, but can still open it.
    MayOpen,
    /// It chose the final item, which closes the menus.
    Closing,
}

impl MenuPress {
    /// Whether `open` menu windows are what this press leads to.
    fn led_to(self, open: usize) -> bool {
        match self {
            Self::Settled => true,
            Self::MayOpen => open > 0,
            Self::Closing => open == 0,
        }
    }
}

/// Cancel the menu a path opened from the menu bar item `top`, and read the result back from
/// WindowServer. Menus in `menus_before` do not count.
unsafe fn close_opened_menu(
    app: &Ax,
    pid: i32,
    top: &str,
    menus_before: &[u32],
    last: MenuPress,
) -> Option<bool> {
    let open = || crate::windows::new_menu_windows(pid, menus_before);
    // A cancel sent before a late menu opens closes nothing, and one sent while
    // the chosen item still closes the menu could abort the choice.
    wait_for_ax(Instant::now() + MENU_SETTLE, || {
        open().is_none_or(|open| last.led_to(open)).then_some(())
    });
    if open()? == 0 {
        return Some(true);
    }
    let Ok(item) = resolve_prefix(app, std::slice::from_ref(&top.to_owned()), None) else {
        return Some(false);
    };
    for child in copy_children(*item).into_iter().map(bounded) {
        if copy_string_attr(*child, "AXRole").as_deref() == Some("AXMenu") {
            let _ = perform_action(*child, "AXCancel");
        }
    }
    wait_for_new_menus_closed(pid, menus_before)
}

/// The refusal for a path that failed after pressing a menu item, saying
/// whether the menu it opened was seen to close.
fn failure_after_press(error: Refusal, top: &str, closed: Option<bool>) -> Refusal {
    let uncertain = error
        .fault()
        .is_some_and(|fault| fault.effect == Effect::Uncertain);
    let error = if uncertain {
        error
    } else {
        error.effect(Effect::Failed)
    };
    match closed {
        Some(true) => error,
        Some(false) | None => error.beside(open_menu_warning(top)),
    }
}

/// The item took the action and answered with an error.
fn press_failed(error: AXError) -> Refusal {
    refusal(format!("the menu item answered AX error {error}")).effect(Effect::Uncertain)
}

fn choose_action(actions: &[String], final_segment: bool) -> Option<&'static str> {
    let supports = |name: &str| actions.iter().any(|action| action == name);
    let order: &[&str] = if final_segment {
        &["AXPress", "AXPick", "AXConfirm"]
    } else {
        &["AXPress", "AXPick", "AXShowMenu", "AXOpen"]
    };
    order.iter().copied().find(|action| supports(action))
}

unsafe fn invoke_path(pid: i32, path: &[String]) -> Result<(), Refusal> {
    let app = app_element(pid)?;
    // Whether this call pressed a menu item (a press that reports an error
    // can still open its menu), so a failure must close what it opened.
    let mut pressed = false;
    let mut last = MenuPress::Settled;
    // Unreadable now counts every menu window later as this call's, which can
    // only make the closed claim more cautious.
    let menus_before = crate::windows::menu_window_ids(pid).unwrap_or_default();
    let result = (|| {
        for depth in 0..path.len() {
            let target = resolve_prefix(&app, &path[..=depth], None)?;
            if copy_bool_attr(*target, "AXEnabled") == Some(false) {
                return Err(refusal(format!("\"{}\" is disabled", path[depth])));
            }
            let action = choose_action(&copy_action_names(*target), depth + 1 == path.len())
                .ok_or_else(|| refusal(format!("\"{}\" takes no menu action", path[depth])))?;
            pressed = true;
            let hop = depth + 1 != path.len();
            last = if hop {
                MenuPress::MayOpen
            } else {
                MenuPress::Closing
            };
            let open = hop.then(|| crate::windows::menu_window_ids(pid).unwrap_or_default());
            let step = if hop {
                AfterPress::Immediate
            } else {
                AfterPress::command(&target, &menus_before)
            };
            step.press(pid, &target, action).map_err(press_failed)?;
            if let Some(open) = open {
                settle_opened_menu(pid, &open, || {
                    resolve_prefix(&app, &path[..=depth + 1], None)
                        .is_ok_and(|next| copy_bool_attr(*next, "AXEnabled") != Some(false))
                });
                last = MenuPress::Settled;
            }
        }
        Ok(())
    })();

    // While an app tracks a menu left open, its next menu command does nothing.
    result.map_err(|error| {
        if !pressed {
            return error;
        }
        let closed = close_opened_menu(&app, pid, &path[0], &menus_before, last);
        failure_after_press(error, &path[0], closed)
    })
}

/// Whether `window_id`'s process is in front. AppKit's view can lag, so WindowServer is asked
/// first.
fn app_is_front(pid: i32, window_id: u32) -> bool {
    crate::input::skylight::front_process_matches(pid, window_id)
        .unwrap_or_else(|| crate::apps::frontmost_pid_fresh() == Some(pid))
}

fn frontmost_app() -> Option<i32> {
    crate::windows::on_screen_descriptions()
        .into_iter()
        .find(|window| {
            window.layer == 0
                && crate::input::skylight::front_process_matches(window.pid, window.window_id)
                    == Some(true)
        })
        .map(|window| window.pid)
        .or_else(crate::apps::frontmost_pid_fresh)
}

/// Raise one window and make it main and focused. The writes are best-effort,
/// for apps that expose only some of the attributes.
fn focus_ax_window(pid: i32, window_id: u32) -> Result<(), Refusal> {
    let app = app_element(pid)?;
    unsafe {
        let target = listed_window(*app, window_id)
            .map(bounded)
            .ok_or_else(|| not_in_front(window_id, "accessibility does not list it"))?;
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        let _ = perform_action(*target, "AXRaise");
        let _ = set_bool_attr_true(*target, "AXMain");
        let _ = set_bool_attr_true(*target, "AXFocused");
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
    }
    Ok(())
}

fn not_in_front(window_id: u32, why: &str) -> Refusal {
    Refusal::new(
        RefusalCode::ForegroundUnavailable,
        format!("window {window_id} did not come to the front: {why}"),
    )
}

/// Make one exact window key before its menus are read. Activation alone can leave the window
/// non-key, and macOS then disables contextual commands such as Move & Resize.
fn focus_exact_window(pid: i32, window_id: u32) -> Result<(), Refusal> {
    watch_window(pid, window_id);
    let wait = AxWait::arm(pid, ACTIVATION_SIGNALS);
    if !crate::input::skylight::make_exact_window_key(pid, window_id) {
        if !app_is_front(pid, window_id) && !crate::apps::activate_pid(pid) {
            return Err(not_in_front(window_id, "its app could not be activated"));
        }
        // Both views of the front app must have followed the activation.
        wait_for_ax(Instant::now() + Duration::from_millis(120), || {
            (app_is_front(pid, window_id) && crate::apps::frontmost_pid_fresh() == Some(pid))
                .then_some(())
        });
    }

    // An embedded driver raises its own window on AppKit's main queue; see `ax::main_thread`.
    crate::ax::main_thread::run_ax_mutation(pid, MAIN_QUEUE_TIMEOUT, move || {
        focus_ax_window(pid, window_id)
    })
    .unwrap_or_else(|error| {
        Err(not_in_front(
            window_id,
            &format!("the host's main queue: {error}"),
        ))
    })?;

    // AXFocusedWindow can lead the `isKeyWindow` that menu validation reads, so the pair must hold
    // after the app announced it, or for a while when it announced nothing.
    let ms = Duration::from_millis;
    let ready = || {
        app_is_front(pid, window_id)
            && crate::ax::bindings::focused_window_id_of_pid(pid)
                .is_some_and(|window| window.own == window_id)
    };
    if !wait_for_focus(ms(800), ms(120), Some(&wait), ready) {
        return Err(not_in_front(window_id, "it did not stay key and frontmost"));
    }
    Ok(())
}

/// Whether the menu levels are opened in front. Raising a window on another Space switches the
/// user's Space (#4635), so that one takes the background route.
fn takes_foreground_route(app_in_front: bool, window_on_current_space: Option<bool>) -> bool {
    app_in_front && window_on_current_space != Some(false)
}

/// Whether the window that was key comes back. Within the app it does not once a command went out:
/// AppKit runs some actions later, against the window that is key then (TextEdit's Save).
fn restores_prior_window(
    prior_pid: i32,
    prior_window_id: Option<u32>,
    target_pid: i32,
    target_window_id: u32,
    dispatched: bool,
) -> bool {
    prior_pid != target_pid || (!dispatched && prior_window_id != Some(target_window_id))
}

/// The item could not be invoked with its app in the background. Activating
/// the app would take the user's front window, so this refuses.
fn background_unavailable(detail: String) -> Refusal {
    Refusal::background(detail).reason(MENU_ITEM_DISABLED)
}

fn save_failure(message: &str, refusal: crate::apple_events::ScriptRefusal) -> Refusal {
    let detail = format!("{message}, and saving by script failed: {}", refusal.reason);
    match refusal.code {
        "automation_consent_required" | "save_unconfirmed" | "automation_timeout" => {
            super::refuse::script_refused(refusal.code, detail)
        }
        _ => background_unavailable(detail),
    }
}

/// Why a background menu item could not be pressed.
#[derive(Debug)]
enum BackgroundPressError {
    /// macOS keeps the item disabled while the app is in the background.
    Disabled {
        message: String,
        is_save: bool,
    },
    Other(Refusal),
    /// The requested window is not the app's menu context, which is this.
    UnboundWindow(MenuContext),
    /// The requested window could not be confirmed as the app's key window
    /// before the command; `key` is the app's focused window then.
    KeyNotConfirmed {
        reason: String,
        key: Option<u32>,
    },
}

impl From<Refusal> for BackgroundPressError {
    fn from(refusal: Refusal) -> Self {
        Self::Other(refusal)
    }
}

/// Make `window_id` the app's key window. The scope hands key back unless the command went out.
fn make_menu_window_key(
    pid: i32,
    window_id: u32,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, BackgroundPressError> {
    if frontmost_app() == Some(pid) {
        return Ok(None);
    }
    let context = MenuContext::of_pid(pid);
    match context.status(window_id) {
        MenuWindowStatus::Confirmed { .. } => return Ok(None),
        // An attached modal sheet holds focus over this window; refuse without
        // posting key-window records that cannot move key off the sheet.
        MenuWindowStatus::BlockedBySheet { .. } => {
            return Err(BackgroundPressError::UnboundWindow(context))
        }
        MenuWindowStatus::Other => {}
    }
    admit()?;
    key_scope::key_scope(pid, Some(window_id)).map_err(|err| {
        // The activation record may have gone out before the window was refused as key.
        defocus_if_still_background(pid, window_id);
        match err {
            key_scope::KeyScopeErr::Stopped(refusal) => BackgroundPressError::Other(refusal),
            key_scope::KeyScopeErr::Unconfirmed(reason) => BackgroundPressError::KeyNotConfirmed {
                reason,
                key: crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.own),
            },
        }
    })
}

/// Whether the call still lasts, asked before each change to the app.
fn admit() -> Result<(), BackgroundPressError> {
    Dispatch::current()
        .admit()
        .map_err(|error| Refusal::from(error).into())
}

/// What the background route knows about the pressed item.
#[derive(Debug, Clone, Copy)]
struct PressedItem {
    is_save: bool,
    /// The item was pressed from its opened menu, not resolved without one.
    opened_menus: bool,
}

/// Whether a menu item's key equivalent is plain Command-S, the Save
/// shortcut in every language.
unsafe fn item_is_save(item: AXUIElementRef) -> bool {
    copy_string_attr(item, "AXMenuItemCmdChar").is_some_and(|ch| ch.eq_ignore_ascii_case("s"))
        && copy_cmd_modifiers(item) == Some(0)
}

/// How long a disabled item gets to enable after its window becomes key, and
/// how often it is re-read.
const ENABLE_WAIT: Duration = Duration::from_millis(600);
const ENABLE_POLL: Duration = Duration::from_millis(40);

/// How a requested window compares with the app's live focused/main context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MenuWindowStatus {
    /// It is focused and main, or the focused sheet of the main window.
    Confirmed { is_sheet: bool },
    /// `requested` is the parent window or an enclosing sheet modal-blocked by
    /// the focused attached `AXSheet` of `AXMainWindow`.
    BlockedBySheet { focused: u32, main: u32 },
    /// Another window holds focus, focused/main disagree without a verified
    /// sheet-to-main parent chain, or either attribute could not be read.
    Other,
}

/// The app's live `AXFocusedWindow` and `AXMainWindow`. AppKit resolves
/// document menus against them, not against the ID a caller supplies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MenuContext {
    focused: Option<AxWindowId>,
    main: Option<u32>,
}

impl MenuContext {
    fn of_pid(pid: i32) -> Self {
        app_element(pid).map_or(Self::default(), |app| unsafe { Self::read(&app) })
    }

    unsafe fn read(app: &Ax) -> Self {
        let window = |name| copy_element_attr(**app, name).map(bounded);
        let main = window("AXMainWindow").and_then(|window| ax_get_window_id(*window));
        let focused = window("AXFocusedWindow").and_then(|window| {
            resolve_focused_menu_window(ax_get_window_id(*window), main, || {
                owning_window_id_with_timeout(*window, AX_MESSAGING_TIMEOUT_SECONDS)
            })
        });
        Self { focused, main }
    }

    /// The one window a menu command acts on: focused and main, or the focused sheet of the main
    /// window, whose parent AppKit keeps main. Any other mismatch is `None`.
    fn confirmed(self) -> Option<u32> {
        let (focused, main) = (self.focused?, self.main?);
        (focused.root == main).then_some(focused.own)
    }

    fn status(self, requested: u32) -> MenuWindowStatus {
        let (Some(focused), Some(main), Some(confirmed)) =
            (self.focused, self.main, self.confirmed())
        else {
            return MenuWindowStatus::Other;
        };
        let is_sheet = focused.own != focused.root;
        if confirmed == requested {
            MenuWindowStatus::Confirmed { is_sheet }
        } else if is_sheet && focused.is(requested) {
            MenuWindowStatus::BlockedBySheet {
                focused: focused.own,
                main,
            }
        } else {
            MenuWindowStatus::Other
        }
    }

    /// A focused sheet is its own context, and its blocked parent is none (#10054).
    fn require(self, requested: u32) -> Result<(), BackgroundPressError> {
        if self.confirmed() == Some(requested) {
            Ok(())
        } else {
            Err(BackgroundPressError::UnboundWindow(self))
        }
    }
}

/// `AXFocusedWindow` against `AXMainWindow`. A sheet without a known owner keeps its own id.
fn resolve_focused_menu_window(
    own: Option<u32>,
    main: Option<u32>,
    resolve_owner: impl FnOnce() -> Option<AxWindowId>,
) -> Option<AxWindowId> {
    let own = own?;
    if main.is_none() || main == Some(own) {
        return Some(AxWindowId::window(own));
    }
    // Only walk AXSheet ancestry when focused and main disagree.
    let resolved = resolve_owner()
        .filter(|id| id.own == own)
        .unwrap_or_else(|| AxWindowId::window(own));
    Some(resolved)
}

/// Inspect `pid`'s live focused/main menu context for `window_id` under
/// bounded AX timeouts.
pub(super) fn live_menu_window_status(pid: i32, window_id: u32) -> MenuWindowStatus {
    MenuContext::of_pid(pid).status(window_id)
}

/// Build the `window_not_key` refusal for a window modal-blocked by a focused
/// attached sheet without issuing key-window or focus mutations first.
pub(super) async fn refuse_blocked_by_sheet(
    pid: i32,
    requested: u32,
    focused_sheet: u32,
    main: u32,
) -> Refusal {
    let context = MenuContext {
        focused: Some(AxWindowId::sheet(focused_sheet, main)),
        main: Some(main),
    };
    refuse_unbound_window(pid, requested, context).await
}

async fn refuse_unbound_window(pid: i32, requested: u32, context: MenuContext) -> Refusal {
    let off_space = spawn_blocking(move || {
        crate::windows::window_on_current_space_by_id(requested) == Some(false)
    })
    .await
    .unwrap_or(false);
    unbound_menu_window(pid, requested, context, off_space)
}

/// A window on another Space takes the same route in the foreground, so nothing else is
/// recommended.
fn unbound_menu_window(pid: i32, requested: u32, context: MenuContext, off_space: bool) -> Refusal {
    let confirmed = context.confirmed();
    let sheet = confirmed.filter(|key| context.main.is_some_and(|main| main != *key));
    let why = if off_space {
        "it is on another Space, which only bring_to_front switches to".to_owned()
    } else if let Some(sheet) = sheet {
        format!("its attached sheet, window {sheet}, holds the keyboard")
    } else {
        "the app has another document window in use".to_owned()
    };
    let refused = window_not_key(pid, requested, &why, confirmed);
    if off_space {
        refused
    } else {
        refused.escalate(EscalationKind::RetryWithForegroundDelivery)
    }
}

/// Names the app's key window, whose menus work in the background.
fn window_not_key(pid: i32, requested: u32, why: &str, key: Option<u32>) -> Refusal {
    let key = key
        .filter(|key| *key != requested)
        .map(|key| format!("; the app's key window is {key}"))
        .unwrap_or_default();
    Refusal::new(
        RefusalCode::BackgroundUnavailable,
        format!("the menus do not act on window {requested}: {why}{key}"),
    )
    .reason(key_scope::WINDOW_NOT_KEY)
    .target(pid as u32, u64::from(requested))
}

/// One menu command for a background app, on the blocking pool.
struct BackgroundMenu<'a> {
    app: Ax,
    pid: i32,
    window_id: u32,
    path: &'a mut [String],
    shortcut: Option<&'a Shortcut>,
    /// The last press on a menu level or the item in an opened menu.
    last: MenuPress,
}

impl BackgroundMenu<'_> {
    unsafe fn require_context(&self) -> Result<(), BackgroundPressError> {
        MenuContext::read(&self.app).require(self.window_id)
    }

    unsafe fn resolve(&self) -> Result<Ax, Refusal> {
        resolve_prefix(&self.app, self.path, self.shortcut)
    }

    /// Resolve the path from the live menu bar and press its item. AppKit keeps most items of a
    /// background app disabled until its key window is set and their menu opens, so for a disabled
    /// one the window is made key and the levels above are opened. `menu_left_open`: one could not
    /// be confirmed closed.
    unsafe fn run(
        &mut self,
        menu_left_open: &mut bool,
    ) -> Result<PressedItem, BackgroundPressError> {
        let (pid, window_id) = (self.pid, self.window_id);
        self.require_context()?;
        let target = self.resolve()?;
        let is_save = item_is_save(*target);
        // Whether the key-window records went out. One can have even when a later one failed.
        let mut primed = None;
        // Menu windows on screen before this call opened any, once it does.
        let mut menus_before: Option<Vec<u32>> = None;
        let result = (|| {
            let disabled = || copy_bool_attr(*target, "AXEnabled") == Some(false);
            if disabled() {
                // The lookup took several round trips, so the window must still be the menu
                // context.
                self.require_context()?;
                admit()?;
                let posted = crate::input::skylight::post_window_key_records(pid, None, window_id);
                primed = Some(posted);
                if posted {
                    wait_until_enabled(*target);
                }
            }
            let opened_menus = disabled();
            if !opened_menus {
                self.check_shortcut(&target)?;
                self.press(&target, &[])?;
            } else {
                if primed != Some(true) {
                    return Err(self.disabled(is_save));
                }
                // Never fix a mismatch by silently switching documents.
                self.require_context()?;
                let before =
                    menus_before.insert(crate::windows::menu_window_ids(pid).unwrap_or_default());
                if !self.press_in_opened_menus(before)? {
                    return Err(self.disabled(is_save));
                }
            }
            Ok(PressedItem {
                is_save,
                opened_menus,
            })
        })();
        if let Some(before) = menus_before {
            // A successful press already waited for dismissal. Never send
            // AXCancel after it, even if the application is slow to close.
            *menu_left_open = if result.is_ok() {
                crate::windows::new_menu_windows(pid, &before) != Some(0)
            } else {
                close_opened_menu(&self.app, pid, &self.path[0], &before, self.last) != Some(true)
            };
        }
        if primed.is_some() {
            // The app still believes it is active. It must have handled the press before it is told
            // otherwise.
            crate::ax::bindings::main_thread_turn(pid, ENABLE_POLL);
            defocus_if_still_background(pid, window_id);
        }
        result
    }

    fn disabled(&self, is_save: bool) -> BackgroundPressError {
        BackgroundPressError::Disabled {
            message: format!(
                "\"{}\" is disabled while the app is in the background",
                self.path.join(" > ")
            ),
            is_save,
        }
    }

    /// A rename during validation must pass the same lookup as one before it.
    unsafe fn check_shortcut(&mut self, item: &Ax) -> Result<(), BackgroundPressError> {
        let Some(shortcut) = self.shortcut else {
            return Ok(());
        };
        let changed = || {
            BackgroundPressError::Other(refusal("the menu item or its shortcut changed meanwhile"))
        };
        let title = copy_string_attr(**item, "AXTitle").ok_or_else(changed)?;
        if item_matches_combo(**item, &shortcut.combo) != Some(true) {
            return Err(changed());
        }
        let last = self.path.last().ok_or_else(changed)?;
        if menu_title_key(last).to_lowercase() != menu_title_key(&title).to_lowercase() {
            // Another item can acquire the shortcut while this one is enabling,
            // so the lookup must still find this item alone.
            let unique = self.resolve().is_ok_and(|found| found == *item);
            if !unique || copy_bool_attr(**item, "AXEnabled") != Some(true) {
                return Err(changed());
            }
            if let Some(last) = self.path.last_mut() {
                *last = title;
            }
        }
        Ok(())
    }

    /// Press the final item. The window context is read again right before it.
    unsafe fn press(&self, item: &Ax, before: &[u32]) -> Result<(), BackgroundPressError> {
        let action = choose_action(&copy_action_names(**item), true)
            .ok_or_else(|| refusal("the menu item takes no menu action"))?;
        let command = AfterPress::command(item, before);
        self.require_context()?;
        admit()?;
        command
            .press(self.pid, item, action)
            .map_err(press_failed)?;
        Ok(())
    }

    /// Open each level above the item, wait until it is enabled, and press it. `Ok(false)` when it,
    /// or a level above it, stays disabled; the caller closes what is left open.
    unsafe fn press_in_opened_menus(
        &mut self,
        before: &[u32],
    ) -> Result<bool, BackgroundPressError> {
        for depth in 0..self.path.len().saturating_sub(1) {
            let level = resolve_prefix(&self.app, &self.path[..=depth], None)?;
            let is_menu = opens_menu(*level);
            let disabled = || is_menu && copy_bool_attr(*level, "AXEnabled") == Some(false);
            // In an opened menu AppKit has validated `level`, but a focus mismatch must still say
            // `window_not_key`. A menu bar item counts as disabled only once opening it fails.
            if depth > 0 && disabled() {
                self.require_context()?;
                return Ok(false);
            }
            // Opening a menu can replace its children: a same-titled command in its place is never
            // pressed.
            let mut opened = false;
            let open = crate::windows::menu_window_ids(self.pid).unwrap_or_default();
            if is_menu {
                let action = choose_action(&copy_action_names(*level), false);
                self.require_context()?;
                self.last = MenuPress::MayOpen;
                admit()?;
                opened = action.is_some_and(|action| {
                    AfterPress::Immediate
                        .press(self.pid, &level, action)
                        .is_ok()
                });
            }
            if !opened {
                if disabled() {
                    return Ok(false);
                }
                let level = &self.path[depth];
                let detail = format!("\"{level}\" could not be opened in the background");
                return Err(refusal(detail).into());
            }
            settle_opened_menu(self.pid, &open, || {
                let shortcut = self.shortcut.filter(|_| depth + 2 == self.path.len());
                resolve_prefix(&self.app, &self.path[..=depth + 1], shortcut)
                    .is_ok_and(|next| copy_bool_attr(*next, "AXEnabled") != Some(false))
            });
            self.last = MenuPress::Settled;
        }
        let item = self.resolve()?;
        wait_until_enabled(*item);
        // Before the shortcut check, which would call a renamed item that
        // stayed disabled changed.
        if copy_bool_attr(*item, "AXEnabled") == Some(false) {
            return Ok(false);
        }
        self.check_shortcut(&item)?;
        self.last = MenuPress::Closing;
        self.press(&item, before)?;
        Ok(true)
    }
}

unsafe fn wait_until_enabled(item: AXUIElementRef) {
    // An item that enables sends no notice of its own. The menu and window
    // events that come with it wake the read.
    wait_for_ax(Instant::now() + ENABLE_WAIT, || {
        (copy_bool_attr(item, "AXEnabled") != Some(false)).then_some(())
    });
}

/// Whether `item` opens a menu: a menu bar item, or a menu item that holds a
/// submenu.
unsafe fn opens_menu(item: AXUIElementRef) -> bool {
    match copy_string_attr(item, "AXRole").as_deref() {
        Some("AXMenuBarItem") => true,
        Some("AXMenuItem") => copy_children(item)
            .iter()
            .any(|child| copy_string_attr(**child, "AXRole").as_deref() == Some("AXMenu")),
        _ => false,
    }
}

/// Tell the app it is no longer active, unless it came to the front meanwhile.
fn defocus_if_still_background(pid: i32, window_id: u32) {
    if frontmost_app() != Some(pid) {
        crate::input::skylight::post_app_defocus_record(pid, window_id);
    }
}

/// The file behind a document window (its `AXDocument` URL), if any.
fn document_path_of_window(pid: i32, window_id: u32) -> Option<std::path::PathBuf> {
    let app = app_element(pid).ok()?;
    // `AXWindows` omits a window on another Space; the probe recovers it.
    let window = unsafe { window_of_app(*app, pid, window_id) }?;
    let url = unsafe { copy_string_attr(*window, "AXDocument") }?;
    crate::apple_events::file_url_to_path(&url)
}

/// Make the window key when asked and press the item.
fn press_in_background(
    pid: i32,
    window_id: u32,
    path: &mut [String],
    shortcut: Option<&Shortcut>,
    make_key: bool,
    menu_left_open: &mut bool,
) -> Result<PressedItem, BackgroundPressError> {
    watch_window(pid, window_id);
    let _key_focus = crate::key_focus_guard::KEY_FOCUS.protect(pid, None);
    let scope = if make_key {
        make_menu_window_key(pid, window_id)?
    } else {
        None
    };
    let result = app_element(pid).map_err(Into::into).and_then(|app| {
        let mut menu = BackgroundMenu {
            app,
            pid,
            window_id,
            path,
            shortcut,
            last: MenuPress::Settled,
        };
        unsafe { menu.run(menu_left_open) }
    });
    if let Some(scope) = scope {
        let posted = scope.posted_records();
        if result.is_ok() {
            scope.keep();
        } else {
            drop(scope);
        }
        if posted {
            // The key records include the activation record; tell the app
            // it is not active, as the enablement path does.
            crate::ax::bindings::main_thread_turn(pid, ENABLE_POLL);
            defocus_if_still_background(pid, window_id);
        }
    }
    result
}

/// Run a menu command without activating the app. A disabled Save goes through the app's scripting
/// interface (TextEdit disables it in the background), and a Save is verified on disk. `make_key`
/// makes the window key inside the app first and leaves it so, as a click would (CUA-1767).
async fn run_in_background(
    pid: i32,
    window_id: u32,
    mut path: Vec<String>,
    shortcut: Option<Shortcut>,
    make_key: bool,
) -> BackgroundRun {
    let document = spawn_blocking(move || document_path_of_window(pid, window_id))
        .await
        .ok()
        .flatten();
    let before = document
        .as_deref()
        .and_then(crate::apple_events::modified_time);
    let worker = spawn_blocking(move || {
        let mut menu_left_open = false;
        let result = press_in_background(
            pid,
            window_id,
            &mut path,
            shortcut.as_ref(),
            make_key,
            &mut menu_left_open,
        );
        (result, menu_left_open, path)
    });
    let (outcome, menu_left_open, path) = match worker.await {
        Ok(done) => done,
        Err(error) => {
            return BackgroundRun {
                result: Err(Refusal::task(error)),
                path: Vec::new(),
                menu_left_open: false,
            }
        }
    };
    let result = match (outcome, document) {
        (Ok(PressedItem { is_save: true, .. }), Some(file)) => {
            let saved = file.clone();
            let written = spawn_blocking(move || {
                crate::apple_events::wait_for_new_mtime(&saved, before, Duration::from_secs(2))
            })
            .await
            .unwrap_or(false);
            let (sent, file) = (sent(ActionTransport::MacosAxAction), file.display());
            // The file on disk is the proof, not the AX return code.
            Ok(if written {
                sent.verified(
                    EvidenceKind::ValueReadback,
                    format!("{file} was written to disk"),
                )
            } else {
                sent.evidence(
                    EvidenceKind::ValueReadback,
                    format!("{file} did not change on disk within 2 s"),
                )
            })
        }
        (Ok(PressedItem { opened_menus, .. }), _) => Ok(sent(ActionTransport::MacosAxAction)
            .evidence(
                EvidenceKind::NativeApiResult,
                if opened_menus {
                    "the menus above the item were opened, and it accepted the action"
                } else {
                    "the item accepted the action without opening its menu"
                },
            )),
        (
            Err(BackgroundPressError::Disabled {
                is_save: true,
                message,
            }),
            Some(file),
        ) => save_by_script(pid, file, &message).await,
        (Err(BackgroundPressError::Disabled { message, .. }), _) => {
            Err(background_unavailable(message))
        }
        (Err(BackgroundPressError::UnboundWindow(context)), _) => {
            Err(refuse_unbound_window(pid, window_id, context).await)
        }
        (Err(BackgroundPressError::KeyNotConfirmed { .. }), _)
            if crate::input::skylight::windowserver_connection_invalid() =>
        {
            Err(windowserver_connection_refusal(pid, Some(window_id)))
        }
        (Err(BackgroundPressError::KeyNotConfirmed { reason, key }), _) => {
            Err(window_not_key(pid, window_id, &reason, key)
                .escalate(EscalationKind::RetryWithForegroundDelivery))
        }
        (Err(BackgroundPressError::Other(refused)), _) => Err(refused),
    };
    BackgroundRun {
        result,
        path,
        menu_left_open,
    }
}

/// What a background menu command did. A menu it opened and could not confirm
/// closed takes the next input, whatever the command reports otherwise.
pub(super) struct BackgroundRun {
    pub(super) result: Result<DeliveryOutcome, Refusal>,
    /// The path as AppKit named its items while it validated them.
    pub(super) path: Vec<String>,
    pub(super) menu_left_open: bool,
}

impl BackgroundRun {
    /// Say beside the result what the caller must know first: `moved` names
    /// the element that got the keyboard focus for the command.
    pub(super) fn said(self, moved: Option<&str>) -> Result<DeliveryOutcome, Refusal> {
        let mut cautions = Vec::new();
        if self.menu_left_open {
            let top = self.path.first().map_or("", String::as_str);
            cautions.push(open_menu_warning(top));
        }
        if let Some(moved) = moved.filter(|_| self.result.is_err()) {
            cautions.push(format!(
                "The keyboard focus went to {moved} before the menu command"
            ));
        }
        if cautions.is_empty() {
            return self.result;
        }
        let caution = cautions.join(". ");
        match self.result {
            Ok(sent) => Ok(sent.note(format!("{caution}."))),
            Err(refusal) => Err(refusal.beside(caution)),
        }
    }
}

/// Save `file` through its app's scripting interface: the app keeps its Save
/// item disabled (`message`) while it is in the background.
async fn save_by_script(
    pid: i32,
    file: std::path::PathBuf,
    message: &str,
) -> Result<DeliveryOutcome, Refusal> {
    let app = crate::apps::get_app_name_for_pid(pid).unwrap_or_else(|| "the app".into());
    let (save_app, save_file) = (app.clone(), file.clone());
    let saved = spawn_blocking(move || {
        let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
        crate::apple_events::save_document(&bundle_id, &save_app, &save_file)
    })
    .await;
    let saved = match saved {
        Ok(Ok(saved)) => saved,
        Ok(Err(refusal)) => return Err(save_failure(message, refusal)),
        Err(error) => return Err(Refusal::task(error)),
    };
    let file = file.display();
    let on_disk = if saved.file_written {
        "was written to disk"
    } else {
        "already held the document's content"
    };
    Ok(sent(ActionTransport::MacosAppleEvent)
        .by(format!("a save through {app}'s scripting interface"))
        .verified(
            EvidenceKind::ValueReadback,
            format!("{app} reports no unsaved changes, and {file} {on_disk}"),
        ))
}

fn sent(transport: ActionTransport) -> DeliveryOutcome {
    DeliveryOutcome::sent(transport, ActualDelivery::Background)
}

/// What a caller must do about a menu this call opened from `top` and could
/// not confirm closed.
fn open_menu_warning(top: &str) -> String {
    format!(
        "The {top} menu this call opened may still be open: press escape on the window before \
         other input"
    )
}

impl Native {
    pub(super) async fn send_menu(&self, menu: Menu) -> Sent {
        let attempt = self.control_menu(&menu).await?;
        act::menu(self, menu, attempt, Self::menu_front, Self::fg_menu).await
    }

    /// Without activating the app, unless it is in front anyway.
    async fn control_menu(&self, menu: &Menu) -> Result<Attempt, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (pid, window_id) = native_target(menu)?;
        crate::security_prompt::refuse_pid(menu.prompt, pid)?;
        if crate::windows::describe_window(window_id).is_none_or(|w| w.pid != pid) {
            return Err(crate::windows::gone(window_id));
        }
        if DesktopMode::foreground() {
            return Ok(Attempt::Fallback);
        }
        let route = spawn_blocking(move || {
            let app_in_front = frontmost_app() == Some(pid);
            let on_current_space = crate::windows::window_on_current_space_by_id(window_id);
            let foreground = takes_foreground_route(app_in_front, on_current_space);
            (app_in_front, foreground)
        });
        let (app_in_front, foreground) = route.await.unwrap_or((false, false));
        if foreground {
            return Ok(Attempt::Fallback);
        }
        let path = menu.path.clone();
        let run = run_in_background(pid, window_id, path, None, !app_in_front).await;
        run.said(None).map(Attempt::Done)
    }

    fn menu_front(&self, menu: &Menu) -> Result<Front, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (pid, window) = native_target(menu)?;
        Ok(Front::Menu { pid, window })
    }

    /// Opens each menu level and presses the final item.
    fn fg_menu(&self, front: &Guard, menu: &Menu) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (pid, _) = native_target(menu)?;
        unsafe { invoke_path(pid, &menu.path) }?;
        front.menu_dispatched();
        let sent =
            DeliveryOutcome::sent(ActionTransport::MacosAxAction, ActualDelivery::Foreground);
        Ok(sent.evidence(
            EvidenceKind::NativeApiResult,
            "every menu level opened, and the item accepted the action",
        ))
    }
}

fn native_target(menu: &Menu) -> Result<(i32, u32), Refusal> {
    i32::try_from(menu.pid)
        .ok()
        .zip(u32::try_from(menu.window_id).ok())
        .ok_or_else(|| super::refuse::bad_argument("pid or window_id is out of range"))
}

/// One window key and frontmost for a menu command. Dropping it puts back the
/// window that was key before.
pub(super) struct MenuHold {
    target: (i32, u32),
    /// The app in front before, and its window.
    prior: Option<(i32, Option<u32>)>,
    pub(super) dispatched: Cell<bool>,
}

impl MenuHold {
    pub(super) fn acquire(pid: i32, window_id: u32) -> Result<Self, Refusal> {
        let prior = DesktopMode::prior(frontmost_app).map(|prior| {
            let window = crate::ax::bindings::focused_window_id_of_pid(prior);
            (prior, window.map(|window| window.own))
        });
        let hold = Self {
            target: (pid, window_id),
            prior,
            dispatched: Cell::new(false),
        };
        focus_exact_window(pid, window_id)?;
        Ok(hold)
    }
}

impl Drop for MenuHold {
    fn drop(&mut self) {
        let (pid, window_id) = self.target;
        let Some((prior, window)) = self.prior else {
            return;
        };
        if !restores_prior_window(prior, window, pid, window_id, self.dispatched.get())
            || !crate::focus_steal::can_restore(prior, window)
        {
            return;
        }
        let restored = window.is_some_and(|window| focus_exact_window(prior, window).is_ok());
        // Apps without an AX window are activated as a whole.
        if prior != pid && !restored {
            let _ = crate::apps::activate_pid(prior);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MenuWindowStatus::{BlockedBySheet, Confirmed, Other};

    #[test]
    fn a_menu_is_cancelled_only_after_the_last_press_could_not_change_it_any_more() {
        assert!(MenuPress::Settled.led_to(0) && MenuPress::Settled.led_to(2));
        assert!(!MenuPress::MayOpen.led_to(0), "it can still open");
        assert!(MenuPress::MayOpen.led_to(1));
        assert!(!MenuPress::Closing.led_to(1), "the choice still closes it");
        assert!(MenuPress::Closing.led_to(0));
    }

    /// #4635: raising a window on another Space switches the user's Space.
    #[test]
    fn a_window_on_another_space_takes_the_background_route() {
        assert!(!takes_foreground_route(true, Some(false)));
        assert!(takes_foreground_route(true, Some(true)));
        assert!(takes_foreground_route(true, None));
        assert!(!takes_foreground_route(false, Some(true)));
    }

    fn context(focused: Option<AxWindowId>, main: Option<u32>) -> MenuContext {
        MenuContext { focused, main }
    }

    fn window(id: u32) -> Option<AxWindowId> {
        Some(AxWindowId::window(id))
    }

    fn sheet(own: u32, root: u32) -> Option<AxWindowId> {
        Some(AxWindowId::sheet(own, root))
    }

    /// #10054: with a sheet open, the sheet is focused and its parent stays
    /// main. A command would act on the sheet, not on its parent.
    #[test]
    fn a_menu_acts_on_a_window_that_is_focused_and_main_or_its_sheet() {
        let nested = Some(AxWindowId::nested_sheet(110, 102, 91));
        let blocked = |focused| BlockedBySheet { focused, main: 91 };
        for (focused, main, asked, status) in [
            (window(91), Some(91), 91, Confirmed { is_sheet: false }),
            (sheet(102, 91), Some(91), 102, Confirmed { is_sheet: true }),
            (sheet(102, 91), Some(91), 91, blocked(102)),
            (sheet(102, 91), Some(91), 99, Other),
            (nested, Some(91), 110, Confirmed { is_sheet: true }),
            (nested, Some(91), 102, blocked(110)),
            // A sheet of another window, or with no main window to prove it.
            (sheet(102, 90), Some(91), 102, Other),
            (sheet(102, 91), None, 102, Other),
            (window(102), Some(91), 102, Other),
            (window(91), None, 91, Other),
            (None, Some(91), 91, Other),
        ] {
            let context = context(focused, main);
            assert_eq!(context.status(asked), status, "{asked} in {context:?}");
            let confirmed = matches!(status, Confirmed { .. });
            assert_eq!(context.require(asked).is_ok(), confirmed);
        }
    }

    /// A sheet whose id or parent can't be read must not pass as its parent.
    #[test]
    fn a_focused_sheet_never_collapses_to_its_parent() {
        let resolve =
            |own, main, owner: Option<AxWindowId>| resolve_focused_menu_window(own, main, || owner);
        assert_eq!(resolve(None, Some(91), window(91)), None);
        assert_eq!(resolve(Some(102), Some(91), window(91)), window(102));
        assert_eq!(resolve(Some(102), Some(91), None), window(102));
        assert_eq!(resolve(Some(102), Some(91), sheet(102, 91)), sheet(102, 91));
        let unread = || panic!("the parent is not needed");
        for main in [Some(91), None] {
            assert_eq!(
                resolve_focused_menu_window(Some(91), main, unread),
                window(91)
            );
        }
    }

    #[test]
    fn a_refused_window_names_the_key_window_and_what_holds_the_keyboard() {
        let refused = |asked, focused, main, off_space| {
            unbound_menu_window(42, asked, context(focused, main), off_space)
        };
        let sibling = refused(7, window(8), Some(8), false);
        let fault = sibling.fault().unwrap();
        assert!(sibling.is(RefusalCode::BackgroundUnavailable));
        assert_eq!(fault.reason, Some(key_scope::WINDOW_NOT_KEY));
        assert_eq!(fault.target, (Some(42), Some(7)));
        assert!(fault.escalation.is_some());
        assert!(sibling.to_string().contains("key window is 8"), "{sibling}");

        let under_sheet = refused(91, sheet(102, 91), Some(91), false).to_string();
        assert!(under_sheet.contains("sheet, window 102"), "{under_sheet}");
        // No single key window, or the one that was asked for.
        for (asked, focused, main) in [(7, window(8), None), (8, window(8), Some(8))] {
            let said = refused(asked, focused, main, false).to_string();
            assert!(!said.contains("key window is"), "{said}");
        }
        // #4635: foreground takes the same route for such a window.
        let off_space = refused(7, window(8), Some(8), true);
        assert!(off_space.fault().unwrap().escalation.is_none());
        assert!(off_space.to_string().contains("another Space"));
    }

    #[test]
    fn what_a_menu_command_left_behind_is_said_on_every_result() {
        let run = |result, menu_left_open| BackgroundRun {
            result,
            path: vec!["Window".into(), "Zoom".into()],
            menu_left_open,
        };
        let saved = || Ok(sent(ActionTransport::MacosAppleEvent));
        let noted = run(saved(), true).said(None).unwrap().notes;
        assert!(noted[0].contains("Window menu"), "{noted:?}");
        assert!(run(saved(), false)
            .said(Some("[3]"))
            .unwrap()
            .notes
            .is_empty());

        let caution = |open, moved| {
            let refused = run(Err(refusal("disabled")), open).said(moved);
            refused.unwrap_err().fault().unwrap().caution.clone()
        };
        assert!(caution(true, None).unwrap().contains("Window menu"));
        assert!(caution(false, Some("[3]")).unwrap().contains("[3]"));
        assert_eq!(caution(false, None), None);

        let missing = |closed| failure_after_press(refusal("no item"), "File", closed);
        let said = |refused: Refusal| {
            let fault = refused.fault().unwrap();
            (fault.effect, fault.caution.is_some())
        };
        assert_eq!(said(missing(Some(true))), (Effect::Failed, false));
        assert_eq!(said(missing(None)), (Effect::Failed, true));
        let uncertain = failure_after_press(press_failed(-25204), "File", Some(true));
        assert_eq!(said(uncertain), (Effect::Uncertain, false));
    }

    /// A save that may have run must not be tried again as a key.
    #[test]
    fn a_save_that_reached_the_app_is_uncertain() {
        let failure = |code| {
            let reason = "no answer".into();
            save_failure(
                "File > Save",
                crate::apple_events::ScriptRefusal { code, reason },
            )
        };
        for (code, refusal, effect) in [
            (
                "save_unconfirmed",
                RefusalCode::OperationFailed,
                Effect::Uncertain,
            ),
            (
                "automation_timeout",
                RefusalCode::OperationFailed,
                Effect::Uncertain,
            ),
            (
                "automation_failed",
                RefusalCode::BackgroundUnavailable,
                Effect::Refused,
            ),
            (
                "automation_consent_required",
                RefusalCode::PermissionDenied,
                Effect::Refused,
            ),
        ] {
            let failed = failure(code);
            assert!(failed.is(refusal), "{failed}");
            assert_eq!(failed.fault().unwrap().effect, effect, "{code}");
        }
    }

    #[test]
    fn a_menu_is_pressed_or_shown_and_its_last_item_only_pressed() {
        let show = ["AXShowMenu".to_owned()];
        let both = ["AXShowMenu".to_owned(), "AXPress".to_owned()];
        assert_eq!(choose_action(&both, false), Some("AXPress"));
        assert_eq!(choose_action(&show, false), Some("AXShowMenu"));
        assert_eq!(choose_action(&show, true), None);
    }

    #[test]
    fn segments_match_exactly_then_ignoring_case() {
        let titles = ["To Next Sheet", "", "Go to Sheet..."].map(String::from);
        assert_eq!(pick_title(&titles, "to next sheet"), TitleMatch::One(0));
        assert_eq!(
            pick_title(&titles, "Go to Sheet\u{2026}"),
            TitleMatch::One(2)
        );
        assert_eq!(pick_title(&titles, "Next Sheet"), TitleMatch::None);
        let twins = ["Copy", "copy"].map(String::from);
        assert_eq!(pick_title(&twins, "Copy"), TitleMatch::One(0));
        assert_eq!(pick_title(&twins, "COPY"), TitleMatch::Ambiguous);
    }

    #[test]
    fn a_missed_segment_lists_the_items_at_its_level() {
        let path = ["Sheet", "Navigate", "Next"].map(String::from);
        let missed = |depth, titles: &[String]| missing_segment(depth, &path, titles).to_string();
        let listed = missed(2, &["To Next".into(), String::new(), "To Last".into()]);
        for said in [
            "\"Next\"",
            "\"Sheet > Navigate\"",
            "\"To Next\", \"To Last\"",
        ] {
            assert!(listed.contains(said), "{listed}");
        }
        assert!(missed(0, &["File".into()]).contains("in the menu bar"));
        assert!(missed(1, &[]).contains("no titled items"));
        let many: Vec<String> = (0..45).map(|i| format!("Item {i}")).collect();
        assert!(missed(1, &many).contains("and 5 more"));
    }

    #[test]
    fn a_shortcut_can_follow_an_added_ellipsis_but_not_another_command() {
        for (asked, title, adds) in [
            ("Save", "Save\u{2026}", true),
            (" Save ", " Save... ", true),
            ("Save\u{2026}", "Save", false),
            ("Save...", "Save......", false),
            ("Save", "Save As\u{2026}", false),
            ("", "\u{2026}", false),
        ] {
            assert_eq!(adds_ellipsis(asked, title), adds, "{asked:?} {title:?}");
        }
        let titles = ["Save As\u{2026}", "Save\u{2026}"].map(String::from);
        let pick =
            |matches: [Option<bool>; 2]| pick_shortcut(&titles, "Save", |i| matches[i], |_| false);
        let (yes, no) = (Some(true), Some(false));
        assert_eq!(pick([no, yes]), TitleMatch::One(1));
        assert_eq!(pick([yes, no]), TitleMatch::None);
        assert_eq!(pick([no, no]), TitleMatch::None);
        assert_eq!(pick([yes, yes]), TitleMatch::Ambiguous);
        assert_eq!(pick([None, yes]), TitleMatch::Ambiguous);
    }

    #[test]
    fn a_dynamic_title_follows_only_the_original_unique_shortcut() {
        let (yes, no) = (Some(true), Some(false));
        let pick = |title: &str, matches: [Option<bool>; 2], same| {
            let titles = [title, "Redo"].map(String::from);
            pick_shortcut(&titles, "Undo", |i| matches[i], |i| same && i == 0)
        };
        assert_eq!(pick("撤销键入", [yes, no], true), TitleMatch::One(0));
        assert_eq!(pick("Undo Paste", [yes, no], false), TitleMatch::None);
        assert_eq!(pick("Undo Typing", [no, yes], true), TitleMatch::None);
        assert_eq!(pick("Undo Typing", [yes, yes], true), TitleMatch::Ambiguous);
        assert_eq!(
            pick("Undo Typing", [yes, None], true),
            TitleMatch::Ambiguous
        );
        assert_eq!(pick("", [yes, no], true), TitleMatch::None);
    }

    #[test]
    fn a_dispatched_command_keeps_its_window_key_within_the_app() {
        let restores = |prior, window, sent| restores_prior_window(prior, window, 7, 42, sent);
        // Another app was in front: it comes back, dispatched or not.
        assert!(restores(8, Some(5), true) && restores(8, None, false));
        // A sibling window comes back only after a refusal.
        assert!(!restores(7, Some(41), true) && restores(7, Some(41), false));
        assert!(!restores(7, Some(42), false));
    }
}
