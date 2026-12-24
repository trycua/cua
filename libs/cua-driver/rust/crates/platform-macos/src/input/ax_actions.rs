// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX action dispatch — the preferred click/interaction path for indexed elements.

use crate::ax::bindings::*;
use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};

const MAX_SELECTION_ANCESTORS: usize = 8;

fn is_selectable_container_role(role: &str) -> bool {
    matches!(role, "AXRow" | "AXCell" | "AXListItem" | "AXImage")
}

/// Select the nearest list-like element at or above `element_ptr` and confirm
/// the write through `AXSelected` read-back.
///
/// Finder and other AppKit collection views commonly expose an item's label as
/// an actionable child (`AXTextField`) while the selectable object is its
/// parent `AXRow`. Neither object necessarily advertises `AXPress`, and Finder
/// can return `kAXErrorCannotComplete` for a press on the row. A pointer click
/// selects that row, so the AX equivalent is to set the row's `AXSelected`
/// attribute rather than treating the failed press as terminal.
///
/// Finder icon views expose each selectable file directly as an `AXImage` with
/// an `AXSelected` attribute, so that role is included alongside the standard
/// row-like containers. The fallback remains bounded and requires a successful
/// `AXSelected=true` read-back, so an arbitrary failed image/button press cannot
/// become a claimed success.
pub fn select_nearest_container(element_ptr: usize) -> Option<String> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role)
            && unsafe { copy_bool_attr(current, "AXSelected") }.is_some()
        {
            let err = unsafe { set_bool_attr_true(current, "AXSelected") };
            if err == kAXErrorSuccess
                && unsafe { copy_bool_attr(current, "AXSelected") } == Some(true)
            {
                if owns_current {
                    unsafe { CFRelease(current as CFTypeRef) };
                }
                return Some(role);
            }
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// A retained selection context for proving the settled result of a modified
/// pointer click.
///
/// Reading only the target's `AXSelected` bit is insufficient for multi-select:
/// AppKit can expose a transient target transition while it is still resolving
/// the synthetic gesture, and a modifier-less outcome can replace the prior
/// selection with the target. Keep the target and every selected sibling alive
/// across delivery so callers can require both the intended target transition
/// and preservation of the pre-existing selection.
pub struct SelectionReadback {
    role: String,
    target: AXUIElementRef,
    peer_model_observed: bool,
    previously_selected_peers: Vec<AXUIElementRef>,
}

impl SelectionReadback {
    pub fn role(&self) -> &str {
        &self.role
    }

    pub(crate) fn center(&self) -> Option<(f64, f64)> {
        unsafe { element_screen_center(self.target) }
    }

    pub fn observe(&self) -> Option<(bool, bool)> {
        let target_selected = unsafe { copy_bool_attr(self.target, "AXSelected") }?;
        let peers_preserved = self.peer_model_observed
            && self
                .previously_selected_peers
                .iter()
                .all(|&peer| unsafe { copy_bool_attr(peer, "AXSelected") } == Some(true));
        Some((target_selected, peers_preserved))
    }
}

impl Drop for SelectionReadback {
    fn drop(&mut self) {
        unsafe {
            CFRelease(self.target as CFTypeRef);
            for peer in self.previously_selected_peers.drain(..) {
                CFRelease(peer as CFTypeRef);
            }
        }
    }
}

/// Capture the nearest selectable container and its currently-selected peers.
/// Returns `None` when the platform does not expose a readable selection model;
/// callers must then leave the action unverifiable instead of inventing proof.
pub fn capture_nearest_container_selection(element_ptr: usize) -> Option<SelectionReadback> {
    let mut current = element_ptr as AXUIElementRef;
    let mut owns_current = false;

    for _ in 0..MAX_SELECTION_ANCESTORS {
        let role = unsafe { copy_string_attr(current, "AXRole") }.unwrap_or_default();
        if is_selectable_container_role(&role)
            && unsafe { copy_bool_attr(current, "AXSelected") }.is_some()
        {
            if !owns_current {
                unsafe { CFRetain(current as CFTypeRef) };
            }
            let target = current;
            let parent = unsafe { copy_element_attr(target, "AXParent") };
            let mut peers = Vec::new();
            let mut peer_model_observed = false;
            if let Some(parent) = parent {
                for child in unsafe { copy_children(parent) } {
                    let is_target =
                        unsafe { CFEqual(child as CFTypeRef, target as CFTypeRef) != 0 };
                    peer_model_observed |= is_target;
                    if !is_target && unsafe { copy_bool_attr(child, "AXSelected") } == Some(true) {
                        peers.push(child);
                    } else {
                        unsafe { CFRelease(child as CFTypeRef) };
                    }
                }
                unsafe { CFRelease(parent as CFTypeRef) };
            }
            return Some(SelectionReadback {
                role,
                target,
                peer_model_observed,
                previously_selected_peers: peers,
            });
        }

        let parent = unsafe { copy_element_attr(current, "AXParent") };
        if owns_current {
            unsafe { CFRelease(current as CFTypeRef) };
        }
        current = parent?;
        owns_current = true;
    }

    if owns_current {
        unsafe { CFRelease(current as CFTypeRef) };
    }
    None
}

/// The live `AXEnabled` read said the target is disabled, so nothing was sent.
/// Tools turn this into a structured `element_disabled` refusal.
#[derive(Debug, thiserror::Error)]
#[error(
    "refusing {action}: the target reports AXEnabled=false, so the app would ignore it. \
     Nothing was sent. Snapshot again and act once the element reports enabled"
)]
pub struct ElementDisabled {
    pub action: String,
}

impl ElementDisabled {
    pub const CODE: &'static str = "element_disabled";
}

fn ensure_ax_enabled_if(
    enabled: Option<bool>,
    action: &str,
    ignores_disabled: impl FnOnce() -> bool,
) -> anyhow::Result<()> {
    if enabled == Some(false) && !ignores_disabled() {
        return Err(ElementDisabled {
            action: action.to_owned(),
        }
        .into());
    }
    Ok(())
}

fn ensure_ax_enabled(enabled: Option<bool>, action: &str) -> anyhow::Result<()> {
    ensure_ax_enabled_if(enabled, action, || false)
}

const MAX_WEB_ANCESTORS: usize = 40;

fn ignores_disabled_flag_for(
    role: Option<&str>,
    actions: Result<&[String], AXError>,
    in_web_content: bool,
) -> bool {
    !in_web_content
        && role.is_some_and(|role| {
            crate::ax::actions::is_actionless_link(
                role,
                crate::ax::actions::confirmed_empty(actions),
            )
        })
}

/// Whether `start` sits inside web content (`AXWebArea` / document role), so
/// the native actionless `AXLink` `AXEnabled=false` exemption must not apply.
///
/// Walks `AXParent` up to `MAX_WEB_ANCESTORS` steps and returns `false` only
/// once a native `AXWindow`, `AXSheet`, or `AXApplication` boundary is reached
/// with no web-content ancestor. Missing parents or roles, cycles, and depth
/// exhaustion fail closed (`true`) so unreadable ancestry or a deeply nested
/// web DOM never bypasses `element_disabled`.
fn has_web_content_ancestor<E>(
    start: &E,
    mut parent: impl FnMut(&E) -> Option<E>,
    mut role: impl FnMut(&E) -> Option<String>,
    mut same: impl FnMut(&E, &E) -> bool,
) -> bool {
    let mut visited: Vec<E> = Vec::new();
    let mut next = parent(start);
    for _ in 0..MAX_WEB_ANCESTORS {
        let Some(current) = next else {
            return true;
        };
        if same(start, &current) || visited.iter().any(|seen| same(seen, &current)) {
            return true;
        }
        let Some(current_role) = role(&current) else {
            return true;
        };
        if crate::ax::tree::is_web_content_role(&current_role) {
            return true;
        }
        if matches!(
            current_role.as_str(),
            "AXWindow" | "AXSheet" | "AXApplication"
        ) {
            return false;
        }
        next = parent(&current);
        visited.push(current);
    }
    true
}

/// [`has_web_content_ancestor`] for a live element.
///
/// # Safety
/// `element` must be a live `AXUIElementRef`.
pub(crate) unsafe fn element_in_web_content(element: AXUIElementRef) -> bool {
    struct AxRef {
        ptr: AXUIElementRef,
        owned: bool,
    }
    impl Drop for AxRef {
        fn drop(&mut self) {
            if self.owned && !self.ptr.is_null() {
                unsafe { CFRelease(self.ptr as CFTypeRef) };
            }
        }
    }
    let start = AxRef {
        ptr: element,
        owned: false,
    };
    has_web_content_ancestor(
        &start,
        |node| copy_element_attr(node.ptr, "AXParent").map(|ptr| AxRef { ptr, owned: true }),
        |node| copy_string_attr(node.ptr, "AXRole"),
        |a, b| CFEqual(a.ptr as CFTypeRef, b.ptr as CFTypeRef) != 0,
    )
}

/// Inline SwiftUI `AXLink` nodes advertise no AX actions and report
/// `AXEnabled=false` even though clicking them opens the link. Only ignore
/// `AXEnabled=false` when the element is a native (non-web) `AXLink` whose
/// action list is confirmed empty; links advertising any action, links inside
/// `AXWebArea`, and unreadable action or ancestry reads fail closed as
/// disabled.
unsafe fn link_has_confirmed_no_actions(element: AXUIElementRef) -> bool {
    let actions = copy_action_names_checked(element);
    ignores_disabled_flag_for(
        Some("AXLink"),
        actions.as_deref().map_err(|&error| error),
        false,
    )
}

unsafe fn element_ignores_disabled_flag(element: AXUIElementRef) -> bool {
    copy_string_attr(element, "AXRole").as_deref() == Some("AXLink")
        && link_has_confirmed_no_actions(element)
        && !element_in_web_content(element)
}

/// Refuse AX actions that macOS reports as disabled.
///
/// This must be checked immediately before dispatch rather than trusting the
/// cached snapshot value: foreground delivery can make a menu item live after
/// it was resolved, while backgrounding can disable it in the other direction.
pub fn ensure_ax_action_enabled(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let element = element_ptr as AXUIElementRef;
    let enabled = unsafe { copy_bool_attr(element, "AXEnabled") };
    ensure_ax_enabled_if(enabled, action, || unsafe {
        element_ignores_disabled_flag(element)
    })
}

/// How long a read made right after a foreground activation waits for a
/// control that reports disabled to become enabled.
const ACTIVATION_ENABLE_SETTLE: std::time::Duration = std::time::Duration::from_millis(750);
const ACTIVATION_ENABLE_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// Like [`ensure_ax_action_enabled`], for a read made right after a foreground
/// activation. The window reports focus before the app has handled its
/// activation, so a control that is enabled only while the app is active can
/// still read `AXEnabled=false` for a moment. Re-read until it reports enabled
/// or the settle window ends, then refuse. A control that stays disabled costs
/// one settle window before the refusal.
pub fn ensure_ax_action_enabled_after_activation(
    element_ptr: usize,
    action: &str,
) -> anyhow::Result<()> {
    let element = element_ptr as AXUIElementRef;
    let deadline = std::time::Instant::now() + ACTIVATION_ENABLE_SETTLE;
    let mut role_checked = false;
    let mut is_link = false;
    let mut in_web_content: Option<bool> = None;
    loop {
        let enabled = unsafe { copy_bool_attr(element, "AXEnabled") };
        if enabled != Some(false) {
            return Ok(());
        }
        if !role_checked {
            role_checked = true;
            is_link = unsafe { copy_string_attr(element, "AXRole") }.as_deref() == Some("AXLink");
        }
        if is_link
            && in_web_content != Some(true)
            && unsafe { link_has_confirmed_no_actions(element) }
            && !*in_web_content.get_or_insert_with(|| unsafe { element_in_web_content(element) })
        {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return ensure_ax_enabled(enabled, action);
        }
        std::thread::sleep(ACTIVATION_ENABLE_POLL);
    }
}

/// Perform an AX action on a cached element.
pub fn perform_ax_action(element_ptr: usize, action: &str) -> anyhow::Result<()> {
    let advertised = unsafe { copy_action_names(element_ptr as AXUIElementRef) };
    let ax_action = crate::ax::actions::wire_name(&advertised, action)?;
    ensure_ax_action_enabled(element_ptr, ax_action)?;
    let err = unsafe { perform_action(element_ptr as AXUIElementRef, ax_action) };

    if err == kAXErrorSuccess {
        Ok(())
    } else {
        anyhow::bail!("AXUIElementPerformAction({action}) failed with error {err}")
    }
}

/// The AX action named by a tool's `action` argument. Accepts the short
/// names (`press`, `show_menu`, ...) and the tree's spelling (`showalternateui`,
/// `AXShowAlternateUI`). An unknown name is an error: falling back to AXPress
/// would press a control the caller meant only to reveal.
pub fn map_action(action: &str) -> anyhow::Result<&'static str> {
    let key: String = action
        .chars()
        .filter(|c| *c != '_' && *c != '-')
        .collect::<String>()
        .to_lowercase();
    let key = key.strip_prefix("ax").unwrap_or(&key);
    Ok(match key {
        "press" | "click" => "AXPress",
        "showmenu" | "rightclick" => "AXShowMenu",
        "pick" => "AXPick",
        "confirm" => "AXConfirm",
        "cancel" => "AXCancel",
        "open" => "AXOpen",
        "showalternateui" => "AXShowAlternateUI",
        "showdefaultui" => "AXShowDefaultUI",
        _ => anyhow::bail!(
            "unknown action \"{action}\": use press, show_menu, pick, confirm, cancel, open, \
             show_alternate_ui or show_default_ui"
        ),
    })
}

/// Set AXFocused=true on an element (for pre-focusing before key press).
pub fn focus_element(element_ptr: usize) -> anyhow::Result<()> {
    let err = unsafe { set_bool_attr_true(element_ptr as AXUIElementRef, "AXFocused") };
    if err == kAXErrorSuccess {
        Ok(())
    } else {
        // Focus errors are often benign (element doesn't support focus).
        tracing::warn!("AXSetAttribute(AXFocused) returned {err}");
        Ok(())
    }
}

/// Report whether `element_ptr` is the application's currently focused element.
///
/// This is a read-only confirmation for the foreground typing rung: an
/// `AXFocused` write can be accepted by the element and then immediately
/// clobbered when AppKit installs the window's remembered first responder, so
/// "the write returned success" is not evidence that focus stuck. Identity is
/// compared with `CFEqual` because the app hands back a fresh `AXUIElementRef`
/// for the same underlying element.
///
/// A `false` return is deliberately conservative: an app whose
/// `AXFocusedUIElement` is unreadable reports not-focused, which at worst costs
/// one extra re-apply.
pub fn is_element_focused(pid: i32, element_ptr: usize) -> bool {
    unsafe {
        let Some(focused) = crate::ax::bindings::focused_element_of_pid(pid) else {
            return false;
        };
        let same = CFEqual(focused as CFTypeRef, element_ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        same
    }
}

/// Report whether `element_ptr` holds keyboard focus, by either readback.
///
/// The application's `AXFocusedUIElement` is the stronger signal, but for
/// web content (the Tauri fixture) in a background window it does not name
/// the DOM control even after the control took focus, so a targeted
/// background `press_key` was refused although the key would have landed.
/// Accept the control's own `AXFocused = true` too. A write that AppKit
/// clobbered reads back `false` either way.
pub fn element_has_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    is_element_focused(pid, element_ptr)
        || unsafe { copy_bool_attr(element_ptr as AXUIElementRef, "AXFocused") } == Some(true)
}

#[derive(Debug, thiserror::Error)]
#[error("the addressed element did not acquire keyboard focus; no key was dispatched")]
pub struct KeyFocusUnconfirmed;

/// Focus `target` and confirm it holds keyboard focus before `dispatch` runs.
/// A target whose focus is not confirmed within 200ms fails with
/// [`KeyFocusUnconfirmed`] and nothing is dispatched; `None` dispatches as is.
pub fn with_confirmed_key_focus<T>(
    target: Option<usize>,
    mut focus: impl FnMut(usize) -> anyhow::Result<()>,
    mut is_focused: impl FnMut(usize) -> bool,
    dispatch: impl FnOnce() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    if let Some(target) = target {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        loop {
            focus(target)?;
            if is_focused(target) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(KeyFocusUnconfirmed.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    dispatch()
}

#[cfg(test)]
mod tests {
    #[test]
    fn action_names_accept_the_tree_spelling_and_refuse_unknown_ones() {
        use super::map_action;
        assert_eq!(map_action("press").unwrap(), "AXPress");
        assert_eq!(
            map_action("show_alternate_ui").unwrap(),
            "AXShowAlternateUI"
        );
        assert_eq!(map_action("showalternateui").unwrap(), "AXShowAlternateUI");
        assert_eq!(map_action("AXShowDefaultUI").unwrap(), "AXShowDefaultUI");
        assert_eq!(map_action("right_click").unwrap(), "AXShowMenu");
        // An unknown name must not fall back to pressing the control.
        assert!(map_action("hover").is_err());
    }

    use super::*;

    #[test]
    fn disabled_elements_are_refused_before_dispatch() {
        let error = ensure_ax_enabled(Some(false), "AXPick").unwrap_err();
        let disabled = error
            .downcast_ref::<ElementDisabled>()
            .expect("a disabled target is a typed refusal");
        assert_eq!(disabled.action, "AXPick");
        let message = error.to_string();
        assert!(message.contains("AXEnabled=false"));
        // A foreground retry does not enable a disabled control.
        assert!(!message.contains("foreground"));
        assert!(!message.contains("bring_to_front"));
    }

    #[test]
    fn enabled_or_unreported_state_is_allowed() {
        assert!(ensure_ax_enabled_if(Some(true), "AXPress", || {
            panic!("must not probe when AXEnabled=true")
        })
        .is_ok());
        assert!(ensure_ax_enabled_if(None, "AXPress", || {
            panic!("must not probe when AXEnabled is absent")
        })
        .is_ok());
    }

    #[test]
    fn only_confirmed_actionless_axlinks_ignore_axenabled_false() {
        let empty: Vec<String> = vec![];
        let nameless = vec!["Name:\nTarget:0x0".to_owned(), " ".to_owned()];
        let press = vec!["AXPress".to_owned()];
        let menu = vec!["AXShowMenu".to_owned()];
        let custom = vec!["Name:Open\nTarget:0x0\nSelector:(null)".to_owned()];

        assert!(ignores_disabled_flag_for(Some("AXLink"), Ok(&empty), false));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&nameless),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNoValue),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorAttributeUnsupported),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorActionUnsupported),
            false
        ));
        assert!(ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNotImplemented),
            false
        ));
        assert!(ensure_ax_enabled_if(Some(false), "AXPress", || true).is_ok());

        // Inside web content (AXWebArea), even confirmed-actionless links stay disabled.
        assert!(!ignores_disabled_flag_for(Some("AXLink"), Ok(&empty), true));
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Err(kAXErrorNoValue),
            true
        ));

        // Links advertising any action still fail as disabled.
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&press),
            false
        ));
        assert!(!ignores_disabled_flag_for(Some("AXLink"), Ok(&menu), false));
        assert!(!ignores_disabled_flag_for(
            Some("AXLink"),
            Ok(&custom),
            false
        ));

        // Unreadable action reads fail closed so a disabled link is never bypassed.
        for error in [
            kAXErrorCannotComplete,
            kAXErrorInvalidUIElement,
            kAXErrorFailure,
            kAXErrorAPIDisabled,
        ] {
            assert!(
                !ignores_disabled_flag_for(Some("AXLink"), Err(error), false),
                "{error}"
            );
        }

        // Other roles and missing roles never ignore AXEnabled=false.
        assert!(!ignores_disabled_flag_for(
            Some("AXButton"),
            Ok(&empty),
            false
        ));
        assert!(!ignores_disabled_flag_for(
            Some("AXStaticText"),
            Ok(&empty),
            false
        ));
        assert!(!ignores_disabled_flag_for(None, Ok(&empty), false));
    }

    #[test]
    fn web_content_ancestor_walk_detects_web_areas_and_fails_closed() {
        #[derive(Clone, Copy)]
        struct Node {
            parent: Option<usize>,
            role: Option<&'static str>,
        }
        // Native sheet chain: 2(AXLink) -> 1(AXStaticText) -> 0(AXSheet)
        // Native window chain: 4(AXLink) -> 3(AXWindow)
        // Web chain: 7(AXLink) -> 6(AXGroup) -> 5(AXWebArea) -> 3(AXWindow)
        // DocumentWeb chain: 9(AXLink) -> 8(AXDocumentWeb) -> 3(AXWindow)
        // Missing parent: 11(AXLink) -> 10(AXGroup, parent None)
        // Missing role: 13(AXLink) -> 12(None role) -> 3(AXWindow)
        // Cycle: 15(AXLink) -> 14(AXGroup -> 15)
        let tree = [
            Node {
                parent: None,
                role: Some("AXSheet"),
            },
            Node {
                parent: Some(0),
                role: Some("AXStaticText"),
            },
            Node {
                parent: Some(1),
                role: Some("AXLink"),
            },
            Node {
                parent: None,
                role: Some("AXWindow"),
            },
            Node {
                parent: Some(3),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: Some("AXWebArea"),
            },
            Node {
                parent: Some(5),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(6),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: Some("AXDocumentWeb"),
            },
            Node {
                parent: Some(8),
                role: Some("AXLink"),
            },
            Node {
                parent: None,
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(10),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(3),
                role: None,
            },
            Node {
                parent: Some(12),
                role: Some("AXLink"),
            },
            Node {
                parent: Some(15),
                role: Some("AXGroup"),
            },
            Node {
                parent: Some(14),
                role: Some("AXLink"),
            },
        ];
        let in_web = |start: usize| {
            has_web_content_ancestor(
                &start,
                |&id| tree[id].parent,
                |&id| tree[id].role.map(str::to_owned),
                |a, b| a == b,
            )
        };
        assert!(!in_web(2));
        assert!(!in_web(4));
        assert!(in_web(7));
        assert!(in_web(9));
        assert!(in_web(11));
        assert!(in_web(13));
        assert!(in_web(15));
        // Exceeding MAX_WEB_ANCESTORS without a window/sheet boundary fails closed.
        assert!(has_web_content_ancestor(
            &0usize,
            |&id| Some(id + 1),
            |_| Some("AXGroup".to_owned()),
            |a, b| a == b,
        ));
    }

    #[test]
    fn selection_fallback_is_limited_to_collection_item_roles() {
        for role in ["AXRow", "AXCell", "AXListItem", "AXImage"] {
            assert!(is_selectable_container_role(role), "{role}");
        }
        for role in ["AXButton", "AXTextField", "AXWindow", "AXOutline"] {
            assert!(!is_selectable_container_role(role), "{role}");
        }
    }
}
