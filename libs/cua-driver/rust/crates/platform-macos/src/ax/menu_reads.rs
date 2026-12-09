// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which menus a read-only accessibility walk may look inside.
//!
//! Reading `AXChildren` of a closed `NSMenu` is not a passive read. AppKit
//! answers it with `-[NSMenu _openForInspection:]`, which simulates opening
//! the menu and runs the application's menu delegate on its main thread to
//! populate the items. A delegate that blocks there freezes the application:
//! Chrome's File > Share submenu asks a system service for sharing extensions
//! over synchronous XPC, and when that service does not reply, Chrome's main
//! thread never returns (#9253).
//!
//! An observation therefore never reads the items of a closed menu. A menu
//! bar's titles are always read (the menu bar is on screen), a menu that is
//! open (its menu bar item or parent menu item is selected) is read, and so
//! is a menu that is not hung off a menu item at all (a context menu or a
//! pop-up button's menu, which the application only exposes while it is on
//! screen). `invoke_menu` opens a requested menu path on purpose; that is the
//! route to a closed menu's items.

use super::batch::ChildrenRead;

/// Whether `role` enters or continues a native menu subtree whose closed
/// children must never be read eagerly. Once any of these is encountered
/// (outside web content), [`ChildrenRead::Deferred`] stays sticky for all
/// descendants so intermediate wrappers (`AXGroup`, `AXScrollArea`) cannot
/// revert to [`ChildrenRead::Batched`].
pub(crate) fn is_native_menu_subtree_root(role: &str) -> bool {
    matches!(
        role,
        "AXMenuBar"
            | "AXMenuBarItem"
            | "AXMenu"
            | "AXMenuItem"
            | "AXExtrasMenuBar"
            | "AXPopUpButton"
            | "AXMenuButton"
    )
}

/// How to read a node that is or is not inside a native menu subtree.
/// Under a native menu subtree the node may be a closed menu, so its
/// children are left out of the batched read until [`may_read_children`]
/// has seen its role and selection.
pub(crate) fn children_read_for(in_native_menu: bool) -> ChildrenRead {
    if in_native_menu {
        ChildrenRead::Deferred
    } else {
        ChildrenRead::Batched
    }
}

/// Whether a read-only walk may read the children of a node with `role`.
///
/// A menu bar item or menu item holds its menu as its only child, and that
/// menu is open only while the item is selected: a pulled-down menu bar title,
/// or the highlighted item of an open menu whose submenu is showing.
///
/// An `AXMenu` directly under an `AXPopUpButton` or `AXMenuButton` is exposed
/// by AppKit whether the pop-up is open or closed. Reading a closed menu's
/// children triggers `_openForInspection:` on the app's main thread (#9253),
/// so the walk gates on `has_screen_rect`: a menu that is on screen (open,
/// context menu, pop-up whose button was pressed) has a rect; a closed one
/// does not.
pub(crate) fn may_read_children(role: &str, selected: Option<bool>, has_screen_rect: bool) -> bool {
    match role {
        "AXMenuBarItem" | "AXMenuItem" => selected == Some(true),
        "AXMenu" => has_screen_rect,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_menu_titles_and_items_are_never_opened() {
        for role in ["AXMenuBarItem", "AXMenuItem"] {
            assert!(
                !may_read_children(role, Some(false), false),
                "{role} closed"
            );
            assert!(
                !may_read_children(role, None, false),
                "{role} unknown state"
            );
            assert!(may_read_children(role, Some(true), true), "{role} open");
            assert!(
                may_read_children(role, Some(true), false),
                "{role} selected"
            );
        }
    }

    #[test]
    fn an_open_menu_on_screen_is_read_and_a_closed_one_is_not() {
        assert!(may_read_children("AXMenu", None, true), "open context menu");
        assert!(
            !may_read_children("AXMenu", None, false),
            "closed menu under a popup button"
        );
        assert!(
            may_read_children("AXMenu", Some(true), true),
            "open submenu"
        );
        assert!(
            !may_read_children("AXMenu", Some(false), false),
            "closed submenu"
        );
    }

    #[test]
    fn non_menu_roles_are_always_read() {
        for role in [
            "AXWindow",
            "AXGroup",
            "AXPopUpButton",
            "AXWebArea",
            "AXMenuBar",
        ] {
            assert!(may_read_children(role, None, false), "{role}");
            assert!(may_read_children(role, None, true), "{role}");
        }
    }

    #[test]
    fn children_under_a_menu_are_read_only_after_the_decision() {
        assert_eq!(children_read_for(true), ChildrenRead::Deferred);
        assert_eq!(children_read_for(false), ChildrenRead::Batched);
    }

    #[test]
    fn native_menu_subtree_roots_cover_all_menu_containers() {
        for role in [
            "AXMenuBar",
            "AXMenuBarItem",
            "AXMenu",
            "AXMenuItem",
            "AXExtrasMenuBar",
            "AXPopUpButton",
            "AXMenuButton",
        ] {
            assert!(is_native_menu_subtree_root(role), "{role}");
        }
        for role in ["AXGroup", "AXScrollArea", "AXWindow", "AXWebArea"] {
            assert!(!is_native_menu_subtree_root(role), "{role}");
        }
    }

    #[test]
    fn web_menu_items_bypass_may_read_children_at_the_caller() {
        // ARIA `role="menuitem"` maps to AXMenuItem. For NATIVE menus,
        // may_read_children correctly returns false when not selected:
        assert!(!may_read_children("AXMenuItem", Some(false), false));
        // But callers (tree.rs, web_effect.rs) bypass may_read_children
        // entirely when inside web content (in_web_content / in_page),
        // so web ARIA menu items always have their children read.
        // This test documents that may_read_children is NOT the safety
        // check for web content; the caller-level bypass is.
        assert!(may_read_children("AXMenu", None, true));
        assert!(!may_read_children("AXMenu", None, false));
    }

    #[test]
    fn a_closed_popup_button_menu_is_never_read() {
        // AXPopUpButton exposes a child AXMenu even when closed. Reading
        // it runs _openForInspection: on the app's main thread (#9253).
        // The walk reaches this AXMenu with in_native_menu=true (because
        // AXPopUpButton is a subtree root) and ChildrenRead::Deferred.
        // may_read_children gates on has_screen_rect: a closed menu has
        // no screen rect, so its children are never read.
        assert!(
            !may_read_children("AXMenu", None, false),
            "closed popup menu must not be read"
        );
        assert!(
            may_read_children("AXMenu", None, true),
            "open popup menu on screen is read"
        );
        // AXMenuButton is treated the same way.
        assert!(is_native_menu_subtree_root("AXMenuButton"));
        assert!(is_native_menu_subtree_root("AXPopUpButton"));
    }
}
