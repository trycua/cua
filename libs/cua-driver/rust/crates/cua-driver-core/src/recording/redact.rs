// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Secret values scrubbed from a recording's text files.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::{accessibility::escape, typed_text::normalize_newlines};

/// Secret values given to `start_recording` that must never reach the
/// recording's files. They live only in memory for the recording's lifetime
/// and are replaced with [`REDACTED`] in every text artifact of a turn
/// (`action.json`, `before_state.json`, `after_state.json`, `app_state.json`).
/// Screenshots and video are not altered.
#[derive(Clone, Default)]
pub struct Redactions(Arc<Vec<String>>);

/// Placeholder written in place of a redacted value.
pub const REDACTED: &str = "[redacted]";

/// The inside of a quoted string. Messages and tree rows quote the values they
/// name, so one with a quote, a backslash or a line break can also appear
/// escaped.
fn quoted(literal: &str) -> String {
    literal[1..literal.len() - 1].to_owned()
}

/// The spellings of `value` a recording can hold. An app stores a line break its
/// own way, whichever way it was sent: a Windows edit control keeps CRLF. A break
/// at either end is an Enter key, which a field need not keep at all.
fn spellings(value: String) -> Vec<String> {
    let lines = normalize_newlines(&value);
    let lines = lines.trim_matches('\n');
    let mut spellings = ["\n", "\r\n", "\r"]
        .map(|line_break| lines.replace('\n', line_break))
        .to_vec();
    spellings.push(value);
    spellings
}

impl Redactions {
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut values: Vec<String> = values
            .into_iter()
            .flat_map(spellings)
            .filter(|v| !v.is_empty())
            .flat_map(|v| {
                let row = escape(&v).into_owned();
                [
                    quoted(&format!("{v:?}")),
                    quoted(&json!(v).to_string()),
                    row,
                    v,
                ]
            })
            .collect();
        // Longest first, so a value that contains another is replaced whole.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self(Arc::new(values))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Matches are found in the original text, and ones that share characters
    /// are replaced together, so no part of an overlapped value is left behind.
    fn scrub_str(&self, text: &str) -> Option<String> {
        let mut matches: Vec<(usize, usize)> = Vec::new();
        for value in self.0.iter() {
            // Step one character past each match start, not past its end: a
            // value can overlap another occurrence of itself.
            let step = value.chars().next().map_or(1, char::len_utf8);
            let mut from = 0;
            while let Some(at) = text[from..].find(value.as_str()) {
                let start = from + at;
                matches.push((start, start + value.len()));
                from = start + step;
            }
        }
        if matches.is_empty() {
            return None;
        }
        matches.sort_unstable();

        let mut out = String::with_capacity(text.len());
        // End of the last replaced range. Values are never empty, so the first
        // match always starts a new range.
        let mut end = 0;
        for (start, stop) in matches {
            if start >= end {
                out.push_str(&text[end..start]);
                out.push_str(REDACTED);
            }
            end = end.max(stop);
        }
        out.push_str(&text[end..]);
        Some(out)
    }

    /// Replace every occurrence in the string values and object keys of
    /// `value`. Returns whether anything was replaced.
    pub fn scrub_json(&self, value: &mut Value) -> bool {
        if self.is_empty() {
            return false;
        }
        match value {
            Value::String(text) => match self.scrub_str(text) {
                Some(scrubbed) => {
                    *text = scrubbed;
                    true
                }
                None => false,
            },
            Value::Array(items) => items
                .iter_mut()
                .fold(false, |hit, item| self.scrub_json(item) | hit),
            Value::Object(map) => {
                let mut hit = false;
                let keys: Vec<String> = map.keys().cloned().collect();
                for key in keys {
                    let mut child = map.remove(&key).unwrap_or(Value::Null);
                    hit |= self.scrub_json(&mut child);
                    let key = match self.scrub_str(&key) {
                        Some(scrubbed) => {
                            hit = true;
                            scrubbed
                        }
                        None => key,
                    };
                    map.insert(key, child);
                }
                hit
            }
            _ => false,
        }
    }

    /// Like [`Self::scrub_json`], but numbers too: `set_value` takes a PIN as
    /// either. Numbers the recorder adds itself, such as timings, must stay.
    pub(super) fn scrub_arguments(&self, arguments: &mut Value) -> bool {
        self.spell_out_numbers(arguments);
        self.scrub_json(arguments)
    }

    /// Turn each number that holds a secret into the string it reads as.
    fn spell_out_numbers(&self, value: &mut Value) {
        match value {
            Value::Number(number) => {
                let text = number.to_string();
                if self.0.iter().any(|secret| text.contains(secret.as_str())) {
                    *value = Value::String(text);
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|v| self.spell_out_numbers(v)),
            Value::Object(map) => map.values_mut().for_each(|v| self.spell_out_numbers(v)),
            _ => {}
        }
    }

    /// Scrub a captured state file. JSON is scrubbed structurally so escaped
    /// characters in a value cannot hide it; anything else is scrubbed as text.
    pub(super) fn scrub_bytes(&self, bytes: &mut Vec<u8>) -> bool {
        if self.is_empty() {
            return false;
        }
        if let Ok(mut json) = serde_json::from_slice::<Value>(bytes) {
            if self.scrub_json(&mut json) {
                if let Ok(out) = serde_json::to_vec_pretty(&json) {
                    *bytes = out;
                    return true;
                }
            }
            return false;
        }
        let text = String::from_utf8_lossy(bytes);
        match self.scrub_str(&text) {
            Some(scrubbed) => {
                *bytes = scrubbed.into_bytes();
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_is_a_substring_of_the_marker_does_not_corrupt_other_markers() {
        let redactions = Redactions::new(["my_api_key".into(), "ed".into()]);
        let scrubbed = redactions
            .scrub_str("token: my_api_key, editor: ed")
            .unwrap();
        assert_eq!(
            scrubbed, "token: [redacted], [redacted]itor: [redacted]",
            "the [redacted] marker from replacing my_api_key must survive intact \
             when a later value (\"ed\") is a substring of the marker text"
        );
    }

    #[test]
    fn multiple_marker_substrings_leave_every_marker_intact() {
        for value in ["ed", "act", "red", "redacted", "redact", "[", "]"] {
            let redactions = Redactions::new(["SECRET".into(), value.into()]);
            let scrubbed = redactions
                .scrub_str(&format!("a]SECRET]b {value} c"))
                .unwrap();
            let count = scrubbed.matches(REDACTED).count();
            assert!(
                count >= 2,
                "value {value:?}: expected at least 2 clean markers, got {count} in {scrubbed:?}"
            );
        }
    }

    #[test]
    fn values_without_marker_overlap_still_work() {
        let redactions = Redactions::new(["password123".into(), "token".into()]);
        let scrubbed = redactions.scrub_str("my password123 and token").unwrap();
        assert_eq!(scrubbed, "my [redacted] and [redacted]");
    }

    #[test]
    fn json_scrub_with_marker_substring_values() {
        let redactions = Redactions::new(["secret_key".into(), "act".into()]);
        let mut json = serde_json::json!({
            "key": "secret_key",
            "note": "the act was recorded"
        });
        assert!(redactions.scrub_json(&mut json));
        assert_eq!(json["key"], "[redacted]");
        assert_eq!(json["note"], "the [redacted] was recorded");
    }

    #[test]
    fn empty_and_absent_values_are_harmless() {
        let redactions = Redactions::new(["".into(), "secret".into()]);
        assert_eq!(redactions.scrub_str("my secret").unwrap(), "my [redacted]");
        let empty = Redactions::new(Vec::<String>::new());
        assert!(empty.scrub_str("anything").is_none());
    }

    #[test]
    fn longest_value_wins_over_its_substrings() {
        let redactions = Redactions::new(["pass".into(), "password".into()]);
        let scrubbed = redactions.scrub_str("my password!").unwrap();
        assert_eq!(scrubbed, "my [redacted]!");
    }

    #[test]
    fn mixed_secret_r_ed_does_not_corrupt_markers() {
        let redactions = Redactions::new(["SECRET".into(), "R".into(), "ed".into()]);
        let scrubbed = redactions.scrub_str("SECRET and Red editor").unwrap();
        assert!(
            !scrubbed.contains('\x00'),
            "no control characters in output: {scrubbed:?}"
        );
        assert!(
            !scrubbed.contains("SCRUB"),
            "no sentinel remnants in output: {scrubbed:?}"
        );
        assert!(
            scrubbed.contains(REDACTED),
            "must contain [redacted] markers: {scrubbed:?}"
        );
    }

    #[test]
    fn control_chars_and_redacted_literal_in_input_are_preserved() {
        let redactions = Redactions::new(["SECRET".into()]);
        let input = "keep \x00\x01 and [redacted] and SECRET gone";
        let scrubbed = redactions.scrub_str(input).unwrap();
        assert_eq!(scrubbed, "keep \x00\x01 and [redacted] and [redacted] gone");
    }

    #[test]
    fn overlapping_and_adjacent_secrets() {
        let redactions = Redactions::new(["password".into(), "pass".into()]);
        let scrubbed = redactions.scrub_str("password pass bypass").unwrap();
        assert_eq!(scrubbed, "[redacted] [redacted] by[redacted]");

        let redactions2 = Redactions::new(["ed".into(), "editor".into()]);
        let scrubbed2 = redactions2.scrub_str("editor ed edition").unwrap();
        assert_eq!(scrubbed2, "[redacted] [redacted] [redacted]ition");
    }

    #[test]
    fn partially_overlapping_values_leave_no_remainder() {
        for (values, text, expected) in [
            (vec!["abcdef", "defghi"], "<abcdefghi>", "<[redacted]>"),
            // The longer value starts second, or a chain links several.
            (vec!["ab", "bSECRET"], "<abSECRET>", "<[redacted]>"),
            (vec!["abc", "cde", "efg"], "<abcdefg>", "<[redacted]>"),
            // One value overlapping another occurrence of itself.
            (vec!["abab"], "<ababab>", "<[redacted]>"),
            (vec!["éaé"], "<éaéaé>", "<[redacted]>"),
            // Values that only touch keep a marker each.
            (vec!["abc", "def"], "<abcdef>", "<[redacted][redacted]>"),
        ] {
            let redactions = Redactions::new(values.iter().map(|v| v.to_string()));
            assert_eq!(
                redactions.scrub_str(text).as_deref(),
                Some(expected),
                "{values:?} in {text:?}"
            );
        }
    }

    #[test]
    fn overlapping_values_are_scrubbed_from_json_and_plain_text() {
        let redactions = Redactions::new(["abcdef".into(), "defghi".into()]);
        let mut json = serde_json::json!({"abcdefghi": ["x abcdefghi y"]});
        assert!(redactions.scrub_json(&mut json));
        assert_eq!(json, serde_json::json!({"[redacted]": ["x [redacted] y"]}));

        let mut text = b"typed abcdefghi".to_vec();
        assert!(redactions.scrub_bytes(&mut text));
        assert_eq!(text, b"typed [redacted]");
    }

    #[test]
    fn a_multi_line_value_is_scrubbed_however_its_lines_end() {
        let breaks = ["\n", "\r\n", "\r"];
        for sent in breaks {
            let secret = ["-----BEGIN KEY-----", "c2VjcmV0", "-----END KEY-----"].join(sent);
            let redactions = Redactions::new([secret.clone()]);
            for stored in breaks {
                let shown = normalize_newlines(&secret).replace('\n', stored);
                let state = json!({
                    "value": shown,
                    "tree_markdown": format!("- [1] Edit \"Key\" [value=\"{shown}\"]\n"),
                    "evidence": format!("the edit control reads {shown:?}"),
                });
                let mut bytes = serde_json::to_vec(&state).unwrap();
                assert!(
                    redactions.scrub_bytes(&mut bytes),
                    "sent with {sent:?}, stored with {stored:?}"
                );
                assert_eq!(
                    serde_json::from_slice::<Value>(&bytes).unwrap(),
                    json!({
                        "value": REDACTED,
                        "tree_markdown": "- [1] Edit \"Key\" [value=\"[redacted]\"]\n",
                        "evidence": "the edit control reads \"[redacted]\"",
                    }),
                    "sent with {sent:?}, stored with {stored:?}"
                );
            }
        }
    }

    #[test]
    fn a_value_is_scrubbed_from_a_tree_row_that_escapes_it() {
        let secret = "a\"b\\c\u{85}d\u{2028}e\u{b}f";
        let redactions = Redactions::new([secret.to_owned()]);
        let row = format!("- [1] Edit [value=\"{}\"]", escape(secret));
        assert_eq!(
            redactions.scrub_str(&row).as_deref(),
            Some("- [1] Edit [value=\"[redacted]\"]")
        );
    }

    #[test]
    fn a_value_ending_in_enter_is_scrubbed_from_a_field_that_drops_it() {
        for secret in ["hunter2\n", "hunter2\r\n", "\nhunter2\n"] {
            let redactions = Redactions::new([secret.to_owned()]);
            assert_eq!(
                redactions.scrub_str("value=\"hunter2\"").as_deref(),
                Some("value=\"[redacted]\""),
                "{secret:?}"
            );
            assert_eq!(redactions.scrub_str(secret).as_deref(), Some(REDACTED));
        }
        // Only line breaks: there is no text to look for without them.
        let redactions = Redactions::new(["\n".to_owned()]);
        assert!(redactions.scrub_str("plain text").is_none());
    }

    #[test]
    fn no_match_allocates_nothing() {
        let redactions = Redactions::new(["SECRET".into()]);
        assert!(redactions.scrub_str("nothing here").is_none());
    }
}
