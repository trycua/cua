// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed classification of consequential `browser_click` targets.
//!
//! The permission plan lists "submit form" as an R3 consequential external
//! action and requires that classification not rest on a model guessing what
//! a generic click means. This module classifies only from the page ref the
//! driver itself minted: the control's role and accessible name (semantic
//! refs) or its element name and attributes (DOM refs). Caller arguments
//! never establish or remove the classification.
//!
//! The classifier is deliberately conservative:
//!
//! - Only button controls are considered. Links, inputs that are not submit
//!   inputs, and custom widgets without a button role stay ordinary bound
//!   input.
//! - The accessible name's first whole token must be in [`SUBMIT_LEXICON`].
//!   "Send feedback" is a submit; "Resend" and "Don't send" are not.
//! - A DOM `<input type=submit>` or `<button type=submit>` is a submit even
//!   without a usable name, because its type proves it.
//! - Payment wording (`buy`, `pay`, `checkout`, ...) is reported as
//!   [`ConsequentialClick::CriticalPayment`], which is *not* treated as R3:
//!   payments belong to a stronger confirmation path, and a fake R3 payment
//!   confirmation would be worse than none.
//! - Coordinate clicks (no ref) and nameless controls
//!   ([`ConsequentialClick::Unprovable`]) cannot be proven and remain
//!   ordinary bound input, as they were before.

use serde_json::{json, Value};

use super::store::RefEntry;

/// First-token accessible names that identify a submit control. Lowercase
/// ASCII, compared against whole tokens only.
pub(crate) const SUBMIT_LEXICON: &[&str] = &["send", "submit", "post", "publish", "reply"];

/// Tokens that mark a payment control anywhere in its name. Payment clicks
/// are not typed as R3 submits; see the module documentation.
pub(crate) const PAYMENT_LEXICON: &[&str] =
    &["buy", "pay", "payment", "purchase", "checkout", "order"];

/// Roles (semantic refs) and element names (DOM refs) of button controls.
const BUTTON_ROLES: &[&str] = &["button"];

/// How a click target was proven to be a submit control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubmitProof {
    /// A button whose accessible name starts with a lexicon token.
    AccessibleName { token: &'static str },
    /// A DOM element whose `type` attribute is `submit`.
    InputTypeSubmit,
}

impl SubmitProof {
    /// The proof as it appears in the consent resource. It names the matched
    /// token, never the control's full accessible name.
    pub(crate) fn as_json(&self) -> Value {
        match self {
            Self::AccessibleName { token } => json!({
                "kind": "accessible_name",
                "token": token,
            }),
            Self::InputTypeSubmit => json!({ "kind": "input_type_submit" }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConsequentialClick {
    /// A proven submit control: an R3 consequential action.
    Submit(SubmitProof),
    /// Payment wording. Not typed as R3; see the module documentation.
    CriticalPayment,
    /// Not a submit control.
    NotConsequential,
    /// A button that exposes no accessible name or submit type, so what it
    /// does cannot be proven. Coordinate clicks have no ref and never reach
    /// this classifier; both stay ordinary bound input.
    Unprovable,
}

impl ConsequentialClick {
    /// The submit proof, when this click is a typed R3 submit.
    pub(crate) fn submit_proof(self) -> Option<SubmitProof> {
        match self {
            Self::Submit(proof) => Some(proof),
            _ => None,
        }
    }
}

/// Classify the control a driver-minted ref names.
pub(crate) fn classify_ref(entry: &RefEntry) -> ConsequentialClick {
    if entry.semantic {
        classify_semantic(&entry.node_name, entry.label.as_deref())
    } else {
        classify_dom(&entry.node_name, &entry.dom_attributes)
    }
}

/// Classify the live node `DOM.describeNode` (with its subtree) returns,
/// using the same evidence the ref was classified from: attributes for a
/// DOM ref, and role plus accessible name for a semantic ref. The live
/// accessible name is approximated from `aria-label`, an input's value, or
/// the node's text, and is not computed when `aria-labelledby` names
/// another element.
pub(crate) fn classify_live_node(node: &Value, semantic: bool) -> ConsequentialClick {
    let element = node
        .get("nodeName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let attributes: Vec<(String, String)> = node
        .get("attributes")
        .and_then(Value::as_array)
        .map(|flat| {
            flat.chunks_exact(2)
                .filter_map(|pair| {
                    Some((
                        pair[0].as_str()?.to_ascii_lowercase(),
                        pair[1].as_str()?.to_owned(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    if !semantic {
        return classify_dom(&element, &attributes);
    }
    let attr = |key: &str| attribute(&attributes, key);
    let input_type = attr("type").map(|value| value.trim().to_ascii_lowercase());
    let role = match attr("role") {
        Some(role) => role.trim().to_ascii_lowercase(),
        None if element == "button" => "button".to_owned(),
        None if element == "input"
            && matches!(input_type.as_deref(), Some("submit" | "button" | "reset")) =>
        {
            "button".to_owned()
        }
        None => element.clone(),
    };
    let text;
    let name = match attr("aria-label") {
        Some(label) => Some(label),
        None if attr("aria-labelledby").is_some() => return ConsequentialClick::Unprovable,
        None if element == "input" => attr("value"),
        None => {
            let mut parts = Vec::new();
            collect_text(node, &mut parts);
            text = parts.join(" ");
            Some(text.as_str())
        }
    };
    classify_semantic(&role, name)
}

fn collect_text(node: &Value, out: &mut Vec<String>) {
    if node.get("nodeType").and_then(Value::as_i64) == Some(3) {
        if let Some(value) = node.get("nodeValue").and_then(Value::as_str) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    for child in node
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_text(child, out);
    }
}

fn classify_semantic(role: &str, name: Option<&str>) -> ConsequentialClick {
    if !BUTTON_ROLES.contains(&role.to_ascii_lowercase().as_str()) {
        return ConsequentialClick::NotConsequential;
    }
    classify_name(name, false)
}

fn classify_dom(element: &str, attributes: &[(String, String)]) -> ConsequentialClick {
    let element = element.to_ascii_lowercase();
    let attr = |key: &str| attribute(attributes, key);
    let input_type = attr("type").map(|value| value.trim().to_ascii_lowercase());
    let typed_submit = input_type.as_deref() == Some("submit");
    let is_button = match element.as_str() {
        "button" => true,
        "input" => matches!(input_type.as_deref(), Some("submit" | "button")),
        _ => attr("role").is_some_and(|role| role.trim().eq_ignore_ascii_case("button")),
    };
    if !is_button {
        return ConsequentialClick::NotConsequential;
    }
    let name = attr("aria-label").or_else(|| {
        // An input button's visible text is its value.
        if element == "input" {
            attr("value")
        } else {
            None
        }
    });
    classify_name(
        name,
        typed_submit && matches!(element.as_str(), "input" | "button"),
    )
}

fn attribute<'a>(attributes: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value.as_str())
}

fn classify_name(name: Option<&str>, typed_submit: bool) -> ConsequentialClick {
    let words = name.map(tokens).unwrap_or_default();
    if words
        .iter()
        .any(|token| PAYMENT_LEXICON.contains(&token.as_str()))
    {
        return ConsequentialClick::CriticalPayment;
    }
    if let Some(token) = words.first().and_then(|first| {
        SUBMIT_LEXICON
            .iter()
            .copied()
            .find(|candidate| *candidate == first.as_str())
    }) {
        return ConsequentialClick::Submit(SubmitProof::AccessibleName { token });
    }
    if typed_submit {
        return ConsequentialClick::Submit(SubmitProof::InputTypeSubmit);
    }
    if words.is_empty() {
        ConsequentialClick::Unprovable
    } else {
        ConsequentialClick::NotConsequential
    }
}

/// Lowercase ASCII alphanumeric whole tokens; everything else separates.
fn tokens(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::store::{BrowserActionKind, FrameRef};

    fn semantic(role: &str, name: Option<&str>) -> RefEntry {
        RefEntry {
            backend_node_id: 1,
            node_name: role.into(),
            label: name.map(str::to_owned),
            dom_attributes: Vec::new(),
            actions: vec![BrowserActionKind::Click],
            visibility: None,
            semantic: true,
            frame: FrameRef::main_unproven(),
        }
    }

    fn dom(element: &str, attributes: &[(&str, &str)]) -> RefEntry {
        let dom_attributes: Vec<(String, String)> = attributes
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        // The flattened display label is deliberately ambiguous here: the
        // classifier must never read it.
        RefEntry {
            backend_node_id: 1,
            node_name: element.into(),
            label: Some("type=submit aria-label=Send".to_owned()),
            dom_attributes,
            actions: Vec::new(),
            visibility: None,
            semantic: false,
            frame: FrameRef::main_unproven(),
        }
    }

    fn submit_token(token: &'static str) -> ConsequentialClick {
        ConsequentialClick::Submit(SubmitProof::AccessibleName { token })
    }

    #[test]
    fn a_send_button_is_a_submit_by_its_first_whole_token() {
        assert_eq!(
            classify_ref(&semantic("button", Some("Send"))),
            submit_token("send")
        );
        assert_eq!(
            classify_ref(&semantic("button", Some("Send feedback"))),
            submit_token("send")
        );
        // Gmail's Send button carries its shortcut in the name.
        assert_eq!(
            classify_ref(&semantic(
                "button",
                Some("Send \u{202a}(Ctrl-Enter)\u{202c}")
            )),
            submit_token("send")
        );
        assert_eq!(
            classify_ref(&semantic("button", Some("Submit"))),
            submit_token("submit")
        );
        assert_eq!(
            classify_ref(&semantic("button", Some("Reply all"))),
            submit_token("reply")
        );
    }

    #[test]
    fn substrings_and_later_tokens_are_not_submits() {
        for name in [
            "Resend",
            "Don't send",
            "Sender settings",
            "Cancel",
            "Save draft",
        ] {
            assert_eq!(
                classify_ref(&semantic("button", Some(name))),
                ConsequentialClick::NotConsequential,
                "{name}"
            );
        }
    }

    #[test]
    fn only_button_controls_are_classified() {
        for role in ["link", "menuitem", "textbox", "checkbox"] {
            assert_eq!(
                classify_ref(&semantic(role, Some("Send"))),
                ConsequentialClick::NotConsequential,
                "{role}"
            );
        }
        assert_eq!(
            classify_ref(&dom("a", &[("href", "/send")])),
            ConsequentialClick::NotConsequential
        );
        assert_eq!(
            classify_ref(&dom("input", &[("aria-label", "Send"), ("type", "text")])),
            ConsequentialClick::NotConsequential
        );
    }

    #[test]
    fn payment_wording_is_not_typed_as_an_r3_submit() {
        for name in [
            "Buy now",
            "Pay",
            "Submit order",
            "Proceed to checkout",
            "Send payment",
        ] {
            let class = classify_ref(&semantic("button", Some(name)));
            assert_eq!(class, ConsequentialClick::CriticalPayment, "{name}");
            assert_eq!(class.submit_proof(), None, "{name}");
        }
    }

    #[test]
    fn nameless_controls_are_unprovable_and_stay_ordinary_input() {
        let class = classify_ref(&semantic("button", None));
        assert_eq!(class, ConsequentialClick::Unprovable);
        assert_eq!(class.submit_proof(), None);
        assert_eq!(
            classify_ref(&dom("button", &[("id", "main-btn")])),
            ConsequentialClick::Unprovable
        );
    }

    #[test]
    fn dom_refs_prove_submit_by_name_or_by_submit_type() {
        assert_eq!(
            classify_ref(&dom(
                "button",
                &[("aria-label", "Send now"), ("id", "compose-send")]
            )),
            submit_token("send")
        );
        assert_eq!(
            classify_ref(&dom(
                "input",
                &[("type", "submit"), ("value", "Post comment")]
            )),
            submit_token("post")
        );
        // A nameless submit input is still proven by its type.
        assert_eq!(
            classify_ref(&dom("input", &[("type", "submit")])),
            ConsequentialClick::Submit(SubmitProof::InputTypeSubmit)
        );
        assert_eq!(
            classify_ref(&dom("button", &[("id", "go"), ("type", "submit")])),
            ConsequentialClick::Submit(SubmitProof::InputTypeSubmit)
        );
        assert_eq!(
            classify_ref(&dom("div", &[("aria-label", "Send"), ("role", "button")])),
            submit_token("send")
        );
        assert_eq!(
            classify_ref(&dom("input", &[("type", "submit"), ("value", "Buy")])),
            ConsequentialClick::CriticalPayment
        );
    }

    #[test]
    fn attribute_like_text_in_a_value_is_not_attribute_evidence() {
        // An id whose text reads like an attribute list proves nothing.
        assert_eq!(
            classify_ref(&dom("button", &[("id", "x type=submit aria-label=Send")])),
            ConsequentialClick::Unprovable
        );
        assert_eq!(
            classify_ref(&dom("button", &[("aria-label", "Cancel type=submit")])),
            ConsequentialClick::NotConsequential
        );
    }

    #[test]
    fn a_live_node_is_classified_from_the_same_evidence_as_its_ref() {
        let button = |attributes: Value, text: &str| {
            json!({
                "nodeName": "BUTTON",
                "attributes": attributes,
                "children": [{ "nodeType": 3, "nodeValue": text }],
            })
        };
        // Semantic refs: role plus an approximated accessible name.
        assert_eq!(
            classify_live_node(&button(json!([]), " Submit "), true),
            submit_token("submit")
        );
        assert_eq!(
            classify_live_node(&button(json!([]), "Continue"), true),
            ConsequentialClick::NotConsequential
        );
        assert_eq!(
            classify_live_node(&button(json!(["aria-label", "Send"]), "Continue"), true),
            submit_token("send")
        );
        assert_eq!(
            classify_live_node(&button(json!(["aria-labelledby", "x"]), "Send"), true),
            ConsequentialClick::Unprovable
        );
        assert_eq!(
            classify_live_node(
                &json!({ "nodeName": "A", "attributes": [], "children": [
                    { "nodeType": 3, "nodeValue": "Send" }
                ]}),
                true
            ),
            ConsequentialClick::NotConsequential
        );
        // DOM refs: attributes only, never text.
        assert_eq!(
            classify_live_node(&button(json!([]), "Send"), false),
            ConsequentialClick::Unprovable
        );
        assert_eq!(
            classify_live_node(&button(json!(["type", "submit"]), "Go"), false),
            ConsequentialClick::Submit(SubmitProof::InputTypeSubmit)
        );
    }

    #[test]
    fn the_consent_proof_names_the_token_not_the_full_name() {
        let proof = classify_ref(&semantic("button", Some("Send to alice@example.com")))
            .submit_proof()
            .unwrap();
        assert_eq!(
            proof.as_json(),
            json!({ "kind": "accessible_name", "token": "send" })
        );
        assert!(!proof.as_json().to_string().contains("alice"));
    }
}
