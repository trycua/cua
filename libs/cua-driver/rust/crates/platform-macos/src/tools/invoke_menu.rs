// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use core_foundation::base::{CFEqual, CFRelease, CFTypeRef};
use cua_driver_contract::InvokeMenuInput;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use super::menu_equivalent::{copy_cmd_modifiers, item_matches_combo, Combo, MAX_ITEMS};
use crate::ax::bindings::{
    ax_get_window_id, copy_action_names, copy_ax_windows, copy_ax_windows_including,
    copy_bool_attr, copy_children, copy_children_limited, copy_element_attr, copy_string_attr,
    kAXErrorSuccess, perform_action, set_bool_attr_true, AXUIElementCreateApplication,
    AXUIElementRef, AXUIElementSetMessagingTimeout,
};
use crate::ax::exact_target::{owning_window_id_with_timeout, AxWindowId};
use crate::ax::snapshot::RetainedElement;

/// `invoke_menu` opens closed menus on purpose (that is its job), so the
/// closed-menu read-gating in `may_read_children` does not apply here.
///
/// When the app's main thread is frozen, the AX calls inside
/// `resolve_exact_prefix` and `perform_action` time out with
/// `kAXErrorCannotComplete`, and the error is reported to the caller directly
/// as a path-resolution or action failure. There is no separate upfront
/// `app_unresponsive` probe: the tool detects an unresponsive app from the
/// real AX interactions it performs, the same way `get_window_state` detects
/// it from its `AXWindows` fetch (after the WindowServer ownership check).
///
/// For foreground delivery on an already-focused frozen window,
/// `focus_exact_window` will time out in its `exact_window_is_ready` poll
/// (the window never becomes stably key), and the tool reports that the
/// window did not become stably key. This is accurate: a frozen main thread
/// cannot process the AXRaise/AXMain/AXFocused mutations.
pub struct InvokeMenuTool;

use crate::ax::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS;
const MAIN_QUEUE_TIMEOUT: Duration = Duration::from_secs(5);

unsafe fn set_messaging_timeout(element: AXUIElementRef) {
    let _ = AXUIElementSetMessagingTimeout(element, AX_MESSAGING_TIMEOUT_SECONDS);
}

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| {
        let contract =
            cua_driver_contract::tool_contract("invoke_menu").expect("invoke_menu contract");
        ToolDef {
            name: contract.name,
            description: contract.description,
            input_schema: contract.input_schema,
            read_only: contract.annotations.read_only,
            destructive: contract.annotations.destructive,
            idempotent: contract.annotations.idempotent,
            open_world: contract.annotations.open_world,
        }
    })
}

fn normalized_path(path: Vec<String>) -> Result<Vec<String>, String> {
    if path.is_empty() || path.len() > 16 {
        return Err("invoke_menu: path must contain between 1 and 16 segments".into());
    }
    path.into_iter()
        .enumerate()
        .map(|(index, segment)| {
            let segment = segment.trim();
            if segment.is_empty() {
                Err(format!("invoke_menu: path segment {index} is empty"))
            } else {
                Ok(segment.to_owned())
            }
        })
        .collect()
}

/// Return the semantic menu children of an AX node. AppKit inserts an
/// untitled `AXMenu` container between a menu-bar/submenu item and its items;
/// callers express paths in visible labels, so that container is transparent.
unsafe fn semantic_children(parent: AXUIElementRef) -> Vec<AXUIElementRef> {
    let mut out = Vec::new();
    for child in copy_children(parent) {
        if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu") {
            out.extend(copy_children(child));
            CFRelease(child as CFTypeRef);
        } else {
            out.push(child);
        }
    }
    out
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

unsafe fn resolve_exact_prefix(
    menu_bar: AXUIElementRef,
    prefix: &[String],
) -> Result<AXUIElementRef, String> {
    resolve_prefix(menu_bar, prefix, None)
}

/// Upper bound on siblings inspected when matching or verifying an
/// ellipsis-renamed shortcut item.
const MAX_SHORTCUT_SIBLINGS: usize = MAX_ITEMS;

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

unsafe fn has_shortcut(item: AXUIElementRef, combo: &Combo) -> Option<bool> {
    item_matches_combo(item, combo)
}

unsafe fn resolve_prefix(
    menu_bar: AXUIElementRef,
    prefix: &[String],
    shortcut: Option<&Combo>,
) -> Result<AXUIElementRef, String> {
    let mut current = menu_bar;
    let mut owns_current = false;

    for (depth, segment) in prefix.iter().enumerate() {
        let children = semantic_children(current);
        if owns_current {
            CFRelease(current as CFTypeRef);
        }

        let titles: Vec<String> = children
            .iter()
            .map(|&child| copy_string_attr(child, "AXTitle").unwrap_or_default())
            .collect();
        let picked = match (pick_title(&titles, segment), shortcut) {
            (TitleMatch::None, Some(combo))
                if depth + 1 == prefix.len() && children.len() <= MAX_SHORTCUT_SIBLINGS =>
            {
                pick_shortcut(&titles, segment, |i| {
                    set_messaging_timeout(children[i]);
                    has_shortcut(children[i], combo)
                })
            }
            (picked, _) => picked,
        };
        let mut chosen = None;
        for (index, child) in children.into_iter().enumerate() {
            if matches!(picked, TitleMatch::One(i) if i == index) {
                chosen = Some(child);
            } else {
                CFRelease(child as CFTypeRef);
            }
        }

        match (picked, chosen) {
            (TitleMatch::One(_), Some(child)) => current = child,
            (TitleMatch::Ambiguous, _) => {
                return Err(format!("invoke_menu: path segment {depth} is ambiguous"));
            }
            _ => return Err(missing_segment_error(depth, prefix, &titles)),
        }
        owns_current = true;
    }

    if owns_current {
        Ok(current)
    } else {
        Err("invoke_menu: path is empty".into())
    }
}

/// Close the menu a failed path opened from the menu bar item `top` with
/// AXCancel on that item's menu (which also ends its submenus), and read the
/// result back from WindowServer's window list. Menu windows in
/// `menus_before` were on screen before this call and do not count.
unsafe fn close_opened_menu(
    app: AXUIElementRef,
    pid: i32,
    top: &str,
    menus_before: &[u32],
) -> Option<bool> {
    // An action that reported an error can still open its menu a moment
    // later; give it the same settle time as a hop before looking.
    std::thread::sleep(Duration::from_millis(80));
    if crate::windows::new_menu_windows(pid, menus_before)? == 0 {
        return Some(true);
    }
    let item = copy_element_attr(app, "AXMenuBar").and_then(|bar| {
        set_messaging_timeout(bar);
        let item = resolve_exact_prefix(bar, std::slice::from_ref(&top.to_owned())).ok();
        CFRelease(bar as CFTypeRef);
        item
    });
    let Some(item) = item else {
        return Some(false);
    };
    set_messaging_timeout(item);
    for child in copy_children(item) {
        set_messaging_timeout(child);
        if copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu") {
            let _ = perform_action(child, "AXCancel");
        }
        CFRelease(child as CFTypeRef);
    }
    CFRelease(item as CFTypeRef);
    crate::windows::wait_for_new_menus_closed(pid, menus_before)
}

/// The refusal for a path that failed after pressing a menu item, saying
/// whether the menu it opened was seen to close.
fn failure_after_press(error: String, top: &str, closed: Option<bool>) -> String {
    match closed {
        Some(true) => format!("{error}. No menu window this call opened is still on screen."),
        Some(false) | None => format!(
            "{error}. The {top} menu this call opened may still be open: press escape on the window before other input."
        ),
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
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Err("invoke_menu: target application is unavailable".into());
    }
    set_messaging_timeout(app);

    // Whether this call pressed a menu item (a press that reports an error
    // can still open its menu), so a failure must close what it opened.
    let mut pressed = false;
    // Unreadable now counts every menu window later as this call's, which can
    // only make the closed claim more cautious.
    let menus_before = crate::windows::menu_window_ids(pid).unwrap_or_default();
    let result = (|| {
        for depth in 0..path.len() {
            // Resolve from the live app root for every hop. Opening a menu can
            // replace its AX objects and reorder unrelated snapshot indices.
            let menu_bar = copy_element_attr(app, "AXMenuBar")
                .ok_or_else(|| "invoke_menu: target exposes no AXMenuBar".to_owned())?;
            set_messaging_timeout(menu_bar);
            let target = resolve_exact_prefix(menu_bar, &path[..=depth]);
            CFRelease(menu_bar as CFTypeRef);
            let target = target?;
            set_messaging_timeout(target);

            if copy_bool_attr(target, "AXEnabled") == Some(false) {
                CFRelease(target as CFTypeRef);
                return Err(format!("invoke_menu: path segment {depth} is disabled"));
            }
            let actions = copy_action_names(target);
            let action = choose_action(&actions, depth + 1 == path.len()).ok_or_else(|| {
                format!("invoke_menu: path segment {depth} has no usable native menu action")
            });
            let action = match action {
                Ok(action) => action,
                Err(error) => {
                    CFRelease(target as CFTypeRef);
                    return Err(error);
                }
            };
            pressed = true;
            let error = perform_action(target, action);
            CFRelease(target as CFTypeRef);
            if error != kAXErrorSuccess {
                return Err(format!(
                    "invoke_menu: native action for path segment {depth} failed with AX error {error}"
                ));
            }
            if depth + 1 != path.len() {
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        Ok(())
    })();

    // A failure after a hop opened a menu: close it, so the app is not left
    // tracking a menu (where the next menu command reports success and does
    // nothing).
    let result = result.map_err(|error| {
        if !pressed {
            return error;
        }
        let closed = close_opened_menu(app, pid, &path[0], &menus_before);
        failure_after_press(error, &path[0], closed)
    });

    CFRelease(app as CFTypeRef);
    result
}

fn select_frontmost_pid(
    front_process_matches: Option<bool>,
    workspace_fallback: impl FnOnce() -> Option<i32>,
    pid: i32,
) -> Option<i32> {
    match front_process_matches {
        Some(true) => Some(pid),
        Some(false) => None,
        None => workspace_fallback(),
    }
}

fn live_frontmost_pid(pid: i32, window_id: u32) -> Option<i32> {
    select_frontmost_pid(
        crate::input::skylight::front_process_matches(pid, window_id),
        crate::apps::frontmost_pid,
        pid,
    )
}

fn live_frontmost_app() -> Option<i32> {
    crate::windows::visible_windows()
        .into_iter()
        .find(|window| {
            crate::input::skylight::front_process_matches(window.pid, window.window_id)
                == Some(true)
        })
        .map(|window| window.pid)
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
fn focus_ax_window(pid: i32, window_id: u32) -> Result<(), String> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return Err("invoke_menu: target application is unavailable".into());
        }
        set_messaging_timeout(app);

        let mut target = None;
        for window in copy_ax_windows(app) {
            if target.is_none() && ax_get_window_id(window) == Some(window_id) {
                target = Some(window);
            } else {
                CFRelease(window as CFTypeRef);
            }
        }
        CFRelease(app as CFTypeRef);

        let Some(target) = target else {
            return Err("invoke_menu: target accessibility window is unavailable".into());
        };
        set_messaging_timeout(target);

        // SkyLight has requested native key status for this exact window. AX
        // raise/main/focus completes the corresponding visible and semantic
        // state; these writes remain best-effort for applications that expose
        // only a subset of the attributes.
        let _ = perform_action(target, "AXRaise");
        let _ = set_bool_attr_true(target, "AXMain");
        let _ = set_bool_attr_true(target, "AXFocused");
        CFRelease(target as CFTypeRef);
    }
    Ok(())
}

fn focus_ax_window_with_thread_affinity(pid: i32, window_id: u32) -> Result<(), String> {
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
    })
}

fn focus_exact_window(pid: i32, window_id: u32) -> Result<(), String> {
    let native_key_requested = crate::input::skylight::make_exact_window_key(pid, window_id);
    if !native_key_requested
        && live_frontmost_pid(pid, window_id) != Some(pid)
        && !crate::apps::activate_pid(pid)
    {
        return Err("invoke_menu: target application could not be activated".into());
    }
    if !native_key_requested {
        std::thread::sleep(Duration::from_millis(120));
    }

    focus_ax_window_with_thread_affinity(pid, window_id)?;

    // AXFocusedWindow can lead AppKit's native `isKeyWindow` state while the
    // WindowServer activation is still settling. Menu validation observes the
    // latter. Require the exact app/window pair to remain stable briefly so a
    // loaded desktop cannot expose a transiently disabled contextual item.
    let deadline = std::time::Instant::now() + Duration::from_millis(800);
    let mut stable_since = None;
    loop {
        let now = std::time::Instant::now();
        if exact_window_is_ready(
            live_frontmost_pid(pid, window_id),
            pid,
            crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.own),
            window_id,
        ) {
            let since = stable_since.get_or_insert(now);
            if now.duration_since(*since) >= Duration::from_millis(120) {
                return Ok(());
            }
        } else {
            stable_since = None;
        }
        if now >= deadline {
            return Err(format!(
                "invoke_menu: target window {window_id} did not become stably key and frontmost"
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How `invoke_menu` reaches the menu of its target window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuRoute {
    /// Make the window key, raise it, and open each menu level.
    Foreground,
    /// Resolve the path without opening a menu or raising the window.
    Background,
}

/// The foreground route raises the target window, which for a window on
/// another Space switches the user's Space (issue #4635). That window takes
/// the background route even when its app is frontmost.
fn menu_route(app_in_front: bool, window_on_current_space: Option<bool>) -> MenuRoute {
    if app_in_front && window_on_current_space != Some(false) {
        MenuRoute::Foreground
    } else {
        MenuRoute::Background
    }
}

fn exact_window_is_ready(
    frontmost_pid: Option<i32>,
    target_pid: i32,
    focused_window_id: Option<u32>,
    target_window_id: u32,
) -> bool {
    frontmost_pid == Some(target_pid) && focused_window_id == Some(target_window_id)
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
            "recommended": "verify_state",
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
    UnboundWindow {
        requested: u32,
        focused: Option<u32>,
        main: Option<u32>,
        /// The confirmed menu-context window (either `focused == main`, or a
        /// focused attached sheet whose root window is `main`), when one exists.
        confirmed: Option<u32>,
    },
    /// The requested window could not be confirmed as the app's key window
    /// before the command; `key` is the app's focused window then.
    KeyNotConfirmed {
        reason: String,
        key: Option<u32>,
    },
}

/// Make `window_id` the app's key window before a background menu command.
/// The returned scope hands key back when dropped; the caller keeps it only
/// once the command was dispatched.
fn make_menu_window_key(
    pid: i32,
    window_id: u32,
    admission: &PressAdmission,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, BackgroundPressError> {
    if live_frontmost_app().or_else(crate::apps::frontmost_pid) == Some(pid) {
        return Ok(None);
    }
    if let Some((focused, main)) = unsafe { read_live_menu_window_pair(pid) } {
        match classify_menu_window(window_id, focused, main) {
            MenuWindowStatus::Confirmed { .. } => return Ok(None),
            MenuWindowStatus::BlockedBySheet {
                focused: sheet,
                main: main_id,
            } => {
                // An attached modal sheet holds focus over this window; refuse
                // without posting key-window records that cannot move key off
                // the sheet.
                return Err(BackgroundPressError::UnboundWindow {
                    requested: window_id,
                    focused: Some(sheet),
                    main: Some(main_id),
                    confirmed: Some(sheet),
                });
            }
            MenuWindowStatus::Other => {}
        }
    }
    match admission.admit(|| super::key_scope(pid, Some(window_id)))? {
        Ok(scope) => Ok(scope),
        Err(reason) => {
            // The activation record may have gone out before the window was
            // refused as key.
            defocus_if_still_background(pid, window_id);
            Err(BackgroundPressError::KeyNotConfirmed {
                reason,
                key: crate::ax::bindings::focused_window_id_of_pid(pid).map(|window| window.own),
            })
        }
    }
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
/// A press already admitted cannot be recalled, so the worker shares the pid's
/// mutation lease and holds the desktop lane until it returns: the next action
/// waits for it rather than running beside it.
async fn run_admitted<T: Send + 'static>(
    mutation: Arc<super::BackgroundMutationLease>,
    work: impl FnOnce(&PressAdmission) -> T + Send + 'static,
) -> Result<T, tokio::task::JoinError> {
    let admission = PressAdmission::default();
    let _cancel = CancelOnDrop(admission.clone());
    let lane = cua_driver_core::tool::DesktopLease::current();
    tokio::task::spawn_blocking(move || {
        let _held = (mutation, lane);
        work(&admission)
    })
    .await
}

/// What the background route knows about the pressed item.
#[derive(Debug, Clone, Copy)]
struct PressedItem {
    is_save: bool,
    /// The item was pressed from its opened menu, not resolved without one.
    opened_menus: bool,
}

const SHORTCUT_CHANGED_ERROR: &str =
    "invoke_menu: the menu item or its shortcut changed before dispatch";

/// Whether `sibling_count` stays within `max_siblings` and exactly one sibling
/// matches the shortcut — the target item itself — with no uncertain modifier
/// reads. Stops as soon as uniqueness is disproved.
fn has_unique_shortcut_sibling(
    sibling_count: usize,
    max_siblings: usize,
    mut inspect: impl FnMut(usize) -> (bool, Option<bool>),
) -> bool {
    if sibling_count > max_siblings {
        return false;
    }
    let mut saw_self = false;
    for index in 0..sibling_count {
        let (is_self, matches) = inspect(index);
        match matches {
            Some(true) => {
                if saw_self || !is_self {
                    return false;
                }
                saw_self = true;
            }
            Some(false) => {}
            None => return false,
        }
    }
    saw_self
}

unsafe fn check_shortcut(
    item: AXUIElementRef,
    shortcut: Option<&Combo>,
    path: &mut [String],
) -> Result<(), BackgroundPressError> {
    let Some(combo) = shortcut else {
        return Ok(());
    };
    let changed = || BackgroundPressError::Other(SHORTCUT_CHANGED_ERROR.into());
    let last = path.last_mut().ok_or_else(changed)?;
    let title = copy_string_attr(item, "AXTitle").ok_or_else(changed)?;
    if has_shortcut(item, combo) != Some(true) {
        return Err(changed());
    }
    if adds_ellipsis(last, &title) {
        if copy_bool_attr(item, "AXEnabled") != Some(true) {
            return Err(changed());
        }
        // Another item can acquire the shortcut while this one is enabling.
        let parent = copy_element_attr(item, "AXParent").ok_or_else(changed)?;
        set_messaging_timeout(parent);
        let siblings = copy_children_limited(parent, MAX_SHORTCUT_SIBLINGS + 1);
        CFRelease(parent as CFTypeRef);
        let unique = has_unique_shortcut_sibling(siblings.len(), MAX_SHORTCUT_SIBLINGS, |index| {
            let sibling = siblings[index];
            set_messaging_timeout(sibling);
            (
                CFEqual(sibling as CFTypeRef, item as CFTypeRef) != 0,
                has_shortcut(sibling, combo),
            )
        });
        for sibling in siblings {
            CFRelease(sibling as CFTypeRef);
        }
        if !unique {
            return Err(changed());
        }
        *last = title;
    } else if menu_title_key(last).to_lowercase() != menu_title_key(&title).to_lowercase() {
        return Err(changed());
    }
    Ok(())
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

/// The single confirmed menu-context window for `(focused, main)`:
/// - normally the window that is both `AXFocusedWindow` and `AXMainWindow`;
/// - while a modal sheet is attached to `AXMainWindow`, the focused sheet
///   itself (`focused.own`), because AppKit keeps `AXMainWindow` on the parent
///   document (`focused.root == main`).
///
/// Any other mismatch (two separate document windows, an orphan sheet, a sheet
/// attached to a different window, or unreadable focus/main) returns `None`.
fn confirmed_menu_window(focused: Option<AxWindowId>, main: Option<u32>) -> Option<u32> {
    let (focused, main) = (focused?, main?);
    (focused.root == main).then_some(focused.own)
}

fn classify_menu_window(
    requested: u32,
    focused: Option<AxWindowId>,
    main: Option<u32>,
) -> MenuWindowStatus {
    let (Some(focused), Some(main)) = (focused, main) else {
        return MenuWindowStatus::Other;
    };
    let Some(confirmed) = confirmed_menu_window(Some(focused), Some(main)) else {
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

/// AppKit resolves document menus against its key/main window, not the ID
/// supplied by a caller. Unknown, sibling, or modal-blocked parent context
/// must fail before lookup; a focused attached sheet whose root is `main` is
/// the active key context for its own ID (#10054).
fn require_menu_window(
    requested: u32,
    focused: Option<AxWindowId>,
    main: Option<u32>,
) -> Result<(), BackgroundPressError> {
    let confirmed = confirmed_menu_window(focused, main);
    if confirmed == Some(requested) {
        Ok(())
    } else {
        Err(BackgroundPressError::UnboundWindow {
            requested,
            focused: focused.map(|window| window.own),
            main,
            confirmed,
        })
    }
}

/// Adopt an already-retained (`+1`) `AXUIElementRef` into a [`RetainedElement`]
/// so every exit path releases it.
unsafe fn adopt_ax(element: AXUIElementRef) -> RetainedElement {
    let retained = RetainedElement::retain(element as usize);
    CFRelease(element as CFTypeRef);
    retained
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
    // Only walk AXSheet ancestry when focused and main disagree, and keep
    // `own` intact so an unreadable sheet CGWindowID never collapses into
    // its parent window's ID.
    let resolved = resolve_owner()
        .filter(|id| id.own == own)
        .unwrap_or_else(|| AxWindowId::window(own));
    Some(resolved)
}

/// Read `AXFocusedWindow` (with verified sheet ancestry when it differs from
/// `AXMainWindow`) and `AXMainWindow` from `app` under bounded AX timeouts.
unsafe fn read_live_menu_window_pair_from_app(
    app: AXUIElementRef,
) -> (Option<AxWindowId>, Option<u32>) {
    let main = copy_element_attr(app, "AXMainWindow").and_then(|window| {
        let retained = adopt_ax(window);
        let ptr = retained.as_ptr() as AXUIElementRef;
        set_messaging_timeout(ptr);
        ax_get_window_id(ptr)
    });
    let focused = copy_element_attr(app, "AXFocusedWindow").and_then(|window| {
        let retained = adopt_ax(window);
        let ptr = retained.as_ptr() as AXUIElementRef;
        set_messaging_timeout(ptr);
        resolve_focused_menu_window(ax_get_window_id(ptr), main, || {
            owning_window_id_with_timeout(ptr, AX_MESSAGING_TIMEOUT_SECONDS)
        })
    });
    (focused, main)
}

unsafe fn read_live_menu_window_pair(pid: i32) -> Option<(Option<AxWindowId>, Option<u32>)> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let retained = adopt_ax(app);
    let ptr = retained.as_ptr() as AXUIElementRef;
    set_messaging_timeout(ptr);
    Some(read_live_menu_window_pair_from_app(ptr))
}

/// Inspect `pid`'s live focused/main menu context for `window_id` under
/// bounded AX timeouts.
pub(super) fn live_menu_window_status(pid: i32, window_id: u32) -> MenuWindowStatus {
    unsafe { read_live_menu_window_pair(pid) }.map_or(MenuWindowStatus::Other, |(focused, main)| {
        classify_menu_window(window_id, focused, main)
    })
}

/// Build the `window_not_key` refusal for a window modal-blocked by a focused
/// attached sheet without issuing key-window or focus mutations first.
pub(super) async fn refuse_blocked_by_sheet(
    pid: i32,
    requested: u32,
    focused_sheet: u32,
    main: u32,
) -> ToolResult {
    let off_space = tokio::task::spawn_blocking(move || {
        crate::windows::window_on_current_space_by_id(requested) == Some(false)
    })
    .await
    .unwrap_or(false);
    unbound_menu_window(
        pid,
        requested,
        Some(focused_sheet),
        Some(main),
        Some(focused_sheet),
        off_space,
    )
}

unsafe fn require_live_menu_window(
    app: AXUIElementRef,
    requested: u32,
) -> Result<(), BackgroundPressError> {
    let (focused, main) = read_live_menu_window_pair_from_app(app);
    require_menu_window(requested, focused, main)
}

/// `off_space`: WindowServer places the requested window on another Space.
/// Foreground delivery takes the same route for that window (see
/// [`menu_route`]), so the refusal names the Space and `bring_to_front`
/// instead of advising `foreground`.
fn unbound_menu_window(
    pid: i32,
    requested: u32,
    focused: Option<u32>,
    main: Option<u32>,
    confirmed: Option<u32>,
    off_space: bool,
) -> ToolResult {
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
    let mut result = super::background_refusal_result(
        pid,
        requested,
        &cua_driver_core::background_input::BackgroundRefusal {
            code: super::WINDOW_NOT_KEY,
            reason,
            advice: (!off_space).then_some("foreground"),
        },
    );
    add_key_window(&mut result, confirmed);
    result
}

/// Name the app's key window in a `window_not_key` refusal. An app-wide
/// command (View, Window, Help) runs the same from any of the app's windows,
/// so binding the call to this window works in the background; foreground is
/// only needed for a command about the requested window's own document.
fn add_key_window(result: &mut ToolResult, key: Option<u32>) {
    let Some(key) = key else {
        return;
    };
    let Some(data) = result.structured_content.as_mut() else {
        return;
    };
    if data["code"] != super::WINDOW_NOT_KEY || data["window_id"] == key {
        return;
    }
    data["key_window_id"] = serde_json::json!(key);
    result
        .content
        .push(cua_driver_core::protocol::Content::text(format!(
            "The app's key window is {key}. For an app-wide command, retry in the background with \
         window_id {key}; use delivery_mode:\"foreground\" only for a command about the \
         requested window's own document."
        )));
}

/// Resolve the whole path from the app's live menu bar, then perform the
/// final item's action. Used for a background app.
///
/// A background app keeps most items disabled: AppKit validates them against
/// its native key window, and only when their menu opens. For a disabled
/// item, make the window key inside the app (activation record plus the
/// make-key pair, no fronting), open the menu levels above the item so AppKit
/// re-validates it, and press it. Either half alone leaves the item disabled.
/// The opened menu is drawn on screen until the press closes it, so a menu
/// only opens for an item that would otherwise be refused. `menu_left_open`
/// is set when a menu this call opened could not be confirmed closed.
unsafe fn invoke_path_in_background(
    pid: i32,
    window_id: u32,
    path: &mut [String],
    shortcut: Option<&Combo>,
    admission: &PressAdmission,
    menu_left_open: &mut bool,
) -> Result<PressedItem, BackgroundPressError> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Err(BackgroundPressError::Other(
            "invoke_menu: target application is unavailable".into(),
        ));
    }
    set_messaging_timeout(app);
    if let Err(error) = require_live_menu_window(app, window_id) {
        CFRelease(app as CFTypeRef);
        return Err(error);
    }
    let menu_bar = copy_element_attr(app, "AXMenuBar");
    CFRelease(app as CFTypeRef);
    let menu_bar = menu_bar.ok_or_else(|| {
        BackgroundPressError::Other("invoke_menu: target exposes no AXMenuBar".to_owned())
    })?;
    set_messaging_timeout(menu_bar);
    let target = resolve_prefix(menu_bar, path, shortcut);
    CFRelease(menu_bar as CFTypeRef);
    let target = target.map_err(BackgroundPressError::Other)?;
    set_messaging_timeout(target);
    let is_save = item_is_save(target);
    let mut primed = false;
    // The activation record may have gone out even when a later make-key
    // record failed, so the defocus is owed whenever the records were tried.
    let mut records_tried = false;
    // Menu windows on screen before this call opened any, once it does.
    let mut menus_before: Option<Vec<u32>> = None;
    let result = (|| {
        // Preserve enablement priming for an already-bound document. The
        // context check above prevents this from switching to a sibling after
        // resolving that sibling's menu; the check below revalidates dispatch.
        if copy_bool_attr(target, "AXEnabled") == Some(false) && !admission.is_cancelled() {
            // Path lookup is several AX round trips: confirm the window is
            // still the menu context before the records, so they never make
            // a window key that the check below would then accept.
            let app = AXUIElementCreateApplication(pid);
            if app.is_null() {
                return Err(BackgroundPressError::Other(
                    "invoke_menu: target application is unavailable".into(),
                ));
            }
            set_messaging_timeout(app);
            let bound = require_live_menu_window(app, window_id);
            CFRelease(app as CFTypeRef);
            bound?;
            let posted = admission.admit(|| {
                records_tried = true;
                crate::input::skylight::post_window_key_records(pid, None, window_id)
            })?;
            if posted {
                primed = true;
                wait_until_enabled(target);
            }
        }
        let enabled = copy_bool_attr(target, "AXEnabled") != Some(false);
        if enabled {
            check_shortcut(target, shortcut, path)?;
        } else if !primed {
            return Err(disabled_in_background(path, is_save));
        }
        // Revalidate after path resolution, immediately before the menu opens
        // or the item is pressed. Never fix a mismatch by silently switching
        // documents.
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return Err(BackgroundPressError::Other(
                "invoke_menu: target application is unavailable before dispatch".into(),
            ));
        }
        set_messaging_timeout(app);
        let bound = (|| -> Result<Option<&'static str>, BackgroundPressError> {
            require_live_menu_window(app, window_id)?;
            if !enabled {
                return Ok(None);
            }
            let actions = copy_action_names(target);
            let action = choose_action(&actions, true).ok_or_else(|| {
                BackgroundPressError::Other(
                    "invoke_menu: the final menu item has no usable native menu action".to_owned(),
                )
            })?;
            // The action query is an AX round trip: re-read the context after
            // it, immediately before the press.
            require_live_menu_window(app, window_id)?;
            Ok(Some(action))
        })();
        CFRelease(app as CFTypeRef);
        let Some(action) = bound? else {
            menus_before = Some(crate::windows::menu_window_ids(pid).unwrap_or_default());
            return match press_in_opened_menus(pid, window_id, path, shortcut, admission)? {
                true => Ok(PressedItem {
                    is_save,
                    opened_menus: true,
                }),
                false => Err(disabled_in_background(path, is_save)),
            };
        };
        let error = admission.admit(|| perform_action(target, action))?;
        if error != kAXErrorSuccess {
            return Err(BackgroundPressError::Other(format!(
                "invoke_menu: native action for the final menu item failed with AX error {error}"
            )));
        }
        Ok(PressedItem {
            is_save,
            opened_menus: false,
        })
    })();
    CFRelease(target as CFTypeRef);
    if let Some(before) = menus_before {
        // The press closes the menu; a disabled item or a failure leaves it
        // open on the user's screen.
        let app = AXUIElementCreateApplication(pid);
        let closed = if app.is_null() {
            None
        } else {
            set_messaging_timeout(app);
            let closed = close_opened_menu(app, pid, &path[0], &before);
            CFRelease(app as CFTypeRef);
            closed
        };
        *menu_left_open = closed != Some(true);
    }
    if records_tried {
        // The app still believes it is active; tell it otherwise so it does
        // not draw or route input as the front app behind the user's window.
        std::thread::sleep(ENABLE_POLL);
        defocus_if_still_background(pid, window_id);
    }
    result
}

fn disabled_in_background(path: &[String], is_save: bool) -> BackgroundPressError {
    BackgroundPressError::Disabled {
        message: format!(
            "invoke_menu: path segment {} is disabled while the app is in the background",
            path.len().saturating_sub(1)
        ),
        is_save,
    }
}

unsafe fn wait_until_enabled(item: AXUIElementRef) {
    let mut waited = Duration::ZERO;
    while waited < ENABLE_WAIT && copy_bool_attr(item, "AXEnabled") == Some(false) {
        std::thread::sleep(ENABLE_POLL);
        waited += ENABLE_POLL;
    }
}

/// Whether `item` opens a menu: a menu bar item, or a menu item that holds a
/// submenu.
unsafe fn opens_menu(item: AXUIElementRef) -> bool {
    match copy_string_attr(item, "AXRole").as_deref() {
        Some("AXMenuBarItem") => true,
        Some("AXMenuItem") => {
            let mut submenu = false;
            for child in copy_children(item) {
                submenu |= copy_string_attr(child, "AXRole").as_deref() == Some("AXMenu");
                CFRelease(child as CFTypeRef);
            }
            submenu
        }
        _ => false,
    }
}

/// Tell the app it is no longer active after this call posted key-window
/// records to it, unless it has come to the front meanwhile: the record would
/// then defocus the user's own front app.
fn defocus_if_still_background(pid: i32, window_id: u32) {
    if live_frontmost_app().or_else(crate::apps::frontmost_pid) != Some(pid) {
        crate::input::skylight::post_app_defocus_record(pid, window_id);
    }
}

/// Return `Ok(false)` when an opened menu's item stays disabled instead of
/// running `check`, preserving `BackgroundPressError::Disabled` (and its
/// Save / foreground fallbacks) for an ellipsis-renamed disabled item.
fn verify_opened_item_before_press(
    enabled: Option<bool>,
    check: impl FnOnce() -> Result<(), BackgroundPressError>,
) -> Result<bool, BackgroundPressError> {
    if enabled == Some(false) {
        return Ok(false);
    }
    check()?;
    Ok(true)
}

/// Whether a non-final menu level should report `Disabled` (`Ok(false)`) rather
/// than failing as an unopenable menu path: inside an already-opened parent
/// menu (`depth > 0`) AppKit has already validated the submenu, and at the top
/// level (`depth == 0`) a disabled item counts once opening it fails.
fn submenu_level_is_disabled(
    is_menu: bool,
    depth: usize,
    enabled: Option<bool>,
    open_failed: bool,
) -> bool {
    is_menu && enabled == Some(false) && (depth > 0 || open_failed)
}

/// Open each menu level above the final item of `path`, wait for the item to
/// enable, and press it. `Ok(false)` when it stays disabled; the caller closes
/// whatever menu is left open. Each opening and the press are admitted
/// separately, and the window context is re-read right before the press.
unsafe fn press_in_opened_menus(
    pid: i32,
    window_id: u32,
    path: &mut [String],
    shortcut: Option<&Combo>,
    admission: &PressAdmission,
) -> Result<bool, BackgroundPressError> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return Err(BackgroundPressError::Other(
            "invoke_menu: target application is unavailable".into(),
        ));
    }
    set_messaging_timeout(app);
    // Resolve from the live app root for every hop: opening a menu can
    // replace its AX objects.
    let resolve = |prefix: &[String],
                   combo: Option<&Combo>|
     -> Result<AXUIElementRef, BackgroundPressError> {
        let menu_bar = copy_element_attr(app, "AXMenuBar").ok_or_else(|| {
            BackgroundPressError::Other("invoke_menu: target exposes no AXMenuBar".to_owned())
        })?;
        set_messaging_timeout(menu_bar);
        let item = resolve_prefix(menu_bar, prefix, combo);
        CFRelease(menu_bar as CFTypeRef);
        let item = item.map_err(BackgroundPressError::Other)?;
        set_messaging_timeout(item);
        Ok(item)
    };
    let result = (|| {
        for depth in 0..path.len().saturating_sub(1) {
            let level = resolve(&path[..=depth], None)?;
            let is_menu = opens_menu(level);
            // Inside an already-opened parent menu (`depth > 0`), AppKit has
            // validated `level`. Check the window context before treating a
            // disabled submenu (such as Edit > Find while a modal sheet is
            // open) as `Disabled`, so a focus mismatch still fails with
            // `window_not_key`.
            if depth > 0
                && submenu_level_is_disabled(
                    is_menu,
                    depth,
                    copy_bool_attr(level, "AXEnabled"),
                    false,
                )
            {
                CFRelease(level as CFTypeRef);
                require_live_menu_window(app, window_id)?;
                return Ok(false);
            }
            let actions = copy_action_names(level);
            // Opening a menu can replace its children: only open an item
            // that still opens a menu, so a same-titled command that took
            // its place is never pressed, and only for the requested window.
            let opened = if is_menu {
                require_live_menu_window(app, window_id).and_then(|()| {
                    admission.admit(|| {
                        choose_action(&actions, false)
                            .is_some_and(|action| perform_action(level, action) == kAXErrorSuccess)
                    })
                })
            } else {
                Ok(false)
            };
            let disabled = matches!(opened, Ok(false))
                && submenu_level_is_disabled(
                    is_menu,
                    depth,
                    copy_bool_attr(level, "AXEnabled"),
                    true,
                );
            CFRelease(level as CFTypeRef);
            if !opened? {
                if disabled {
                    return Ok(false);
                }
                return Err(BackgroundPressError::Other(format!(
                    "invoke_menu: path segment {depth} could not be opened in the background"
                )));
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        let item = resolve(path, shortcut)?;
        wait_until_enabled(item);
        let pressed = (|| {
            if !verify_opened_item_before_press(copy_bool_attr(item, "AXEnabled"), || {
                check_shortcut(item, shortcut, path)
            })? {
                return Ok(false);
            }
            let actions = copy_action_names(item);
            let action = choose_action(&actions, true).ok_or_else(|| {
                BackgroundPressError::Other(
                    "invoke_menu: the final menu item has no usable native menu action".to_owned(),
                )
            })?;
            // The wait above can outlast a document closing or key moving to
            // a sibling: re-read the context immediately before the press.
            require_live_menu_window(app, window_id)?;
            match admission.admit(|| perform_action(item, action))? {
                error if error == kAXErrorSuccess => Ok(true),
                error => Err(BackgroundPressError::Other(format!(
                    "invoke_menu: native action for the final menu item failed with AX error \
                     {error}"
                ))),
            }
        })();
        CFRelease(item as CFTypeRef);
        pressed
    })();
    CFRelease(app as CFTypeRef);
    result
}

/// The file behind a document window (its `AXDocument` URL), if any.
fn document_path_of_window(pid: i32, window_id: u32) -> Option<std::path::PathBuf> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        set_messaging_timeout(app);
        let mut url = None;
        // `AXWindows` omits a window on another Space; the probe recovers it.
        for window in copy_ax_windows_including(app, pid, window_id) {
            if url.is_none() && ax_get_window_id(window) == Some(window_id) {
                url = copy_string_attr(window, "AXDocument");
            }
            CFRelease(window as CFTypeRef);
        }
        CFRelease(app as CFTypeRef);
        url.as_deref()
            .and_then(crate::apple_events::file_url_to_path)
    }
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
    fn preface(&self, path: &[String]) -> String {
        match self {
            MenuRequest::Path => String::new(),
            MenuRequest::KeyEquivalent(combo, _) => format!(
                "{combo} is the key equivalent of {}. Key events do not reach a background \
                 app's menus, so no keys were sent. ",
                path.join(" > ")
            ),
        }
    }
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
/// as a click on it would. Done in the admitted worker, under the pid's
/// mutation lease, and skipped when the app has come to the front since the
/// route was chosen or the window already is the menu context.
pub(super) async fn run_in_background(
    pid: i32,
    window_id: u32,
    path: Vec<String>,
    request: MenuRequest,
    make_key: bool,
) -> ToolResult {
    let mutation = Arc::new(super::acquire_background_mutation(pid).await);
    let document = tokio::task::spawn_blocking(move || document_path_of_window(pid, window_id))
        .await
        .ok()
        .flatten();
    let before = document
        .as_deref()
        .and_then(crate::apple_events::modified_time);
    let mut press_path = path.clone();
    let shortcut = match &request {
        MenuRequest::KeyEquivalent(_, combo) => Some(combo.clone()),
        MenuRequest::Path => None,
    };
    let outcome = run_admitted(mutation.clone(), move |admission| {
        let _key_focus = crate::key_focus_guard::protect(pid);
        let mut menu_left_open = false;
        let scope = if make_key {
            match make_menu_window_key(pid, window_id, admission) {
                Ok(scope) => scope,
                Err(error) => return (Err(error), false, press_path),
            }
        } else {
            None
        };
        let result = unsafe {
            invoke_path_in_background(
                pid,
                window_id,
                &mut press_path,
                shortcut.as_ref(),
                admission,
                &mut menu_left_open,
            )
        };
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
                std::thread::sleep(ENABLE_POLL);
                defocus_if_still_background(pid, window_id);
            }
        }
        (result, menu_left_open, press_path)
    })
    .await;
    let (outcome, menu_left_open, path) = match outcome {
        Ok((result, menu_left_open, resolved)) => (Ok(result), menu_left_open, resolved),
        Err(error) => (Err(error), false, path),
    };
    let preface = request.preface(&path);
    let mut result = match outcome {
        Ok(Ok(PressedItem { is_save: true, .. })) if document.is_some() => {
            let file = document.clone().expect("checked");
            let written = tokio::task::spawn_blocking(move || {
                crate::apple_events::wait_for_new_mtime(&file, before, Duration::from_secs(2))
            })
            .await
            .unwrap_or(false);
            let file = document.expect("checked");
            if written {
                background_success(
                    format!(
                        "{preface}Pressed {} through accessibility with the app in the \
                         background (not activated). Verified: {} was written to disk.",
                        path.join(" > "),
                        file.display()
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAxAction,
                    "The document's file modification time moved after the press",
                )
            } else {
                background_success(
                    format!(
                        "{preface}Pressed {} through accessibility with the app in the \
                         background (not activated), but {} did not change on disk within 2 s. \
                         The document may have had no unsaved changes, or the save did not run; \
                         verify from fresh state.",
                        path.join(" > "),
                        file.display()
                    ),
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    "AX accepted the press; the file modification time did not move",
                )
            }
        }
        Ok(Ok(PressedItem { opened_menus, .. })) => background_success(
            format!(
                "{preface}Invoked {} through accessibility with the app in the background (not \
                 activated); verify the command's semantic effect from fresh state.",
                path.join(" > ")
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
        Ok(Err(BackgroundPressError::Disabled {
            is_save: true,
            message,
        })) if document.is_some() => {
            let file = document.expect("checked");
            let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
            let app_name =
                crate::apps::get_app_name_for_pid(pid).unwrap_or_else(|| "the app".into());
            let save_file = file.clone();
            let save_app = app_name.clone();
            let saved = tokio::task::spawn_blocking(move || {
                crate::apple_events::save_document(&bundle_id, &save_app, &save_file)
            })
            .await;
            match saved {
                Ok(Ok(saved)) => background_success(
                    format!(
                        "{preface}{} is disabled while {app_name} is in the background, so the \
                         document was saved through {app_name}'s scripting interface instead \
                         (not activated). Verified: {app_name} reports no unsaved changes{}.",
                        path.join(" > "),
                        if saved.file_written {
                            format!(" and {} was written to disk", file.display())
                        } else {
                            format!(
                                "; {} did not change on disk because it already held the \
                                 document's content",
                                file.display()
                            )
                        }
                    ),
                    ActionEffect::Confirmed,
                    ActionTransport::MacosAppleEvent,
                    "The app's scripting interface reported the document saved",
                ),
                Ok(Err(refusal)) => save_failure(&preface, &message, &app_name, &refusal),
                Err(error) => refusal(format!("invoke_menu: blocking task failed: {error}")),
            }
        }
        Ok(Err(BackgroundPressError::Disabled { message, .. })) => {
            background_unavailable(format!("{preface}{message}"))
        }
        Ok(Err(BackgroundPressError::UnboundWindow {
            requested,
            focused,
            main,
            confirmed,
        })) => {
            let off_space = tokio::task::spawn_blocking(move || {
                crate::windows::window_on_current_space_by_id(requested) == Some(false)
            })
            .await
            .unwrap_or(false);
            unbound_menu_window(pid, requested, focused, main, confirmed, off_space)
        }
        Ok(Err(BackgroundPressError::KeyNotConfirmed { .. }))
            if crate::input::skylight::windowserver_connection_invalid() =>
        {
            super::windowserver_connection_refusal(pid, Some(window_id))
        }
        Ok(Err(BackgroundPressError::KeyNotConfirmed { reason, key })) => {
            let mut result = super::background_refusal_result(
                pid,
                window_id,
                &cua_driver_core::background_input::BackgroundRefusal {
                    code: super::WINDOW_NOT_KEY,
                    reason,
                    advice: Some("foreground"),
                },
            );
            add_key_window(&mut result, key);
            result
        }
        Ok(Err(BackgroundPressError::Other(error))) => refusal(error),
        Err(error) => refusal(format!("invoke_menu: blocking task failed: {error}")),
    };
    if menu_left_open {
        warn_menu_may_be_open(&mut result, &path[0]);
    }
    result
}

/// Mark `result` of a call whose opened menu could not be confirmed closed,
/// whatever it reports otherwise: the menu may still take the next input.
/// The warning leads the first text block, which a successful action's
/// public result carries as its summary; a refusal also gets
/// `menu_may_be_open`, which `press_key` reads before falling back to keys.
fn warn_menu_may_be_open(result: &mut ToolResult, top: &str) {
    let warning = format!(
        "The {top} menu this call opened may still be open: press escape on the window before \
         other input."
    );
    match result.content.first_mut() {
        Some(cua_driver_core::protocol::Content::Text { text, .. }) => {
            *text = format!("{warning} {text}");
        }
        _ => result
            .content
            .insert(0, cua_driver_core::protocol::Content::text(warning)),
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
    // A confirmed result rests on a readback of the effect (the file on disk
    // or the app's own saved state), not on the AX return code.
    let kind = if matches!(effect, ActionEffect::Confirmed) {
        EvidenceKind::ValueReadback
    } else {
        EvidenceKind::NativeApiResult
    };
    ToolResult::text(text).with_action_record(
        ActionExecutionRecord::builder(effect, transport, RequestedDelivery::Background)
            .actual_delivery(ActualDelivery::Background)
            .evidence(ActionEvidence {
                kind,
                detail: detail.into(),
            })
            .build()
            .expect("invoke_menu record is valid"),
    )
}

fn refusal(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": { "code": "menu_path_unavailable", "message": message }
    }))
}

#[async_trait]
impl Tool for InvokeMenuTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        // The menu bar belongs to the app: with only a pid, use its focused
        // window.
        let mut args = args;
        super::default_window_for_pid(&mut args);
        let prompt = cua_driver_core::security_prompt::PromptInput::from_args(&args);
        let input: InvokeMenuInput =
            match cua_driver_core::tool_args::parse_typed_input("invoke_menu", args) {
                Ok(input) => input,
                Err(result) => return result,
            };
        let path = match normalized_path(input.path) {
            Ok(path) => path,
            Err(error) => return refusal(error),
        };
        let pid = match i32::try_from(input.pid) {
            Ok(pid) => pid,
            Err(_) => return refusal("invoke_menu: pid is out of range".into()),
        };
        if let Err(refusal) = crate::security_prompt::refuse_pid(prompt, pid) {
            return refusal;
        }
        let window_id = match u32::try_from(input.window_id) {
            Ok(window_id) => window_id,
            Err(_) => return refusal("invoke_menu: window_id is out of range".into()),
        };
        if !crate::windows::all_windows()
            .iter()
            .any(|window| window.pid == pid && window.window_id == window_id)
        {
            return refusal("invoke_menu: window_id does not belong to pid".into());
        }

        // A background target: invoke the item without activating the app or
        // raising its window. When macOS keeps the item unavailable to a
        // background app, refuse and say so instead of activating it.
        let (app_in_front, route) = tokio::task::spawn_blocking(move || {
            let app_in_front =
                live_frontmost_app().or_else(crate::apps::frontmost_pid) == Some(pid);
            let route = menu_route(
                app_in_front,
                crate::windows::window_on_current_space_by_id(window_id),
            );
            (app_in_front, route)
        })
        .await
        .unwrap_or((false, MenuRoute::Background));
        if route == MenuRoute::Background {
            return run_in_background(pid, window_id, path, MenuRequest::Path, !app_in_front).await;
        }

        let outcome = tokio::task::spawn_blocking(move || {
            let prior_frontmost = live_frontmost_app().or_else(crate::apps::frontmost_pid);
            let prior_frontmost_window = prior_frontmost.and_then(|prior| {
                crate::ax::bindings::focused_window_id_of_pid(prior).map(|window| window.own)
            });
            let needs_activation = prior_frontmost != Some(pid);

            let result = focus_exact_window(pid, window_id)
                .and_then(|()| unsafe { invoke_path(pid, &path) });

            // Restore the exact prior key window when one was observable,
            // including across applications. Falling back to app activation
            // preserves the previous behavior for apps without an AX window.
            if let Some(prior_pid) = prior_frontmost {
                if restores_prior_window(
                    prior_pid,
                    prior_frontmost_window,
                    pid,
                    window_id,
                    result.is_ok(),
                ) {
                    let restored_exact = prior_frontmost_window.is_some_and(|prior_window_id| {
                        focus_exact_window(prior_pid, prior_window_id).is_ok()
                    });
                    if needs_activation && !restored_exact {
                        let _ = crate::apps::activate_pid(prior_pid);
                    }
                }
            }
            result
        })
        .await;

        match outcome {
            Ok(Ok(())) => ToolResult::text(
                "Resolved the live native menu path and dispatched its final accessibility action; verify the command's semantic effect from fresh state.",
            )
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::MacosAxAction,
                    RequestedDelivery::Foreground,
                )
                .actual_delivery(ActualDelivery::Foreground)
                .evidence(ActionEvidence {
                    kind: EvidenceKind::NativeApiResult,
                    detail: "Every menu hop resolved uniquely and AX accepted the final action".into(),
                })
                .build()
                .expect("invoke_menu record is valid"),
            ),
            Ok(Err(error)) => refusal(error),
            Err(error) => refusal(format!("invoke_menu: blocking task failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #4635: a frontmost app's window on another Space must not be
    /// raised (that switches the user's Space), so its menu goes through the
    /// background route. Only a window known to be on another Space is
    /// diverted; an unreadable Space view keeps the app-in-front route.
    #[test]
    fn a_window_on_another_space_takes_the_background_route() {
        assert_eq!(menu_route(true, Some(false)), MenuRoute::Background);
        assert_eq!(menu_route(true, Some(true)), MenuRoute::Foreground);
        assert_eq!(menu_route(true, None), MenuRoute::Foreground);
        for space in [Some(true), Some(false), None] {
            assert_eq!(menu_route(false, space), MenuRoute::Background);
        }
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
        assert!(require_menu_window(102, sheet(102, 91), Some(91)).is_ok());
        // The command would act on the sheet, not on its parent.
        assert!(require_menu_window(91, sheet(102, 91), Some(91)).is_err());
        // A sheet of another window, or with no main window to prove it.
        assert!(require_menu_window(102, sheet(102, 90), Some(91)).is_err());
        assert!(require_menu_window(102, sheet(102, 91), None).is_err());
    }

    #[test]
    fn a_window_refused_under_its_sheet_names_the_sheet_for_a_background_retry() {
        let result = unbound_menu_window(42, 91, Some(102), Some(91), Some(102), false);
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
        assert!(matches!(
            require_menu_window(91, unmapped, Some(91)),
            Err(BackgroundPressError::UnboundWindow {
                requested: 91,
                focused: None,
                main: Some(91),
                confirmed: None,
            })
        ));
        assert_eq!(
            classify_menu_window(91, unmapped, Some(91)),
            MenuWindowStatus::Other
        );

        // If a sheet's own ID (102) was read initially but owning_window_id
        // transiently collapsed onto the parent window (91), the id.own == own
        // guard rejects the collapse so neither 91 nor 102 is confirmed.
        let collapsed = resolve_focused_menu_window(Some(102), Some(91), || window(91));
        assert_eq!(collapsed, window(102));
        for requested in [91, 102] {
            assert!(matches!(
                require_menu_window(requested, collapsed, Some(91)),
                Err(BackgroundPressError::UnboundWindow {
                    requested: r,
                    focused: Some(102),
                    main: Some(91),
                    confirmed: None,
                }) if r == requested
            ));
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
        assert!(require_menu_window(7, window(7), Some(7)).is_ok());
        for (focused, main) in [
            (window(8), Some(8)),
            (window(7), Some(8)),
            (window(8), Some(7)),
            (None, Some(7)),
            (window(7), None),
            (None, None),
        ] {
            let expected_focused = focused.map(|window| window.own);
            assert!(matches!(
                require_menu_window(7, focused, main),
                Err(BackgroundPressError::UnboundWindow { requested: 7, focused: f, main: m, .. })
                    if f == expected_focused && m == main
            ));
        }
    }

    #[test]
    fn focused_attached_sheet_of_main_is_confirmed_while_blocked_parent_and_siblings_fail_closed() {
        // Focused attached sheet 102 whose parent window is main 91 (#10054).
        let sheet = Some(AxWindowId::sheet(102, 91));
        assert!(require_menu_window(102, sheet, Some(91)).is_ok());
        assert_eq!(
            classify_menu_window(102, sheet, Some(91)),
            MenuWindowStatus::Confirmed { is_sheet: true }
        );

        // Modal-blocked parent document 91 is refused with sheet 102 confirmed
        // as the active key window so callers do not retarget document menus
        // onto the sheet.
        assert!(matches!(
            require_menu_window(91, sheet, Some(91)),
            Err(BackgroundPressError::UnboundWindow {
                requested: 91,
                focused: Some(102),
                main: Some(91),
                confirmed: Some(102),
            })
        ));
        assert_eq!(
            classify_menu_window(91, sheet, Some(91)),
            MenuWindowStatus::BlockedBySheet {
                focused: 102,
                main: 91,
            }
        );

        // Unrelated third window 99 while sheet 102 is open over 91 stays Other
        // so background invoke_menu may still attempt switching key to it.
        assert_eq!(
            classify_menu_window(99, sheet, Some(91)),
            MenuWindowStatus::Other
        );
        assert!(matches!(
            require_menu_window(99, sheet, Some(91)),
            Err(BackgroundPressError::UnboundWindow {
                requested: 99,
                focused: Some(102),
                main: Some(91),
                confirmed: Some(102),
            })
        ));

        // Nested sheet 110 (e.g. Go to Folder) over sheet 102 over main 91.
        let nested = Some(AxWindowId::nested_sheet(110, 102, 91));
        assert!(require_menu_window(110, nested, Some(91)).is_ok());
        assert_eq!(
            classify_menu_window(110, nested, Some(91)),
            MenuWindowStatus::Confirmed { is_sheet: true }
        );
        for blocked in [102, 91] {
            assert_eq!(
                classify_menu_window(blocked, nested, Some(91)),
                MenuWindowStatus::BlockedBySheet {
                    focused: 110,
                    main: 91,
                }
            );
            assert!(require_menu_window(blocked, nested, Some(91)).is_err());
        }

        // Unrelated second document window (or orphan sheet whose parent did
        // not resolve to main, so `own == root == 102`) must still fail closed.
        let unrelated = Some(AxWindowId::window(102));
        assert!(matches!(
            require_menu_window(102, unrelated, Some(91)),
            Err(BackgroundPressError::UnboundWindow {
                requested: 102,
                focused: Some(102),
                main: Some(91),
                confirmed: None,
            })
        ));
        assert_eq!(
            classify_menu_window(102, unrelated, Some(91)),
            MenuWindowStatus::Other
        );

        // Sheet attached to a different window (80) than main (91), or with
        // missing main, fails closed.
        let wrong_parent = Some(AxWindowId::sheet(102, 80));
        assert!(matches!(
            require_menu_window(102, wrong_parent, Some(91)),
            Err(BackgroundPressError::UnboundWindow {
                confirmed: None,
                ..
            })
        ));
        assert!(matches!(
            require_menu_window(102, sheet, None),
            Err(BackgroundPressError::UnboundWindow {
                confirmed: None,
                ..
            })
        ));

        // Normal single-window case reports non-sheet Confirmed.
        assert_eq!(
            classify_menu_window(91, Some(AxWindowId::window(91)), Some(91)),
            MenuWindowStatus::Confirmed { is_sheet: false }
        );
    }

    #[test]
    fn disabled_submenu_level_reports_disabled_instead_of_open_error() {
        // Inside an already-opened parent menu (`depth > 0`), a disabled
        // submenu is reported before attempting to open it.
        assert!(submenu_level_is_disabled(true, 1, Some(false), false));
        assert!(!submenu_level_is_disabled(true, 1, Some(true), false));
        assert!(!submenu_level_is_disabled(true, 1, None, false));
        // Top-level menu bar items (`depth == 0`) are only treated as disabled
        // once opening them fails.
        assert!(!submenu_level_is_disabled(true, 0, Some(false), false));
        assert!(submenu_level_is_disabled(true, 0, Some(false), true));
        // A node that no longer opens a menu is never treated as disabled here.
        assert!(!submenu_level_is_disabled(false, 1, Some(false), false));
        assert!(!submenu_level_is_disabled(false, 0, Some(false), true));
    }

    #[test]
    fn unbound_menu_refuses_before_dispatch_with_the_exact_target() {
        let result = unbound_menu_window(42, 7, Some(8), None, None, false);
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
        let blocked = unbound_menu_window(42, 91, Some(102), Some(91), Some(102), false);
        let data = blocked.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert_eq!(data["key_window_id"], 102);
        let reason = data["reason"].as_str().unwrap();
        assert!(reason.contains("no menu action was dispatched"), "{reason}");
        assert!(
            reason.contains("Window 102 is an attached sheet of window 91"),
            "{reason}"
        );

        let unrelated = unbound_menu_window(42, 102, Some(102), Some(91), None, false);
        let data = unrelated.structured_content.as_ref().unwrap();
        assert_eq!(data["code"], "window_not_key");
        assert!(data.get("key_window_id").is_none());
        assert!(!data["reason"].as_str().unwrap().contains("attached sheet"));
    }

    #[test]
    fn unbound_menu_names_the_key_window_for_a_background_retry() {
        let result = unbound_menu_window(42, 7, Some(8), Some(8), Some(8), false);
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
        let result = unbound_menu_window(42, 8, Some(8), Some(8), Some(8), false);
        assert!(result
            .structured_content
            .unwrap()
            .get("key_window_id")
            .is_none());
        // Another refusal code gets no retry advice.
        let mut other = refusal("invoke_menu: unrelated".into());
        add_key_window(&mut other, Some(8));
        assert!(other
            .structured_content
            .unwrap()
            .get("key_window_id")
            .is_none());
        assert_eq!(other.content.len(), 1);
    }

    /// Issue #4635: an off-Space window whose sibling holds the menu context
    /// is refused with the Space named. Foreground takes the same route for
    /// that window, so the refusal must not recommend it.
    #[test]
    fn an_unbound_off_space_window_is_refused_with_the_space_named() {
        let result = unbound_menu_window(42, 7, Some(8), Some(8), Some(8), true);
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
            assert_eq!(data["escalation"]["recommended"], "verify_state");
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
        let mutation = Arc::new(super::super::acquire_background_mutation(-92_002).await);
        let call = tokio::spawn(run_admitted(mutation, move |admission| {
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

    /// The next action on the same pid waits for a dropped call's worker to
    /// finish its press, instead of running beside it.
    #[tokio::test]
    async fn a_dropped_call_keeps_the_pid_until_its_worker_returns() {
        let pid = -92_001;
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        // The call holds the pid's lease while it awaits the worker, as
        // run_in_background does.
        let call = tokio::spawn(async move {
            let mutation = Arc::new(super::super::acquire_background_mutation(pid).await);
            run_admitted(mutation.clone(), move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            })
            .await
        });
        started_rx.await.unwrap();
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        let mut next = tokio::spawn(super::super::acquire_background_mutation(pid));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut next)
                .await
                .is_err(),
            "the next action started while the dropped call's worker still ran"
        );
        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), next)
            .await
            .expect("the next action starts once the worker returns")
            .unwrap();
    }

    #[tokio::test]
    async fn a_live_background_call_presses_once() {
        let mutation = Arc::new(super::super::acquire_background_mutation(-92_003).await);
        let pressed = run_admitted(mutation, |admission| admission.admit(|| 7))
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
    fn path_normalization_rejects_empty_segments() {
        assert_eq!(
            normalized_path(vec![" Window ".into(), " Left ".into()]).unwrap(),
            vec!["Window", "Left"]
        );
        assert!(normalized_path(vec!["Window".into(), "  ".into()]).is_err());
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
    fn unique_shortcut_sibling_is_bounded_and_fails_closed() {
        assert!(!has_unique_shortcut_sibling(3, 2, |_| {
            panic!("must not inspect siblings past max_siblings");
        }));
        assert!(has_unique_shortcut_sibling(2, 2, |i| (
            i == 1,
            Some(i == 1)
        )));
        let mut seen = 0;
        assert!(!has_unique_shortcut_sibling(3, 3, |i| {
            seen += 1;
            match i {
                0 => (true, Some(true)),
                1 => (false, Some(true)),
                _ => panic!("must stop after finding duplicate sibling"),
            }
        }));
        assert_eq!(seen, 2);
        assert!(!has_unique_shortcut_sibling(2, 2, |i| {
            if i == 0 {
                (true, Some(true))
            } else {
                (false, None)
            }
        }));
        assert!(!has_unique_shortcut_sibling(2, 2, |i| (
            i == 0,
            Some(false)
        )));
        assert!(!has_unique_shortcut_sibling(2, 2, |_| (true, Some(true))));
    }

    #[test]
    fn opened_menu_disabled_item_precedes_shortcut_check() {
        assert!(!verify_opened_item_before_press(Some(false), || {
            panic!("shortcut check must not run when AXEnabled is false");
        })
        .unwrap());
        let path = ["File".into(), "Save".into()];
        assert!(matches!(
            disabled_in_background(&path, true),
            BackgroundPressError::Disabled { is_save: true, .. }
        ));
        assert!(verify_opened_item_before_press(Some(true), || Ok(())).unwrap());
        assert!(matches!(
            verify_opened_item_before_press(Some(true), || {
                Err(BackgroundPressError::Other(SHORTCUT_CHANGED_ERROR.into()))
            }),
            Err(BackgroundPressError::Other(message)) if message == SHORTCUT_CHANGED_ERROR
        ));
        assert!(matches!(
            verify_opened_item_before_press(None, || {
                Err(BackgroundPressError::Other(SHORTCUT_CHANGED_ERROR.into()))
            }),
            Err(BackgroundPressError::Other(message)) if message == SHORTCUT_CHANGED_ERROR
        ));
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
    fn menu_focus_requires_the_exact_frontmost_app_and_window() {
        assert!(exact_window_is_ready(Some(7), 7, Some(42), 42));
        assert!(!exact_window_is_ready(Some(8), 7, Some(42), 42));
        assert!(!exact_window_is_ready(Some(7), 7, Some(41), 42));
        assert!(!exact_window_is_ready(Some(7), 7, None, 42));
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

    fn workspace_frontmost_must_not_be_read() -> Option<i32> {
        panic!("stale workspace state must not be consulted");
    }

    #[test]
    fn windowserver_mismatch_never_falls_back_to_stale_workspace_state() {
        assert_eq!(
            select_frontmost_pid(Some(true), workspace_frontmost_must_not_be_read, 7),
            Some(7)
        );
        assert_eq!(
            select_frontmost_pid(Some(false), workspace_frontmost_must_not_be_read, 7),
            None
        );
        assert_eq!(select_frontmost_pid(None, || Some(8), 7), Some(8));
        assert_eq!(select_frontmost_pid(None, || None, 7), None);
    }
}
