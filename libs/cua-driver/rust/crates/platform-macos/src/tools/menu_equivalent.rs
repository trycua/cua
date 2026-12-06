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
    copy_bool_attr, copy_children, copy_element_attr, copy_number_attr, copy_string_attr,
    AXUIElementCreateApplication, AXUIElementRef, AXUIElementSetMessagingTimeout,
};

/// `kAXMenuItemModifier*` bits of `AXMenuItemCmdModifiers`.
const MOD_SHIFT: i64 = 1 << 0;
const MOD_OPTION: i64 = 1 << 1;
const MOD_CONTROL: i64 = 1 << 2;
const MOD_NO_COMMAND: i64 = 1 << 3;

/// Upper bound on menu items read per lookup, so a huge dynamic menu cannot
/// stall the call.
const MAX_ITEMS: usize = 2000;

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
    fn matches(&self, cmd_char: &str, modifiers: i64) -> bool {
        modifiers & MOD_NO_COMMAND == 0
            && cmd_char.to_uppercase() == self.character
            && (modifiers & MOD_SHIFT != 0) == self.shift
            && (modifiers & MOD_OPTION != 0) == self.option
            && (modifiers & MOD_CONTROL != 0) == self.control
    }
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
            let modifiers = copy_number_attr(item, "AXMenuItemCmdModifiers").unwrap_or(0.0) as i64;
            if combo.matches(&cmd_char, modifiers) {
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

/// Format a modifier list and base key for menu-equivalent result summaries
/// (e.g. `["cmd"]`, `"a"` -> `"cmd+a"`).
pub(super) fn format_chord_display(modifiers: &[String], key: &str) -> String {
    if modifiers.is_empty() {
        key.to_owned()
    } else {
        format!("{}+{key}", modifiers.join("+"))
    }
}

/// The screenshot-pixel centre of a snapshot element in web content, so the
/// pixel focus click can move the page's focus to it. `None` for an element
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

/// Result of attempting to run a background Command chord via the app's menu bar.
pub(super) enum BackgroundMenuDispatch {
    /// Not a background menu key equivalent, or plain `background_unavailable`
    /// fallback: continue with normal key-event delivery.
    FallThrough(Option<crate::input::skylight::WindowKeyScope>),
    /// The menu route handled the request (success or non-fallback refusal).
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

/// Run a background Command chord through accessibility when it matches a menu
/// item's key equivalent in a native app that is not frontmost.
///
/// Must run before the caller acquires a background mutation lease for `pid`,
/// because `invoke_menu::run_in_background` acquires its own per-pid lease.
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
        if native && !in_front {
            find(pid, &combo)
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten();
    let Some(item) = menu_item else {
        return BackgroundMenuDispatch::FallThrough(None);
    };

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
        (Some(x), Some(y)) => Some((x, y)),
        (None, None) => {
            web_ax_focus_point(pid, wid, target.element_guard.clone(), target.element_index).await
        }
        _ => None,
    };
    if let Some((x, y)) = focus_xy {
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
        if let Err(error) = super::focus_by_pixel(
            target.state,
            pid,
            Some(wid),
            x,
            y,
            false,
            target.args.opt_str("session"),
            target.args.opt_str("_session_id"),
            target
                .args
                .get("from_zoom")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            Some(&lease),
        )
        .await
        {
            return BackgroundMenuDispatch::Handled(error);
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
        super::invoke_menu::MenuRequest::KeyEquivalent(target.key_display),
        false,
    )
    .await;
    // Only unavailable background menus may fall back to keys; target-safety
    // refusals must survive this route unchanged.
    if !menu_allows_key_fallback(&menu_result) {
        return BackgroundMenuDispatch::Handled(menu_result);
    }
    BackgroundMenuDispatch::FallThrough(key_scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(modifiers: &[&str], key: &str) -> Option<Combo> {
        let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
        Combo::parse(&modifiers, key)
    }

    #[test]
    fn format_chord_display_joins_modifiers_and_base_key() {
        assert_eq!(format_chord_display(&[], "a"), "a");
        assert_eq!(format_chord_display(&["cmd".into()], "a"), "cmd+a");
        assert_eq!(
            format_chord_display(&["cmd".into(), "shift".into()], "s"),
            "cmd+shift+s"
        );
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
}
