// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only DOM attribute query on an exactly bound tab.
//!
//! `get_browser_state` with `dom_query` runs a CSS selector through CDP's
//! `DOM.querySelectorAll` against the tab's main document and reads the
//! requested attributes with `DOM.describeNode`. Both are DOM-agent reads:
//! no page script runs. The request shape and output bounds live here; the
//! CDP calls live in [`super::engine`].

use serde_json::{json, Value};

/// Matches returned when the request names no `max_results`.
pub(crate) const DEFAULT_DOM_QUERY_MAX_RESULTS: usize = 50;
/// Largest `max_results` a request may ask for.
pub(crate) const MAX_DOM_QUERY_RESULTS: usize = 200;
/// Attribute values longer than this many characters are cut and named in
/// the match's `truncated_attributes`.
pub(crate) const MAX_DOM_QUERY_VALUE_CHARS: usize = 1024;

/// A validated `dom_query` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DomQueryRequest {
    pub selector: String,
    /// Requested attribute names, in request order, without duplicates.
    pub attributes: Vec<String>,
    pub max_results: usize,
}

/// Why a query could not run, split like the tab screenshot errors: a bad
/// request is the caller's to fix; a refusal is the binding's state.
pub(crate) enum DomQueryError {
    InvalidArguments(String),
    Refusal(super::refusal::BrowserRefusal),
}

impl From<super::refusal::BrowserRefusal> for DomQueryError {
    fn from(refusal: super::refusal::BrowserRefusal) -> Self {
        Self::Refusal(refusal)
    }
}

/// One matched element.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DomQueryMatch {
    pub node_name: String,
    /// The element's ref in the tab's current snapshot, when that snapshot
    /// is of the live main document and listed this element.
    pub reference: Option<String>,
    /// `(name, value)` per requested attribute, in request order; `None`
    /// when the element does not carry it.
    pub attributes: Vec<(String, Option<String>)>,
    pub truncated_attributes: Vec<String>,
}

pub(crate) struct DomQueryOutcome {
    pub url: String,
    pub total_matches: usize,
    pub matches: Vec<DomQueryMatch>,
    /// The snapshot whose refs the matches carry, when one lines up.
    pub ref_snapshot_id: Option<u64>,
}

/// Parse the `dom_query` argument object.
pub(crate) fn parse_dom_query(value: &Value) -> Result<DomQueryRequest, String> {
    let fields = value.as_object().ok_or_else(|| {
        format!("dom_query must be an object with selector and attributes, got {value}")
    })?;
    if let Some(unknown) = fields
        .keys()
        .find(|key| !matches!(key.as_str(), "selector" | "attributes" | "max_results"))
    {
        return Err(format!(
            "dom_query accepts only selector, attributes, and max_results, got {unknown:?}"
        ));
    }
    let selector = fields
        .get("selector")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|selector| !selector.is_empty())
        .ok_or_else(|| "dom_query.selector must be a non-empty CSS selector string".to_owned())?
        .to_owned();
    let names = fields
        .get("attributes")
        .and_then(Value::as_array)
        .filter(|names| !names.is_empty())
        .ok_or_else(|| {
            "dom_query.attributes must be a non-empty array of attribute names".to_owned()
        })?;
    let mut attributes: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let name = name
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace))
            .ok_or_else(|| {
                format!("dom_query.attributes entries must be attribute names, got {name}")
            })?;
        if !attributes
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(name))
        {
            attributes.push(name.to_owned());
        }
    }
    let max_results = match fields.get("max_results") {
        None | Some(Value::Null) => DEFAULT_DOM_QUERY_MAX_RESULTS,
        Some(value) => value
            .as_u64()
            .and_then(|max| usize::try_from(max).ok())
            .filter(|max| (1..=MAX_DOM_QUERY_RESULTS).contains(max))
            .ok_or_else(|| {
                format!(
                    "dom_query.max_results must be an integer from 1 to \
                     {MAX_DOM_QUERY_RESULTS}, got {value}"
                )
            })?,
    };
    Ok(DomQueryRequest {
        selector,
        attributes,
        max_results,
    })
}

/// Pick the requested attributes out of CDP's flat `[name, value, ...]`
/// attribute list. Names match ASCII case-insensitively, as HTML
/// `getAttribute` does; long values are cut at a character boundary.
pub(crate) fn select_attributes(
    flat: &[Value],
    requested: &[String],
) -> (Vec<(String, Option<String>)>, Vec<String>) {
    let mut truncated = Vec::new();
    let selected = requested
        .iter()
        .map(|wanted| {
            let value = flat
                .chunks_exact(2)
                .find(|pair| {
                    pair[0]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(wanted))
                })
                .and_then(|pair| pair[1].as_str())
                .map(
                    |value| match value.char_indices().nth(MAX_DOM_QUERY_VALUE_CHARS) {
                        Some((cut, _)) => {
                            truncated.push(wanted.clone());
                            value[..cut].to_owned()
                        }
                        None => value.to_owned(),
                    },
                );
            (wanted.clone(), value)
        })
        .collect();
    (selected, truncated)
}

pub(crate) fn dom_query_match_value(matched: &DomQueryMatch) -> Value {
    let attributes = matched
        .attributes
        .iter()
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect::<serde_json::Map<_, _>>();
    json!({
        "node": matched.node_name,
        "ref": matched.reference,
        "attributes": attributes,
        "truncated_attributes": matched.truncated_attributes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_applies_defaults_and_deduplicates_names() {
        let request = parse_dom_query(&json!({
            "selector": " link[rel=stylesheet] ",
            "attributes": ["href", "HREF", "data-plugin"]
        }))
        .unwrap();
        assert_eq!(
            request,
            DomQueryRequest {
                selector: "link[rel=stylesheet]".into(),
                attributes: vec!["href".into(), "data-plugin".into()],
                max_results: DEFAULT_DOM_QUERY_MAX_RESULTS,
            }
        );
    }

    #[test]
    fn parse_refuses_each_malformed_field() {
        for (value, fragment) in [
            (json!("a"), "must be an object"),
            (json!({"attributes": ["id"]}), "dom_query.selector"),
            (
                json!({"selector": " ", "attributes": ["id"]}),
                "dom_query.selector",
            ),
            (json!({"selector": "a"}), "dom_query.attributes"),
            (
                json!({"selector": "a", "attributes": []}),
                "dom_query.attributes",
            ),
            (
                json!({"selector": "a", "attributes": [""]}),
                "entries must be",
            ),
            (
                json!({"selector": "a", "attributes": ["a b"]}),
                "entries must be",
            ),
            (
                json!({"selector": "a", "attributes": [3]}),
                "entries must be",
            ),
            (
                json!({"selector": "a", "attributes": ["id"], "max_results": 0}),
                "max_results",
            ),
            (
                json!({"selector": "a", "attributes": ["id"], "max_results": 201}),
                "max_results",
            ),
            (
                json!({"selector": "a", "attributes": ["id"], "script": "x"}),
                "accepts only",
            ),
        ] {
            let error = parse_dom_query(&value).unwrap_err();
            assert!(error.contains(fragment), "{value}: {error}");
        }
    }

    #[test]
    fn select_attributes_reports_missing_and_cuts_long_values() {
        let long = "é".repeat(MAX_DOM_QUERY_VALUE_CHARS + 5);
        let flat = vec![json!("class"), json!("a b"), json!("data-x"), json!(long)];
        let (selected, truncated) =
            select_attributes(&flat, &["CLASS".into(), "data-x".into(), "href".into()]);
        assert_eq!(selected[0], ("CLASS".into(), Some("a b".into())));
        assert_eq!(
            selected[1].1.as_deref().map(|value| value.chars().count()),
            Some(MAX_DOM_QUERY_VALUE_CHARS)
        );
        assert_eq!(selected[2], ("href".into(), None));
        assert_eq!(truncated, vec!["data-x".to_owned()]);
    }
}
