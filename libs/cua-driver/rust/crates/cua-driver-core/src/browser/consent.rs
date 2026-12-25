// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure checks for browser-owned consent UI. A platform first proves the
//! window and native dialog, then supplies its exact button candidates.

use super::{BrowserRefusal, BrowserRefusalCode::BrowserWrongTargetRefused};
use crate::accessibility::Node;
use cua_driver_contract::Platform;
use std::collections::HashMap;

/// Keep the native row order and resolve each indexed parent once. A row
/// with a missing, forward or renderer-owned parent cannot authorize input.
pub struct NativeTree<'a, N> {
    pub nodes: &'a [N],
    native: Vec<bool>,
    links: HashMap<usize, (usize, Option<usize>)>,
}

impl<'a, N> NativeTree<'a, N> {
    pub fn new(nodes: &'a [N], row: impl Fn(&N) -> Node<'_>) -> Self {
        let mut links = HashMap::new();
        let mut native = Vec::with_capacity(nodes.len());
        for (at, node) in nodes.iter().enumerate() {
            let node = row(node);
            let trusted = !node.in_web_content
                && !["Document", "document frame", "document web"]
                    .iter()
                    .any(|role| node.role.trim().eq_ignore_ascii_case(role))
                && node.parent.is_none_or(|parent| links.contains_key(&parent));
            native.push(trusted);
            if let Some(index) = node.index.filter(|_| trusted) {
                links.entry(index).or_insert((at, node.parent));
            }
        }
        Self {
            nodes,
            native,
            links,
        }
    }

    pub fn trusted(&self, position: usize) -> bool {
        self.native[position]
    }

    pub fn rows(&self) -> impl DoubleEndedIterator<Item = &'a N> + '_ {
        self.nodes
            .iter()
            .zip(&self.native)
            .filter_map(|(node, &native)| native.then_some(node))
    }

    pub fn indexed(&self, index: usize) -> Option<&'a N> {
        self.links
            .get(&index)
            .map(|&(position, _)| &self.nodes[position])
    }

    pub fn descends_from(&self, mut parent: Option<usize>, ancestor: usize) -> bool {
        while let Some(id) = parent {
            if id == ancestor {
                return true;
            }
            parent = self.links.get(&id).and_then(|(_, next)| *next);
        }
        false
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Button {
    pub element: usize,
    /// Left, top, right, bottom in one coordinate space.
    pub rect: [f64; 4],
    pub focused: bool,
}

impl Button {
    pub fn pixels(element: usize, (l, t, r, b): (i32, i32, i32, i32), focused: bool) -> Self {
        Self {
            element,
            rect: [l, t, r, b].map(f64::from),
            focused,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Actions {
    pub allow: usize,
    pub cancel: usize,
}

fn wrong_target(message: &str) -> BrowserRefusal {
    BrowserRefusal::new(BrowserWrongTargetRefused, message)
}

/// Chromium mirrors the physical row in RTL locales. AX and AT-SPI
/// preserve semantic order (extra, cancel, allow), while UIA identifies
/// the standard pair by spacing, with Allow next to the extra action.
pub fn actions(buttons: &[Button], platform: Platform) -> Result<Actions, BrowserRefusal> {
    let [a, b, c] = buttons else {
        return Err(wrong_target(
            "the native Chromium consent prompt did not expose exactly three distinct dialog buttons",
        ));
    };
    if a.element == b.element || a.element == c.element || b.element == c.element {
        return Err(wrong_target(
            "the native Chromium consent actions share an element",
        ));
    }
    let mut row = [a, b, c];
    row.sort_unstable_by(|x, y| x.rect[0].total_cmp(&y.rect[0]));
    let [left, middle, right] = row;
    let tolerance = if platform == Platform::Macos {
        2.0
    } else {
        0.0
    };
    let gaps = [
        middle.rect[0] - left.rect[2],
        right.rect[0] - middle.rect[2],
    ];
    if row.iter().any(|button| {
        let [l, t, r, b] = button.rect;
        !(l < r && t < b && button.rect.into_iter().all(f64::is_finite))
    }) || [1, 3].iter().any(|&i| {
        let [x, y, z] = row.map(|button| button.rect[i]);
        x.max(y).max(z) - x.min(y).min(z) > tolerance
    }) || gaps.iter().any(|gap| *gap < 0.0)
    {
        return Err(wrong_target(
            "the native Chromium consent buttons did not form one non-overlapping row",
        ));
    }
    let (allow, cancel, standard, extra) = if platform == Platform::Windows {
        if gaps[0] < gaps[1] {
            (middle, left, gaps[0], gaps[1])
        } else {
            (middle, right, gaps[1], gaps[0])
        }
    } else {
        if middle.rect != b.rect {
            return Err(wrong_target(
                "the native Chromium consent buttons did not place cancel between extra and allow",
            ));
        }
        let [extra, standard] = if left.rect == a.rect {
            gaps
        } else {
            [gaps[1], gaps[0]]
        };
        (c, b, standard, extra)
    };
    if platform != Platform::Linux {
        let width = |button: &Button| button.rect[2] - button.rect[0];
        if standard >= extra || standard > width(allow).max(width(cancel)) || extra < standard * 2.0
        {
            return Err(wrong_target(
                "the native Chromium consent prompt had no uniquely separated standard button pair",
            ));
        }
    }
    if row
        .iter()
        .any(|button| button.focused && button.rect != cancel.rect)
    {
        return Err(wrong_target(
            "the native Chromium consent prompt focus contradicted its structural cancel button",
        ));
    }
    Ok(Actions {
        allow: allow.element,
        cancel: cancel.element,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_native_backwards_links_can_prove_ancestry() {
        let nodes = [
            (0, None, "frame"),
            (1, Some(0), "alert"),
            (2, Some(1), "Document"),
            (3, Some(2), "button"),
            (4, Some(8), "button"),
            (5, Some(6), "button"),
            (6, Some(0), "pane"),
            (7, Some(7), "button"),
        ];
        let tree = NativeTree::new(&nodes, |&(index, parent, role)| Node {
            index: Some(index),
            parent,
            role,
            ..Default::default()
        });
        assert_eq!(tree.rows().map(|n| n.0).collect::<Vec<_>>(), [0, 1, 6]);
        assert!(tree.descends_from(Some(1), 0));
        assert!(!tree.descends_from(Some(3), 0));
    }

    #[test]
    fn two_positions_for_the_same_control_cannot_prove_consent() {
        let buttons = [
            Button::pixels(1, (0, 0, 30, 20), false),
            Button::pixels(2, (90, 0, 120, 20), false),
            Button::pixels(2, (125, 0, 155, 20), false),
        ];
        for platform in [Platform::Linux, Platform::Macos, Platform::Windows] {
            assert_eq!(
                actions(&buttons, platform).unwrap_err().code,
                BrowserWrongTargetRefused
            );
        }
    }
}
