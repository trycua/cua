// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::ActionEffect,
    action_record::ActionEvidence,
    action_record::ActionExecutionRecord,
    action_record::ActionTransport,
    action_record::ActualDelivery,
    action_record::EvidenceKind,
    action_record::RequestedDelivery,
    desktop_state::{desktop, spawn_blocking, DesktopMode},
    os_backend::menu_refusal as refusal,
    protocol::{Content, ToolResult},
};

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use super::menu_equivalent::{
    copy_cmd_modifiers, item_matches_combo, semantic_items, Combo, MAX_ITEMS,
};
use crate::ax::bindings::{
    ax_get_window_id, copy_action_names, copy_bool_attr, copy_children, copy_element_attr,
    copy_string_attr, kAXErrorSuccess, listed_window, perform_action, set_bool_attr_true,
    window_of_app, AXUIElementRef, Ax,
};
use crate::ax::exact_target::{owning_window_id_with_timeout, AxWindowId};
use crate::ax::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS;
use crate::events::AxWait;
use crate::input::skylight::ACTIVATION_SIGNALS;
const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

/// `element` with the walker's messaging timeout, so an app that stops
/// answering cannot hold a menu read for the system default.
fn bounded(element: Ax) -> Ax {
    element.set_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
    element
}

fn app_element(pid: i32) -> Result<Ax, String> {
    Ax::app(pid)
        .map(bounded)
        .ok_or_else(|| "invoke_menu: target application is unavailable".into())
}

/// A menu title as paths compare it: trimmed, with three periods read as
/// the ellipsis character macOS menu titles use ("Save As..." finds
/// "Save As…").
fn menu_title_key(title: &str) -> String {
    title.trim().replace("...", "\u{2026}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TitleMatch {
    One(usize),
    Ambiguous,
    None,
}

/// Find a path segment among the titles of one menu level: an exact title
/// first, then a title that differs only in letter case. Anything looser
/// (word overlap, prefixes) is left to the caller, who sees the titles in
/// the error, because a wrong guess would run a different command.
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

/// A missed segment names what was asked for, where, and the items that are
/// there, so the next call can use the real title instead of a full tree
/// read (LibreOffice calls it "To Next Sheet", not "Next Sheet").
fn missing_segment_error(depth: usize, prefix: &[String], titles: &[String]) -> String {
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
        return format!(
            "invoke_menu: path segment {depth} \"{wanted}\" was not found {location}, which lists no titled items (the app may fill this menu only while it is open)"
        );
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
    format!(
        "invoke_menu: path segment {depth} \"{wanted}\" was not found {location}. Items there: {listed}{more}"
    )
}

// AppKit can add an ellipsis while validating a document menu. Only a
// shortcut may follow the rename, and only within the same parent menu.
// An uncertain match (`None`, from a transient modifier read failure on a
// sibling with the same base key) makes any hit ambiguous so we fail closed.
fn pick_shortcut(
    titles: &[String],
    segment: &str,
    matches: impl Fn(usize) -> Option<bool>,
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
        Some(index) if adds_ellipsis(segment, &titles[index]) => TitleMatch::One(index),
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
    shortcut: Option<&Combo>,
) -> Result<Ax, String> {
    if prefix.is_empty() {
        return Err("invoke_menu: path is empty".into());
    }
    let mut current = copy_element_attr(**app, "AXMenuBar")
        .map(bounded)
        .ok_or("invoke_menu: target exposes no AXMenuBar")?;
    for (depth, segment) in prefix.iter().enumerate() {
        let mut children = semantic_items(*current);
        let titles: Vec<String> = children
            .iter()
            .map(|child| copy_string_attr(**child, "AXTitle").unwrap_or_default())
            .collect();
        let picked = match (pick_title(&titles, segment), shortcut) {
            (TitleMatch::None, Some(combo))
                if depth + 1 == prefix.len() && children.len() <= MAX_ITEMS =>
            {
                pick_shortcut(&titles, segment, |i| {
                    children[i].set_timeout(AX_MESSAGING_TIMEOUT_SECONDS);
                    item_matches_combo(*children[i], combo)
                })
            }
            (picked, _) => picked,
        };
        current = match picked {
            TitleMatch::One(index) => children.swap_remove(index),
            TitleMatch::Ambiguous => {
                return Err(format!("invoke_menu: path segment {depth} is ambiguous"))
            }
            TitleMatch::None => return Err(missing_segment_error(depth, prefix, &titles)),
        };
    }
    Ok(bounded(current))
}

/// Longest a pressed menu item may take to open or close its menu.
const MENU_SETTLE: Duration = Duration::from_millis(80);
/// Longest gap between two looks at the menus when no menu event arrives.
const MENU_TICK: Duration = Duration::from_millis(20);

/// Wait until a hop's menu is on screen and its next item is `ready`, on the
/// app's menu events. `before` holds the menu windows from before the press.
/// AppKit validates a menu's items before it shows the menu, so an item that is
/// still missing or disabled gets the rest of [`MENU_SETTLE`].
fn settle_opened_menu(pid: i32, before: &[u32], mut ready: impl FnMut() -> bool) {
    desktop().poll(Instant::now() + MENU_SETTLE, MENU_TICK, || {
        let opened = crate::windows::new_menu_windows(pid, before).is_some_and(|open| open > 0);
        (opened && ready()).then_some(())
    });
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

/// Close the menu a path opened from the menu bar item `top` with
/// AXCancel on that item's menu (which also ends its submenus), and read the
/// result back from WindowServer's window list. Menu windows in
/// `menus_before` were on screen before this call and do not count.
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
    desktop().poll(Instant::now() + MENU_SETTLE, MENU_TICK, || {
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
    crate::windows::wait_for_new_menus_closed(pid, menus_before)
}

/// The refusal for a path that failed after pressing a menu item, saying
/// whether the menu it opened was seen to close.
fn failure_after_press(error: String, top: &str, closed: Option<bool>) -> String {
    match closed {
        Some(true) => format!("{error}. No menu window this call opened is still on screen."),
        Some(false) | None => format!("{error}. {}", open_menu_warning(top)),
    }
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

unsafe fn invoke_path(pid: i32, path: &[String]) -> Result<(), String> {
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
                return Err(format!("invoke_menu: path segment {depth} is disabled"));
            }
            let action = choose_action(&copy_action_names(*target), depth + 1 == path.len())
                .ok_or_else(|| {
                    format!("invoke_menu: path segment {depth} has no usable native menu action")
                })?;
            pressed = true;
            let hop = depth + 1 != path.len();
            last = if hop {
                MenuPress::MayOpen
            } else {
                MenuPress::Closing
            };
            let open = hop.then(|| crate::windows::menu_window_ids(pid).unwrap_or_default());
            let error = perform_action(*target, action);
            if error != kAXErrorSuccess {
                return Err(format!(
                    "invoke_menu: native action for path segment {depth} failed with AX error {error}"
                ));
            }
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

    // A failure after a hop opened a menu: close it, so the app is not left
    // tracking a menu (where the next menu command reports success and does
    // nothing).
    result.map_err(|error| {
        if !pressed {
            return error;
        }
        let closed = close_opened_menu(&app, pid, &path[0], &menus_before, last);
        failure_after_press(error, &path[0], closed)
    })
}

/// Whether WindowServer has the process that owns `window_id` in front.
/// AppKit's view, which can lag behind an activation, is asked only when
/// WindowServer gives no answer.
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
fn focus_ax_window(pid: i32, window_id: u32) -> Result<(), String> {
    let app = app_element(pid)?;
    unsafe {
        let target = listed_window(*app, window_id)
            .map(bounded)
            .ok_or("invoke_menu: target accessibility window is unavailable")?;
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
        let _ = perform_action(*target, "AXRaise");
        let _ = set_bool_attr_true(*target, "AXMain");
        let _ = set_bool_attr_true(*target, "AXFocused");
        crate::input::skylight::invalidate_primed_key_windows_for_pid(pid);
    }
    Ok(())
}

/// Make one exact application window key before resolving focus-sensitive
/// native menu state.
///
/// `SLPSSetFrontProcessWithOptions(..., kCPSNoWindows)` makes the application
/// active without broadly raising its windows. That is the right default for
/// input delivery, but it can leave the requested window non-key. macOS then
/// exposes contextual Window-menu commands (including Move & Resize) as
/// disabled even though the application itself is frontmost. Raise and mark
/// only the requested AX window, then require an exact focused-window readback
/// before menu resolution proceeds.
fn focus_exact_window(pid: i32, window_id: u32) -> Result<(), String> {
    let wait = AxWait::arm(pid, ACTIVATION_SIGNALS);
    if !crate::input::skylight::make_exact_window_key(pid, window_id) {
        if !app_is_front(pid, window_id) && !crate::apps::activate_pid(pid) {
            return Err("invoke_menu: target application could not be activated".into());
        }
        // Both views of the front app must have followed the activation.
        wait.until(Duration::from_millis(120), |_| {
            (app_is_front(pid, window_id) && crate::apps::frontmost_pid_fresh() == Some(pid))
                .then_some(())
        });
    }

    // An embedded driver targeting its own window must raise it on AppKit's
    // main queue; see `ax::main_thread`. Only the AX mutation moves there; the
    // blocking worker keeps readiness polling and menu traversal.
    crate::ax::main_thread::run_ax_mutation(pid, MAIN_QUEUE_TIMEOUT, move || {
        focus_ax_window(pid, window_id)
    })
    .unwrap_or_else(|error| {
        Err(format!(
            "invoke_menu: failed waiting for the embedded host window on the AppKit main queue: {error}"
        ))
    })?;

    // AXFocusedWindow can lead AppKit's native `isKeyWindow` state while the
    // WindowServer activation is still settling. Menu validation observes the
    // latter. Require the exact app/window pair after the app announced its
    // activation or key window, or to remain stable briefly when it announced
    // nothing, so a loaded desktop cannot expose a transiently disabled
    // contextual item.
    let ms = Duration::from_millis;
    let ready = || {
        app_is_front(pid, window_id)
            && crate::ax::bindings::focused_window_id_of_pid(pid)
                .is_some_and(|window| window.own == window_id)
    };
    if !wait.until_held(ms(800), ms(120), ready) {
        return Err(format!(
            "invoke_menu: target window {window_id} did not become stably key and frontmost"
        ));
    }
    Ok(())
}

/// Whether `invoke_menu` makes the window key, raises it, and opens each menu
/// level. Otherwise the path is resolved without opening a menu or raising the
/// window: raising a window on another Space switches the user's Space (issue
/// #4635), so that window takes the background route even when its app is
/// frontmost.
fn takes_foreground_route(app_in_front: bool, window_on_current_space: Option<bool>) -> bool {
    app_in_front && window_on_current_space != Some(false)
}

/// Whether invoke_menu puts the previously key window back after the call.
/// Another application's window always comes back. Within the target app the
/// requested window stays key once the command was dispatched: AppKit runs
/// some menu actions after the press returns, against the key window then
/// (TextEdit's File > Save), so re-keying a sibling would retarget them.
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
/// the app would take the user's front window, so refuse and name the route.
fn background_unavailable(reason: String) -> ToolResult {
    let message = format!(
        "{reason}. invoke_menu does not activate a background app: macOS keeps this menu item \
         unavailable while the app is behind the user's window. If the user allows it, call \
         bring_to_front for this window first, then invoke_menu, or send the app's keyboard \
         shortcut with press_key and delivery_mode:\"foreground\". A background hotkey does not \
         help: the disabled item ignores its shortcut too. Otherwise use the control in the \
         window."
    );
    structured_refusal("background_unavailable", message)
}

fn save_failure(
    preface: &str,
    message: &str,
    app_name: &str,
    refusal: &crate::apple_events::ScriptRefusal,
) -> ToolResult {
    if refusal.code == "automation_consent_required" {
        return structured_refusal(refusal.code, format!("{preface}{}", refusal.reason));
    }
    if !matches!(refusal.code, "save_unconfirmed" | "automation_timeout") {
        return background_unavailable(format!(
            "{preface}{message}, and saving through {app_name}'s scripting interface did not \
             complete ({}: {}). Nothing was saved",
            refusal.code, refusal.reason
        ));
    }
    let sent = if refusal.code == "automation_timeout" {
        "The save request may have reached the app"
    } else {
        "The save request was sent"
    };
    let text = format!(
        "{preface}{message}, so the save was tried through {app_name}'s scripting interface, \
         but it did not confirm ({}: {}). {sent} and its outcome is unknown: read the \
         document's state (the window's edited mark or the file on disk) before saving again.",
        refusal.code, refusal.reason
    );
    ToolResult::error(text).with_structured(serde_json::json!({
        "status": "indeterminate",
        "code": "save_indeterminate",
        "effect": "indeterminate",
        "retryable": false,
        "escalation": {
            "recommended": "get_window_state",
            "reason": format!(
                "{sent}; read the document's state before deciding whether to save again."
            )
        }
    }))
}

fn structured_refusal(code: &str, message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "code": code,
        "effect": "refused",
        "refusal": { "code": code, "message": message }
    }))
}

/// Why a background menu item could not be pressed.
#[derive(Debug)]
enum BackgroundPressError {
    /// macOS keeps the item disabled while the app is in the background.
    Disabled {
        message: String,
        is_save: bool,
    },
    Other(String),
    /// The requested window is not the app's menu context, which is this.
    UnboundWindow(MenuContext),
    /// The requested window could not be confirmed as the app's key window
    /// before the command; `key` is the app's focused window then.
    KeyNotConfirmed {
        reason: String,
        key: Option<u32>,
    },
}

impl From<String> for BackgroundPressError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

/// Make `window_id` the app's key window before a background menu command.
/// The returned scope hands key back when dropped; the caller keeps it only
/// once the command was dispatched.
fn make_menu_window_key(
    pid: i32,
    window_id: u32,
    admission: &PressAdmission,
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
    admission
        .admit(|| super::key_scope(pid, Some(window_id)))?
        .map_err(|reason| {
            // The activation record may have gone out before the window was
            // refused as key.
            defocus_if_still_background(pid, window_id);
            BackgroundPressError::KeyNotConfirmed {
                reason,
                key: crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.own),
            }
        })
}

/// Whether the background worker may still act for its call. The worker
/// keeps running on the blocking pool after the caller's future is dropped,
/// so it checks this before each mutation of the target app.
#[derive(Clone, Default)]
struct PressAdmission(Arc<AtomicBool>);

/// Cancels its [`PressAdmission`] when dropped. Held where the caller waits.
struct CancelOnDrop(PressAdmission);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Release);
    }
}

impl PressAdmission {
    fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Run `press` unless the call was cancelled.
    fn admit<T>(&self, press: impl FnOnce() -> T) -> Result<T, BackgroundPressError> {
        if self.is_cancelled() {
            return Err(BackgroundPressError::Other(
                "invoke_menu: the call was cancelled, so the menu item was not pressed".into(),
            ));
        }
        Ok(press())
    }
}

/// Run `work` on the blocking pool with an admission that is cancelled when
/// this future is dropped, so a worker that outlives its call presses nothing.
/// A press already admitted cannot be recalled, so the worker holds the desktop
/// lane until it returns: the next action waits for it rather than running
/// beside it.
async fn run_admitted<T: Send + 'static>(
    work: impl FnOnce(&PressAdmission) -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let admission = PressAdmission::default();
    let _cancel = CancelOnDrop(admission.clone());
    spawn_blocking(move || work(&admission)).await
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
    /// `requested` is both `AXFocusedWindow` and `AXMainWindow`, or it is the
    /// focused attached `AXSheet` whose enclosing root `AXWindow` is
    /// `AXMainWindow`.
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

    /// The one window a menu command acts on: the window that is both focused
    /// and main, or the focused sheet attached to the main window, because
    /// AppKit keeps `AXMainWindow` on the parent document. Any other mismatch
    /// (two separate document windows, an orphan sheet, a sheet attached to a
    /// different window, or an unreadable attribute) is `None`.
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

    /// Unknown, sibling, or modal-blocked parent context must fail before
    /// lookup; a focused attached sheet whose root is `main` is the active key
    /// context for its own ID (#10054).
    fn require(self, requested: u32) -> Result<(), BackgroundPressError> {
        if self.confirmed() == Some(requested) {
            Ok(())
        } else {
            Err(BackgroundPressError::UnboundWindow(self))
        }
    }
}

/// Resolve `AXFocusedWindow` against `AXMainWindow`, returning `None` when
/// `own` is unreadable and keeping `own` intact so an unmapped `AXSheet` never
/// collapses into its parent window's ID.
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
) -> ToolResult {
    let context = MenuContext {
        focused: Some(AxWindowId::sheet(focused_sheet, main)),
        main: Some(main),
    };
    refuse_unbound_window(pid, requested, context).await
}

async fn refuse_unbound_window(pid: i32, requested: u32, context: MenuContext) -> ToolResult {
    let off_space = spawn_blocking(move || {
        crate::windows::window_on_current_space_by_id(requested) == Some(false)
    })
    .await
    .unwrap_or(false);
    unbound_menu_window(pid, requested, context, off_space)
}

/// `off_space`: WindowServer places the requested window on another Space.
/// Foreground delivery takes the same route for that window (see
/// [`takes_foreground_route`]), so the refusal names the Space and
/// `bring_to_front` instead of advising `foreground`.
fn unbound_menu_window(
    pid: i32,
    requested: u32,
    context: MenuContext,
    off_space: bool,
) -> ToolResult {
    let focused = context.focused.map(|window| window.own);
    let (main, confirmed) = (context.main, context.confirmed());
    let mut reason = format!(
        "invoke_menu: requested window {requested} is not the confirmed document menu context \
         (focused={focused:?}, main={main:?}); no menu action was dispatched"
    );
    if let (Some(sheet), Some(main_id)) = (confirmed, main) {
        if sheet != main_id && sheet != requested {
            reason.push_str(&format!(
                ". Window {sheet} is an attached sheet of window {main_id} holding key focus; \
                 retry with window_id {sheet} to target the sheet, or dismiss it first"
            ));
        }
    }
    if off_space {
        reason.push_str(&format!(
            ". Window {requested} is on another Space, and making it the menu context would \
             switch the user's Space. If the user allows it, call bring_to_front for this \
             window first, then invoke_menu"
        ));
    }
    let advice = (!off_space).then_some("foreground");
    window_not_key(pid, requested, reason, advice, confirmed)
}

/// A `window_not_key` refusal that names the app's key window. An app-wide
/// command (View, Window, Help) runs the same from any of the app's windows,
/// so binding the call to that window works in the background; foreground is
/// only needed for a command about the requested window's own document.
fn window_not_key(
    pid: i32,
    requested: u32,
    reason: String,
    advice: Option<&'static str>,
    key: Option<u32>,
) -> ToolResult {
    let refusal = cua_driver_core::background_input::BackgroundRefusal {
        code: super::WINDOW_NOT_KEY,
        reason,
        advice,
    };
    let mut result = super::background_refusal_result(pid, requested, &refusal);
    if let (Some(key), Some(data)) = (
        key.filter(|key| *key != requested),
        result.structured_content.as_mut(),
    ) {
        data["key_window_id"] = serde_json::json!(key);
        result.content.push(Content::text(format!(
            "The app's key window is {key}. For an app-wide command, retry in the background with \
             window_id {key}; use delivery_mode:\"foreground\" only for a command about the \
             requested window's own document."
        )));
    }
    result
}

/// One menu command for a background app, on the blocking pool.
struct BackgroundMenu<'a> {
    app: Ax,
    pid: i32,
    window_id: u32,
    path: &'a mut [String],
    shortcut: Option<&'a Combo>,
    admission: &'a PressAdmission,
    /// The last press on a menu level or the item in an opened menu.
    last: MenuPress,
}

impl BackgroundMenu<'_> {
    unsafe fn require_context(&self) -> Result<(), BackgroundPressError> {
        MenuContext::read(&self.app).require(self.window_id)
    }

    unsafe fn resolve(&self) -> Result<Ax, String> {
        resolve_prefix(&self.app, self.path, self.shortcut)
    }

    /// Resolve the whole path from the app's live menu bar, then perform the
    /// final item's action.
    ///
    /// A background app keeps most items disabled: AppKit validates them against
    /// its native key window, and only when their menu opens. For a disabled
    /// item, make the window key inside the app (activation record plus the
    /// make-key pair, no fronting), open the menu levels above the item so AppKit
    /// re-validates it, and press it. Either half alone leaves the item disabled.
    /// The opened menu is drawn on screen until the press closes it, so a menu
    /// only opens for an item that would otherwise be refused. `menu_left_open`
    /// is set when a menu this call opened could not be confirmed closed.
    unsafe fn run(
        &mut self,
        menu_left_open: &mut bool,
    ) -> Result<PressedItem, BackgroundPressError> {
        let (pid, window_id) = (self.pid, self.window_id);
        self.require_context()?;
        let target = self.resolve()?;
        let is_save = item_is_save(*target);
        // Whether the key-window records went out, once they were tried. The
        // activation record may have gone out even when a later one failed, so
        // the defocus is owed whenever they were tried.
        let mut primed = None;
        // Menu windows on screen before this call opened any, once it does.
        let mut menus_before: Option<Vec<u32>> = None;
        let result = (|| {
            let disabled = || copy_bool_attr(*target, "AXEnabled") == Some(false);
            if disabled() && !self.admission.is_cancelled() {
                // Path lookup is several AX round trips: confirm the window is
                // still the menu context before the records, so they never make
                // a window key that the check below would then accept.
                self.require_context()?;
                let posted = self.admission.admit(|| {
                    crate::input::skylight::post_window_key_records(pid, None, window_id)
                })?;
                primed = Some(posted);
                if posted {
                    wait_until_enabled(*target);
                }
            }
            let opened_menus = disabled();
            if !opened_menus {
                self.check_shortcut(&target)?;
                self.press(&target)?;
            } else {
                if primed != Some(true) {
                    return Err(self.disabled(is_save));
                }
                // Never fix a mismatch by silently switching documents.
                self.require_context()?;
                menus_before = Some(crate::windows::menu_window_ids(pid).unwrap_or_default());
                if !self.press_in_opened_menus()? {
                    return Err(self.disabled(is_save));
                }
            }
            Ok(PressedItem {
                is_save,
                opened_menus,
            })
        })();
        if let Some(before) = menus_before {
            // The press closes the menu; a disabled item or a failure leaves it
            // open on the user's screen.
            *menu_left_open =
                close_opened_menu(&self.app, pid, &self.path[0], &before, self.last) != Some(true);
        }
        if primed.is_some() {
            // The app still believes it is active; tell it otherwise so it does
            // not draw or route input as the front app behind the user's window.
            // It must have handled the press first, which needs it active.
            crate::ax::bindings::main_thread_turn(pid, ENABLE_POLL);
            defocus_if_still_background(pid, window_id);
        }
        result
    }

    fn disabled(&self, is_save: bool) -> BackgroundPressError {
        BackgroundPressError::Disabled {
            message: format!(
                "invoke_menu: path segment {} is disabled while the app is in the background",
                self.path.len().saturating_sub(1)
            ),
            is_save,
        }
    }

    /// Confirm that `item` still has the caller's shortcut and title, or the
    /// title AppKit gave it while validating its menu (an added ellipsis).
    unsafe fn check_shortcut(&mut self, item: &Ax) -> Result<(), BackgroundPressError> {
        let Some(combo) = self.shortcut else {
            return Ok(());
        };
        let changed = || {
            BackgroundPressError::Other(
                "invoke_menu: the menu item or its shortcut changed before dispatch".into(),
            )
        };
        let title = copy_string_attr(**item, "AXTitle").ok_or_else(changed)?;
        if item_matches_combo(**item, combo) != Some(true) {
            return Err(changed());
        }
        let last = self.path.last().ok_or_else(changed)?;
        if adds_ellipsis(last, &title) {
            // Another item can acquire the shortcut while this one is enabling,
            // so the lookup must still find this item alone.
            let unique = self.resolve().is_ok_and(|found| found == *item);
            if !unique || copy_bool_attr(**item, "AXEnabled") != Some(true) {
                return Err(changed());
            }
            if let Some(last) = self.path.last_mut() {
                *last = title;
            }
        } else if menu_title_key(last).to_lowercase() != menu_title_key(&title).to_lowercase() {
            return Err(changed());
        }
        Ok(())
    }

    /// Press the final item. The action query is an AX round trip, and a wait for
    /// the item can outlast a document closing or key moving to a sibling, so the
    /// window context is read again immediately before the press.
    unsafe fn press(&self, item: &Ax) -> Result<(), BackgroundPressError> {
        let action = choose_action(&copy_action_names(**item), true).ok_or_else(|| {
            "invoke_menu: the final menu item has no usable native menu action".to_owned()
        })?;
        self.require_context()?;
        let error = self.admission.admit(|| perform_action(**item, action))?;
        if error != kAXErrorSuccess {
            return Err(BackgroundPressError::Other(format!(
                "invoke_menu: native action for the final menu item failed with AX error {error}"
            )));
        }
        Ok(())
    }

    /// Open each menu level above the final item, wait for the item to enable,
    /// and press it. `Ok(false)` when it, or a level above it, stays disabled;
    /// the caller closes whatever menu is left open. Each opening and the press
    /// are admitted separately, and the window context is re-read right before
    /// the press.
    unsafe fn press_in_opened_menus(&mut self) -> Result<bool, BackgroundPressError> {
        for depth in 0..self.path.len().saturating_sub(1) {
            let level = resolve_prefix(&self.app, &self.path[..=depth], None)?;
            let is_menu = opens_menu(*level);
            let disabled = || is_menu && copy_bool_attr(*level, "AXEnabled") == Some(false);
            // Inside an already-opened parent menu, AppKit has validated
            // `level`. Check the window context before reporting a disabled
            // submenu (such as Edit > Find while a modal sheet is open), so a
            // focus mismatch still fails with `window_not_key`. A menu bar item
            // counts as disabled only once opening it fails.
            if depth > 0 && disabled() {
                self.require_context()?;
                return Ok(false);
            }
            // Opening a menu can replace its children: only open an item
            // that still opens a menu, so a same-titled command that took
            // its place is never pressed, and only for the requested window.
            let mut opened = false;
            let open = crate::windows::menu_window_ids(self.pid).unwrap_or_default();
            if is_menu {
                let action = choose_action(&copy_action_names(*level), false);
                self.require_context()?;
                self.last = MenuPress::MayOpen;
                opened = self.admission.admit(|| {
                    action.is_some_and(|action| perform_action(*level, action) == kAXErrorSuccess)
                })?;
            }
            if !opened {
                if disabled() {
                    return Ok(false);
                }
                return Err(BackgroundPressError::Other(format!(
                    "invoke_menu: path segment {depth} could not be opened in the background"
                )));
            }
            settle_opened_menu(self.pid, &open, || {
                resolve_prefix(&self.app, &self.path[..=depth + 1], None)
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
        self.press(&item)?;
        Ok(true)
    }
}

unsafe fn wait_until_enabled(item: AXUIElementRef) {
    // An item that enables sends no notice of its own. The menu and window
    // events that come with it wake the read; ENABLE_POLL covers the rest.
    desktop().poll(Instant::now() + ENABLE_WAIT, ENABLE_POLL, || {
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

/// Tell the app it is no longer active after this call posted key-window
/// records to it, unless it has come to the front meanwhile: the record would
/// then defocus the user's own front app.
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

/// How a background menu command was asked for, so the result can say it.
#[derive(Debug, Clone)]
pub(super) enum MenuRequest {
    /// `invoke_menu` with a path.
    Path,
    /// `press_key` with this combo, which is the item's key equivalent.
    KeyEquivalent(String, Combo),
}

impl MenuRequest {
    fn preface(&self, command: &str) -> String {
        match self {
            MenuRequest::Path => String::new(),
            MenuRequest::KeyEquivalent(combo, _) => format!(
                "{combo} is the key equivalent of {command}. Key events do not reach a background \
                 app's menus, so no keys were sent. "
            ),
        }
    }
}

/// Make the window key when asked and press the item, on the admitted worker.
fn press_in_background(
    pid: i32,
    window_id: u32,
    path: &mut [String],
    shortcut: Option<&Combo>,
    make_key: bool,
    admission: &PressAdmission,
    menu_left_open: &mut bool,
) -> Result<PressedItem, BackgroundPressError> {
    let _key_focus = crate::key_focus_guard::KEY_FOCUS.protect(pid, None);
    let scope = if make_key {
        make_menu_window_key(pid, window_id, admission)?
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
            admission,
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

/// Run a menu command in a background app without activating it. Presses
/// the item through accessibility when macOS keeps it enabled; a disabled
/// Save of a document window goes through the app's scripting interface
/// instead (TextEdit disables Save while it is behind the user's window).
/// A Save is verified on disk. Anything else that is disabled is refused
/// with `background_unavailable`.
///
/// `make_key`: first make `window_id` the app's key window inside the app
/// (no activation, no raise), as `press_key` does (CUA-1767), and leave it key,
/// as a click on it would. Skipped when the app has come to the front since the
/// route was chosen or the window already is the menu context.
pub(super) async fn run_in_background(
    pid: i32,
    window_id: u32,
    mut path: Vec<String>,
    request: MenuRequest,
    make_key: bool,
) -> ToolResult {
    let document = spawn_blocking(move || document_path_of_window(pid, window_id))
        .await
        .ok()
        .flatten();
    let before = document
        .as_deref()
        .and_then(crate::apple_events::modified_time);
    let shortcut = match &request {
        MenuRequest::KeyEquivalent(_, combo) => Some(combo.clone()),
        MenuRequest::Path => None,
    };
    let worker = run_admitted(move |admission| {
        let mut menu_left_open = false;
        let result = press_in_background(
            pid,
            window_id,
            &mut path,
            shortcut.as_ref(),
            make_key,
            admission,
            &mut menu_left_open,
        );
        (result, menu_left_open, path)
    });
    let (outcome, menu_left_open, path) = match worker.await {
        Ok(done) => done,
        Err(error) => return task_failed(error),
    };
    let command = path.join(" > ");
    let preface = request.preface(&command);
    let mut result = match (outcome, document) {
        (Ok(PressedItem { is_save: true, .. }), Some(file)) => {
            let saved = file.clone();
            let written = spawn_blocking(move || {
                crate::apple_events::wait_for_new_mtime(&saved, before, Duration::from_secs(2))
            })
            .await
            .unwrap_or(false);
            let pressed = format!(
                "{preface}Pressed {command} through accessibility with the app in the background \
                 (not activated)"
            );
            let file = file.display();
            if written {
                background_success(
                    format!("{pressed}. Verified: {file} was written to disk."),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAxAction,
                    "The document's file modification time moved after the press",
                )
            } else {
                background_success(
                    format!(
                        "{pressed}, but {file} did not change on disk within 2 s. The document \
                         may have had no unsaved changes, or the save did not run; verify from \
                         fresh state."
                    ),
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    "AX accepted the press; the file modification time did not move",
                )
            }
        }
        (Ok(PressedItem { opened_menus, .. }), _) => background_success(
            format!(
                "{preface}Invoked {command} through accessibility with the app in the background \
                 (not activated); verify the command's semantic effect from fresh state."
            ),
            ActionEffect::Unverifiable,
            ActionTransport::MacosAxAction,
            if opened_menus {
                "The menu levels above the item were opened so AppKit re-validated it, and AX \
                 accepted the final action"
            } else {
                "Every menu hop resolved uniquely without opening it and AX accepted the final \
                 action"
            },
        ),
        (
            Err(BackgroundPressError::Disabled {
                is_save: true,
                message,
            }),
            Some(file),
        ) => save_by_script(pid, file, &preface, &command, &message).await,
        (Err(BackgroundPressError::Disabled { message, .. }), _) => {
            background_unavailable(format!("{preface}{message}"))
        }
        (Err(BackgroundPressError::UnboundWindow(context)), _) => {
            refuse_unbound_window(pid, window_id, context).await
        }
        (Err(BackgroundPressError::KeyNotConfirmed { .. }), _)
            if crate::input::skylight::windowserver_connection_invalid() =>
        {
            super::windowserver_connection_refusal(pid, Some(window_id))
        }
        (Err(BackgroundPressError::KeyNotConfirmed { reason, key }), _) => {
            window_not_key(pid, window_id, reason, Some("foreground"), key)
        }
        (Err(BackgroundPressError::Other(error)), _) => refusal(error),
    };
    if menu_left_open {
        warn_menu_may_be_open(&mut result, &path[0]);
    }
    result
}

/// Save `file` through its app's scripting interface: the app keeps its Save
/// item disabled (`message`) while it is in the background.
async fn save_by_script(
    pid: i32,
    file: std::path::PathBuf,
    preface: &str,
    command: &str,
    message: &str,
) -> ToolResult {
    let app = crate::apps::get_app_name_for_pid(pid).unwrap_or_else(|| "the app".into());
    let (save_app, save_file) = (app.clone(), file.clone());
    let saved = spawn_blocking(move || {
        let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
        crate::apple_events::save_document(&bundle_id, &save_app, &save_file)
    })
    .await;
    let saved = match saved {
        Ok(Ok(saved)) => saved,
        Ok(Err(refusal)) => return save_failure(preface, message, &app, &refusal),
        Err(error) => return task_failed(error),
    };
    let file = file.display();
    let on_disk = if saved.file_written {
        format!(" and {file} was written to disk")
    } else {
        format!("; {file} did not change on disk because it already held the document's content")
    };
    background_success(
        format!(
            "{preface}{command} is disabled while {app} is in the background, so the document was \
             saved through {app}'s scripting interface instead (not activated). Verified: {app} \
             reports no unsaved changes{on_disk}."
        ),
        ActionEffect::Confirmed,
        ActionTransport::MacosAppleEvent,
        "The app's scripting interface reported the document saved",
    )
}

/// What a caller must do about a menu this call opened from `top` and could
/// not confirm closed.
fn open_menu_warning(top: &str) -> String {
    format!(
        "The {top} menu this call opened may still be open: press escape on the window before \
         other input."
    )
}

/// Mark `result` of a call whose opened menu could not be confirmed closed,
/// whatever it reports otherwise: the menu may still take the next input.
/// The warning leads the first text block, which a successful action's
/// public result carries as its summary; a refusal also gets
/// `menu_may_be_open`, which `press_key` reads before falling back to keys.
fn warn_menu_may_be_open(result: &mut ToolResult, top: &str) {
    let warning = open_menu_warning(top);
    match result.content.first_mut() {
        Some(Content::Text { text, .. }) => *text = format!("{warning} {text}"),
        _ => result.content.insert(0, Content::text(warning)),
    }
    if result.action_record.is_none() {
        let data = result
            .structured_content
            .get_or_insert_with(|| serde_json::json!({}));
        if data.is_object() {
            data["menu_may_be_open"] = serde_json::json!(true);
        }
    }
}

fn background_success(
    text: String,
    effect: ActionEffect,
    transport: ActionTransport,
    detail: &str,
) -> ToolResult {
    let delivery = (RequestedDelivery::Background, ActualDelivery::Background);
    dispatched(text, delivery, effect, transport, detail)
}

fn dispatched(
    text: String,
    (requested, actual): (RequestedDelivery, ActualDelivery),
    effect: ActionEffect,
    transport: ActionTransport,
    detail: &str,
) -> ToolResult {
    // A confirmed result rests on a readback of the effect (the file on disk
    // or the app's own saved state), not on the AX return code.
    let kind = if matches!(effect, ActionEffect::Confirmed) {
        EvidenceKind::ValueReadback
    } else {
        EvidenceKind::NativeApiResult
    };
    ToolResult::text(text).with_action_record(
        ActionExecutionRecord::builder(effect, transport, requested)
            .actual_delivery(actual)
            .evidence(ActionEvidence {
                kind,
                detail: detail.into(),
            })
            .build()
            .expect("invoke_menu record is valid"),
    )
}

fn task_failed(error: tokio::task::JoinError) -> ToolResult {
    refusal(format!("invoke_menu: blocking task failed: {error}"))
}

pub(super) async fn menu(menu: cua_driver_core::os_backend::Menu) -> ToolResult {
    let cua_driver_core::os_backend::Menu {
        pid,
        window_id,
        path,
        prompt,
        ..
    } = menu;
    let Ok(pid) = i32::try_from(pid) else {
        return refusal("invoke_menu: pid is out of range".into());
    };
    if let Err(refusal) = crate::security_prompt::refuse_pid(prompt, pid) {
        return refusal;
    }
    let Ok(window_id) = u32::try_from(window_id) else {
        return refusal("invoke_menu: window_id is out of range".into());
    };
    if crate::windows::describe_window(window_id).is_none_or(|w| w.pid != pid) {
        return refusal(
            "invoke_menu: window_id does not belong to pid; call list_windows for a current pair"
                .into(),
        );
    }

    // A background target: invoke the item without activating the app or
    // raising its window. When macOS keeps the item unavailable to a
    // background app, refuse and say so instead of activating it.
    if !DesktopMode::foreground() {
        let (app_in_front, foreground) = spawn_blocking(move || {
            let app_in_front = frontmost_app() == Some(pid);
            let on_current_space = crate::windows::window_on_current_space_by_id(window_id);
            (
                app_in_front,
                takes_foreground_route(app_in_front, on_current_space),
            )
        })
        .await
        .unwrap_or((false, false));
        if !foreground {
            return run_in_background(pid, window_id, path, MenuRequest::Path, !app_in_front).await;
        }
    }
    match spawn_blocking(move || invoke_in_foreground(pid, window_id, &path)).await {
        Ok(Ok(())) => dispatched(
            "Resolved the live native menu path and dispatched its final accessibility action; verify the command's semantic effect from fresh state.".into(),
            (RequestedDelivery::Foreground, ActualDelivery::Foreground),
            ActionEffect::Unverifiable,
            ActionTransport::MacosAxAction,
            "Every menu hop resolved uniquely and AX accepted the final action",
        ),
        Ok(Err(error)) => refusal(error),
        Err(error) => task_failed(error),
    }
}

/// Make the window key, open each menu level and press the final item, then
/// put back the window that was key before.
fn invoke_in_foreground(pid: i32, window_id: u32, path: &[String]) -> Result<(), String> {
    let prior_pid = DesktopMode::prior(frontmost_app);
    let prior_window = prior_pid.and_then(|prior| {
        crate::ax::bindings::focused_window_id_of_pid(prior).map(|window| window.own)
    });
    let result =
        focus_exact_window(pid, window_id).and_then(|()| unsafe { invoke_path(pid, path) });

    // Falling back to app activation preserves the previous behavior for apps
    // without an AX window.
    if let Some(prior_pid) = prior_pid
        .filter(|prior| restores_prior_window(*prior, prior_window, pid, window_id, result.is_ok()))
    {
        let restored =
            prior_window.is_some_and(|prior| focus_exact_window(prior_pid, prior).is_ok());
        if prior_pid != pid && !restored {
            let _ = crate::apps::activate_pid(prior_pid);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_menu_is_cancelled_only_after_the_last_press_could_not_change_it_any_more() {
        for open in [0, 2] {
            assert!(MenuPress::Settled.led_to(open));
        }
        assert!(!MenuPress::MayOpen.led_to(0), "it can still open");
        assert!(MenuPress::MayOpen.led_to(1));
        assert!(!MenuPress::Closing.led_to(1), "the choice still closes it");
        assert!(MenuPress::Closing.led_to(0));
    }

    /// Issue #4635: a frontmost app's window on another Space must not be
    /// raised (that switches the user's Space), so its menu goes through the
    /// background route. Only a window known to be on another Space is
    /// diverted; an unreadable Space view keeps the app-in-front route.
    #[test]
    fn a_window_on_another_space_takes_the_background_route() {
        assert!(!takes_foreground_route(true, Some(false)));
        assert!(takes_foreground_route(true, Some(true)));
        assert!(takes_foreground_route(true, None));
        for space in [Some(true), Some(false), None] {
            assert!(!takes_foreground_route(false, space));
        }
    }

    fn context(focused: Option<AxWindowId>, main: Option<u32>) -> MenuContext {
        MenuContext { focused, main }
    }

    fn window(id: u32) -> Option<AxWindowId> {
        Some(AxWindowId::window(id))
    }

    /// Sheet `own`, attached to window `root`.
    fn sheet(own: u32, root: u32) -> Option<AxWindowId> {
        Some(AxWindowId::sheet(own, root))
    }

    /// Issue #10054: with a sheet open, the sheet is focused and its parent
    /// stays main, so requiring one window to be both refused every id.
    #[test]
    fn a_focused_sheet_over_the_main_window_is_the_menu_context() {
        assert!(context(sheet(102, 91), Some(91)).require(102).is_ok());
        // The command would act on the sheet, not on its parent.
        assert!(context(sheet(102, 91), Some(91)).require(91).is_err());
        // A sheet of another window, or with no main window to prove it.
        assert!(context(sheet(102, 90), Some(91)).require(102).is_err());
        assert!(context(sheet(102, 91), None).require(102).is_err());
    }

    #[test]
    fn a_window_refused_under_its_sheet_names_the_sheet_for_a_background_retry() {
        let result = unbound_menu_window(42, 91, context(sheet(102, 91), Some(91)), false);
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["window_id"], 91);
        assert_eq!(data["key_window_id"], 102);
        let reason = data["reason"].as_str().unwrap();
        assert!(reason.contains("focused=Some(102), main=Some(91)"));
    }

    #[test]
    fn unmapped_focused_sheet_fails_closed_without_collapsing_to_parent() {
        // An unmapped AXSheet (own == None) attached to main window 91 would
        // collapse to AxWindowId::window(91) inside owning_window_id; fail
        // closed instead of walking its parent or accepting the parent as key.
        let unmapped = resolve_focused_menu_window(None, Some(91), || {
            panic!("must not walk AXParent when AXFocusedWindow has no window ID")
        });
        assert_eq!(unmapped, None);
        assert!(context(unmapped, Some(91)).require(91).is_err());
        assert_eq!(context(unmapped, Some(91)).confirmed(), None);
        assert_eq!(
            context(unmapped, Some(91)).status(91),
            MenuWindowStatus::Other
        );

        // If a sheet's own ID (102) was read initially but owning_window_id
        // transiently collapsed onto the parent window (91), the id.own == own
        // guard rejects the collapse so neither 91 nor 102 is confirmed.
        let collapsed = resolve_focused_menu_window(Some(102), Some(91), || window(91));
        assert_eq!(collapsed, window(102));
        for requested in [91, 102] {
            assert!(context(collapsed, Some(91)).require(requested).is_err());
            assert_eq!(context(collapsed, Some(91)).confirmed(), None);
        }

        // A verified sheet keeps its own ID and parent root; an unreadable
        // ancestry walk keeps own without claiming main as root.
        assert_eq!(
            resolve_focused_menu_window(Some(102), Some(91), || sheet(102, 91)),
            sheet(102, 91)
        );
        assert_eq!(
            resolve_focused_menu_window(Some(102), Some(91), || None),
            window(102)
        );

        // Matching main or absent main skips the parent walk entirely.
        assert_eq!(
            resolve_focused_menu_window(Some(91), Some(91), || {
                panic!("must not walk AXParent when focused matches main")
            }),
            window(91)
        );
        assert_eq!(
            resolve_focused_menu_window(Some(102), None, || {
                panic!("must not walk AXParent when main is absent")
            }),
            window(102)
        );
    }

    #[test]
    fn background_menu_requires_both_exact_document_contexts() {
        assert!(context(window(7), Some(7)).require(7).is_ok());
        for (focused, main) in [
            (window(8), Some(8)),
            (window(7), Some(8)),
            (window(8), Some(7)),
            (None, Some(7)),
            (window(7), None),
            (None, None),
        ] {
            assert!(context(focused, main).require(7).is_err());
        }
    }

    #[test]
    fn focused_attached_sheet_of_main_is_confirmed_while_blocked_parent_and_siblings_fail_closed() {
        // Focused attached sheet 102 whose parent window is main 91 (#10054).
        let sheet = Some(AxWindowId::sheet(102, 91));
        assert!(context(sheet, Some(91)).require(102).is_ok());
        assert_eq!(
            context(sheet, Some(91)).status(102),
            MenuWindowStatus::Confirmed { is_sheet: true }
        );

        // Modal-blocked parent document 91 is refused with sheet 102 confirmed
        // as the active key window so callers do not retarget document menus
        // onto the sheet.
        assert!(context(sheet, Some(91)).require(91).is_err());
        assert_eq!(context(sheet, Some(91)).confirmed(), Some(102));
        assert_eq!(
            context(sheet, Some(91)).status(91),
            MenuWindowStatus::BlockedBySheet {
                focused: 102,
                main: 91,
            }
        );

        // Unrelated third window 99 while sheet 102 is open over 91 stays Other
        // so background invoke_menu may still attempt switching key to it.
        assert_eq!(context(sheet, Some(91)).status(99), MenuWindowStatus::Other);
        assert!(context(sheet, Some(91)).require(99).is_err());
        assert_eq!(context(sheet, Some(91)).confirmed(), Some(102));

        // Nested sheet 110 (e.g. Go to Folder) over sheet 102 over main 91.
        let nested = Some(AxWindowId::nested_sheet(110, 102, 91));
        assert!(context(nested, Some(91)).require(110).is_ok());
        assert_eq!(
            context(nested, Some(91)).status(110),
            MenuWindowStatus::Confirmed { is_sheet: true }
        );
        for blocked in [102, 91] {
            assert_eq!(
                context(nested, Some(91)).status(blocked),
                MenuWindowStatus::BlockedBySheet {
                    focused: 110,
                    main: 91,
                }
            );
            assert!(context(nested, Some(91)).require(blocked).is_err());
        }

        // Unrelated second document window (or orphan sheet whose parent did
        // not resolve to main, so `own == root == 102`) must still fail closed.
        let unrelated = Some(AxWindowId::window(102));
        assert!(context(unrelated, Some(91)).require(102).is_err());
        assert_eq!(context(unrelated, Some(91)).confirmed(), None);
        assert_eq!(
            context(unrelated, Some(91)).status(102),
            MenuWindowStatus::Other
        );

        // Sheet attached to a different window (80) than main (91), or with
        // missing main, fails closed.
        let wrong_parent = Some(AxWindowId::sheet(102, 80));
        assert!(context(wrong_parent, Some(91)).require(102).is_err());
        assert_eq!(context(wrong_parent, Some(91)).confirmed(), None);
        assert!(context(sheet, None).require(102).is_err());
        assert_eq!(context(sheet, None).confirmed(), None);

        // Normal single-window case reports non-sheet Confirmed.
        assert_eq!(
            context(Some(AxWindowId::window(91)), Some(91)).status(91),
            MenuWindowStatus::Confirmed { is_sheet: false }
        );
    }

    #[test]
    fn unbound_menu_refuses_before_dispatch_with_the_exact_target() {
        let result = unbound_menu_window(42, 7, context(window(8), None), false);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["pid"], 42);
        assert_eq!(data["window_id"], 7);
        assert_eq!(data["escalation"]["recommended"], "foreground");
        assert!(data["reason"]
            .as_str()
            .unwrap()
            .contains("no menu action was dispatched"));
        // Focused and main disagree: no single key window to name.
        assert!(data.get("key_window_id").is_none());
    }

    #[test]
    fn unbound_menu_names_blocking_attached_sheet_only_when_verified() {
        let blocked = unbound_menu_window(42, 91, context(sheet(102, 91), Some(91)), false);
        let data = blocked.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["key_window_id"], 102);
        let reason = data["reason"].as_str().unwrap();
        assert!(reason.contains("no menu action was dispatched"), "{reason}");
        assert!(
            reason.contains("Window 102 is an attached sheet of window 91"),
            "{reason}"
        );

        let unrelated = unbound_menu_window(42, 102, context(window(102), Some(91)), false);
        let data = unrelated.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert!(data.get("key_window_id").is_none());
        assert!(!data["reason"].as_str().unwrap().contains("attached sheet"));
    }

    #[test]
    fn unbound_menu_names_the_key_window_for_a_background_retry() {
        let result = unbound_menu_window(42, 7, context(window(8), Some(8)), false);
        let data = result.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["key_window_id"], 8);
        let text: String = result
            .content
            .iter()
            .filter_map(|content| serde_json::to_value(content).ok())
            .filter_map(|value| value["text"].as_str().map(str::to_owned))
            .collect();
        assert!(text.contains("retry in the background with window_id 8"));
    }

    #[test]
    fn a_menu_left_open_is_flagged_on_every_result() {
        let leads_with_warning = |result: &ToolResult, rest: &str| {
            let first = serde_json::to_value(&result.content[0]).unwrap();
            let text = first["text"].as_str().unwrap();
            assert!(text.starts_with("The Window menu this call opened may still be open"));
            assert!(text.contains(rest), "{text}");
        };
        for mut result in [
            background_unavailable("invoke_menu: path segment 2 is disabled".into()),
            refusal("invoke_menu: failed".into()),
        ] {
            warn_menu_may_be_open(&mut result, "Window");
            assert_eq!(
                result.structured_content.as_ref().unwrap()["menu_may_be_open"],
                true
            );
            leads_with_warning(&result, "invoke_menu:");
        }
        // A success: the public result is rebuilt from the action record and
        // carries only the first text block, so the outcome and the warning
        // share it.
        let mut saved = background_success(
            "Saved the document.".into(),
            ActionEffect::Confirmed,
            ActionTransport::MacosAppleEvent,
            "The app's scripting interface reported the document saved",
        );
        warn_menu_may_be_open(&mut saved, "Window");
        assert_eq!(saved.content.len(), 1);
        leads_with_warning(&saved, "Saved the document.");
    }

    #[test]
    fn a_key_window_is_named_only_on_window_not_key_for_another_window() {
        // The requested window is the focused one but was not confirmed key:
        // retrying with the same id would not help.
        let result = unbound_menu_window(42, 8, context(window(8), Some(8)), false);
        assert!(result
            .structured_content
            .unwrap()
            .get("key_window_id")
            .is_none());
    }

    /// Issue #4635: an off-Space window whose sibling holds the menu context
    /// is refused with the Space named. Foreground takes the same route for
    /// that window, so the refusal must not recommend it.
    #[test]
    fn an_unbound_off_space_window_is_refused_with_the_space_named() {
        let result = unbound_menu_window(42, 7, context(window(8), Some(8)), true);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["window_id"], 7);
        assert!(data.get("escalation").is_none());
        let reason = data["reason"].as_str().unwrap();
        assert!(reason.contains("no menu action was dispatched"));
        assert!(reason.contains("on another Space"));
        assert!(reason.contains("bring_to_front"));
    }

    #[test]
    fn a_save_that_reached_the_app_is_indeterminate_and_not_refused_as_unavailable() {
        let failure = |code| {
            let refusal = crate::apple_events::ScriptRefusal {
                code,
                reason: "no answer".into(),
            };
            save_failure(
                "",
                "invoke_menu: File > Save is disabled",
                "TextEdit",
                &refusal,
            )
        };
        let text = |result: &ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("a text reply"),
        };
        for code in ["save_unconfirmed", "automation_timeout"] {
            let result = failure(code);
            let reply = text(&result);
            assert_eq!(result.is_error, Some(true));
            assert!(!text(&result).contains("invoke_menu does not activate a background app"));
            assert!(text(&result).contains("outcome is unknown"));
            let data = result.structured_content.expect("structured result");
            assert_ne!(data["code"], "background_unavailable", "{code}");
            assert_eq!(data["effect"], "indeterminate");
            assert_eq!(data["retryable"], false);
            assert_eq!(data["escalation"]["recommended"], "get_window_state");
            let sent = if code == "automation_timeout" {
                "may have reached the app"
            } else {
                "was sent"
            };
            assert!(reply.contains(sent), "{code}");
            let reason = data["escalation"]["reason"].as_str().expect("reason");
            assert!(reason.contains(sent), "{code}: {reason}");
        }
        for code in ["automation_failed", "automation_denied"] {
            let result = failure(code);
            assert!(text(&result).contains("invoke_menu does not activate a background app"));
            let data = result.structured_content.expect("structured refusal");
            assert_eq!(data["code"], "background_unavailable", "{code}");
            assert_eq!(data["effect"], "refused");
        }
        let consent = failure("automation_consent_required")
            .structured_content
            .expect("structured refusal");
        assert_eq!(consent["code"], "automation_consent_required");
    }

    #[test]
    fn a_save_that_timed_out_at_the_consent_prompt_is_refused_as_unavailable() {
        use crate::apple_events::{save_result, AutomationPermission, ScriptRefusal};
        use AutomationPermission::{Denied, Granted, NeedsConsent, Unknown};
        let timed_out = |before: AutomationPermission, after: AutomationPermission| {
            let refusal = save_result(
                Err(ScriptRefusal {
                    code: "automation_timeout",
                    reason: "the app did not answer within 30 s (a macOS Automation prompt may be \
                             waiting for the user)"
                        .into(),
                }),
                before,
                || after,
                "TextEdit",
                std::path::Path::new("/tmp/a.txt"),
            )
            .expect_err("a timeout fails the save");
            save_failure(
                "",
                "invoke_menu: File > Save is disabled",
                "TextEdit",
                &refusal,
            )
        };
        let text = |result: &ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("a text reply"),
        };
        for (before, after, refused) in [
            (NeedsConsent, NeedsConsent, true),
            (NeedsConsent, Denied, true),
            (Granted, Unknown(-50), false),
            (Granted, Denied, false),
            (NeedsConsent, Granted, false),
            (Unknown(-50), Denied, false),
            (Unknown(-50), NeedsConsent, false),
        ] {
            let result = timed_out(before, after);
            let reply = text(&result);
            let data = result.structured_content.expect("structured result");
            let case = format!("{before:?} then {after:?}");
            assert_eq!(
                reply.contains("invoke_menu does not activate a background app"),
                refused,
                "{case}"
            );
            let code = if refused {
                "background_unavailable"
            } else {
                "save_indeterminate"
            };
            assert_eq!(data["code"], code, "{case}");
            if !refused {
                assert!(!reply.contains("prompt may be waiting"), "{case}: {reply}");
            }
        }
        let declined = text(&timed_out(NeedsConsent, Denied));
        assert!(
            declined.contains("the user declined Automation for TextEdit"),
            "{declined}"
        );
        assert!(
            !declined.contains("still has no Automation permission"),
            "{declined}"
        );
        let pending = text(&timed_out(NeedsConsent, NeedsConsent));
        assert!(
            pending.contains("consent prompt may be waiting"),
            "{pending}"
        );
    }

    #[test]
    fn a_background_menu_refusal_names_the_code_and_the_route() {
        let result = background_unavailable("invoke_menu: path segment 1 is disabled".into());
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        let message = structured["refusal"]["message"].as_str().unwrap();
        assert!(message.contains("does not activate a background app"));
        assert!(message.contains("bring_to_front"));
        assert!(message.contains("delivery_mode:\"foreground\""));
        assert!(message.contains("A background hotkey does not help"));
        let reason = "hotkey cmd+s: Grant TextEdit access in System Settings > Privacy & Security > Automation";
        let result = structured_refusal("automation_consent_required", reason.into());
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "automation_consent_required");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["refusal"]["code"], "automation_consent_required");
        assert_eq!(data["refusal"]["message"], reason);
    }

    #[tokio::test]
    async fn a_dropped_background_call_never_presses_its_item() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (pressed_tx, pressed_rx) = std::sync::mpsc::channel();
        let call = tokio::spawn(run_admitted(move |admission| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            let _ = pressed_tx.send(admission.admit(|| ()).is_ok());
        }));
        started_rx.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        // The worker outlived its call and now reaches the press.
        release_tx.send(()).unwrap();
        let pressed = pressed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!pressed, "a worker whose call was dropped pressed the item");
    }

    /// The next action waits for a dropped call's worker to finish its press,
    /// instead of running beside it.
    #[tokio::test]
    async fn a_dropped_call_keeps_the_desktop_until_its_worker_returns() {
        use cua_driver_core::tool::DesktopCall;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let call = tokio::spawn(async move {
            let Ok(lane) = DesktopCall::acquire().await else {
                panic!("the desktop lane is free")
            };
            lane.scope(run_admitted(move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            }))
            .await
        });
        started_rx.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let mut next = tokio::spawn(DesktopCall::acquire());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut next)
                .await
                .is_err(),
            "the next action started while the dropped call's worker still ran"
        );
        release_tx.send(()).unwrap();
        let next = tokio::time::timeout(Duration::from_secs(5), next).await;
        assert!(next
            .expect("starts once the worker returns")
            .unwrap()
            .is_ok());
    }

    #[tokio::test]
    async fn a_live_background_call_presses_once() {
        let pressed = run_admitted(|admission| admission.admit(|| 7))
            .await
            .unwrap();
        assert!(matches!(pressed, Ok(7)));
        let cancelled = PressAdmission::default();
        drop(CancelOnDrop(cancelled.clone()));
        assert!(matches!(
            cancelled.admit(|| 7),
            Err(BackgroundPressError::Other(message)) if message.contains("cancelled")
        ));
    }

    #[test]
    fn action_selection_is_explicit_and_ordered() {
        let actions = vec!["AXShowMenu".into(), "AXPress".into()];
        assert_eq!(choose_action(&actions, false), Some("AXPress"));
        assert_eq!(choose_action(&actions, true), Some("AXPress"));
        assert_eq!(choose_action(&["AXShowMenu".into()], true), None);
    }

    #[test]
    fn a_failed_path_says_whether_its_menu_was_closed() {
        let error = || "invoke_menu: path segment 1 was not found".to_owned();
        assert_eq!(
            failure_after_press(error(), "File", Some(true)),
            "invoke_menu: path segment 1 was not found. No menu window this call opened is still on screen."
        );
        for unconfirmed in [Some(false), None] {
            assert!(failure_after_press(error(), "File", unconfirmed)
                .ends_with("The File menu this call opened may still be open: press escape on the window before other input."));
        }
    }

    #[test]
    fn segments_match_exactly_then_ignoring_case() {
        let titles: Vec<String> = ["To Next Sheet", "To Previous Sheet", "", "Go to Sheet..."]
            .map(String::from)
            .to_vec();
        assert_eq!(pick_title(&titles, "To Next Sheet"), TitleMatch::One(0));
        assert_eq!(pick_title(&titles, "to next sheet"), TitleMatch::One(0));
        assert_eq!(pick_title(&titles, "Go to Sheet…"), TitleMatch::One(3));
        assert_eq!(pick_title(&titles, "Next Sheet"), TitleMatch::None);
        let twins: Vec<String> = ["Copy", "copy"].map(String::from).to_vec();
        assert_eq!(pick_title(&twins, "Copy"), TitleMatch::One(0));
        assert_eq!(pick_title(&twins, "COPY"), TitleMatch::Ambiguous);
    }

    #[test]
    fn a_missed_segment_lists_the_items_at_its_level() {
        let path: Vec<String> = ["Sheet", "Navigate", "Next Sheet"]
            .map(String::from)
            .to_vec();
        let titles: Vec<String> = ["To Next Sheet", "", "To Previous Sheet"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            missing_segment_error(2, &path, &titles),
            "invoke_menu: path segment 2 \"Next Sheet\" was not found under \"Sheet > Navigate\". Items there: \"To Next Sheet\", \"To Previous Sheet\""
        );
        assert!(missing_segment_error(0, &path, &["File".into()]).contains("in the menu bar"));
        assert!(missing_segment_error(1, &path, &[]).contains("lists no titled items"));
        let many: Vec<String> = (0..45).map(|i| format!("Item {i}")).collect();
        assert!(missing_segment_error(1, &path, &many).ends_with("and 5 more"));
    }

    #[test]
    fn adds_ellipsis_accepts_single_append_and_rejects_strip_stack_and_other_titles() {
        assert!(adds_ellipsis("Save", "Save…"));
        assert!(adds_ellipsis("Save", "Save..."));
        assert!(adds_ellipsis(" Save ", " Save… "));
        assert!(!adds_ellipsis("Save…", "Save"));
        assert!(!adds_ellipsis("Save…", "Save……"));
        assert!(!adds_ellipsis("Save...", "Save......"));
        assert!(!adds_ellipsis("Save", "Save……"));
        assert!(!adds_ellipsis("Save", "Save As…"));
        assert!(!adds_ellipsis("Save", "Save"));
        assert!(!adds_ellipsis("", "…"));
        assert!(!adds_ellipsis("…", "……"));
    }

    #[test]
    fn a_shortcut_can_follow_an_added_ellipsis_but_not_another_command() {
        let titles = ["Save As…", "Save…"].map(String::from);
        assert_eq!(pick_title(&titles, "Save"), TitleMatch::None);
        assert_eq!(
            pick_shortcut(&titles, "Save", |i| Some(i == 1)),
            TitleMatch::One(1)
        );
        assert_eq!(
            pick_shortcut(&titles, "Save", |i| Some(i == 0)),
            TitleMatch::None
        );
        assert_eq!(
            pick_shortcut(&titles, "Save", |_| Some(false)),
            TitleMatch::None
        );
        assert_eq!(
            pick_shortcut(&titles, "Save", |_| Some(true)),
            TitleMatch::Ambiguous
        );
        assert_eq!(
            pick_shortcut(&titles, "Save", |i| if i == 1 { Some(true) } else { None }),
            TitleMatch::Ambiguous
        );
        assert_eq!(
            pick_shortcut(&titles, "Save", |i| if i == 1 { None } else { Some(false) }),
            TitleMatch::None
        );
        assert_eq!(
            pick_shortcut(&["Save".into()], "Save…", |_| Some(true)),
            TitleMatch::None
        );
        assert_eq!(
            pick_shortcut(&["Save……".into()], "Save…", |_| Some(true)),
            TitleMatch::None
        );
    }

    #[test]
    fn three_periods_match_the_ellipsis_in_menu_titles() {
        assert_eq!(
            menu_title_key(" Save As... "),
            menu_title_key("Save As\u{2026}")
        );
        assert_eq!(menu_title_key("Save As..."), menu_title_key("Save As..."));
        assert_ne!(menu_title_key("Save As"), menu_title_key("Save As\u{2026}"));
        assert_ne!(
            menu_title_key("save as..."),
            menu_title_key("Save As\u{2026}")
        );
    }

    #[test]
    fn a_dispatched_command_keeps_its_window_key_within_the_app() {
        // Another app was in front: it comes back, dispatched or not.
        assert!(restores_prior_window(8, Some(5), 7, 42, true));
        assert!(restores_prior_window(8, None, 7, 42, false));
        // A sibling window of the target app was key: it stays behind once
        // the command was dispatched, and comes back after a refusal.
        assert!(!restores_prior_window(7, Some(41), 7, 42, true));
        assert!(restores_prior_window(7, Some(41), 7, 42, false));
        // The requested window was already key: nothing to put back.
        assert!(!restores_prior_window(7, Some(42), 7, 42, false));
    }
}
