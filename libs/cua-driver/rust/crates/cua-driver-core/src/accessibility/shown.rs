// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A tree as the text a model reads. An adapter passes these along and cannot
//! write one, so every OS words its rows in one place.

use super::{escape, walk::render_lines, Node, Quoted};
use crate::element_query;
use cua_driver_contract::Platform;
use std::{collections::HashSet, fmt::Write, ops::Deref};

/// One row, without its indent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowText(pub(super) String);

#[cfg(test)]
impl From<String> for RowText {
    fn from(row: String) -> Self {
        Self(row)
    }
}

/// What a row says besides its element's own properties.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowNote<'a> {
    /// The items of a closed menu are counted, not listed.
    ClosedMenu { items: usize },
    /// Only the items of an open menu are listed below a menu bar.
    ClosedMenus,
    /// A value control that nothing on the screen names. `whole` is false
    /// while the walk has not seen every sibling: the row then stops at the
    /// ordinal, so that it is a prefix of the one the finished walk prints and
    /// any text it matches the answer matches too.
    Unlabelled { note: &'a str, whole: bool },
}

impl Node<'_> {
    pub fn text(&self, platform: Platform) -> RowText {
        let mut line = self.line(platform);
        for note in self.notes {
            match note {
                RowNote::ClosedMenu { items } => {
                    write!(line, " (closed menu, {items} items; click it to open)").unwrap();
                }
                RowNote::ClosedMenus => line.push_str(
                    " (menus collapsed: closed menus are not read; run an item with invoke_menu \
                     path, which lists a level's items when a segment is not found)",
                ),
                RowNote::Unlabelled { note, whole } => {
                    write!(line, " ({}", escape(note)).unwrap();
                    if *whole {
                        line.push(')');
                    }
                }
            }
        }
        RowText(line)
    }
}

/// Why a window has no rows, where the text says so itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    /// The system does not let this process read the app.
    Barred(String),
    /// The older MSAA had no root object for the window either.
    Msaa(String),
}

/// The rows of one walk, or the ones a query kept.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TreeText {
    text: String,
    visible: Option<HashSet<usize>>,
}

impl TreeText {
    pub fn of(rows: &[(usize, RowText)]) -> Self {
        Self {
            text: render_lines(rows),
            visible: None,
        }
    }

    pub(crate) fn filtered_with_indices(text: String, visible: HashSet<usize>) -> Self {
        Self {
            text,
            visible: Some(visible),
        }
    }

    pub fn unread(why: &Unread) -> Self {
        Self {
            text: match why {
                Unread::Barred(why) => why.clone(),
                Unread::Msaa(why) => {
                    format!("- Window <SAL/VCL — MSAA fallback failed ({why})>\n")
                }
            },
            visible: None,
        }
    }

    /// The only row of a window that is known by its title alone.
    pub fn titled_window(title: &str, query: Option<&str>) -> Self {
        let row = format!("- window {}\n", Quoted(title));
        match query {
            Some(query) => Self {
                text: element_query::filter_tree(&row, query),
                visible: Some(HashSet::new()),
            },
            None => Self {
                text: row,
                visible: None,
            },
        }
    }

    /// What stands for the rows of a walk that never returned.
    pub(crate) fn unanswered(window: u64) -> Self {
        Self {
            text: format!(
                "(window_id {window} did not answer accessibility in time. Read it again for its \
                 controls.)"
            ),
            visible: None,
        }
    }

    /// Say how many rows are left out because they are scrolled out of view.
    pub fn out_of_view(mut self, rows: usize) -> Self {
        if rows > 0 {
            self.below(&format!(
                "{rows} row(s) scrolled out of view are not listed. Pass query to search every \
                 row, full_output:true to list them all, or scroll."
            ));
        }
        self
    }

    fn below(&mut self, note: &str) {
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(note);
    }

    #[cfg(test)]
    pub(crate) fn visible(&self) -> Option<&HashSet<usize>> {
        self.visible.as_ref()
    }

    pub(crate) fn into_parts(self) -> (String, Option<HashSet<usize>>) {
        (self.text, self.visible)
    }
}

impl Deref for RowText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for RowText {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Deref for TreeText {
    type Target = str;
    fn deref(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_cannot_forge_a_row_and_is_found_by_a_query() {
        for (title, shown) in [
            ("a\n- [0] button", r"a\n- [0] button"),
            ("a\r\n- [0] button", r"a\r\n- [0] button"),
            ("a\"\r- [0] button", r#"a\"\r- [0] button"#),
        ] {
            let text = TreeText::titled_window(title, None);
            assert_eq!(&*text, format!("- window \"{shown}\"\n"));
        }
        assert_eq!(&*TreeText::titled_window("", None), "- window \"\"\n");
        let found = |query| !TreeText::titled_window("Fallback window", Some(query)).is_empty();
        assert!(found("fallback") && found("other | FALLBACK") && !found("absent"));
    }

    #[test]
    fn a_row_ends_with_its_notes() {
        let row = |notes: &[RowNote]| {
            let node = Node {
                index: Some(2),
                role: "spin button",
                name: Some(""),
                notes,
                ..Node::default()
            };
            node.text(Platform::Linux).to_string()
        };
        let plain = row(&[]);
        let menu = row(&[RowNote::ClosedMenu { items: 3 }]);
        assert_eq!(
            menu,
            format!("{plain} (closed menu, 3 items; click it to open)")
        );
        let half = |whole| {
            let note = "unlabelled spin button; 3rd";
            row(&[RowNote::Unlabelled { note, whole }])
        };
        assert_eq!(half(true), format!("{}{}", half(false), ")"));
    }

    #[test]
    fn notes_go_below_the_rows() {
        let rows = [(0, RowText("- [0] AXWindow".into()))];
        let text = TreeText::of(&rows).out_of_view(4);
        assert!(text.starts_with("- [0] AXWindow\n\n4 row(s) scrolled out of view"));
        assert_eq!(TreeText::of(&rows).out_of_view(0), TreeText::of(&rows));
    }
}
