// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Structural interpretation of a Chromium native tab strip.
//!
//! UIA exposes each tab and the trailing new-tab control as native nodes, but
//! their accessible names are localized diagnostic text, not an automation
//! contract. The exactness rule is structural: the new-tab control must follow
//! the last tab at the same or a shallower depth and share its row. Chrome's
//! side tabs stack tab items in a column instead, so the row predicate refuses
//! an approved window without saying why.
//!
//! This module decides what a walked tab strip means. The Win32 adapter only
//! supplies node facts, so the decision and its tests run on any host.

/// The node facts the structural decision needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabStripNode<'a> {
    pub control_type: &'a str,
    pub in_web_content: bool,
    pub depth: usize,
    pub rect: Option<(i32, i32, i32, i32)>,
    pub enabled: Option<bool>,
    pub invokes: bool,
    pub element_ptr: usize,
}

/// Which way the native tabs of a strip advance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabStripLayout {
    Row,
    Column,
    Unknown,
}

/// What the exact structural probe concluded about the new-tab action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StructuralNewTab {
    /// The one exact new-tab element, as a UIA element pointer.
    Exact(usize),
    /// The strip exposed no native tab geometry to reason about.
    Missing,
    /// A successor existed but was not the exact new-tab action.
    NotExact,
    /// The tabs form a vertical strip the setup path cannot drive.
    SideTabs,
}

fn valid_rect(rect: (i32, i32, i32, i32)) -> bool {
    let (left, top, right, bottom) = rect;
    left < right && top < bottom
}

fn is_native_tab(node: &TabStripNode<'_>) -> bool {
    !node.in_web_content && node.control_type == "TabItem" && node.rect.is_some_and(valid_rect)
}

fn same_edge(left: i32, right: i32) -> bool {
    (left - right).abs() <= 2
}

fn advances(left: i32, right: i32) -> bool {
    (left - right).abs() > 2
}

fn vertically_overlaps(tab: (i32, i32, i32, i32), button: (i32, i32, i32, i32)) -> bool {
    tab.1 < button.3 && button.1 < tab.3
}

/// Tabs in one strip share either their top edge (top tabs) or their left
/// edge (side tabs) while advancing along the other axis. Fewer than two such
/// pairs is not enough evidence to name a layout.
fn strip_layout(nodes: &[TabStripNode<'_>]) -> TabStripLayout {
    let tabs = nodes
        .iter()
        .filter(|node| is_native_tab(node))
        .filter_map(|node| node.rect)
        .collect::<Vec<_>>();
    let mut row_votes = 0;
    let mut column_votes = 0;
    for pair in tabs.windows(2) {
        let [first, second] = pair else { continue };
        if same_edge(first.1, second.1) && advances(first.0, second.0) {
            row_votes += 1;
        }
        if same_edge(first.0, second.0) && advances(first.1, second.1) {
            column_votes += 1;
        }
    }
    if column_votes > row_votes {
        TabStripLayout::Column
    } else if row_votes > 0 {
        TabStripLayout::Row
    } else {
        TabStripLayout::Unknown
    }
}

/// The new-tab button is the trailing sibling of the last native tab: same or
/// shallower depth, native, enabled, invokable, and overlapping the tab row.
pub(crate) fn structural_new_tab_action(nodes: &[TabStripNode<'_>]) -> StructuralNewTab {
    let Some(last_index) = nodes.iter().rposition(is_native_tab) else {
        return StructuralNewTab::Missing;
    };
    let last_tab = nodes[last_index];
    let Some(last_rect) = last_tab.rect else {
        return StructuralNewTab::Missing;
    };
    let successor = nodes[last_index + 1..]
        .iter()
        .find(|node| node.depth <= last_tab.depth);
    let exact = successor.is_some_and(|node| {
        !node.in_web_content
            && node.control_type == "Button"
            && node.enabled != Some(false)
            && node.element_ptr != 0
            && node.invokes
            && node
                .rect
                .is_some_and(|rect| valid_rect(rect) && vertically_overlaps(last_rect, rect))
    });
    if exact {
        return StructuralNewTab::Exact(successor.expect("exact successor").element_ptr);
    }
    if strip_layout(nodes) == TabStripLayout::Column {
        return StructuralNewTab::SideTabs;
    }
    StructuralNewTab::NotExact
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        control_type: &'static str,
        depth: usize,
        rect: Option<(i32, i32, i32, i32)>,
    ) -> TabStripNode<'static> {
        TabStripNode {
            control_type,
            in_web_content: false,
            depth,
            rect,
            enabled: None,
            invokes: control_type == "Button",
            element_ptr: 7,
        }
    }

    /// Two tabs and their close buttons followed by the new-tab button.
    fn strip(rects: [(i32, i32, i32, i32); 3]) -> Vec<TabStripNode<'static>> {
        let mut first = node("TabItem", 8, Some(rects[0]));
        first.element_ptr = 10;
        let mut first_close = node("Button", 9, None);
        first_close.element_ptr = 11;
        let mut second = node("TabItem", 8, Some(rects[1]));
        second.element_ptr = 20;
        let mut second_close = node("Button", 9, None);
        second_close.element_ptr = 21;
        let mut new_tab = node("Button", 8, Some(rects[2]));
        new_tab.element_ptr = 30;
        vec![first, first_close, second, second_close, new_tab]
    }

    fn top_tabs() -> Vec<TabStripNode<'static>> {
        strip([(10, 10, 110, 40), (120, 10, 220, 40), (220, 10, 260, 40)])
    }

    fn side_tabs() -> Vec<TabStripNode<'static>> {
        strip([(10, 10, 230, 50), (10, 52, 230, 92), (10, 94, 40, 134)])
    }

    #[test]
    fn a_vertical_side_tab_strip_reports_an_explicit_unsupported_layout() {
        assert_eq!(
            structural_new_tab_action(&side_tabs()),
            StructuralNewTab::SideTabs
        );
    }

    #[test]
    fn a_top_tab_strip_still_selects_the_exact_new_tab_button() {
        assert_eq!(
            structural_new_tab_action(&top_tabs()),
            StructuralNewTab::Exact(30)
        );
        assert_eq!(strip_layout(&top_tabs()), TabStripLayout::Row);
    }

    #[test]
    fn a_non_overlapping_button_in_a_row_strip_is_not_reported_as_side_tabs() {
        let mut nodes = top_tabs();
        nodes[4].rect = Some((220, 80, 260, 110));
        assert_eq!(
            structural_new_tab_action(&nodes),
            StructuralNewTab::NotExact
        );
        assert_eq!(strip_layout(&nodes), TabStripLayout::Row);
    }

    #[test]
    fn renderer_owned_tab_items_do_not_change_the_native_layout_diagnosis() {
        let mut nodes = side_tabs();
        nodes.insert(
            0,
            TabStripNode {
                in_web_content: true,
                rect: Some((900, 10, 1100, 400)),
                ..node("TabItem", 3, None)
            },
        );
        assert_eq!(
            structural_new_tab_action(&nodes),
            StructuralNewTab::SideTabs
        );
    }

    #[test]
    fn a_single_tab_without_a_row_or_column_is_not_named_as_side_tabs() {
        let mut nodes = vec![node("TabItem", 8, Some((10, 10, 110, 40)))];
        let mut button = node("Button", 8, Some((10, 60, 40, 90)));
        button.element_ptr = 30;
        nodes.push(button);
        assert_eq!(strip_layout(&nodes), TabStripLayout::Unknown);
        assert_eq!(
            structural_new_tab_action(&nodes),
            StructuralNewTab::NotExact
        );
    }

    #[test]
    fn a_strip_without_native_tab_geometry_has_no_structural_action() {
        assert_eq!(
            structural_new_tab_action(&[node("TabItem", 8, None)]),
            StructuralNewTab::Missing
        );
    }
}
