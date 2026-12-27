// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Secret values scrubbed from a recording's text files.

use std::sync::Arc;

use serde_json::Value;

/// Secret values given to `start_recording` that must never reach the
/// recording's files. They live only in memory for the recording's lifetime
/// and are replaced with [`REDACTED`] in every text artifact of a turn
/// (`action.json`, `before_state.json`, `after_state.json`, `app_state.json`).
/// Screenshots and video are not altered.
#[derive(Clone, Default)]
pub struct Redactions(Arc<Vec<String>>);

/// Placeholder written in place of a redacted value.
pub const REDACTED: &str = "[redacted]";

impl Redactions {
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        let mut values: Vec<String> = values.into_iter().filter(|v| !v.is_empty()).collect();
        // Longest first, so a value that contains another is replaced whole.
        values.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self(Arc::new(values))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn scrub_str(&self, text: &str) -> Option<String> {
        let mut out: Option<String> = None;
        for value in self.0.iter() {
            let current = out.as_deref().unwrap_or(text);
            if current.contains(value.as_str()) {
                out = Some(current.replace(value.as_str(), REDACTED));
            }
        }
        out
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
