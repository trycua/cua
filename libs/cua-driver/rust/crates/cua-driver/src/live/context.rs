// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Text alongside the action frame. Keep native row numbers and state.
//! Deep indentation and repeated lists of toolkit actions otherwise crowd
//! actual labels, values and document text out of a turn.

const LIMIT: usize = 8_000;

pub(super) fn compact(tree: &str) -> (String, bool) {
    let mut remaining = LIMIT;
    let mut out = String::with_capacity(tree.len().min(LIMIT));
    for line in tree.lines() {
        let left = line.trim_start_matches(' ');
        let row = if left.starts_with("- ") {
            let indent = ((line.len() - left.len()) / 2).min(6);
            let mut row = String::from(&"      "[..indent]);
            // Drop only the trailing action catalogue, never a substring
            // inside a quoted value or a block with other state flags.
            let (body, point) = left
                .rsplit_once(" @(")
                .filter(|(_, pos)| {
                    pos.bytes()
                        .all(|b| b.is_ascii_digit() || b",)- x".contains(&b))
                })
                .map_or((left, ""), |(body, _)| (body, &left[body.len()..]));
            let body = body
                .strip_suffix("]]")
                .and_then(|s| s.rsplit_once(" [actions=["))
                .filter(|(_, names)| !names.contains(['"', '[', ']']))
                .map_or(body, |(prefix, _)| prefix);
            row.push_str(body);
            row.push_str(point);
            row
        } else {
            line.to_owned()
        };
        if !out.is_empty() {
            if remaining == 0 {
                return (out, true);
            }
            remaining -= 1;
            out.push('\n');
        }
        let len = row.chars().count();
        if len > remaining {
            out.extend(row.chars().take(remaining.saturating_sub(1)));
            if remaining > 0 {
                out.push('…');
            }
            return (out, true);
        }
        remaining -= len;
        out.push_str(&row);
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_state_and_coordinates_survive_compaction_without_renumbering() {
        let tree = concat!(
            "  - [3] button \"Save [actions=[press]]\" [actions=[press,showContextMenu]] @(12,22) 32x14\n",
            "    - static = \"copy [actions=[press]]\"\n",
            "  - [84] AXButton \"Close\" [enabled=false actions=[press]]\n",
            "  - [87] entry \"Key\" = \"文\" [actions=[]]"
        );
        let (text, truncated) = compact(tree);
        assert!(!truncated);
        assert_eq!(
            text,
            concat!(
                " - [3] button \"Save [actions=[press]]\" @(12,22) 32x14\n",
                "  - static = \"copy [actions=[press]]\"\n",
                " - [84] AXButton \"Close\" [enabled=false actions=[press]]\n",
                " - [87] entry \"Key\" = \"文\""
            )
        );
        let (long, cut) = compact(&format!("{tree}{}", "文".repeat(LIMIT)));
        assert!(cut && long.ends_with('…'));
        assert_eq!(long.chars().count(), LIMIT);
    }
}
