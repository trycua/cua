// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which rows of a native list the tree walk reads, and when.
//!
//! AppKit and SwiftUI list every row in `AXChildren` and `AXRows` but build
//! only the rows on screen. Reading any attribute of another row makes the
//! application build it, which costs milliseconds to hundreds of them per row,
//! so a depth-first walk of a long list spent its whole budget on rows nobody
//! can see and never reached the controls after the list (#3906).
//!
//! The walk therefore reads the rows in `AXVisibleRows` in place and defers
//! the others until the rest of the window is done. A selected row is then
//! read, and any other hidden row only when the caller asked for them (see
//! [`DeferredRows::new`]). [`merge_rows`] puts the rows back where the list
//! has them.

use super::bindings::{copy_element_array_attr, AXUIElementRef};
use super::snapshot::RetainedElement;
use super::tree::AXNode;
use core_foundation::base::{CFEqual, CFHash, CFRelease, CFTypeRef};
use cua_driver_core::accessibility::walk::Place;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// A tree row as the walk emits it: its depth and its rendered line.
pub(crate) type Line = (usize, String);

/// How many nodes, then lines, a walk had emitted.
type Counts = (usize, usize);

/// When the walk reads one child of a list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChildRead {
    /// In place: a visible row, or a child that is not a row.
    Now,
    /// After the rest of the window: a selected row that is not visible.
    Selected,
    /// Not visible and not selected.
    Hidden,
}

/// A row to read after the rest of the window, with the walk state its list
/// had when the walk passed it.
pub(crate) struct DeferredRow {
    pub element: RetainedElement,
    pub depth: usize,
    pub walk_depth: usize,
    /// Where the row belongs among what the walk emitted.
    pub place: Place,
    /// `element_index` of the nearest indexed ancestor, as first numbered.
    pub parent_index: Option<usize>,
}

/// The rows a walk put off.
pub(crate) struct DeferredRows {
    read_hidden: bool,
    /// False once the deferred rows themselves are being read: lists inside
    /// them are read in place.
    deferring: bool,
    rows: Vec<DeferredRow>,
    /// Hidden rows the walk leaves unread.
    pub not_read: usize,
}

impl DeferredRows {
    /// `read_hidden` is false for an ordinary read, which leaves hidden rows
    /// alone and counts them. A read that searches (`query`) or must cover
    /// everything (`full_output`, `verify_state`) passes true.
    pub fn new(read_hidden: bool) -> Self {
        Self {
            read_hidden,
            deferring: true,
            rows: Vec::new(),
            not_read: 0,
        }
    }

    /// [`plan_children`], while rows are still being deferred.
    ///
    /// # Safety
    ///
    /// As [`plan_children`].
    pub unsafe fn plan(
        &self,
        element: AXUIElementRef,
        role: &str,
        children: &[AXUIElementRef],
    ) -> Option<Vec<ChildRead>> {
        self.deferring
            .then(|| unsafe { plan_children(element, role, children) })
            .flatten()
    }

    /// Stop deferring and hand over the rows to read now.
    pub fn take(&mut self) -> Vec<DeferredRow> {
        self.deferring = false;
        std::mem::take(&mut self.rows)
    }

    /// Whether the walk reads a child classified as `read` now. Otherwise the
    /// child is queued through `row`, or counted as not read.
    pub fn read_now(&mut self, read: ChildRead, row: impl FnOnce() -> DeferredRow) -> bool {
        match read {
            ChildRead::Now => return true,
            ChildRead::Hidden if !self.read_hidden => self.not_read += 1,
            ChildRead::Selected | ChildRead::Hidden => self.rows.push(row()),
        }
        false
    }
}

/// A native role that may model rows and say which are visible.
fn has_rows(role: &str) -> bool {
    matches!(role, "AXTable" | "AXOutline" | "AXList" | "AXBrowser")
}

/// When to read each of `children`, or `None` to read them all in place: the
/// element is not a list, or does not say which rows are visible. Asks only
/// the list itself, never a row.
///
/// # Safety
///
/// `element` and every child must be valid `AXUIElementRef`s.
unsafe fn plan_children(
    element: AXUIElementRef,
    role: &str,
    children: &[AXUIElementRef],
) -> Option<Vec<ChildRead>> {
    if !has_rows(role) || children.is_empty() {
        return None;
    }
    let read =
        |attr| Elements(unsafe { copy_element_array_attr(element, attr) }.unwrap_or_default());
    let visible = read("AXVisibleRows");
    if visible.0.is_empty() {
        return None;
    }
    let rows = read("AXRows");
    if rows.0.len() <= visible.0.len() {
        return None;
    }
    let selected = read("AXSelectedRows");
    let children: Vec<Identity> = children.iter().copied().map(Identity).collect();
    classify(&children, &rows.set(), &visible.set(), &selected.set())
}

/// [`plan_children`]'s decision. `None` when nothing is hidden, or when no
/// child is one of the visible rows: then the lists do not describe the same
/// elements, and nothing says which children are hidden.
fn classify<T: Eq + Hash>(
    children: &[T],
    rows: &HashSet<T>,
    visible: &HashSet<T>,
    selected: &HashSet<T>,
) -> Option<Vec<ChildRead>> {
    if !children.iter().any(|child| visible.contains(child)) {
        return None;
    }
    let plan: Vec<ChildRead> = children
        .iter()
        .map(|child| {
            if visible.contains(child) || !rows.contains(child) {
                ChildRead::Now
            } else if selected.contains(child) {
                ChildRead::Selected
            } else {
                ChildRead::Hidden
            }
        })
        .collect();
    plan.iter()
        .any(|read| *read != ChildRead::Now)
        .then_some(plan)
}

/// An array attribute's elements, released on drop.
struct Elements(Vec<AXUIElementRef>);

impl Elements {
    fn set(&self) -> HashSet<Identity> {
        self.0.iter().copied().map(Identity).collect()
    }
}

impl Drop for Elements {
    fn drop(&mut self) {
        for &element in &self.0 {
            unsafe { CFRelease(element as CFTypeRef) };
        }
    }
}

/// AX identity: `AXChildren` and `AXRows` can return different proxies for
/// one row, so pointers do not compare. `CFEqual` and `CFHash` do not call the
/// application. Borrows the element, which must outlive it.
struct Identity(AXUIElementRef);

impl PartialEq for Identity {
    fn eq(&self, other: &Self) -> bool {
        unsafe { CFEqual(self.0 as CFTypeRef, other.0 as CFTypeRef) != 0 }
    }
}

impl Eq for Identity {}

impl Hash for Identity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        unsafe { CFHash(self.0 as CFTypeRef) }.hash(state);
    }
}

/// Put the deferred rows back in list order. The first `main` nodes and lines
/// were walked in place. Each of `late` is a row's place ([`DeferredRow::place`])
/// and where its subtree ends, in the order walked. Indices are renumbered so
/// they still follow the rendered order.
pub(crate) fn merge_rows(
    lines: &mut Vec<Line>,
    nodes: &mut Vec<AXNode>,
    main: Counts,
    late: &[(Counts, Counts)],
) {
    if nodes.len() == main.0 {
        return;
    }
    let order = list_order(main.0, late.iter().map(|(at, end)| (at.0, end.0)));
    let mut renumbered = vec![0; nodes.len()];
    let mut next = 0;
    for &position in &order {
        if let Some(index) = nodes[position].element_index {
            renumbered[index] = next;
            next += 1;
        }
    }
    for node in nodes.iter_mut() {
        for index in [&mut node.element_index, &mut node.parent_element_index] {
            *index = index.map(|index| renumbered[index]);
        }
    }
    for (_, line) in lines.iter_mut() {
        // Only an indexed row starts `- [N]`.
        let index = line
            .strip_prefix("- [")
            .and_then(|rest| rest.split_once(']')?.0.parse::<usize>().ok());
        if let Some(index) = index {
            let new = renumbered[index];
            line.replace_range(..format!("- [{index}]").len(), &format!("- [{new}]"));
        }
    }
    reorder(nodes, &order);
    let order = list_order(main.1, late.iter().map(|(at, end)| (at.1, end.1)));
    reorder(lines, &order);
}

/// Positions in list order: `0..main` in place, then each subtree's
/// `(place, end)`. A stable sort by place keeps a subtree together and ahead
/// of what was walked next in place.
fn list_order(main: usize, late: impl Iterator<Item = (usize, usize)>) -> Vec<usize> {
    let mut place: Vec<(usize, u8)> = (0..main).map(|at| (at, 1)).collect();
    for (at, end) in late {
        place.resize(end, (at, 0));
    }
    let mut order: Vec<usize> = (0..place.len()).collect();
    order.sort_by_key(|&position| place[position]);
    order
}

fn reorder<T>(items: &mut Vec<T>, order: &[usize]) {
    let mut taken: Vec<Option<T>> = items.drain(..).map(Some).collect();
    items.extend(order.iter().filter_map(|&position| taken[position].take()));
}

#[cfg(test)]
mod tests {
    use super::super::bindings::AXUIElementCreateApplication;
    use super::*;
    use cua_driver_core::accessibility::walk::Walk;
    use cua_driver_core::walk_budget::WalkBudget;

    fn set(items: &[u32]) -> HashSet<u32> {
        items.iter().copied().collect()
    }

    fn deferred_row() -> DeferredRow {
        let mut budget = WalkBudget::nodes_only(1);
        DeferredRow {
            element: unsafe { RetainedElement::retain(0) },
            depth: 1,
            walk_depth: 1,
            place: Walk::<()>::new(&mut budget, 1).place(1),
            parent_index: None,
        }
    }

    /// A header (90) and a scroll bar (91) are children but not rows.
    #[test]
    fn visible_rows_and_other_children_are_read_in_place() {
        use ChildRead::*;
        let plan = classify(
            &[90, 1, 2, 3, 4, 91],
            &set(&[1, 2, 3, 4]),
            &set(&[2, 3]),
            &set(&[3, 4]),
        );
        assert_eq!(plan, Some(vec![Now, Hidden, Now, Now, Selected, Now]));
    }

    #[test]
    fn a_list_with_nothing_hidden_or_no_usable_visible_rows_is_read_as_before() {
        let rows = set(&[1, 2]);
        let none = set(&[]);
        assert_eq!(classify(&[1, 2], &rows, &rows, &none), None);
        assert_eq!(classify(&[1, 2], &rows, &none, &none), None);
        // Visible rows that are not among the children say nothing about them.
        assert_eq!(classify(&[1, 2], &rows, &set(&[7]), &none), None);
    }

    /// No process has this pid, so every attribute read fails.
    #[test]
    fn a_list_that_cannot_say_which_rows_are_visible_is_read_as_before() {
        unsafe {
            let element = AXUIElementCreateApplication(i32::MAX);
            assert_eq!(plan_children(element, "AXTable", &[element]), None);
            CFRelease(element as CFTypeRef);
        }
    }

    #[test]
    fn rows_compare_by_ax_identity_not_by_pointer() {
        unsafe {
            let elements = Elements(vec![
                AXUIElementCreateApplication(1),
                AXUIElementCreateApplication(1),
                AXUIElementCreateApplication(2),
            ]);
            assert_ne!(elements.0[0], elements.0[1]);
            assert_eq!(elements.set().len(), 2);
        }
    }

    #[test]
    fn an_ordinary_read_counts_hidden_rows_and_never_queues_them() {
        let mut deferred = DeferredRows::new(false);
        assert!(deferred.read_now(ChildRead::Now, || unreachable!()));
        assert!(!deferred.read_now(ChildRead::Hidden, || unreachable!()));
        assert!(!deferred.read_now(ChildRead::Selected, deferred_row));
        assert_eq!(deferred.not_read, 1);
        assert_eq!(deferred.take().len(), 1, "the selected row is still read");
    }

    #[test]
    fn a_searching_read_queues_hidden_rows_for_later() {
        let mut deferred = DeferredRows::new(true);
        assert!(!deferred.read_now(ChildRead::Hidden, deferred_row));
        assert_eq!(deferred.not_read, 0);
        assert_eq!(deferred.take().len(), 1);
    }

    fn node(index: Option<usize>, parent: Option<usize>, element_ptr: usize) -> AXNode {
        AXNode {
            element_index: index,
            role: "AXRow".into(),
            title: None,
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: vec![],
            custom_actions: vec![],
            element_ptr,
            depth: 0,
            parent_element_index: parent,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        }
    }

    /// List [0] shows row B; A and C are hidden. Save follows the list.
    #[test]
    fn deferred_rows_return_to_their_place_with_document_order_indices() {
        let walked = [
            (Some(0), None, 0, "- [0] AXTable"),
            (Some(1), Some(0), 1, "- [1] AXRow \"B\""),
            (Some(2), None, 0, "- [2] AXButton \"Save\""),
            // Deferred: A with an unindexed label, a button and an echo that
            // lost its line, then C.
            (Some(3), Some(0), 1, "- [3] AXRow \"A\""),
            (None, Some(3), 2, "- AXStaticText = \"[3] a\""),
            (Some(4), Some(3), 2, "- [4] AXButton \"Open\""),
            (None, Some(4), 3, ""),
            (Some(5), Some(0), 1, "- [5] AXRow \"C\""),
        ];
        let mut nodes = Vec::new();
        let mut lines = Vec::new();
        for (ptr, (index, parent, depth, line)) in walked.into_iter().enumerate() {
            nodes.push(node(index, parent, ptr));
            if !line.is_empty() {
                lines.push((depth, line.to_owned()));
            }
        }
        merge_rows(
            &mut lines,
            &mut nodes,
            (3, 3),
            &[((1, 1), (7, 6)), ((2, 2), (8, 7))],
        );
        let shown: Vec<&str> = lines.iter().map(|(_, line)| line.as_str()).collect();
        assert_eq!(
            shown,
            [
                "- [0] AXTable",
                "- [1] AXRow \"A\"",
                "- AXStaticText = \"[3] a\"",
                "- [2] AXButton \"Open\"",
                "- [3] AXRow \"B\"",
                "- [4] AXRow \"C\"",
                "- [5] AXButton \"Save\"",
            ]
        );
        let identity: Vec<_> = nodes
            .iter()
            .map(|n| (n.element_ptr, n.element_index, n.parent_element_index))
            .collect();
        assert_eq!(
            identity,
            [
                (0, Some(0), None),
                (3, Some(1), Some(0)),
                (4, None, Some(1)),
                (5, Some(2), Some(1)),
                (6, None, Some(2)),
                (1, Some(3), Some(0)),
                (7, Some(4), Some(0)),
                (2, Some(5), None),
            ]
        );
    }
}
