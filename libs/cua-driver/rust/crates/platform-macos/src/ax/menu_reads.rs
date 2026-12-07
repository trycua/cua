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

/// Roles that make up a menu: the menu bar, its titles, menus and items.
pub(crate) fn is_menu_role(role: &str) -> bool {
    matches!(
        role,
        "AXMenuBar" | "AXMenuBarItem" | "AXMenu" | "AXMenuItem"
    )
}

/// How to read a node whose parent has `parent_role`. Under a menu role the
/// node may be a closed menu, so its children are left out of the batched read
/// until [`may_read_children`] has seen its role and selection.
pub(crate) fn children_read_under(parent_role: Option<&str>) -> ChildrenRead {
    if parent_role.is_some_and(is_menu_role) {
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
        for parent in ["AXMenuBar", "AXMenuBarItem", "AXMenu", "AXMenuItem"] {
            assert_eq!(
                children_read_under(Some(parent)),
                ChildrenRead::Deferred,
                "{parent}"
            );
        }
        for parent in [
            None,
            Some("AXApplication"),
            Some("AXWindow"),
            Some("AXPopUpButton"),
        ] {
            assert_eq!(
                children_read_under(parent),
                ChildrenRead::Batched,
                "{parent:?}"
            );
        }
    }
}
