// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Depth-first walks share admission, indexing and rendering. A reader asks
//! for the next child only while this branch can still yield a usable node.

use crate::walk_budget::WalkBudget;

/// Raw depth bounds recursion even when transparent layout containers spend
/// no logical depth. A reader with no separate raw cap uses the default.
pub struct Walk<'a, N, const RAW_LIMIT: usize = { usize::MAX }> {
    pub budget: &'a mut WalkBudget,
    pub max_depth: usize,
    pub complete: bool,
    pub depth_truncated: bool,
    pub nodes: Vec<N>,
    pub lines: Vec<(usize, String)>,
    pub indexed: usize,
    echo_parents: Option<ParentChain>,
    pending_echo: bool,
}

impl<'a, N, const RAW_LIMIT: usize> Walk<'a, N, RAW_LIMIT> {
    pub fn new(budget: &'a mut WalkBudget, max_depth: usize) -> Self {
        Self {
            budget,
            max_depth,
            complete: true,
            depth_truncated: false,
            nodes: Vec::new(),
            lines: Vec::new(),
            indexed: 0,
            echo_parents: None,
            pending_echo: false,
        }
    }

    /// Collapse bare static text only when an indexed parent already shows
    /// its content. A display-only group cannot stand in for its child.
    pub fn prune_echoes(mut self) -> Self {
        self.echo_parents = Some(ParentChain::default());
        self
    }

    /// Exact fits are complete. Only a discovered node beyond the bound counts
    /// as skipped. A depth refusal applies to this level, not its parent.
    pub fn enter(&mut self, depth: usize, logical_depth: usize) -> bool {
        if logical_depth > self.max_depth || depth > self.max_depth.max(RAW_LIMIT) {
            self.depth_truncated = true;
        } else if self.budget.admit() {
            return true;
        }
        self.complete = false;
        false
    }

    pub fn mark_incomplete(&mut self) {
        self.complete = false;
    }

    pub fn exhausted(&self) -> bool {
        self.budget.stopped()
    }

    /// Check between provider calls too. Never poll a new sibling at every
    /// level while unwinding a timed-out branch.
    pub fn can_fetch(&mut self) -> bool {
        if self.exhausted() {
            return false;
        }
        if self.budget.expired() {
            self.budget.stop_for_timeout();
            self.complete = false;
            return false;
        }
        true
    }

    /// Keep the full index space, including rows a query or echo pruning
    /// hides. A native-only topology read need not format any rows.
    pub fn push(&mut self, node: N, depth: usize, index: Option<usize>, line: Option<String>) {
        if let Some(index) = index {
            debug_assert_eq!(index, self.indexed);
            self.indexed += 1;
        }
        if let Some(line) = line {
            self.settle_echo(depth);
            if let Some(parents) = &mut self.echo_parents {
                let parent = parents.next(self.lines.len(), depth, 0);
                self.pending_echo = parent.is_some_and(|i| {
                    let (at, parent) = &self.lines[i];
                    *at + 1 == depth
                        && parent.starts_with("- [")
                        && echo_text_of(&line)
                            .is_some_and(|text| quoted_text_contains(parent, text))
                });
            }
            if !self.pending_echo {
                self.budget.observe_row(&line);
            }
            self.lines.push((depth, line));
        }
        self.nodes.push(node);
    }

    /// The next depth tells us whether the preceding echo is a leaf. Only a
    /// surviving row spends a query slot. Its snapshot entry stays either way.
    fn settle_echo(&mut self, depth: usize) {
        if std::mem::take(&mut self.pending_echo) {
            let (last, previous) = self.lines.last().unwrap();
            if depth > *last {
                self.budget.observe_row(previous);
            } else {
                self.lines.pop();
            }
        }
    }

    /// Mark where a node at `depth` belongs, for a reader that walks it later.
    pub fn place(&mut self, depth: usize) -> Place {
        self.settle_echo(depth);
        Place {
            nodes: self.nodes.len(),
            lines: self.lines.len(),
            echo_parents: self.echo_parents.clone(),
        }
    }

    /// Walk next the node put off at `place`: echoes compare with the rows
    /// above that place, not with the rows walked since.
    pub fn resume(&mut self, place: Place) {
        self.settle_echo(0);
        self.echo_parents = place.echo_parents;
    }

    pub fn render(&mut self, query: Option<&str>) -> String {
        self.settle_echo(0);
        match query {
            Some(q) => self.budget.filter_query_rows(&self.lines, q),
            None => render_lines(&self.lines),
        }
    }
}

/// A position in a walk (see [`Walk::place`]). Pruned echoes keep their node
/// but not their line, so the two counts differ.
pub struct Place {
    pub nodes: usize,
    pub lines: usize,
    echo_parents: Option<ParentChain>,
}

pub fn child_depths(depth: usize, logical_depth: usize, transparent: bool) -> (usize, usize) {
    (depth + 1, logical_depth + usize::from(!transparent))
}

/// A nameless layout container can be transparent only when it has no
/// independent content or action. The reader supplies the native role test.
pub fn anonymous_wrapper<'a>(
    layout: bool,
    text: impl IntoIterator<Item = Option<&'a str>>,
    has_actions: impl FnOnce() -> bool,
) -> bool {
    layout && text.into_iter().flatten().all(|v| v.trim().is_empty()) && !has_actions()
}

pub fn render_lines(lines: &[(usize, String)]) -> String {
    let mut out = String::new();
    for (depth, line) in lines {
        for _ in 0..*depth {
            out.push_str("  ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Visit `first` and each sibling `next` returns after it, in order, and stop
/// at the first one for which `visit` returns `false`. A node refused for
/// depth or budget means every later sibling would be refused too, so the
/// target is never asked for a sibling the walk cannot use. That bounds a provider
/// whose children never end. `Err` means a sibling could not be fetched; the siblings after it are
/// not reached.
pub fn visit_siblings<T, E>(
    first: Result<Option<T>, E>,
    mut next: impl FnMut(&T) -> Result<Option<T>, E>,
    mut visit: impl FnMut(&T) -> bool,
) -> Result<(), E> {
    let mut current = first?;
    while let Some(node) = current {
        if !visit(&node) {
            return Ok(());
        }
        current = next(&node)?;
    }
    Ok(())
}

/// Most children a node holds nodes for (see [`SiblingShares`]). A pane,
/// toolbar or button row is this small; a list or table is not.
const MAX_RESERVED_SIBLINGS: usize = 16;

/// Most nodes held for one sibling: enough for a later container's own row
/// and a few controls nested in it (a button bar inside an unnamed group).
const MAX_SHARE_PER_SIBLING: usize = 8;

/// Nodes of the budget held for a native node's children before the first is
/// walked, so a deep early child cannot use up `max_elements` before the
/// children after it get rows. An Open panel's file browser holds hundreds of
/// rows and took the whole default budget ahead of the panel's Cancel and Open
/// buttons, so a read of the panel showed no way to answer it (#3351).
///
/// Each child's share is at most [`MAX_SHARE_PER_SIBLING`], spread evenly
/// over what is free. Lists and tables (more than [`MAX_RESERVED_SIBLINGS`]
/// children) and web content keep their depth-first order, so their first
/// rows still show their cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SiblingShares {
    held: usize,
    children: usize,
}

impl SiblingShares {
    pub fn reserve(budget: &mut WalkBudget, in_web_content: bool, children: usize) -> Self {
        let held = if in_web_content || children > MAX_RESERVED_SIBLINGS {
            0
        } else {
            budget.reserve(children * MAX_SHARE_PER_SIBLING)
        };
        Self { held, children }
    }

    /// The nodes held for the child at `position`; the walker releases them
    /// just before walking it. The shares add up to `held`.
    pub fn of(self, position: usize) -> usize {
        if self.children == 0 {
            return 0;
        }
        self.held / self.children + usize::from(position < self.held % self.children)
    }
}

/// Track the current pre-order ancestor chain. Frames are independent and
/// a depth gap never turns a preceding cousin into a parent.
#[derive(Clone, Default)]
pub struct ParentChain {
    chain: Vec<(usize, usize)>,
    frame: Option<usize>,
}

impl ParentChain {
    pub fn next(&mut self, position: usize, depth: usize, frame: usize) -> Option<usize> {
        if self.frame != Some(frame) {
            self.chain.clear();
            self.frame = Some(frame);
        }
        while self.chain.last().is_some_and(|&(d, _)| d >= depth) {
            self.chain.pop();
        }
        let parent = self.chain.last().map(|&(_, i)| i);
        self.chain.push((depth, position));
        parent
    }
}

/// The text of a bare static-text row: `- [N] AXStaticText = "text"` with
/// nothing else on the row.
fn echo_text_of(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("- ")?;
    let rest = match rest.strip_prefix('[') {
        Some(after) => after.split_once("] ")?.1,
        None => rest,
    };
    let text = rest.strip_prefix("AXStaticText = \"")?.strip_suffix('"')?;
    (!text.is_empty() && !text.contains('"')).then_some(text)
}

/// Whether one of the double-quoted strings on `line` contains `text`.
fn quoted_text_contains(line: &str, text: &str) -> bool {
    line.split('"')
        .skip(1)
        .step_by(2)
        .any(|quoted| quoted.contains(text))
}

#[cfg(test)]
mod tests {
    use super::*;
    const DEFAULT_MAX_DEPTH: usize = 25;
    type WalkState<'a> = Walk<'a, (), DEFAULT_MAX_DEPTH>;
    fn star(child_count: usize) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); child_count + 1];
        children[0] = (1..=child_count).collect();
        children
    }

    fn chain(len: usize) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); len];
        for (i, slot) in children.iter_mut().enumerate().take(len.saturating_sub(1)) {
            *slot = vec![i + 1];
        }
        children
    }

    fn walk_synthetic_tree(
        children: &[Vec<usize>],
        node: usize,
        depth: usize,
        state: &mut WalkState<'_>,
    ) {
        walk_synthetic_wrappers(children, &[], node, depth, depth, state);
    }

    /// Walk a synthetic tree whose `wrappers` are anonymous wrappers, with
    /// the walker's own depth rule. Returns the nodes visited, in order.
    fn walk_synthetic_wrappers(
        children: &[Vec<usize>],
        wrappers: &[usize],
        node: usize,
        depth: usize,
        logical_depth: usize,
        state: &mut WalkState<'_>,
    ) -> Vec<usize> {
        if !state.enter(depth, logical_depth) {
            return Vec::new();
        }
        let (child_depth, child_logical) =
            child_depths(depth, logical_depth, wrappers.contains(&node));
        let mut seen = vec![node];
        for child in &children[node] {
            seen.extend(walk_synthetic_wrappers(
                children,
                wrappers,
                *child,
                child_depth,
                child_logical,
                state,
            ));
        }
        seen
    }

    #[test]
    fn anonymous_wrappers_spend_no_max_depth() {
        // window(0) > wrapper(1) > wrapper(2) > wrapper(3) > pane(4) > button(5)
        let tree = chain(6);
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&tree, &[1, 2, 3], 0, 0, 0, &mut state);
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
        assert!(state.complete);

        // The same chain without wrappers stops at max_depth.
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&tree, &[], 0, 0, 0, &mut state);
        assert_eq!(seen, vec![0, 1, 2]);
        assert!(!state.complete);

        // A chain of wrappers deeper than the platform cap stops there.
        let deep = chain(DEFAULT_MAX_DEPTH + 3);
        let wrappers: Vec<usize> = (0..deep.len()).collect();
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&deep, &wrappers, 0, 0, 0, &mut state);
        assert_eq!(seen.len(), DEFAULT_MAX_DEPTH + 1);
        assert!(!state.complete);
    }

    #[test]
    fn walk_state_is_complete_only_when_no_bound_skips_a_node() {
        struct Case {
            name: &'static str,
            children: Vec<Vec<usize>>,
            max_elements: usize,
            max_depth: usize,
            expected_visited: usize,
            expected_complete: bool,
        }

        let cases = [
            Case {
                name: "default bounds admit a 55-node tree",
                children: star(54),
                max_elements: 5000,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 55,
                expected_complete: true,
            },
            Case {
                name: "visiting exactly max_elements is still complete",
                children: star(54),
                max_elements: 55,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 55,
                expected_complete: true,
            },
            Case {
                name: "skipping a node past max_elements is incomplete",
                children: star(54),
                max_elements: 54,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 54,
                expected_complete: false,
            },
            Case {
                name: "a leaf at exactly max_depth is still complete",
                children: chain(3),
                max_elements: 10,
                max_depth: 2,
                expected_visited: 3,
                expected_complete: true,
            },
            Case {
                name: "skipping a descendant past max_depth is incomplete",
                children: chain(3),
                max_elements: 10,
                max_depth: 1,
                expected_visited: 2,
                expected_complete: false,
            },
        ];

        for case in cases {
            let mut budget = WalkBudget::nodes_only(case.max_elements);
            let mut state = WalkState::new(&mut budget, case.max_depth);
            walk_synthetic_tree(&case.children, 0, 0, &mut state);
            assert_eq!(
                state.budget.outcome().nodes_visited,
                case.expected_visited,
                "{}: visited",
                case.name
            );
            assert_eq!(
                state.complete, case.expected_complete,
                "{}: complete",
                case.name
            );
        }
    }

    /// A row put off under [0] is walked after [2]. Its text echoes [0], the
    /// row above its place, and not [2], the row walked just before it.
    #[test]
    fn a_resumed_row_compares_echoes_with_the_rows_above_its_place() {
        let mut budget = WalkBudget::nodes_only(100);
        let mut walk = Walk::<()>::new(&mut budget, 25).prune_echoes();
        let text = |t: &str| Some(format!("- AXStaticText = \"{t}\""));
        walk.push((), 0, Some(0), Some("- [0] AXList \"Inbox\"".into()));
        walk.push((), 1, Some(1), Some("- [1] AXRow \"Shown\"".into()));
        walk.push((), 2, None, text("Shown"));
        let first = walk.place(1);
        assert_eq!((first.nodes, first.lines), (3, 2), "the echo lost its line");
        let second = walk.place(1);
        walk.push((), 0, Some(2), Some("- [2] AXButton \"Save\"".into()));
        walk.resume(first);
        walk.push((), 1, None, text("Inbox"));
        walk.resume(second);
        walk.push((), 1, None, text("Save"));
        let end = walk.place(0);
        assert_eq!((end.nodes, end.lines), (6, 4));
        assert_eq!(walk.lines[3].1, "- AXStaticText = \"Save\"");
    }

    /// Paint's "Edit colours" dialog has a list whose UIA children never
    /// end. The walk asks the target for one sibling at a time and stops at
    /// the first sibling the budget refuses, so the target is asked for one
    /// sibling past the budget and no more.
    #[test]
    fn siblings_that_never_end_stop_at_the_budget() {
        let mut budget = WalkBudget::nodes_only(5);
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);
        let mut fetched = 1;
        let mut visited = Vec::new();

        let walked = visit_siblings(
            Ok::<_, ()>(Some(0usize)),
            |&sibling| {
                fetched += 1;
                Ok(Some(sibling + 1))
            },
            |&sibling| {
                let admitted = state.enter(1, 1);
                if admitted {
                    visited.push(sibling);
                }
                admitted
            },
        );

        assert_eq!(walked, Ok(()));
        assert_eq!(visited, vec![0, 1, 2, 3, 4]);
        assert_eq!(fetched, 6);
        assert!(!state.complete);
        assert_eq!(state.budget.outcome().reason(), Some("node_budget"));
    }

    /// Once the budget runs out deep in the tree, no ancestor asks the target
    /// for another sibling. A depth refusal ends only its own level.
    #[test]
    fn a_spent_budget_stops_every_level_and_a_depth_refusal_only_its_own() {
        fn walk(depth: usize, state: &mut WalkState<'_>, fetched: &mut usize) -> bool {
            if !state.enter(depth, depth) {
                return false;
            }
            let fetches = std::cell::Cell::new(0);
            let walked = visit_siblings(
                Ok::<_, ()>(Some(0usize)),
                |&sibling| {
                    fetches.set(fetches.get() + 1);
                    Ok((sibling < 2).then_some(sibling + 1))
                },
                |_| walk(depth + 1, state, fetched),
            );
            *fetched += fetches.get();
            assert_eq!(walked, Ok(()));
            !state.exhausted()
        }

        // Depths 0 to 3 use up the budget, and the node at depth 4 is refused.
        let mut budget = WalkBudget::nodes_only(4);
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);
        let mut fetched = 0;
        assert!(!walk(0, &mut state, &mut fetched));
        assert_eq!(fetched, 0);
        assert_eq!(budget.outcome().nodes_pending, 1);

        // Nodes at depth 2 are refused, and all three at depth 1 are walked.
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 1);
        let mut fetched = 0;
        assert!(walk(0, &mut state, &mut fetched));
        assert_eq!(fetched, 3);
        assert_eq!(budget.outcome().nodes_visited, 4);
        assert!(!budget.outcome().truncated());
    }

    #[test]
    fn siblings_end_where_the_target_says_or_at_a_failed_fetch() {
        let mut visited = Vec::new();
        let walked = visit_siblings(
            Ok::<_, &str>(Some(0usize)),
            |&sibling| Ok((sibling < 2).then_some(sibling + 1)),
            |&sibling| {
                visited.push(sibling);
                true
            },
        );
        assert_eq!((walked, visited), (Ok(()), vec![0, 1, 2]));

        let mut visited = Vec::new();
        let walked = visit_siblings(
            Ok(Some(0usize)),
            |&sibling| {
                if sibling == 1 {
                    Err("E_FAIL")
                } else {
                    Ok(Some(sibling + 1))
                }
            },
            |&sibling| {
                visited.push(sibling);
                true
            },
        );
        assert_eq!((walked, visited), (Err("E_FAIL"), vec![0, 1]));

        let walked = visit_siblings(
            Ok::<Option<usize>, &str>(None),
            |_| unreachable!(),
            |_| true,
        );
        assert_eq!(walked, Ok(()));
    }

    #[test]
    fn walk_state_keeps_the_callers_budget_across_walks() {
        let mut budget = WalkBudget::nodes_only(2);
        assert!(budget.admit());
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);

        walk_synthetic_tree(&star(1), 0, 0, &mut state);

        assert!(!state.complete);
        let outcome = state.budget.outcome();
        assert_eq!((outcome.nodes_visited, outcome.nodes_pending), (2, 1));
        assert_eq!(outcome.reason(), Some("node_budget"));
    }

    #[test]
    fn timed_out_walk_cannot_report_complete() {
        let mut budget = WalkBudget::new(100, 10);
        budget.stop_for_timeout();
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);

        walk_synthetic_tree(&star(0), 0, 0, &mut state);

        assert!(!state.complete);
        assert_eq!(state.budget.outcome().reason(), Some("timeout"));
        assert_eq!(state.budget.outcome().nodes_visited, 0);
    }
}

#[cfg(test)]
mod sibling_reservation_tests {
    use super::{SiblingShares, MAX_RESERVED_SIBLINGS, MAX_SHARE_PER_SIBLING};
    use crate::walk_budget::WalkBudget;

    #[test]
    fn a_pane_holds_nodes_for_each_child_but_a_list_does_not() {
        let mut budget = WalkBudget::nodes_only(250);
        let pane = SiblingShares::reserve(&mut budget, false, 5);
        assert_eq!(pane.of(0), MAX_SHARE_PER_SIBLING);
        let list = SiblingShares::reserve(&mut budget, false, MAX_RESERVED_SIBLINGS + 1);
        assert_eq!(list.of(0), 0);
        let web = SiblingShares::reserve(&mut budget, true, 5);
        assert_eq!(web.of(0), 0);
    }

    #[test]
    fn a_short_budget_is_spread_evenly_and_fully_released() {
        let mut budget = WalkBudget::nodes_only(8);
        assert!(budget.admit());
        // 7 free nodes over 3 children: 3, 2, 2.
        let shares = SiblingShares::reserve(&mut budget, false, 3);
        assert_eq!((0..3).map(|i| shares.of(i)).collect::<Vec<_>>(), [3, 2, 2]);
    }

    /// A deep first child, then a group whose two buttons sit one level down:
    /// the group's share leaves room for both buttons.
    #[test]
    fn a_later_group_keeps_rows_for_its_nested_controls() {
        let mut budget = WalkBudget::nodes_only(40);
        assert!(budget.admit(), "sheet");
        let sheet = SiblingShares::reserve(&mut budget, false, 2);
        budget.release(sheet.of(0));
        let mut deep = 0;
        while budget.admit() {
            deep += 1;
        }
        assert!(deep > 0, "the file list still gets the free nodes");
        budget.release(sheet.of(1));
        assert!(budget.admit(), "button group");
        let group = SiblingShares::reserve(&mut budget, false, 2);
        for button in 0..2 {
            budget.release(group.of(button));
            assert!(budget.admit(), "button {button}");
        }
    }
}

#[cfg(test)]
mod lean_row_tests {
    use super::{echo_text_of, Walk, WalkBudget};

    fn rows(lines: &[(usize, &str)]) -> Vec<(usize, String)> {
        let mut budget = WalkBudget::nodes_only(lines.len());
        let mut walk = Walk::<()>::new(&mut budget, 16).prune_echoes();
        for &(depth, line) in lines {
            walk.push((), depth, None, Some(line.to_owned()));
        }
        walk.render(None);
        walk.lines
    }

    #[test]
    fn only_surviving_rows_spend_query_slots() {
        let mut budget = WalkBudget::new(60_000, 2);
        budget.count_matches("Save");
        let mut walk = Walk::<()>::new(&mut budget, 5).prune_echoes();
        for (depth, text) in [
            (0, "- AXWindow \"Doc\""),
            (1, "- [0] AXButton \"Save\""),
            (2, "- AXStaticText = \"Save\""),
            (1, "- [1] AXButton \"Save As\""),
        ] {
            assert!(walk.enter(depth, depth));
            walk.push((), depth, None, Some(text.to_owned()));
        }
        assert!(!walk.enter(1, 1));
        assert_eq!(walk.render(Some("Save")).lines().count(), 3);
        assert_eq!(walk.nodes.len(), 4);
    }

    #[test]
    fn an_echo_with_a_child_counts_once_the_child_is_seen() {
        let mut budget = WalkBudget::new(60_000, 2);
        budget.count_matches("Save");
        let mut walk = Walk::<()>::new(&mut budget, 5).prune_echoes();
        for (depth, text) in [
            (0, "- [0] AXButton \"Save\""),
            (1, "- AXStaticText = \"Save\""),
            (2, "- AXStaticText = \"Save draft\""),
        ] {
            assert!(walk.enter(depth, depth));
            walk.push((), depth, None, Some(text.to_owned()));
        }
        // Two more matches were confirmed by one admission. The filter
        // honors the cap even with no further node to refuse.
        assert_eq!(walk.render(Some("Save")).lines().count(), 2);
        assert!(walk.exhausted());
    }

    #[test]
    fn echo_text_rows_under_a_labelled_parent_are_dropped() {
        let lines = rows(&[
            (0, "- [0] AXWindow \"Mail\" [actions=[raise]]"),
            (
                1,
                "- [8] AXButton \"Atrium plant service CM-199\" [actions=[press]]",
            ),
            (2, "- [9] AXStaticText = \"Atrium plant service\""),
            (2, "- [10] AXStaticText = \"CM-199\""),
            (1, "- [11] AXHeading \"Messages\""),
            (2, "- [12] AXStaticText = \"Inbox\""),
            (1, "- [13] AXStaticText = \"Mail\""),
        ]);
        let kept: Vec<&str> = lines.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            kept,
            [
                "- [0] AXWindow \"Mail\" [actions=[raise]]",
                "- [8] AXButton \"Atrium plant service CM-199\" [actions=[press]]",
                "- [11] AXHeading \"Messages\"",
                "- [12] AXStaticText = \"Inbox\"",
            ]
        );
    }

    #[test]
    fn echo_text_under_an_unindexed_group_is_kept_as_the_target() {
        // A named group is a display row with no element_index, so the text
        // row repeating its name is the only addressable carrier (a web
        // scroll region labelled by its own text).
        let lines = rows(&[
            (0, "- [0] AXWindow \"Harness\" [actions=[raise]]"),
            (1, "- AXGroup \"scroll-tall\""),
            (2, "- [33] AXStaticText = \"top marker\""),
            (2, "- [34] AXStaticText = \"scroll-tall\""),
            (2, "- [35] AXStaticText = \"line 02\""),
        ]);
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn rows_with_children_or_other_fields_are_kept() {
        let lines = rows(&[
            (0, "- [1] AXLink \"Docs\""),
            (1, "- [2] AXStaticText = \"Docs\" [actions=[press]]"),
            (1, "- [3] AXStaticText = \"Docs\""),
            (2, "- [4] AXStaticText = \"child\""),
        ]);
        assert_eq!(lines.len(), 4);
        assert_eq!(echo_text_of("- AXStaticText = \"x\""), Some("x"));
        assert_eq!(echo_text_of("- [2] AXStaticText = \"\""), None);
    }
}
