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
/// or the highlighted item of an open menu whose submenu is showing. Every
/// other node, including an `AXMenu` reached that way or shown on its own, is
/// read as usual.
pub(crate) fn may_read_children(role: &str, selected: Option<bool>) -> bool {
    match role {
        "AXMenuBarItem" | "AXMenuItem" => selected == Some(true),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_menu_titles_and_items_are_never_opened() {
        for role in ["AXMenuBarItem", "AXMenuItem"] {
            assert!(!may_read_children(role, Some(false)), "{role} closed");
            assert!(!may_read_children(role, None), "{role} unknown state");
            assert!(may_read_children(role, Some(true)), "{role} open");
        }
    }

    #[test]
    fn the_menu_bar_and_shown_menus_are_read() {
        assert!(may_read_children("AXMenuBar", None));
        // Reached only through an open item, or shown on its own (a context
        // menu, an open pop-up button).
        assert!(may_read_children("AXMenu", None));
        for role in ["AXWindow", "AXGroup", "AXPopUpButton", "AXWebArea"] {
            assert!(may_read_children(role, None), "{role}");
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
        assert!(!may_read_children("AXMenuItem", Some(false)));
        // But callers (tree.rs, web_effect.rs) bypass may_read_children
        // entirely when inside web content (in_web_content / in_page),
        // so web ARIA menu items always have their children read.
        // This test documents that may_read_children is NOT the safety
        // check for web content; the caller-level bypass is.
        assert!(may_read_children("AXMenu", None));
    }
}
