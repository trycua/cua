// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the menu item a key combination stands for. Background keys never reach an app's menu
//! shortcuts (#7892), so `press_key` acts on the item through accessibility instead.

use super::{
    live_menu_window_status, refuse_blocked_by_sheet, run_in_background, BackgroundRun,
    MenuWindowStatus, MENU_ITEM_DISABLED,
};
use crate::os::{
    gate::admit_background,
    key_scope::{acquire_key_scope, window_keyboard_action, KeyScopeHints},
    pixel_focus::focus_by_pixel,
    px_frame::resolve_window_px_frame,
    text::{is_browser_pid, target_in_web_area},
    Native,
};
use cua_driver_core::{
    background_input::BackgroundAction,
    command::{Call, Pixels},
    desktop_state::spawn_blocking,
    os::{DeliveryOutcome, FocusClick, Refusal},
};

use crate::apps;
use crate::ax::bindings::{
    copy_bool_attr, copy_children, copy_element_attr, copy_number_attr_checked, copy_string_attr,
    element_screen_center, kAXErrorAttributeUnsupported, kAXErrorNoValue, AXError, AXUIElementRef,
    Ax,
};
use crate::ax::snapshot::RetainedElement;
use crate::input::{ax_actions, pointer_toolkit, skylight::WindowKeyScope};

/// `kAXMenuItemModifier*` bits of `AXMenuItemCmdModifiers`.
const MOD_SHIFT: i64 = 1 << 0;
const MOD_OPTION: i64 = 1 << 1;
const MOD_CONTROL: i64 = 1 << 2;
const MOD_NO_COMMAND: i64 = 1 << 3;

/// Upper bound on menu items read per lookup, so a huge dynamic menu cannot
/// stall the call.
pub(crate) const MAX_ITEMS: usize = 2000;

/// A hotkey as a menu key equivalent compares it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Combo {
    shift: bool,
    option: bool,
    control: bool,
    /// The uppercase character of the base key.
    character: String,
}

impl Combo {
    /// A combo with Command and one printable key; `None` for anything else, which stays a key
    /// event.
    pub(crate) fn parse(modifiers: &[String], key: &str) -> Option<Self> {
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
    pub(crate) fn matches(&self, cmd_char: &str, modifiers: i64) -> bool {
        modifiers & MOD_NO_COMMAND == 0
            && cmd_char.to_uppercase() == self.character
            && (modifiers & MOD_SHIFT != 0) == self.shift
            && (modifiers & MOD_OPTION != 0) == self.option
            && (modifiers & MOD_CONTROL != 0) == self.control
    }

    /// Whether `cmd_char` and its modifiers fire on this combo; `None` when they could not be read.
    pub(crate) fn matches_with_modifiers(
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

/// Interpret a read of `AXMenuItemCmdModifiers`, which AppKit omits for a plain Command shortcut.
/// Other failures are `None`, never plain Command.
pub(crate) fn cmd_modifiers_from_read(read: Result<f64, AXError>) -> Option<i64> {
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

/// Read `AXMenuItemCmdModifiers`; see [`cmd_modifiers_from_read`].
pub(crate) unsafe fn copy_cmd_modifiers(item: AXUIElementRef) -> Option<i64> {
    cmd_modifiers_from_read(copy_number_attr_checked(item, "AXMenuItemCmdModifiers"))
}

/// Whether `item` has `combo` as its key equivalent; `None` when its modifiers could not be read.
pub(crate) unsafe fn item_matches_combo(item: AXUIElementRef, combo: &Combo) -> Option<bool> {
    let Some(cmd_char) = copy_string_attr(item, "AXMenuItemCmdChar") else {
        return Some(false);
    };
    combo.matches_with_modifiers(&cmd_char, || copy_cmd_modifiers(item))
}

/// A menu item found for a combo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MenuMatch {
    /// Titles from the menu bar item down to the item.
    pub path: Vec<String>,
    pub enabled: bool,
}

/// Find the item with the key equivalent `combo`, an enabled one first. The Apple menu is the
/// system's.
pub(crate) fn find(pid: i32, combo: &Combo) -> Option<MenuMatch> {
    unsafe {
        let bar = copy_element_attr(*Ax::app_within(pid, 1.0)?, "AXMenuBar")?;
        let mut found: Option<MenuMatch> = None;
        let mut budget = MAX_ITEMS;
        for (index, top) in semantic_items(*bar).into_iter().enumerate() {
            let title = copy_string_attr(*top, "AXTitle").unwrap_or_default();
            if index > 0 || title != "Apple" {
                search(*top, vec![title], combo, &mut found, &mut budget, 0);
            }
            if found.as_ref().is_some_and(|m| m.enabled) {
                break;
            }
        }
        found
    }
}

/// The items under a menu bar item or submenu item (through the untitled
/// `AXMenu` container AppKit puts between them).
pub(crate) unsafe fn semantic_items(parent: AXUIElementRef) -> Vec<Ax> {
    let mut out = Vec::new();
    for child in copy_children(parent) {
        if copy_string_attr(*child, "AXRole").as_deref() == Some("AXMenu") {
            out.extend(copy_children(*child));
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
            return;
        }
        *budget -= 1;
        let title = copy_string_attr(*item, "AXTitle").unwrap_or_default();
        let cmd_char = copy_string_attr(*item, "AXMenuItemCmdChar").unwrap_or_default();
        if !cmd_char.is_empty() {
            if combo.matches_with_modifiers(&cmd_char, || copy_cmd_modifiers(*item)) == Some(true) {
                let enabled = copy_bool_attr(*item, "AXEnabled") != Some(false);
                if found.is_none() || enabled {
                    let mut path = path.clone();
                    path.push(title);
                    *found = Some(MenuMatch { path, enabled });
                }
            }
        } else if depth < 2 && !title.is_empty() {
            let mut sub_path = path.clone();
            sub_path.push(title);
            search(*item, sub_path, combo, found, budget, depth + 1);
        }
    }
}

/// Keys may follow only a disabled menu item: not while a menu the menu route
/// opened may still be open and would take them.
fn allows_key_fallback(run: &BackgroundRun) -> bool {
    let fault = run.result.as_ref().err().and_then(Refusal::fault);
    let disabled = fault.is_some_and(|fault| fault.reason == Some(MENU_ITEM_DISABLED));
    disabled && !run.menu_left_open
}

/// The window-pixel centre of an element in web content, for the pixel focus click.
pub(crate) async fn web_ax_focus_point(
    pid: i32,
    window_id: u32,
    element: Option<RetainedElement>,
) -> Option<(f64, f64)> {
    let element = element?;
    spawn_blocking(move || unsafe {
        let target = Some(element.as_ptr());
        if !target_in_web_area(pid, target, Some(window_id)) {
            return None;
        }
        let (screen_x, screen_y) = element_screen_center(element.as_ptr() as AXUIElementRef)?;
        let frame = resolve_window_px_frame(window_id).ok()?;
        Some((
            (screen_x - frame.bounds.x) * frame.scale,
            (screen_y - frame.bounds.y) * frame.scale,
        ))
    })
    .await
    .unwrap_or(None)
}

/// A combo that is a menu item's key equivalent in a native app which is not
/// in front.
#[derive(Clone)]
pub(crate) struct Equivalent {
    path: Vec<String>,
    combo: Combo,
    /// The focused sheet and the main window under it, which it blocks.
    blocked_by_sheet: Option<(u32, u32)>,
}

/// The menu item `combo` stands for, or `None` when it goes out as key events:
/// it is no menu key equivalent here, or the app takes shortcuts as keys.
pub(crate) async fn lookup(pid: i32, window_id: u32, combo: Combo) -> Option<Equivalent> {
    spawn_blocking(move || {
        let native = !is_browser_pid(pid) && !crate::browser::is_electron(pid);
        let in_front = apps::frontmost_pid() == Some(pid);
        if !native || in_front {
            return None;
        }
        let blocked_by_sheet = match live_menu_window_status(pid, window_id) {
            // The Open and Save Panel Service handles panel shortcuts such as Cmd+Shift+G itself;
            // the host's menu bar can hold unrelated items for them (#10054).
            MenuWindowStatus::Confirmed { is_sheet: true }
                if crate::windows::panel_key_recipient(pid, window_id).is_some() =>
            {
                return None
            }
            MenuWindowStatus::BlockedBySheet { focused, main } => Some((focused, main)),
            _ => None,
        };
        let path = find(pid, &combo)?.path;
        Some(Equivalent {
            path,
            combo,
            blocked_by_sheet,
        })
    })
    .await
    .ok()
    .flatten()
}

/// What the menu route did with the combo.
pub(crate) enum Ran {
    Menu(Box<DeliveryOutcome>),
    /// LibreOffice or a sheet takes a disabled item's shortcut as keys. The
    /// window is the app's key window already, for as long as this is held.
    Keys {
        scope: Option<WindowKeyScope>,
        point_focused: bool,
    },
}

/// What the menu command is about: the element or point that gets the focus.
pub(crate) struct Subject<'a> {
    pub(crate) os: &'a Native,
    pub(crate) call: &'a Call,
    pub(crate) pid: i32,
    pub(crate) window_id: u32,
    pub(crate) point: Option<(f64, f64)>,
    pub(crate) element: Option<&'a RetainedElement>,
    pub(crate) element_index: Option<usize>,
}

/// Run the menu item through accessibility, or refuse when macOS keeps it
/// disabled. No key events are sent on this route.
pub(crate) async fn run(item: Equivalent, subject: Subject<'_>) -> Result<Ran, Refusal> {
    let (pid, wid) = (subject.pid, subject.window_id);
    if let Some((focused_sheet, main_window)) = item.blocked_by_sheet {
        return Err(refuse_blocked_by_sheet(pid, wid, focused_sheet, main_window).await);
    }
    // The menu command acts on the app's key window. Make the addressed window
    // key first, confirmed, or refuse: never act on another window (CUA-1767).
    let mut key_scope = acquire_key_scope(pid, Some(wid), false, KeyScopeHints::default()).await?;
    let focused = focus_subject(&subject, &mut key_scope).await?;
    let ran = run_in_background(pid, wid, item.path, Some(item.combo), false).await;
    // LibreOffice's VCL (#5306) and a focused sheet (#10054) handle shortcuts themselves. The
    // status is read again, so that a sheet that closed meanwhile fails closed.
    if allows_key_fallback(&ran) {
        let takes_keys = spawn_blocking(move || {
            let vcl =
                pointer_toolkit::detect(pid) == Some(pointer_toolkit::PointerReadingToolkit::Vcl);
            let sheet = MenuWindowStatus::Confirmed { is_sheet: true };
            vcl || live_menu_window_status(pid, wid) == sheet
        });
        if takes_keys.await.unwrap_or(false) {
            return Ok(Ran::Keys {
                scope: key_scope,
                point_focused: subject.point.is_some(),
            });
        }
    }
    let command = ran.path.join(" > ");
    let sent = ran.said(focused.as_deref())?;
    // A scripted save has said already what it did.
    let sent = match sent.action {
        Some(_) => sent,
        None => sent.by(format!("the menu command {command}")),
    };
    Ok(Ran::Menu(Box::new(sent)))
}

/// An explicit point can already be in native pixels after capture admission.
/// Only a point derived from a web element targets that element for AX focus.
fn pixel_focus_target(
    explicit: Option<(f64, f64)>,
    pixels: Pixels,
    element: Option<&RetainedElement>,
) -> (bool, Option<&RetainedElement>) {
    match explicit {
        Some(_) => (pixels == Pixels::Native, None),
        None => (true, element),
    }
}

/// Give the subject the focus the menu command acts on. In web content AXFocused can be
/// acknowledged without moving the page's focus, so that takes the focus click (#5355). Returns
/// what was focused.
async fn focus_subject(
    subject: &Subject<'_>,
    key_scope: &mut Option<WindowKeyScope>,
) -> Result<Option<String>, Refusal> {
    let (pid, wid) = (subject.pid, subject.window_id);
    let element = subject.element;
    let at = match subject.point {
        Some(point) => Some(point),
        None => web_ax_focus_point(pid, wid, element.cloned()).await,
    };
    let named = subject
        .element_index
        .map(|index| format!("element [{index}]"));
    if let Some(point) = at {
        let action = window_keyboard_action(BackgroundAction::GenericKey);
        admit_background(pid, wid, element.map(RetainedElement::as_ptr), action).await?;
        let (native, target) = pixel_focus_target(subject.point, subject.call.pixels, element);
        let click = FocusClick {
            pid: pid as u32,
            window_id: Some(wid.into()),
            point,
            native,
            parent: subject.call,
        };
        let focused = focus_by_pixel(subject.os, click, false, target).await?;
        if focused.used_background_pointer() {
            if let Some(scope) = key_scope.take() {
                scope.release_async().await;
                *key_scope =
                    acquire_key_scope(pid, Some(wid), false, KeyScopeHints::default()).await?;
            }
        }
        let (x, y) = point;
        let here = || format!("the element at ({x:.0}, {y:.0})");
        return Ok(focused.acted().then(|| named.unwrap_or_else(here)));
    }
    let Some(element) = element.cloned() else {
        return Ok(None);
    };
    let focused = spawn_blocking(move || {
        ax_actions::with_confirmed_key_focus(
            pid,
            Some(element.as_ptr()),
            ax_actions::focus_element,
            |target| ax_actions::element_has_keyboard_focus(pid, target),
            || Ok(()),
        )
    });
    let focused = focused.await.map_err(Refusal::task)?;
    focused?;
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::bindings::{kAXErrorCannotComplete, kAXErrorInvalidUIElement};

    fn combo(modifiers: &[&str], key: &str) -> Option<Combo> {
        let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
        Combo::parse(&modifiers, key)
    }

    #[test]
    fn only_a_web_element_point_uses_the_element_as_its_focus_target() {
        let element = unsafe { RetainedElement::retain(0) };
        for pixels in [Pixels::Native, Pixels::Screenshot] {
            let (native, target) = pixel_focus_target(Some((400.0, 600.0)), pixels, Some(&element));
            assert_eq!(native, pixels == Pixels::Native);
            assert!(target.is_none());

            let (native, target) = pixel_focus_target(None, pixels, Some(&element));
            assert!(native);
            assert!(std::ptr::eq(target.unwrap(), &element));
        }
    }

    #[test]
    fn only_a_disabled_menu_item_falls_back_to_keys() {
        let allows = |refusal: Refusal, menu_left_open| {
            allows_key_fallback(&BackgroundRun {
                result: Err(refusal),
                path: Vec::new(),
                menu_left_open,
            })
        };
        let disabled = || Refusal::background("disabled").reason(MENU_ITEM_DISABLED);
        assert!(allows(disabled(), false));
        // A menu the route opened may still be open: keys would land in it.
        assert!(!allows(disabled(), true));
        assert!(!allows(Refusal::background("no consent"), false));
    }

    #[test]
    fn a_menu_item_matches_one_printable_key_with_the_exact_modifiers() {
        for (modifiers, key) in [
            (&["ctrl"][..], "a"),
            (&["cmd"], "return"),
            (&["cmd"], "up"),
            (&["cmd", "hyper"], "s"),
        ] {
            assert_eq!(combo(modifiers, key), None, "{modifiers:?} {key}");
        }
        let save = combo(&["cmd"], "s").unwrap();
        assert!(save.matches("S", 0) && save.matches("s", 0));
        assert!(!save.matches("S", MOD_SHIFT) && !save.matches("S", MOD_NO_COMMAND));
        assert!(!save.matches("A", 0));
        let save_as = combo(&["command", "shift"], "S").unwrap();
        assert!(save_as.matches("S", MOD_SHIFT) && !save_as.matches("S", 0));
        assert!(combo(&["cmd"], ",").is_some());
    }

    #[test]
    fn missing_cmd_modifiers_mean_plain_command_while_errors_fail_closed() {
        for (read, modifiers) in [
            (Ok(MOD_SHIFT as f64), Some(MOD_SHIFT)),
            (Err(kAXErrorNoValue), Some(0)),
            (Err(kAXErrorAttributeUnsupported), Some(0)),
            (Err(kAXErrorCannotComplete), None),
            (Err(kAXErrorInvalidUIElement), None),
            (Ok(f64::NAN), None),
            (Ok(1.5), None),
            (Ok(i64::MAX as f64), None),
        ] {
            assert_eq!(cmd_modifiers_from_read(read), modifiers, "{read:?}");
        }
        let save = combo(&["cmd"], "s").unwrap();
        assert_eq!(save.matches_with_modifiers("S", || None), None);
        assert_eq!(save.matches_with_modifiers("S", || Some(0)), Some(true));
        let unread = || panic!("not read for the wrong key");
        assert_eq!(save.matches_with_modifiers("A", unread), Some(false));
    }
}
