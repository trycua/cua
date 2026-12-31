// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native walk owns handles. This borrowed view never touches the provider,
//! changes the index space, or needs a second walk for a filtered response.

mod line;
mod shown;
mod text;
pub mod walk;

pub use shown::{RowNote, RowText, TreeText, Unread};
pub use text::TextColumns;

use crate::{
    element_query::{self, Query, MAX_OBSERVATIONS},
    element_token, window_state_view,
};
use cua_driver_contract::{
    CheckedState, ElementCustomAction, ElementFrame, Platform, WindowObservation,
};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Frame {
    Pixels(i32, i32, u32, u32),
    Points([f64; 4]),
}

impl Frame {
    /// `[x, y, width, height]`.
    pub fn sides(&self) -> [f64; 4] {
        match *self {
            Self::Pixels(x, y, w, h) => [x.into(), y.into(), w.into(), h.into()],
            Self::Points(rect) => rect,
        }
    }

    fn coordinates(&self) -> Option<ElementFrame> {
        let [x, y, w, h] = self.sides();
        let finite = [x, y, w, h].iter().all(|side| side.is_finite());
        finite.then_some(ElementFrame { x, y, w, h })
    }

    fn json(&self) -> Option<Value> {
        // Keep integral screen coordinates integral on the wire.
        match *self {
            Self::Pixels(x, y, w, h) => Some(json!({"x":x,"y":y,"w":w,"h":h})),
            Self::Points(_) => Some(json!(self.coordinates()?)),
        }
    }
}

/// A row in native DFS order. An unindexed row is display-only. An indexed
/// row without proven snapshot membership is discoverable, but has no token.
#[derive(Default, Clone)]
pub struct Node<'a> {
    pub index: Option<usize>,
    pub discovery_only: bool,
    pub role: &'a str,
    pub depth: usize,
    pub parent: Option<usize>,
    pub in_web_content: bool,
    /// What the OS itself names it. The label may fall back to the value, an
    /// identifier or the help, and the row would print the same text twice.
    pub name: Option<&'a str>,
    pub label: Option<&'a str>,
    pub unlabelled: bool,
    pub automation_id: Option<&'a str>,
    pub value: Option<&'a str>,
    pub description: Option<&'a str>,
    pub help: Option<&'a str>,
    /// The help as the row prints it, also where the label repeats it.
    pub native_help: Option<&'a str>,
    pub title: Option<&'a str>,
    pub placeholder: Option<&'a str>,
    pub subrole: Option<&'a str>,
    pub value_description: Option<&'a str>,
    pub range: Option<(f64, f64)>,
    pub url: Option<&'a str>,
    pub enabled: Option<bool>,
    pub selected: Option<bool>,
    /// `None` when the toolkit could not report keyboard focus at all.
    pub focused: Option<bool>,
    pub is_password: Option<bool>,
    pub checked: Option<CheckedState>,
    pub expanded: Option<bool>,
    pub actions: &'a [String],
    pub custom_actions: &'a [ElementCustomAction],
    pub frame: Option<Frame>,
    pub notes: &'a [RowNote<'a>],
}

impl Node<'_> {
    fn value(&self) -> Option<&str> {
        self.value.filter(|s| !s.is_empty())
    }

    /// Whether [`Self::observation`] has a row for this node.
    fn is_observation(&self) -> bool {
        self.index.is_none() && (self.label.is_some() || self.value().is_some())
    }

    /// Whether the Markdown may show less of this row than the row says.
    fn may_be_cut(&self) -> bool {
        let texts = [self.label, self.value(), self.title, self.description];
        window_state_view::may_cut(self.role, texts)
    }

    fn id(&self) -> Option<&str> {
        self.automation_id.filter(|s| !s.is_empty())
    }

    pub fn observation(&self) -> Option<WindowObservation> {
        self.is_observation().then(|| WindowObservation {
            role: self.role.to_owned(),
            depth: self.depth as u32,
            automation_id: self.id().map(str::to_owned),
            label: self.label.map(str::to_owned),
            value: self.value().map(str::to_owned),
            frame: self.frame.as_ref().and_then(Frame::coordinates),
            parent_index: self.parent.map(|i| i as u64),
            in_web_content: self.in_web_content.then_some(true),
        })
    }

    pub fn element(&self, snapshot: Option<u32>) -> Option<Value> {
        let index = self.index?;
        let mut entry = json!({"element_index": index, "role": self.role, "depth": self.depth});
        if let Some(id) = snapshot.filter(|_| !self.discovery_only) {
            entry["element_token"] = element_token::token_for(id, index).into();
        }
        for (key, value) in [
            ("automation_id", self.id()),
            ("label", self.label),
            ("value", self.value()),
            ("title", self.title),
            ("description", self.description),
            ("help", self.help),
            ("placeholder", self.placeholder),
            ("subrole", self.subrole),
            ("value_description", self.value_description),
            ("url", self.url),
        ] {
            if let Some(value) = value {
                entry[key] = value.into();
            }
        }
        for (key, value) in [
            ("in_web_content", self.in_web_content.then_some(true)),
            ("unlabelled", self.unlabelled.then_some(true)),
            ("enabled", self.enabled),
            ("selected", self.selected),
            ("focused", self.focused),
            ("expanded", self.expanded),
            ("is_password", self.is_password),
        ] {
            if let Some(value) = value {
                entry[key] = value.into();
            }
        }
        if let Some(checked) = self.checked {
            entry["checked"] = json!(checked);
        }
        if let Some((min, max)) = self
            .range
            .filter(|(min, max)| min.is_finite() && max.is_finite() && max > min)
        {
            entry["min"] = min.into();
            entry["max"] = max.into();
        }
        if !self.actions.is_empty() {
            let actions: Vec<_> = self
                .actions
                .iter()
                .filter(|a| !a.trim().is_empty())
                .map(|a| Value::String(a.clone()))
                .collect();
            if !actions.is_empty() {
                entry["actions"] = Value::Array(actions);
            }
        }
        if !self.custom_actions.is_empty() {
            entry["custom_actions"] = json!(self.custom_actions);
        }
        if let Some(parent) = self.parent {
            entry["parent_index"] = parent.into();
        }
        if let Some(frame) = self.frame.as_ref().and_then(Frame::json) {
            entry["frame"] = frame;
        }
        Some(entry)
    }
}

/// Native scope and coordinate conversions run on this projection before it is
/// published. They cannot renumber the original rows or change token ownership.
pub struct Projection<'q> {
    snapshot: Option<u32>,
    query: Option<&'q str>,
    pub total: usize,
    /// Elements counted but not built, in a projection for its text alone.
    unlisted: usize,
    pub elements: Vec<Value>,
    pub observations: Option<Vec<WindowObservation>>,
}

impl<'q> Projection<'q> {
    /// A `text_only` projection is for an answer that drops the structured
    /// rows. It counts every element, and of the rows it would otherwise hold
    /// it builds only those that may name a text the Markdown cuts.
    pub fn new<'a>(
        nodes: impl IntoIterator<Item = Node<'a>>,
        snapshot: Option<u32>,
        query: Option<&'q str>,
        text: &str,
        text_only: bool,
    ) -> Self {
        let visible = query.map(|_| element_query::visible_indices(text));
        let matcher = query.filter(|_| text_only).map(Query::parse);
        let (mut total, mut unlisted, mut observed) = (0, 0, 0);
        let mut elements = Vec::new();
        let mut observations = Vec::new();
        for node in nodes {
            let build = !text_only || node.may_be_cut();
            if let Some(index) = node.index {
                total += 1;
                if visible
                    .as_ref()
                    .is_none_or(|indices| indices.contains(&index))
                {
                    if build {
                        elements.extend(node.element(snapshot));
                    } else {
                        unlisted += 1;
                    }
                }
            } else if !text_only {
                observations.extend(node.observation());
            } else if observed < MAX_OBSERVATIONS && node.is_observation() {
                // The rows that `publish_observations` keeps.
                let texts = [Some(node.role), node.label, node.value()];
                if matcher
                    .as_ref()
                    .is_none_or(|query| query.matches_any(texts))
                {
                    observed += 1;
                    if build {
                        observations.extend(node.observation());
                    }
                }
            }
        }
        Self {
            snapshot,
            query,
            total,
            unlisted,
            elements,
            observations: Some(observations),
        }
    }

    /// Whether the rows are only those a query matched.
    pub(crate) fn is_filtered(&self) -> bool {
        self.query.is_some()
    }

    pub fn publish(self, out: &mut Value, platform: Platform, markdown: String, complete: bool) {
        let returned = self.elements.len() + self.unlisted;
        out["element_count"] = self.total.into();
        out["total_element_count"] = self.total.into();
        out["returned_element_count"] = returned.into();
        out["elements_complete"] = complete.into();
        out["tree_markdown"] = markdown.into();
        if platform == Platform::Macos && self.query.is_some() {
            out["filtered_element_count"] = returned.into();
        }
        out["elements"] = Value::Array(self.elements);
        if let Some(rows) = self.observations {
            element_query::publish_observations(out, rows, self.query);
        }
        if let Some(id) = self.snapshot {
            out["snapshot_id"] = element_token::format_snapshot_id(id).into();
        }
        let (instruction, backend) = match platform {
            Platform::Macos => ("Use", "AX"),
            Platform::Linux => ("Use", "AT-SPI"),
            Platform::Windows => ("Issue #22865: use", "UIA"),
        };
        out["_note"] = format!(
            "Prefer `elements` — `tree_markdown` will continue to work \
             but new fields will only be added to the structured side. \
             {instruction} `max_elements` / `max_depth` to bound the \
             {backend} walk on apps with very large trees."
        )
        .into();
    }
}

/// Resolve a menu target in one pre-order pass. Each entry supplies its
/// parent's row position, its menu label (other roles are transparent), and
/// its enabled state. Return every match so native invocation can refuse
/// ambiguity. A repeated container label contributes only one path segment.
pub fn menu_matches<'a>(
    path: &[String],
    rows: impl IntoIterator<Item = (Option<usize>, Option<&'a str>, Option<bool>)>,
) -> Vec<usize> {
    let mut prefixes: Vec<Option<usize>> = Vec::new();
    let mut matches = Vec::new();
    for (parent, label, enabled) in rows {
        let prefix = parent.map_or(Some(0), |p| prefixes.get(p).copied().flatten());
        let label = label.map(str::trim).filter(|s| !s.is_empty());
        let prefix = prefix.and_then(|len| match label {
            None => Some(len),
            Some(name) if len > 0 && path[len - 1] == name => Some(len),
            Some(name) if path.get(len).is_some_and(|next| next == name) => Some(len + 1),
            _ => None,
        });
        if label.is_some() && prefix == Some(path.len()) && enabled != Some(false) {
            matches.push(prefixes.len());
        }
        prefixes.push(prefix);
    }
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_paths_ignore_wrappers_preserve_ambiguity_and_exclude_other_branches() {
        let rows = [
            (None, Some("File"), None),
            (Some(0), Some(" File "), Some(true)),
            (Some(1), None, None),
            (Some(2), Some("Open"), Some(false)),
            (Some(2), Some("Open"), Some(true)),
            (None, Some("Edit"), None),
            (Some(5), Some("Open"), None),
            (Some(0), Some("Open"), None),
        ];
        assert_eq!(menu_matches(&["File".into(), "Open".into()], rows), [4, 7]);
        assert_eq!(menu_matches(&["Edit".into(), "Open".into()], rows), [6]);
        assert!(menu_matches(&["Open".into()], rows).is_empty());
    }

    #[test]
    fn element_keeps_the_observed_focus_state() {
        for focused in [None, Some(false), Some(true)] {
            let node = Node {
                index: Some(1),
                role: "button",
                focused,
                ..Default::default()
            };
            let entry = node.element(Some(7)).unwrap();
            assert_eq!(entry.get("focused").and_then(Value::as_bool), focused);
        }
    }
}
