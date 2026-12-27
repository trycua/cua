// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the menu item a key combination stands for.
//!
//! Background key events reach a window's views but never its app's menu key
//! equivalents. A background `cmd+s` to TextEdit was reported as "Pressed" and saved nothing, and a
//! background `press_key` with `cmd+a` was silently dropped (#7892). When a
//! combo is a menu item's key equivalent, `press_key` acts on that
//! menu item through accessibility instead, or refuse when macOS keeps the item
//! disabled in the background.

use super::{
    live_menu_window_status, refuse_blocked_by_sheet, run_in_background, BackgroundRun,
    MenuWindowStatus,
};
use crate::os::{
    gate::admit_background,
    key_scope::{acquire_key_scope, window_keyboard_action},
    native::Native,
    pixel_focus::focus_by_pixel,
    px_frame::resolve_window_px_frame,
    text::{is_browser_pid, target_in_web_area},
};
use cua_driver_core::{
    background_input::BackgroundAction,
    call::Call,
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, FocusClick, InputFault, NoBackground, Refusal},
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
    /// A combo with Command and one printable base key; `None` for anything
    /// else (no Command, a named key such as `return`), which keeps today's
    /// key-event route.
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

    /// Whether `cmd_char` and a modifier read fire on this combo. Returns
    /// `Some(false)` without calling `read_modifiers` when `cmd_char` cannot
    /// match, `Some(true)`/`Some(false)` when modifiers were resolved, and
    /// `None` when reading modifiers failed.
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

/// Interpret a checked read of `AXMenuItemCmdModifiers`.
///
/// AppKit omits `AXMenuItemCmdModifiers` (`kAXErrorNoValue` or
/// `kAXErrorAttributeUnsupported`) for a plain Command shortcut (`0`).
/// Other AX failures and non-integral or out-of-range values return `None` so
/// transient errors are never mistaken for plain Command.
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

/// Read `AXMenuItemCmdModifiers` on `item`, returning `Some(0)` when the
/// attribute is absent (plain Command) and `None` on AX read errors.
///
/// # Safety
///
/// `item` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn copy_cmd_modifiers(item: AXUIElementRef) -> Option<i64> {
    cmd_modifiers_from_read(copy_number_attr_checked(item, "AXMenuItemCmdModifiers"))
}

/// Whether `item` exposes `combo` as its key equivalent. Returns `None` when
/// `AXMenuItemCmdChar` matches `combo` but reading `AXMenuItemCmdModifiers`
/// failed with a non-absence AX error.
///
/// # Safety
///
/// `item` must be a valid, live `AXUIElementRef` for the duration of the call.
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

/// Find the item in `pid`'s menu bar whose key equivalent is `combo`. An
/// enabled match wins over a disabled one with the same equivalent. The
/// Apple menu is skipped: its commands belong to the system.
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
    let disabled = matches!(
        fault,
        Some(InputFault::Background(NoBackground::MenuItem { .. }))
    );
    disabled && !run.menu_left_open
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
    status: MenuWindowStatus,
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
        MenuWindowStatus::Confirmed { is_sheet: true } if remote_panel => {
            MenuEquivalentPlan::FallThrough
        }
        MenuWindowStatus::BlockedBySheet { focused, main } => MenuEquivalentPlan::Lookup {
            blocked_by_sheet: Some((focused, main)),
        },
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
fn allows_disabled_menu_key_fallback(vcl: bool, status: MenuWindowStatus) -> bool {
    vcl || status == MenuWindowStatus::Confirmed { is_sheet: true }
}

/// The native-window-pixel centre of a snapshot element in web content, so
/// the pixel focus click can move the page's focus to it. `None` for an element
/// outside a web area.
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
        let status = live_menu_window_status(pid, window_id);
        let remote_panel = matches!(status, MenuWindowStatus::Confirmed { is_sheet: true })
            && crate::windows::panel_key_recipient(pid, window_id).is_some();
        let MenuEquivalentPlan::Lookup { blocked_by_sheet } =
            plan_menu_equivalent(native, in_front, status, remote_panel)
        else {
            return None;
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
    Keys(Option<WindowKeyScope>),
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
    let key_scope = acquire_key_scope(pid, Some(wid), false).await?;
    let focused = focus_subject(&subject).await?;
    let ran = run_in_background(pid, wid, item.path, Some(item.combo), false).await;
    // LibreOffice's VCL (#5306) and focused attached sheets (#10054) can take
    // a disabled item's shortcut as keys (e.g. a panel's own key equivalent);
    // re-read live status so a sheet that closed during menu inspection fails
    // closed. Target-safety refusals survive unchanged.
    if allows_key_fallback(&ran) {
        let takes_keys = spawn_blocking(move || {
            let vcl =
                pointer_toolkit::detect(pid) == Some(pointer_toolkit::PointerReadingToolkit::Vcl);
            let status = if vcl {
                MenuWindowStatus::Other
            } else {
                live_menu_window_status(pid, wid)
            };
            allows_disabled_menu_key_fallback(vcl, status)
        });
        if takes_keys.await.unwrap_or(false) {
            return Ok(Ran::Keys(key_scope));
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

/// Give the subject the keyboard focus, which the menu command acts on. A
/// pixel target, or an element in web content (where AXFocused can be
/// acknowledged without moving the page's focus), is focused with the pixel
/// focus click (#5355). Returns what was focused, if this moved the focus.
async fn focus_subject(subject: &Subject<'_>) -> Result<Option<String>, Refusal> {
    let (pid, wid) = (subject.pid, subject.window_id);
    let element = subject.element;
    let at = match subject.point {
        Some(point) => Some((point, false)),
        None => web_ax_focus_point(pid, wid, element.cloned())
            .await
            .map(|point| (point, true)),
    };
    let named = subject
        .element_index
        .map(|index| format!("element [{index}]"));
    if let Some((point, native)) = at {
        let action = window_keyboard_action(BackgroundAction::GenericKey);
        admit_background(pid, wid, element.map(RetainedElement::as_ptr), action).await?;
        let click = FocusClick {
            pid: pid as u32,
            window_id: Some(wid.into()),
            point,
            native,
            parent: subject.call,
        };
        let element = element.filter(|_| native);
        let acted = focus_by_pixel(subject.os, click, false, element)
            .await?
            .acted();
        let (x, y) = point;
        let here = || format!("the element at ({x:.0}, {y:.0})");
        return Ok(acted.then(|| named.unwrap_or_else(here)));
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
    focused.map_err(crate::os::key::delivery_failed)?;
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(modifiers: &[&str], key: &str) -> Option<Combo> {
        let modifiers: Vec<String> = modifiers.iter().map(|m| m.to_string()).collect();
        Combo::parse(&modifiers, key)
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
        let disabled = || {
            let reason = "disabled".to_owned();
            Refusal::from(NoBackground::MenuItem { reason })
        };
        assert!(allows(disabled(), false));
        // A menu the route opened may still be open: keys would land in it.
        assert!(!allows(disabled(), true));
        let consent = InputFault::Script {
            code: "automation_consent_required",
            reason: "denied".into(),
            saved: None,
        };
        assert!(!allows(consent.into(), false));
        assert!(!allows(Refusal::failed("unknown"), false));
    }

    #[test]
    fn remote_panel_sheets_bypass_host_menu_and_in_process_sheets_fall_back_when_disabled() {
        use super::MenuWindowStatus;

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
