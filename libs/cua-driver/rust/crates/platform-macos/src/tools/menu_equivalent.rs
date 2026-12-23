// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the menu item a key combination stands for.
//!
//! Background key events reach a window's views but never its app's menu key
//! equivalents (see `input::keyboard::press_key_no_auth`). A background
//! `cmd+s` to TextEdit was reported as "Pressed" and saved nothing, and a
//! background `press_key` with `cmd+a` was silently dropped (#7892). When a
//! combo is a menu item's key equivalent, `hotkey` and `press_key` act on that
//! menu item through accessibility instead, or refuse when macOS keeps the item
//! disabled in the background.

use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_core::{protocol::ToolResult, tool_args::ArgsExt};
use serde_json::Value;

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_children, copy_element_attr, copy_number_attr_checked, copy_string_attr,
    kAXErrorAttributeUnsupported, kAXErrorNoValue, AXError, AXUIElementCreateApplication,
    AXUIElementRef, AXUIElementSetMessagingTimeout,
};

/// `kAXMenuItemModifier*` bits of `AXMenuItemCmdModifiers`.
const MOD_SHIFT: i64 = 1 << 0;
const MOD_OPTION: i64 = 1 << 1;
const MOD_CONTROL: i64 = 1 << 2;
const MOD_NO_COMMAND: i64 = 1 << 3;

/// Upper bound on menu items read per lookup, so a huge dynamic menu cannot
/// stall the call.
pub(super) const MAX_ITEMS: usize = 2000;

/// A hotkey as a menu key equivalent compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Combo {
    shift: bool,
    option: bool,
    control: bool,
    /// The uppercase character of the base key.
    character: String,
}

impl Combo {
    /// A combo with Command and one printable base key; `None` for anything
    /// else (no Command, a named key such as `return`), which keeps today's
    /// key-event route.
    pub(super) fn parse(modifiers: &[String], key: &str) -> Option<Self> {
        let mut cmd = false;
        let mut combo = Combo {
            shift: false,
            option: false,
            control: false,
            character: String::new(),
        };
        for modifier in modifiers {
            match modifier.to_ascii_lowercase().as_str() {
                "cmd" | "command" | "super" | "meta" | "win" => cmd = true,
                "shift" => combo.shift = true,
                "option" | "alt" => combo.option = true,
                "ctrl" | "control" => combo.control = true,
                _ => return None,
            }
        }
        let mut chars = key.chars();
        let (Some(ch), None) = (chars.next(), chars.next()) else {
            return None;
        };
        if !cmd || ch.is_whitespace() || ch.is_control() {
            return None;
        }
        combo.character = ch.to_uppercase().collect();
        Some(combo)
    }

    /// Whether a menu item with this `AXMenuItemCmdChar` and
    /// `AXMenuItemCmdModifiers` fires on this combo.
    pub(super) fn matches(&self, cmd_char: &str, modifiers: i64) -> bool {
        modifiers & MOD_NO_COMMAND == 0
            && cmd_char.to_uppercase() == self.character
            && (modifiers & MOD_SHIFT != 0) == self.shift
            && (modifiers & MOD_OPTION != 0) == self.option
            && (modifiers & MOD_CONTROL != 0) == self.control
    }

    /// Whether `cmd_char` and a modifier read fire on this combo. Returns
    /// `Some(false)` without calling `read_modifiers` when `cmd_char` cannot
    /// match, `Some(true)`/`Some(false)` when modifiers were resolved, and
    /// `None` when reading modifiers failed.
    pub(super) fn matches_with_modifiers(
        &self,
        cmd_char: &str,
        read_modifiers: impl FnOnce() -> Option<i64>,
    ) -> Option<bool> {
        if cmd_char.is_empty() || cmd_char.to_uppercase() != self.character {
            return Some(false);
        }
        read_modifiers().map(|modifiers| self.matches(cmd_char, modifiers))
    }
}

/// Interpret a checked read of `AXMenuItemCmdModifiers`.
///
/// AppKit omits `AXMenuItemCmdModifiers` (`kAXErrorNoValue` or
/// `kAXErrorAttributeUnsupported`) for a plain Command shortcut (`0`).
/// Other AX failures and non-integral or out-of-range values return `None` so
/// transient errors are never mistaken for plain Command.
pub(super) fn cmd_modifiers_from_read(read: Result<f64, AXError>) -> Option<i64> {
    match read {
        Ok(value)
            if value.is_finite()
                && value.fract() == 0.0
                && value >= i64::MIN as f64
                && value < i64::MAX as f64 =>
        {
            Some(value as i64)
        }
        Ok(_) => None,
        Err(err) if err == kAXErrorNoValue || err == kAXErrorAttributeUnsupported => Some(0),
        Err(_) => None,
    }
}

/// Read `AXMenuItemCmdModifiers` on `item`, returning `Some(0)` when the
/// attribute is absent (plain Command) and `None` on AX read errors.
///
/// # Safety
///
/// `item` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(super) unsafe fn copy_cmd_modifiers(item: AXUIElementRef) -> Option<i64> {
    cmd_modifiers_from_read(copy_number_attr_checked(item, "AXMenuItemCmdModifiers"))
}

/// Whether `item` exposes `combo` as its key equivalent. Returns `None` when
/// `AXMenuItemCmdChar` matches `combo` but reading `AXMenuItemCmdModifiers`
/// failed with a non-absence AX error.
///
/// # Safety
///
/// `item` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(super) unsafe fn item_matches_combo(item: AXUIElementRef, combo: &Combo) -> Option<bool> {
    let Some(cmd_char) = copy_string_attr(item, "AXMenuItemCmdChar") else {
        return Some(false);
    };
    combo.matches_with_modifiers(&cmd_char, || copy_cmd_modifiers(item))
}

/// A menu item found for a combo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MenuMatch {
    /// Titles from the menu bar item down to the item.
    pub path: Vec<String>,
    pub enabled: bool,
}

/// Find the item in `pid`'s menu bar whose key equivalent is `combo`. An
/// enabled match wins over a disabled one with the same equivalent. The
/// Apple menu is skipped: its commands belong to the system.
pub(super) fn find(pid: i32, combo: &Combo) -> Option<MenuMatch> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let _ = AXUIElementSetMessagingTimeout(app, 1.0);
        let bar = copy_element_attr(app, "AXMenuBar");
        CFRelease(app as CFTypeRef);
        let bar = bar?;
        let mut found: Option<MenuMatch> = None;
        let mut budget = MAX_ITEMS;
        for (index, top) in semantic_items(bar).into_iter().enumerate() {
            let title = copy_string_attr(top, "AXTitle").unwrap_or_default();
            if index > 0 || title != "Apple" {
                search(top, vec![title], combo, &mut found, &mut budget, 0);
            }
            CFRelease(top as CFTypeRef);
            if found.as_ref().is_some_and(|m| m.enabled) {
                break;
            }
        }
        CFRelease(bar as CFTypeRef);
        found
    }
}

/// The items under a menu bar item or submenu item (through the untitled
/// `AXMenu` container AppKit puts between them).
unsafe fn semantic_items(parent: AXUIElementRef) -> Vec<AXUIElementRef> {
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

unsafe fn search(
    parent: AXUIElementRef,
    path: Vec<String>,
    combo: &Combo,
    found: &mut Option<MenuMatch>,
    budget: &mut usize,
    depth: usize,
) {
    for item in semantic_items(parent) {
        if *budget == 0 || found.as_ref().is_some_and(|m| m.enabled) {
            CFRelease(item as CFTypeRef);
            continue;
        }
        *budget -= 1;
        let title = copy_string_attr(item, "AXTitle").unwrap_or_default();
        let cmd_char = copy_string_attr(item, "AXMenuItemCmdChar").unwrap_or_default();
        if !cmd_char.is_empty() {
            if combo.matches_with_modifiers(&cmd_char, || copy_cmd_modifiers(item)) == Some(true) {
                let enabled = copy_bool_attr(item, "AXEnabled") != Some(false);
                if found.is_none() || enabled {
                    let mut item_path = path.clone();
                    item_path.push(title.clone());
                    *found = Some(MenuMatch {
                        path: item_path,
                        enabled,
                    });
                }
            }
        } else if depth < 2 && !title.is_empty() {
            let mut sub_path = path.clone();
            sub_path.push(title);
            search(item, sub_path, combo, found, budget, depth + 1);
        }
        CFRelease(item as CFTypeRef);
    }
}

/// Keys may follow only a plain `background_unavailable`: not while a menu
/// the menu route opened may still be open and would take them.
pub(super) fn menu_allows_key_fallback(result: &ToolResult) -> bool {
    let data = result.structured_content.as_ref();
    result.is_error == Some(true)
        && data.and_then(|v| v["code"].as_str()) == Some("background_unavailable")
        && data.and_then(|v| v["menu_may_be_open"].as_bool()) != Some(true)
}

/// How `try_run_background_menu_equivalent` should handle a parsed Command
/// chord before touching the host app's menu bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuEquivalentPlan {
    /// Skip the host app's menu bar and send the chord as key events.
    FallThrough,
    /// Look up the chord in the host app's menu bar. When `blocked_by_sheet` is
    /// `Some((focused_sheet, main))`, a matching menu item is refused directly
    /// without posting key-window records or writing element focus.
    Lookup {
        blocked_by_sheet: Option<(u32, u32)>,
    },
}

fn plan_menu_equivalent(
    native: bool,
    in_front: bool,
    status: super::invoke_menu::MenuWindowStatus,
    remote_panel: bool,
) -> MenuEquivalentPlan {
    if !native || in_front {
        return MenuEquivalentPlan::FallThrough;
    }
    match status {
        // A focused attached sheet hosted by the Open and Save Panel Service
        // lives in that process and handles panel shortcuts (such as
        // Cmd+Shift+G for Go to Folder, Cmd+Shift+D for Desktop, and
        // Cmd+Shift+N for New Folder) directly. Routing them through the host
        // app's menu bar can collide with unrelated host items (such as
        // Edit > Find > Find Previous) (#10054).
        super::invoke_menu::MenuWindowStatus::Confirmed { is_sheet: true } if remote_panel => {
            MenuEquivalentPlan::FallThrough
        }
        super::invoke_menu::MenuWindowStatus::BlockedBySheet { focused, main } => {
            MenuEquivalentPlan::Lookup {
                blocked_by_sheet: Some((focused, main)),
            }
        }
        _ => MenuEquivalentPlan::Lookup {
            blocked_by_sheet: None,
        },
    }
}

/// Whether a disabled background menu item (`background_unavailable`) may fall
/// through to key events: LibreOffice's VCL handles shortcuts from key events
/// (#5306), and a focused attached sheet can handle its own key equivalents
/// (such as Go to Folder or Don't Save) independently of the host app's menu
/// bar (#10054).
fn allows_disabled_menu_key_fallback(
    vcl: bool,
    status: super::invoke_menu::MenuWindowStatus,
) -> bool {
    vcl || status == super::invoke_menu::MenuWindowStatus::Confirmed { is_sheet: true }
}

/// The result of a background combo whose menu route answered `result`, or
/// `None` when the combo goes out as keys.
fn menu_route_result(
    mut result: ToolResult,
    allow_disabled_key_fallback: bool,
    focused: Option<&str>,
) -> Option<ToolResult> {
    let unavailable = menu_allows_key_fallback(&result);
    if unavailable && allow_disabled_key_fallback {
        return None;
    }
    if let Some(focused) = focused.filter(|_| result.is_error == Some(true)) {
        note_focus(&mut result, focused);
    }
    if !unavailable {
        return Some(result);
    }
    if let Some(structured) = result.structured_content.as_mut() {
        structured["escalation"] = serde_json::json!({
            "recommended": "foreground",
            "reason": "macOS keeps this menu item disabled while the app is in the background, \
                       and background key events never reach a native app's menus.",
            "requires": ["window_id"]
        });
    }
    Some(result)
}

fn note_focus(result: &mut ToolResult, focused: &str) {
    let note = format!(" Before the menu command, the call wrote the keyboard focus to {focused}.");
    if let Some(cua_driver_core::protocol::Content::Text { text, .. }) = result.content.first_mut()
    {
        text.push_str(&note);
    }
    if let Some(message) = result
        .structured_content
        .as_mut()
        .and_then(|structured| structured.pointer_mut("/refusal/message"))
    {
        if let Some(text) = message.as_str() {
            *message = format!("{text}{note}").into();
        }
    }
}

/// Format a modifier list and base key for menu-equivalent result summaries
/// (e.g. `["cmd"]`, `"a"` -> `"cmd+a"`).
pub(super) fn format_chord_display(modifiers: &[String], key: &str) -> String {
    if modifiers.is_empty() {
        key.to_owned()
    } else {
        format!("{}+{key}", modifiers.join("+"))
    }
}

/// The native-window-pixel centre of a snapshot element in web content, so
/// the pixel focus click can move the page's focus to it. `None` for an element
/// outside a web area.
pub(super) async fn web_ax_focus_point(
    pid: i32,
    window_id: u32,
    element: Option<crate::ax::snapshot::RetainedElement>,
    element_index: Option<usize>,
) -> Option<(f64, f64)> {
    let (Some(element), Some(index)) = (element, element_index) else {
        return None;
    };
    let web_element = element.clone();
    let is_web = tokio::task::spawn_blocking(move || {
        super::type_text::target_in_web_area(
            pid,
            Some((web_element.as_ptr(), Some(index))),
            Some(window_id),
        )
    })
    .await
    .unwrap_or(true);
    if !is_web {
        return None;
    }
    tokio::task::spawn_blocking(move || unsafe {
        let (screen_x, screen_y) = crate::ax::bindings::element_screen_center(
            element.as_ptr() as crate::ax::bindings::AXUIElementRef
        )?;
        let frame = super::px_frame::resolve_window_px_frame(window_id).ok()?;
        Some((
            (screen_x - frame.bounds.x) * frame.scale,
            (screen_y - frame.bounds.y) * frame.scale,
        ))
    })
    .await
    .unwrap_or(None)
}

/// What the background menu route did with a combo.
pub(super) enum BackgroundMenuDispatch {
    /// The combo goes out as key events: it is no menu key equivalent here,
    /// or LibreOffice takes a disabled item's shortcut as keys. Carries the
    /// key-window scope the route acquired, if any.
    FallThrough(Option<crate::input::skylight::WindowKeyScope>),
    /// The menu route ran the item or refused; send no keys.
    Handled(ToolResult),
}

pub(super) struct BackgroundMenuTarget<'a> {
    pub state: &'a std::sync::Arc<super::ToolState>,
    pub args: &'a Value,
    pub pid: i32,
    pub window_id: u32,
    pub modifiers: &'a [String],
    pub key: &'a str,
    pub key_display: String,
    pub px: Option<f64>,
    pub py: Option<f64>,
    pub element_guard: Option<crate::ax::snapshot::RetainedElement>,
    pub element_index: Option<usize>,
}

/// Run a background combo that is a menu item's key equivalent in a native
/// app that is not in front through accessibility, or refuse when macOS
/// keeps the item disabled. No key events are sent on this route.
///
/// `focus_ax` focuses an AX element target and refuses when it cannot.
/// Call this before taking a background mutation lease for `pid`:
/// `invoke_menu::run_in_background` takes its own.
pub(super) async fn try_run_background_menu_equivalent<F>(
    target: BackgroundMenuTarget<'_>,
    focus_ax: F,
) -> BackgroundMenuDispatch
where
    F: FnOnce(usize) -> Result<(), ToolResult> + Send + 'static,
{
    let Some(combo) = Combo::parse(target.modifiers, target.key) else {
        return BackgroundMenuDispatch::FallThrough(None);
    };
    let pid = target.pid;
    let wid = target.window_id;
    let menu_item = tokio::task::spawn_blocking(move || {
        let native = !super::type_text::is_browser_pid(pid)
            && !crate::browser::electron_js::ElectronJs::is_electron(pid);
        let in_front = apps::frontmost_pid() == Some(pid);
        if !native || in_front {
            return None;
        }
        let status = super::invoke_menu::live_menu_window_status(pid, wid);
        let remote_panel = matches!(
            status,
            super::invoke_menu::MenuWindowStatus::Confirmed { is_sheet: true }
        ) && crate::windows::panel_key_recipient(pid, wid).is_some();
        match plan_menu_equivalent(native, in_front, status, remote_panel) {
            MenuEquivalentPlan::FallThrough => None,
            MenuEquivalentPlan::Lookup { blocked_by_sheet } => {
                find(pid, &combo).map(|item| (item, combo, blocked_by_sheet))
            }
        }
    })
    .await
    .ok()
    .flatten();
    let Some((item, combo, blocked_by_sheet)) = menu_item else {
        return BackgroundMenuDispatch::FallThrough(None);
    };
    if let Some((focused_sheet, main_window)) = blocked_by_sheet {
        return BackgroundMenuDispatch::Handled(
            super::invoke_menu::refuse_blocked_by_sheet(pid, wid, focused_sheet, main_window).await,
        );
    }

    // The menu command acts on the app's key window. Make the addressed window
    // key first, confirmed, or refuse: never act on another window (CUA-1767).
    let key_scope = match super::acquire_key_scope(pid, Some(wid), false).await {
        Ok(scope) => scope,
        Err(refusal) => return BackgroundMenuDispatch::Handled(refusal),
    };

    // The menu command acts on the focused element. A pixel target, or an
    // element in web content (where AXFocused can be acknowledged without
    // moving the page's focus), is focused with the pixel focus click (#5355).
    let element_ptr = target.element_guard.as_ref().map(|guard| guard.as_ptr());
    let focus_xy = match (target.px, target.py) {
        (Some(x), Some(y)) => Some((x, y, false)),
        (None, None) => {
            web_ax_focus_point(pid, wid, target.element_guard.clone(), target.element_index)
                .await
                .map(|(x, y)| (x, y, true))
        }
        _ => None,
    };
    let mut focused = match (target.element_index, focus_xy) {
        (Some(index), _) => Some(format!("element [{index}]")),
        (None, Some((x, y, _))) => Some(format!("the element at ({x:.0}, {y:.0})")),
        (None, None) => None,
    };
    if let Some((x, y, native_pixels)) = focus_xy {
        let lease = match super::gate_background_window_action(
            pid,
            wid,
            element_ptr,
            super::window_keyboard_action(
                cua_driver_core::background_input::BackgroundAction::GenericKey,
            ),
        )
        .await
        {
            Ok(lease) => lease,
            Err(refusal) => return BackgroundMenuDispatch::Handled(refusal),
        };
        let from_zoom = target
            .args
            .get("from_zoom")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let focus_result = match target.element_guard.as_ref().filter(|_| native_pixels) {
            Some(element) => super::focus_element_with_pixel_fallback(
                target.state,
                pid,
                Some(wid),
                element,
                x,
                y,
                false,
                target.args.opt_str("session"),
                target.args.opt_str("_session_id"),
                from_zoom,
                true,
                Some(&lease),
            )
            .await
            .map(super::PixelFocusOutcome::acted),
            None => {
                super::focus_by_pixel(
                    target.state,
                    pid,
                    Some(wid),
                    x,
                    y,
                    false,
                    target.args.opt_str("session"),
                    target.args.opt_str("_session_id"),
                    from_zoom,
                    native_pixels,
                    Some(&lease),
                )
                .await
            }
        };
        match focus_result {
            Ok(true) => {}
            Ok(false) => focused = None,
            Err(error) => return BackgroundMenuDispatch::Handled(error),
        }
    } else if let Some(ptr) = element_ptr {
        match tokio::task::spawn_blocking(move || focus_ax(ptr)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return BackgroundMenuDispatch::Handled(error),
            Err(error) => {
                return BackgroundMenuDispatch::Handled(ToolResult::error(format!(
                    "focus task failed: {error}"
                )));
            }
        }
    }

    let menu_result = super::invoke_menu::run_in_background(
        pid,
        wid,
        item.path,
        super::invoke_menu::MenuRequest::KeyEquivalent(target.key_display, combo),
        false,
    )
    .await;
    // LibreOffice's VCL (#5306) and focused attached sheets (#10054) can take
    // a disabled item's shortcut as keys (e.g. a panel's own key equivalent);
    // re-read live status so a sheet that closed during menu inspection fails
    // closed. Target-safety refusals survive unchanged.
    let fallback_to_keys = menu_allows_key_fallback(&menu_result)
        && tokio::task::spawn_blocking(move || {
            let vcl = crate::input::pointer_toolkit::detect(pid)
                == Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl);
            let status = if vcl {
                super::invoke_menu::MenuWindowStatus::Other
            } else {
                super::invoke_menu::live_menu_window_status(pid, wid)
            };
            allows_disabled_menu_key_fallback(vcl, status)
        })
        .await
        .unwrap_or(false);
    match menu_route_result(menu_result, fallback_to_keys, focused.as_deref()) {
        Some(result) => BackgroundMenuDispatch::Handled(result),
        None => BackgroundMenuDispatch::FallThrough(key_scope),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(modifiers: &[&str], key: &str) -> Option<Combo> {
        let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
        Combo::parse(&modifiers, key)
    }

    #[test]
    fn menu_safety_refusals_do_not_fall_back_to_keys() {
        for code in [
            "window_not_key",
            "background_unavailable",
            "automation_consent_required",
        ] {
            let result =
                ToolResult::error("refused").with_structured(serde_json::json!({ "code": code }));
            assert_eq!(
                menu_allows_key_fallback(&result),
                code == "background_unavailable"
            );
        }
        assert!(!menu_allows_key_fallback(&ToolResult::error("unknown")));
        assert!(!menu_allows_key_fallback(&ToolResult::text("done")));
        // A menu the route opened may still be open: keys would land in it.
        let open = ToolResult::error("refused").with_structured(serde_json::json!({
            "code": "background_unavailable",
            "menu_may_be_open": true
        }));
        assert!(!menu_allows_key_fallback(&open));
    }

    #[test]
    fn a_disabled_menu_item_is_refused_unless_the_app_takes_its_shortcut_as_keys() {
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "status": "refused",
                "code": "background_unavailable",
                "effect": "refused",
            }))
        };
        let refused = menu_route_result(unavailable(), false, None).expect("a native app refuses");
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.expect("structured refusal");
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert!(
            menu_route_result(unavailable(), true, None).is_none(),
            "LibreOffice takes the shortcut as keys"
        );
        let unbound = ToolResult::error("refused")
            .with_structured(serde_json::json!({ "code": "window_not_key" }));
        assert!(menu_route_result(unbound, true, None).is_some());
        assert!(menu_route_result(ToolResult::text("done"), true, None).is_some());
        let open_menu = ToolResult::error("refused").with_structured(serde_json::json!({
            "code": "background_unavailable",
            "menu_may_be_open": true,
        }));
        assert!(menu_route_result(open_menu, true, None).is_some());
    }

    #[test]
    fn remote_panel_sheets_bypass_host_menu_and_in_process_sheets_fall_back_when_disabled() {
        use super::super::invoke_menu::MenuWindowStatus;

        let sheet = MenuWindowStatus::Confirmed { is_sheet: true };
        let window = MenuWindowStatus::Confirmed { is_sheet: false };
        let blocked = MenuWindowStatus::BlockedBySheet {
            focused: 102,
            main: 91,
        };

        // Focused remote Open/Save panel sheet skips the host app's menu bar
        // so panel shortcuts like Cmd+Shift+G go straight to the panel service.
        assert_eq!(
            plan_menu_equivalent(true, false, sheet, true),
            MenuEquivalentPlan::FallThrough
        );
        // Focused in-process sheet still checks the host menu bar first (so
        // enabled Edit > Select All / Paste runs), then falls back to keys if
        // the menu item is disabled.
        assert_eq!(
            plan_menu_equivalent(true, false, sheet, false),
            MenuEquivalentPlan::Lookup {
                blocked_by_sheet: None
            }
        );
        assert!(allows_disabled_menu_key_fallback(false, sheet));
        // Normal document windows never bypass the menu bar or fall back on a
        // disabled item unless the app is LibreOffice VCL.
        assert_eq!(
            plan_menu_equivalent(true, false, window, false),
            MenuEquivalentPlan::Lookup {
                blocked_by_sheet: None
            }
        );
        assert!(!allows_disabled_menu_key_fallback(false, window));
        assert!(allows_disabled_menu_key_fallback(true, window));
        // A modal-blocked parent document refuses matching menu shortcuts
        // without bypassing to keys or falling back on disabled items.
        assert_eq!(
            plan_menu_equivalent(true, false, blocked, true),
            MenuEquivalentPlan::Lookup {
                blocked_by_sheet: Some((102, 91))
            }
        );
        assert!(!allows_disabled_menu_key_fallback(false, blocked));
        // Unrelated focused/main mismatch stays on the normal lookup path and
        // does not fall back when disabled.
        assert_eq!(
            plan_menu_equivalent(true, false, MenuWindowStatus::Other, false),
            MenuEquivalentPlan::Lookup {
                blocked_by_sheet: None
            }
        );
        assert!(!allows_disabled_menu_key_fallback(
            false,
            MenuWindowStatus::Other
        ));
        // Non-native or frontmost apps keep their existing key-event route.
        assert_eq!(
            plan_menu_equivalent(false, false, window, false),
            MenuEquivalentPlan::FallThrough
        );
        assert_eq!(
            plan_menu_equivalent(true, true, window, false),
            MenuEquivalentPlan::FallThrough
        );
    }

    #[test]
    fn a_disabled_menu_refusal_names_the_element_the_call_focused() {
        let text = |result: ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => panic!("a text reply"),
        };
        let unavailable = || {
            ToolResult::error("disabled").with_structured(serde_json::json!({
                "code": "background_unavailable",
                "refusal": { "code": "background_unavailable", "message": "disabled" },
            }))
        };
        let note = " Before the menu command, the call wrote the keyboard focus to element [3].";
        let refused =
            menu_route_result(unavailable(), false, Some("element [3]")).expect("refused");
        let message = refused.structured_content.as_ref().expect("structured")["refusal"]
            ["message"]
            .as_str()
            .expect("message")
            .to_owned();
        let focused = text(refused);
        assert!(focused.ends_with(note), "{focused}");
        assert_eq!(message, focused, "the text and the refusal message match");
        let unfocused = text(menu_route_result(unavailable(), false, None).expect("refused"));
        assert_eq!(unfocused, "disabled");
        let consent = ToolResult::error("no consent").with_structured(serde_json::json!({
            "code": "automation_consent_required",
        }));
        let consent = text(menu_route_result(consent, true, Some("element [3]")).expect("refused"));
        assert!(consent.ends_with(note), "{consent}");
        let done = text(
            menu_route_result(ToolResult::text("done"), true, Some("element [3]")).expect("done"),
        );
        assert_eq!(done, "done");
    }

    #[test]
    fn only_command_combos_with_one_printable_key_are_menu_candidates() {
        assert!(combo(&["cmd"], "s").is_some());
        assert!(combo(&["command", "shift"], "S").is_some());
        assert!(combo(&["cmd"], ",").is_some());
        assert_eq!(combo(&["ctrl"], "a"), None);
        assert_eq!(combo(&["cmd"], "return"), None);
        assert_eq!(combo(&["cmd"], "up"), None);
        assert_eq!(combo(&["cmd", "hyper"], "s"), None);
    }

    #[test]
    fn modifiers_must_match_exactly() {
        let save = combo(&["cmd"], "s").unwrap();
        assert!(save.matches("S", 0));
        assert!(save.matches("s", 0));
        assert!(!save.matches("S", MOD_SHIFT), "Save As is cmd+shift+s");
        assert!(!save.matches("S", MOD_NO_COMMAND));
        assert!(!save.matches("A", 0));
        let save_as = combo(&["cmd", "shift"], "s").unwrap();
        assert!(save_as.matches("S", MOD_SHIFT));
        assert!(!save_as.matches("S", 0));
        let minimize_all = combo(&["cmd", "option"], "m").unwrap();
        assert!(minimize_all.matches("M", MOD_OPTION));
        assert!(!minimize_all.matches("M", MOD_OPTION | MOD_CONTROL));
    }

    #[test]
    fn missing_cmd_modifiers_default_to_plain_command_while_errors_fail_closed() {
        use crate::ax::bindings::{
            kAXErrorCannotComplete, kAXErrorFailure, kAXErrorInvalidUIElement,
        };

        assert_eq!(cmd_modifiers_from_read(Ok(0.0)), Some(0));
        assert_eq!(
            cmd_modifiers_from_read(Ok(MOD_SHIFT as f64)),
            Some(MOD_SHIFT)
        );
        assert_eq!(cmd_modifiers_from_read(Err(kAXErrorNoValue)), Some(0));
        assert_eq!(
            cmd_modifiers_from_read(Err(kAXErrorAttributeUnsupported)),
            Some(0)
        );
        for error in [
            kAXErrorCannotComplete,
            kAXErrorInvalidUIElement,
            kAXErrorFailure,
        ] {
            assert_eq!(cmd_modifiers_from_read(Err(error)), None, "{error}");
        }
        assert_eq!(cmd_modifiers_from_read(Ok(f64::NAN)), None);
        assert_eq!(cmd_modifiers_from_read(Ok(f64::INFINITY)), None);
        assert_eq!(cmd_modifiers_from_read(Ok(1.5)), None);
        assert_eq!(cmd_modifiers_from_read(Ok(i64::MAX as f64)), None);

        let save = combo(&["cmd"], "s").unwrap();
        assert_eq!(
            save.matches_with_modifiers("S", || cmd_modifiers_from_read(Err(kAXErrorNoValue))),
            Some(true)
        );
        assert_eq!(
            save.matches_with_modifiers("S", || cmd_modifiers_from_read(Err(
                kAXErrorAttributeUnsupported
            ))),
            Some(true)
        );
        assert_eq!(
            save.matches_with_modifiers("S", || cmd_modifiers_from_read(Err(
                kAXErrorCannotComplete
            ))),
            None
        );
        assert_eq!(
            save.matches_with_modifiers("S", || cmd_modifiers_from_read(Ok(MOD_SHIFT as f64))),
            Some(false)
        );
        assert_eq!(
            save.matches_with_modifiers("A", || panic!("must not read modifiers for wrong key")),
            Some(false)
        );

        let save_as = combo(&["cmd", "shift"], "s").unwrap();
        assert_eq!(
            save_as.matches_with_modifiers("S", || cmd_modifiers_from_read(Err(kAXErrorNoValue))),
            Some(false)
        );
    }
}
