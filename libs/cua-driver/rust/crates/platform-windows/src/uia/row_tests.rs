// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How a UIA element reaches a published row and a line of the text tree.

use super::{redact_password_value, text_entry_is_password, UiaNode, PLATFORM};
use serde_json::json;

fn node(actions: Vec<String>) -> UiaNode {
    UiaNode {
        element_index: Some(1),
        control_type: "Button".to_owned(),
        name: Some("OK".to_owned()),
        actions,
        enabled: Some(true),
        ..Default::default()
    }
}

#[test]
fn display_only_rows_are_observations_without_action_handles() {
    let mut text = node(Vec::new());
    text.element_index = None;
    text.control_type = "Text".to_owned();
    text.name = Some("Display is 6".to_owned());
    text.parent_element_index = Some(1);
    let mut blank = node(Vec::new());
    blank.element_index = None;
    blank.name = None;
    let nodes = [node(vec!["invoke".to_owned()]), text, blank];
    assert!(nodes[1].row().element(None).is_none());
    let observations: Vec<_> = nodes.iter().filter_map(|n| n.row().observation()).collect();
    assert_eq!(observations.len(), 1);
    assert_eq!(
        serde_json::to_value(&observations[0]).unwrap(),
        json!({"role": "Text", "depth": 0, "label": "Display is 6", "parent_index": 1})
    );
}

#[test]
fn rows_carry_their_uia_automation_id() {
    let mut field = node(vec!["set_value".to_owned()]);
    field.control_type = "Edit".to_owned();
    field.automation_id = Some("dtReturn".to_owned());
    let mut agent = node(Vec::new());
    agent.element_index = None;
    agent.control_type = "Text".to_owned();
    agent.name = Some("RP-20417".to_owned());
    agent.automation_id = Some("lblAgent".to_owned());
    let mut caption = agent.clone();
    caption.name = Some("Agent:".to_owned());
    caption.automation_id = Some(String::new());

    assert_eq!(
        field.row().element(Some(7)).unwrap()["automation_id"],
        json!("dtReturn")
    );
    assert!(node(Vec::new())
        .row()
        .element(None)
        .unwrap()
        .get("automation_id")
        .is_none());
    let observations: Vec<_> = [field, caption, agent]
        .iter()
        .filter_map(|n| n.row().observation())
        .collect();
    assert_eq!(
        observations[0].automation_id, None,
        "an empty AutomationId is absent"
    );
    assert_eq!(
        serde_json::to_value(&observations[1]).unwrap(),
        json!({"role": "Text", "depth": 0, "automation_id": "lblAgent", "label": "RP-20417"})
    );
}

#[test]
fn is_password_false_is_kept_only_for_edit_controls() {
    assert_eq!(text_entry_is_password(Some(true), "Button"), Some(true));
    assert_eq!(text_entry_is_password(Some(true), "Edit"), Some(true));
    assert_eq!(text_entry_is_password(Some(false), "Edit"), Some(false));
    assert_eq!(text_entry_is_password(Some(false), "Slider"), None);
    assert_eq!(text_entry_is_password(Some(false), "Document"), None);
    assert_eq!(text_entry_is_password(Some(false), "Button"), None);
    assert_eq!(text_entry_is_password(None, "Edit"), None);
}

#[test]
fn a_text_row_marks_password_fields_only() {
    let mut n = node(vec!["set_value".to_owned()]);
    n.control_type = "Edit".to_owned();
    n.name = Some("Password".to_owned());
    n.is_password = Some(true);
    assert_eq!(
        &*n.row().text(PLATFORM),
        "- [1] Edit \"Password\" [password actions=[\"set_value\"]]"
    );
    n.is_password = Some(false);
    assert_eq!(
        &*n.row().text(PLATFORM),
        "- [1] Edit \"Password\" [actions=[\"set_value\"]]"
    );

    n.element_index = None;
    n.is_password = Some(true);
    assert_eq!(&*n.row().text(PLATFORM), "- Edit \"Password\" [password]");
    n.is_password = Some(false);
    assert_eq!(&*n.row().text(PLATFORM), "- Edit \"Password\"");

    // An automation id tells a state apart without matching the label (#6385).
    n.automation_id = Some("lock".to_owned());
    n.selected = Some(false);
    n.enabled = Some(false);
    assert_eq!(
        &*n.row().text(PLATFORM),
        "- Edit \"Password\" [id=\"lock\" enabled=false selected=false]"
    );
}

#[test]
fn password_field_value_is_never_echoed() {
    let secret = Some("hunter2".to_owned());
    assert_eq!(redact_password_value(secret.clone(), Some(true)), None);
    assert_eq!(redact_password_value(secret.clone(), Some(false)), secret);
    assert_eq!(redact_password_value(secret.clone(), None), secret);
}
