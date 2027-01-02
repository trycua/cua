// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared `query` matching for accessibility snapshots.
//!
//! A query is a case-insensitive substring of a rendered tree row; `a|b`
//! matches rows containing either alternative. [`filter_tree`] keeps matching
//! rows plus their ancestor chain. Platform walkers keep their complete native
//! cache so original handles stay resolvable; [`crate::accessibility::Projection`]
//! only projects the protocol response to the indexed rows the filtered tree
//! renders.

use crate::accessibility::unescape;
use cua_driver_contract::WindowObservation;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Hard cap on `observations` rows in one response.
pub const MAX_OBSERVATIONS: usize = 500;

/// Publish a walk's display-only rows as `observations`.
///
/// A `query` read keeps the rows whose role or one of whose texts contains the
/// query (case-insensitive, `a|b` for either), as its filtered Markdown does.
/// The list stops at [`MAX_OBSERVATIONS`] and then says so with
/// `observations_truncated: true`.
pub fn publish_observations(
    structured: &mut Value,
    rows: Vec<WindowObservation>,
    query: Option<&str>,
) {
    let query = query.map(Query::parse);
    let mut kept: Vec<WindowObservation> = rows
        .into_iter()
        .filter(|row| {
            query.as_ref().is_none_or(|query| {
                query.matches_any([
                    Some(row.role.as_str()),
                    row.label.as_deref(),
                    row.value.as_deref(),
                    row.description.as_deref(),
                    row.help.as_deref(),
                ])
            })
        })
        .take(MAX_OBSERVATIONS + 1)
        .collect();
    if kept.len() > MAX_OBSERVATIONS {
        kept.truncate(MAX_OBSERVATIONS);
        structured["observations_truncated"] = json!(true);
    }
    structured["observations"] = serde_json::to_value(kept).expect("WindowObservation serializes");
}

/// A parsed `query`: lowercase alternatives, any one of which must occur in a
/// row. Blank alternatives (`"a||b"`, a trailing `|`) are dropped; a query with
/// no non-blank alternative is matched literally.
///
/// Walkers use it to count matching rows while they walk (see
/// [`crate::walk_budget::WalkBudget::count_matches`]), so the same predicate
/// bounds the walk and filters its tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query(Vec<String>);

impl Query {
    pub fn parse(query: &str) -> Self {
        let lower = query.to_lowercase();
        let alternatives: Vec<String> = lower
            .split('|')
            .map(str::trim)
            .filter(|alt| !alt.is_empty())
            .map(str::to_owned)
            .collect();
        if alternatives.is_empty() {
            Self(vec![lower])
        } else {
            Self(alternatives)
        }
    }

    /// Whether a rendered row matches: one of its physical lines (a
    /// multi-line label or value spans several) contains an alternative, as
    /// [`filter_tree`] tests each line. [`filter_rows`] keeps a row by this.
    pub fn matches_row(&self, row: &str) -> bool {
        row.lines().any(|line| self.matches(line))
    }

    /// Whether the role or one of the texts of a display-only row matches.
    pub(crate) fn matches_any(&self, texts: [Option<&str>; 5]) -> bool {
        texts.into_iter().flatten().any(|text| self.found_in(text))
    }

    /// Whether `line` of a row contains any alternative, ignoring case. A
    /// query may write app text as it is or as the row escapes it.
    pub fn matches(&self, line: &str) -> bool {
        self.found_in(line) || (line.contains('\\') && self.found_in(&unescape(line)))
    }

    fn found_in(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.0.iter().any(|alt| text.contains(alt.as_str()))
    }
}

/// Lines of `markdown` matching `query`, each preceded by its ancestor chain
/// (by two-space indent), without repeating an ancestor already emitted.
pub fn filter_tree(markdown: &str, query: &str) -> String {
    let query = Query::parse(query);
    let mut ancestors: Vec<&str> = Vec::new();
    let mut last_emitted: Vec<Option<&str>> = Vec::new();
    let mut output: Vec<&str> = Vec::new();

    for line in markdown.lines() {
        let depth = line.chars().take_while(|c| *c == ' ').count() / 2;
        while ancestors.len() <= depth {
            ancestors.push("");
            last_emitted.push(None);
        }
        last_emitted[depth + 1..].fill(None);
        ancestors[depth] = line;

        if query.matches(line) {
            for d in 0..depth {
                if ancestors[d].is_empty() || last_emitted[d] == Some(ancestors[d]) {
                    continue;
                }
                last_emitted[d] = Some(ancestors[d]);
                output.push(ancestors[d]);
            }
            last_emitted[depth] = Some(line);
            output.push(line);
        }
    }

    if output.is_empty() {
        return String::new();
    }
    let mut result = output.join("\n");
    result.push('\n');
    result
}

fn row_index(first_line: &str) -> Option<usize> {
    let rendered = first_line.strip_prefix("- [")?;
    let (index, _) = rendered.split_once(']')?;
    index.parse().ok()
}

pub(crate) struct FilteredRows {
    pub text: String,
    pub visible: HashSet<usize>,
    pub cut: bool,
}

/// A walk's rows, each `(depth, row)` as the walker emitted it, filtered to
/// those matching `query` ([`Query::matches_row`]) plus their ancestors, and
/// rendered with two spaces of indent per depth. Working on the walker's own
/// rows rather than rendered text tells a row from a continuation line, so a
/// row counts once against `max_rows` exactly as the walk charged it. Only
/// the first `max_rows` matching rows are kept; the flag says whether a
/// later one was cut.
///
/// Every kept row shows its first line, which carries its index, so
/// [`crate::accessibility::Projection`] keeps its element; a matching row adds the
/// continuation lines that match, as [`filter_tree`] shows them, and never a
/// blank one. An ancestor is the nearest shallower row, as the indent shows
/// it.
pub fn filter_rows<R: AsRef<str>>(
    rows: &[(usize, R)],
    query: &Query,
    max_rows: usize,
) -> (String, bool) {
    let result = filter_rows_with_indices(rows, query, max_rows);
    (result.text, result.cut)
}

pub(crate) fn filter_rows_with_indices<R: AsRef<str>>(
    rows: &[(usize, R)],
    query: &Query,
    max_rows: usize,
) -> FilteredRows {
    let mut chain: Vec<Option<usize>> = Vec::new();
    let mut emitted = vec![false; rows.len()];
    let mut output = String::new();
    let mut visible = HashSet::new();
    let mut matched = 0usize;
    let mut cut = false;
    for (position, (depth, row)) in rows.iter().enumerate() {
        chain.truncate(*depth);
        chain.resize(*depth, None);
        chain.push(Some(position));
        if !query.matches_row(row.as_ref()) {
            continue;
        }
        if matched >= max_rows {
            cut = true;
            break;
        }
        matched += 1;
        for &at in chain.iter().flatten() {
            if emitted[at] {
                continue;
            }
            emitted[at] = true;
            let (depth, row) = &rows[at];
            for (number, line) in row.as_ref().lines().enumerate() {
                let shown = number == 0 || (at == position && query.matches(line));
                if shown {
                    if number == 0 {
                        output.push_str(&"  ".repeat(*depth));
                        if let Some(idx) = row_index(line) {
                            visible.insert(idx);
                        }
                    }
                    output.push_str(line);
                    output.push('\n');
                }
            }
        }
    }
    FilteredRows {
        text: output,
        visible,
        cut,
    }
}

/// Rows of a rendered tree that match `query` themselves, not counting the
/// ancestor rows [`filter_tree`] adds for context. A row runs from its `- `
/// line through its continuation lines; a blank line ends the tree, so a note
/// appended after it is not counted.
pub fn matching_rows(markdown: &str, query: &str) -> usize {
    let query = Query::parse(query);
    let mut count = 0;
    let mut row_matched = false;
    for line in markdown.lines() {
        if line.trim().is_empty() {
            break;
        }
        if line.trim_start().starts_with("- ") {
            row_matched = false;
        }
        if !row_matched && query.matches(line) {
            row_matched = true;
            count += 1;
        }
    }
    count
}

#[cfg(test)]
fn visible_indices(filtered_markdown: &str) -> HashSet<usize> {
    filtered_markdown
        .lines()
        .filter_map(|line| {
            let rendered = line.trim_start().strip_prefix("- [")?;
            let (index, _) = rendered.split_once(']')?;
            index.parse().ok()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accessibility::{Node, Projection};
    use serde_json::json;

    fn project(
        indices: impl Iterator<Item = usize>,
        query: Option<&str>,
        visible: Option<&HashSet<usize>>,
    ) -> Vec<Value> {
        let nodes = indices.map(|index| Node {
            index: Some(index),
            role: "button",
            ..Default::default()
        });
        Projection::new(nodes, Some(7), query, visible, false).elements
    }

    const TREE: &str = "- [0] AXWindow \"Xcode\"\n  - [1] AXGroup \"Toolbar\"\n    - [2] AXButton \"Build\"\n    - [3] AXButton \"Run\"\n  - [4] AXGroup \"Editor\"\n    - [5] AXButton \"Reload plugin\"\n";

    #[test]
    fn a_query_keeps_matching_rows_and_their_ancestors() {
        assert_eq!(
            filter_tree(TREE, "build"),
            "- [0] AXWindow \"Xcode\"\n  - [1] AXGroup \"Toolbar\"\n    - [2] AXButton \"Build\"\n"
        );
        assert_eq!(matching_rows(&filter_tree(TREE, "build"), "build"), 1);
    }

    #[test]
    fn a_bar_separates_alternatives() {
        let filtered = filter_tree(TREE, "Build | plugin|");
        assert_eq!(
            filtered,
            "- [0] AXWindow \"Xcode\"\n  - [1] AXGroup \"Toolbar\"\n    - [2] AXButton \"Build\"\n  - [4] AXGroup \"Editor\"\n    - [5] AXButton \"Reload plugin\"\n"
        );
        assert_eq!(matching_rows(&filtered, "Build | plugin|"), 2);
    }

    #[test]
    fn a_query_finds_escaped_text_as_the_app_wrote_it() {
        let row = r#"- [1] AXTextField "Say \"hi\"" = "C:\\Users\\me""#;
        for query in [r#"say "hi""#, r"c:\users", r"c:\\users", "\"say"] {
            assert!(Query::parse(query).matches_row(row), "{query}");
        }
        assert!(!Query::parse(r"c:\me").matches_row(row));
    }

    fn rows(rows: &[(usize, &str)]) -> Vec<(usize, String)> {
        rows.iter().map(|(d, r)| (*d, (*r).to_owned())).collect()
    }

    /// Filtering a walk's own rows keeps a multi-line row whole and counts
    /// it once, even when a continuation line looks like a row (#6270).
    #[test]
    fn filtering_rows_counts_each_matching_row_once() {
        let save = Query::parse("save");
        let walked = rows(&[
            (0, "- [0] Window \"Doc\""),
            (1, "- [1] Edit value=\"Save\nSave as\n- Save copy\""),
            (1, "- [2] Button \"Save\""),
            (1, "- [3] Button \"Cancel\""),
        ]);
        let (tree, cut) = filter_rows(&walked, &save, 2);
        assert!(!cut);
        assert_eq!(
            tree,
            "- [0] Window \"Doc\"\n  - [1] Edit value=\"Save\nSave as\n- Save copy\"\n  - [2] Button \"Save\"\n"
        );
        assert_eq!(
            matching_rows(&tree, "save"),
            3,
            "filter_tree's reading of it"
        );
        let (tree, cut) = filter_rows(&walked, &save, 1);
        assert!(cut);
        assert!(!tree.contains("[2]"), "{tree}");

        // A row shows the lines that match, as filter_tree does, so a blank
        // line inside its value never ends the tree early.
        let notes = rows(&[
            (0, "- [0] Edit value=\"Notes\n\nApply\""),
            (0, "- [1] Button \"OK\""),
        ]);
        let (tree, _) = filter_rows(&notes, &Query::parse("apply"), usize::MAX);
        assert_eq!(tree, "- [0] Edit value=\"Notes\nApply\"\n");
        assert_eq!(matching_rows(&tree, "apply"), 1);

        // A row matched only by a continuation line keeps its indexed first
        // line, so its element survives the projection.
        let edit = rows(&[
            (0, "- [0] Window \"W\""),
            (1, "- [1] Edit value=\"Notes\n    Apply\""),
        ]);
        let result = filter_rows_with_indices(&edit, &Query::parse("apply"), usize::MAX);
        assert_eq!(
            result.text,
            "- [0] Window \"W\"\n  - [1] Edit value=\"Notes\n    Apply\"\n"
        );
        let kept = project(0..2, Some("apply"), Some(&result.visible));
        assert_eq!(kept.len(), 2, "{kept:?}");

        // A match never spans lines.
        let split = Query::parse("Alpha\nBeta|Save");
        assert!(!split.matches_row("- AXStaticText = \"Alpha\nBeta\""));
        assert!(split.matches_row("- [1] AXButton \"Save\""));
    }

    /// An ancestor is the nearest shallower row, even across a depth gap
    /// left by a wrapper with no row.
    #[test]
    fn filtering_rows_keeps_the_true_ancestors() {
        let walked = rows(&[
            (0, "- [0] Window \"W\""),
            (1, "- [1] Group \"Left\""),
            (2, "- [2] Button \"Old\""),
            (2, "- Text = \"x\""),
            (3, "- [3] Button \"Apply\""),
        ]);
        let (tree, _) = filter_rows(&walked, &Query::parse("apply"), usize::MAX);
        assert_eq!(
            tree,
            "- [0] Window \"W\"\n  - [1] Group \"Left\"\n    - Text = \"x\"\n      - [3] Button \"Apply\"\n"
        );
    }

    #[test]
    fn a_query_that_matches_nothing_yields_an_empty_tree() {
        assert_eq!(filter_tree(TREE, "Settings|Preferences"), "");
        assert_eq!(matching_rows(TREE, "Settings|Preferences"), 0);
    }

    #[test]
    fn a_query_of_only_bars_is_matched_literally() {
        assert_eq!(filter_tree(TREE, "|"), "");
        let piped = "- [0] AXStaticText \"a | b\"\n";
        assert_eq!(filter_tree(piped, " | "), piped);
    }

    #[test]
    fn projection_preserves_original_indices_for_matches_and_ancestors() {
        let markdown = "- [0] Window\n  - [1] Window\n    - [3] Left\n";
        let vis = visible_indices(markdown);
        let projected = project(0..5, Some("Left"), Some(&vis));
        assert_eq!(projected[2]["element_token"], "s00000007:3");
        let indices: Vec<_> = projected
            .iter()
            .map(|entry| entry["element_index"].as_u64().unwrap())
            .collect();
        assert_eq!(indices, vec![0, 1, 3]);
    }

    fn text(role: &str, value: &str) -> WindowObservation {
        WindowObservation {
            role: role.into(),
            depth: 1,
            automation_id: None,
            label: Some(value.into()),
            value: Some(value.into()),
            description: None,
            help: None,
            frame: None,
            parent_index: Some(0),
            in_web_content: None,
        }
    }

    #[test]
    fn observations_carry_no_action_handle() {
        let mut structured = json!({});
        publish_observations(&mut structured, vec![text("AXStaticText", "6")], None);
        let row = &structured["observations"][0];
        assert_eq!(row["role"], "AXStaticText");
        assert_eq!(row["value"], "6");
        assert_eq!(row["parent_index"], 0);
        assert!(row.get("element_index").is_none());
        assert!(row.get("element_token").is_none());
        assert!(structured.get("observations_truncated").is_none());
    }

    #[test]
    fn a_query_keeps_matching_observations_only() {
        let mut structured = json!({});
        publish_observations(
            &mut structured,
            vec![
                text("AXStaticText", "4+2"),
                text("AXStaticText", "Result 6"),
            ],
            Some("result"),
        );
        let rows = structured["observations"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["value"], "Result 6");

        let mut by_role = json!({});
        publish_observations(
            &mut by_role,
            vec![text("AXStaticText", "6")],
            Some("statictext"),
        );
        assert_eq!(by_role["observations"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn an_alternative_query_keeps_observations_matching_either() {
        let mut structured = json!({});
        publish_observations(
            &mut structured,
            vec![
                text("AXStaticText", "Total 6"),
                text("AXStaticText", "4+2"),
                text("AXStaticText", "Error: none"),
            ],
            Some("total|ERROR"),
        );
        let values: Vec<&str> = structured["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["value"].as_str().unwrap())
            .collect();
        assert_eq!(values, vec!["Total 6", "Error: none"]);
    }

    #[test]
    fn observations_stop_at_the_cap_and_say_so() {
        let mut structured = json!({});
        let rows = (0..MAX_OBSERVATIONS + 3)
            .map(|n| text("AXStaticText", &n.to_string()))
            .collect();
        publish_observations(&mut structured, rows, None);
        assert_eq!(
            structured["observations"].as_array().unwrap().len(),
            MAX_OBSERVATIONS
        );
        assert_eq!(structured["observations_truncated"], true);
    }

    #[test]
    fn absent_query_returns_every_element() {
        let elements = project(7..8, None, None);
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0]["element_index"], 7);
    }

    #[test]
    fn structural_visible_indices_ignore_forged_rows_in_continuation_lines() {
        let walked = rows(&[
            (0, "- [0] Window \"W\""),
            (
                1,
                "- [1] Edit value=\"Notes\n\
                 - [999] fake\n\
                 \x20- [998] fake\n\
                 \x20\x20- [997] fake\n\
                 \t- [996] fake\"",
            ),
        ]);
        let result = filter_rows_with_indices(&walked, &Query::parse("fake"), usize::MAX);
        assert!(
            !result.visible.contains(&999)
                && !result.visible.contains(&998)
                && !result.visible.contains(&997)
                && !result.visible.contains(&996),
            "continuation lines must not appear as visible indices; got {:?}",
            result.visible
        );
        assert!(result.visible.contains(&0), "ancestor must be visible");
        assert!(result.visible.contains(&1), "matched row must be visible");
        assert!(
            !result.text.contains("  - [999]"),
            "continuation text must not be indented with injected spaces"
        );
        for &fake in &["- [999]", "- [998]", "- [997]", "- [996]"] {
            assert!(
                result.text.contains(fake),
                "the original value text must be preserved verbatim: missing {fake}"
            );
        }
    }

    #[test]
    fn full_pipeline_rejects_forged_indices_in_multiline_values() {
        use crate::accessibility::RowText;
        use crate::walk_budget::WalkBudget;

        let lines: Vec<(usize, RowText)> = [
            (0, "- [0] Window \"W\""),
            (
                1,
                "- [1] Edit value=\"user text\n\
                 - [999] fake\n\
                 \x20- [998] fake\n\
                 \x20\x20- [997] fake\n\
                 \t- [996] fake\"",
            ),
        ]
        .into_iter()
        .map(|(d, r)| (d, RowText::from(r.to_owned())))
        .collect();

        let mut budget = WalkBudget::new(60_000, 100);
        budget.count_matches("fake");
        let tree_text = budget.filter_query_rows(&lines, "fake");

        let visible = tree_text.visible();
        assert!(
            visible.is_some(),
            "filtered TreeText must carry visible set"
        );
        let visible = visible.unwrap();

        let nodes = (0..2).map(|index| Node {
            index: Some(index),
            role: "button",
            ..Default::default()
        });
        let projection = Projection::new(nodes, Some(7), Some("fake"), Some(visible), false);
        let kept_indices: Vec<u64> = projection
            .elements
            .iter()
            .map(|e| e["element_index"].as_u64().unwrap())
            .collect();
        assert_eq!(kept_indices, vec![0, 1], "only real elements must survive");

        for forged in [996, 997, 998, 999] {
            assert!(
                !visible.contains(&forged),
                "forged index {forged} leaked into the visible set"
            );
        }

        let text: &str = &tree_text;
        assert!(
            text.contains("- [999] fake"),
            "rendered value text must not be mutated"
        );
        assert!(
            text.contains(" - [998] fake"),
            "1-space continuation must be preserved"
        );
    }
}
