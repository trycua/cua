// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How the state of an AT-SPI node reaches a published row.

use super::{snapshot::AtspiSnapshot, AtspiIdentity, AtspiNode};
use serde_json::json;

fn node(actions: Vec<String>) -> AtspiNode {
    AtspiNode {
        element_index: Some(1),
        role: "button".to_owned(),
        name: Some("ok".to_owned()),
        value: None,
        checked: None,
        expanded: None,
        enabled: Some(true),
        selected: None,
        focused: None,
        description: None,
        document_uri: None,
        actions,
        element_key: 1,
        identity: None,
        depth: 0,
        parent_element_index: None,
        in_web_content: false,
        object_ref: None,
    }
}

#[test]
fn element_entry_omits_actions_when_empty() {
    let n = node(Vec::new());
    let entry = n.row(None).element(None).unwrap();
    assert!(entry.get("actions").is_none());
    assert!(entry.get("checked").is_none());
    assert!(entry.get("expanded").is_none());
    assert!(entry.get("selected").is_none());
}

#[test]
fn element_entry_exports_checked_and_expanded_states_without_conflating_selected() {
    use cua_driver_contract::CheckedState;

    for (checked, expected) in [
        (Some(CheckedState::Checked), Some(json!(true))),
        (Some(CheckedState::Unchecked), Some(json!(false))),
        (Some(CheckedState::Mixed), Some(json!("mixed"))),
        (None, None),
    ] {
        let mut n = node(vec!["click".to_owned()]);
        n.role = "check box".to_owned();
        n.checked = checked;
        let entry = n.row(None).element(None).unwrap();
        assert_eq!(entry.get("checked").cloned(), expected);
        assert!(entry.get("selected").is_none());
        assert!(entry.get("expanded").is_none());
    }

    for (expanded, expected) in [
        (Some(true), Some(json!(true))),
        (Some(false), Some(json!(false))),
        (None, None),
    ] {
        let mut n = node(vec!["expand or contract".to_owned()]);
        n.role = "tree item".to_owned();
        n.expanded = expanded;
        let entry = n.row(None).element(None).unwrap();
        assert_eq!(entry.get("expanded").cloned(), expected);
        assert!(entry.get("checked").is_none());
    }
}

#[test]
fn element_entry_filters_blank_action_names() {
    let n = node(vec![
        "Press".to_owned(),
        "".to_owned(),
        "   ".to_owned(),
        "Open".to_owned(),
    ]);
    let entry = n.row(None).element(None).unwrap();
    assert_eq!(entry["actions"], json!(["Press", "Open"]));
}

#[test]
fn element_entry_mints_token_only_for_snapshot_members() {
    use cua_driver_core::observations::SnapshotPayload;

    let unproven = node(vec!["click".to_owned()]);
    let entry = unproven.row(None).element(Some(7)).unwrap();
    assert_eq!(entry["element_index"], 1);
    assert!(entry.get("element_token").is_none());
    assert!(AtspiSnapshot::from_nodes(std::slice::from_ref(&unproven)).is_empty());

    let mut proven = unproven;
    proven.identity = Some(AtspiIdentity {
        bus_name: ":1.1".to_owned(),
        path: "/node/1".to_owned(),
        frame_bus_name: ":1.1".to_owned(),
        frame_path: "/frame".to_owned(),
    });
    let entry = proven.row(None).element(Some(7)).unwrap();
    assert_eq!(entry["element_token"], "s00000007:1");
    assert!(AtspiSnapshot::from_nodes(&[proven]).retain(1).is_some());
}

#[test]
fn the_x11_fallback_has_no_rows_to_act_on() {
    let title = "Fallback window".to_owned();
    let tree = super::x11_property_tree(42, title, "fixture".to_owned(), None);
    assert!(!tree.trusted);
    assert!(tree.nodes.iter().all(|node| node.element_index.is_none()));
}
