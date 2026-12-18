// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether a background pixel click on web content lands on an item of an
//! open popup: a search combobox's result row, a menu item, a date picker's
//! day cell (#7696).
//!
//! A background pixel click on web content normally goes to the page as a
//! routed pointer event, because an `AXPress` drops the coordinates that a
//! canvas or a caret placement needs (#5484). On a popup item the routed click
//! closes the popup without acting on the item: the popup reacts to the
//! pointer before the item does. An `AXPress` on the item itself acts on it,
//! and an item needs no coordinates. So when the element under the point is,
//! or sits inside, an element that advertises `AXPress`, and that element sits
//! inside an open popup, the click presses that element instead.
//!
//! A popup here is, between the item and the page's `AXWebArea`:
//! * an `AXMenu` (ARIA `menu`);
//! * an `AXComboBox` that holds its own list (the ARIA 1.0 combobox pattern);
//! * a list box: an `AXList` without the `AXContentList` or
//!   `AXDescriptionList` subrole that Chromium and WebKit give a plain `<ul>`,
//!   `<ol>` or `<dl>` (ARIA `listbox`, a search combobox's results); or
//! * a dialog (subrole `AXApplicationDialog` or `AXApplicationAlertDialog`):
//!   ARIA `dialog`, which is how a date picker shows its calendar grid.
//!
//! A table or grid outside a dialog is not a popup. A separate exception
//! for Chromium matches the exact center of a button or link, where the
//! browser dispatches its press. The page's focused element would say which
//! control opened the popup, but a background browser does not name its DOM
//! focus in `AXFocusedUIElement`, so the path itself is the evidence.
//!
//! A text entry between the point and the item keeps the pixel click: the
//! click there places the caret.

use core_foundation::base::{CFRelease, CFTypeRef};

use super::bindings::{
    copy_action_names, copy_bool_attr, copy_element_attr, copy_string_attr, element_screen_rect,
    is_attribute_settable, AXUIElementRef,
};
use super::snapshot::RetainedElement;

/// The deepest path read from the hit element up to its web area.
const MAX_DEPTH: usize = 40;

/// One element on the path from the hit-test element up to its `AXWebArea`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PathNode {
    pub(crate) role: String,
    pub(crate) subrole: Option<String>,
    /// The element advertises `AXPress`.
    pub(crate) presses: bool,
}

/// The hit element and its ancestors below the nearest `AXWebArea`, hit
/// element first.
pub(crate) struct WebPath {
    nodes: Vec<PathNode>,
    elements: Vec<RetainedElement>,
}

impl WebPath {
    /// The path from `element` up to its nearest `AXWebArea`, or `None` when
    /// `element` is not web content (no `AXWebArea` within reach). An
    /// `element` that is itself the web area gives an empty path.
    ///
    /// # Safety
    ///
    /// `element` must be a live `AXUIElementRef`.
    pub(crate) unsafe fn read(element: AXUIElementRef) -> Option<Self> {
        let mut path = Self {
            nodes: Vec::new(),
            elements: Vec::new(),
        };
        let mut current = RetainedElement::retain(element as usize);
        loop {
            let ptr = current.as_ptr() as AXUIElementRef;
            let role = copy_string_attr(ptr, "AXRole").unwrap_or_default();
            if role == "AXWebArea" {
                return Some(path);
            }
            if role == "AXWindow" || path.nodes.len() >= MAX_DEPTH {
                return None;
            }
            path.nodes.push(PathNode {
                subrole: copy_string_attr(ptr, "AXSubrole"),
                presses: copy_action_names(ptr).iter().any(|a| a == "AXPress"),
                role,
            });
            let parent = copy_element_attr(ptr, "AXParent")?;
            path.elements.push(current);
            current = RetainedElement::retain(parent as usize);
            CFRelease(parent as CFTypeRef);
        }
    }

    /// Chromium delivers a button or link press at the control's center.
    /// Match only that point (including screenshot rounding) on the control
    /// itself or its own text label. Other pixels keep their coordinates.
    pub(crate) fn centered_control(&self, x: f64, y: f64) -> Option<(&RetainedElement, &str)> {
        let index = usize::from(self.nodes.first()?.role == "AXStaticText");
        let node = self.nodes.get(index)?;
        if !node.presses || !matches!(node.role.as_str(), "AXButton" | "AXLink") {
            return None;
        }
        let element = &self.elements[index];
        let el = element.as_ptr() as AXUIElementRef;
        // SAFETY: the path owns the element for the whole read.
        unsafe {
            let [left, top, width, height] = element_screen_rect(el)?;
            (width > 2.0
                && height > 2.0
                && (left + width / 2.0 - x).abs() <= 1.0
                && (top + height / 2.0 - y).abs() <= 1.0
                && copy_bool_attr(el, "AXEnabled") == Some(true)
                && !is_attribute_settable(el, "AXValue"))
            .then_some((element, node.role.as_str()))
        }
    }

    /// The element of the popup item to press instead of the pixel click,
    /// with its role.
    pub(crate) fn popup_item(&self) -> Option<(&RetainedElement, &str)> {
        let index = popup_item_index(&self.nodes)?;
        Some((&self.elements[index], self.nodes[index].role.as_str()))
    }
}

/// The index in `path` (hit element first, up to but not including the
/// `AXWebArea`) of the popup item to press, if the point is on one.
pub(crate) fn popup_item_index(path: &[PathNode]) -> Option<usize> {
    let mut item = None;
    for (index, node) in path.iter().enumerate() {
        match item {
            None if is_text_entry(&node.role) => return None,
            None if node.presses => item = Some(index),
            None => {}
            Some(_) if is_popup(node) => return item,
            Some(_) => {}
        }
    }
    None
}

fn is_text_entry(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXSecureTextField"
            | "AXSearchField"
            | "AXComboBox"
            | "AXDateField"
            | "AXTimeField"
    )
}

/// Whether `node` is a popup container.
fn is_popup(node: &PathNode) -> bool {
    let subrole = node.subrole.as_deref();
    match node.role.as_str() {
        "AXMenu" | "AXComboBox" => true,
        "AXList" => !matches!(subrole, Some("AXContentList" | "AXDescriptionList")),
        _ => matches!(
            subrole,
            Some("AXApplicationDialog" | "AXApplicationAlertDialog")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{popup_item_index, PathNode};

    fn node(role: &str, presses: bool) -> PathNode {
        PathNode {
            role: role.to_owned(),
            subrole: None,
            presses,
        }
    }

    fn with_subrole(role: &str, subrole: &str) -> PathNode {
        PathNode {
            subrole: Some(subrole.to_owned()),
            ..node(role, false)
        }
    }

    fn dialog() -> PathNode {
        with_subrole("AXGroup", "AXApplicationDialog")
    }

    #[test]
    fn a_result_link_in_a_list_box_is_pressed() {
        // The text of a result link, the link, its option, the listbox.
        let path = [
            node("AXStaticText", false),
            node("AXLink", true),
            node("AXStaticText", true),
            node("AXList", false),
            node("AXGroup", false),
        ];
        assert_eq!(popup_item_index(&path), Some(1));
    }

    #[test]
    fn a_day_cell_in_a_date_picker_dialog_is_pressed() {
        let path = [
            node("AXStaticText", false),
            node("AXCell", true),
            node("AXRow", false),
            node("AXTable", false),
            dialog(),
        ];
        assert_eq!(popup_item_index(&path), Some(1));
        let alert = [
            node("AXButton", true),
            with_subrole("AXGroup", "AXApplicationAlertDialog"),
        ];
        assert_eq!(popup_item_index(&alert), Some(0));
    }

    #[test]
    fn a_menu_item_is_pressed() {
        let path = [node("AXMenuItem", true), node("AXMenu", false)];
        assert_eq!(popup_item_index(&path), Some(0));
    }

    #[test]
    fn content_outside_a_popup_keeps_the_pixel_click() {
        // A button in the page body, a canvas, a link in a plain list, a
        // cell of a data table.
        assert_eq!(
            popup_item_index(&[node("AXButton", true), node("AXGroup", false)]),
            None
        );
        assert_eq!(popup_item_index(&[node("AXImage", false)]), None);
        for plain in ["AXContentList", "AXDescriptionList"] {
            let link = [node("AXLink", true), with_subrole("AXList", plain)];
            assert_eq!(popup_item_index(&link), None, "{plain}");
        }
        let cell = [
            node("AXCell", true),
            node("AXRow", false),
            node("AXTable", false),
        ];
        assert_eq!(popup_item_index(&cell), None);
        assert_eq!(popup_item_index(&[]), None);
    }

    #[test]
    fn a_popup_with_nothing_pressable_under_the_point_keeps_the_pixel_click() {
        // A month heading in the picker, the menu's own padding.
        assert_eq!(
            popup_item_index(&[node("AXHeading", false), dialog()]),
            None
        );
        assert_eq!(popup_item_index(&[node("AXMenu", true)]), None);
    }

    #[test]
    fn a_text_entry_in_a_popup_keeps_the_pixel_click() {
        // A filter field inside a dialog, and a combobox's own input.
        assert_eq!(
            popup_item_index(&[node("AXTextField", true), dialog()]),
            None
        );
        assert_eq!(
            popup_item_index(&[node("AXComboBox", true), dialog()]),
            None
        );
        // An ARIA 1.0 combobox holds its list: its rows are items.
        let in_combobox = [
            node("AXStaticText", true),
            with_subrole("AXList", "AXContentList"),
            node("AXComboBox", false),
        ];
        assert_eq!(popup_item_index(&in_combobox), Some(0));
    }
}
