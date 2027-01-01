// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How an AX element reaches a published row.

use super::tree::AXNode;
use cua_driver_core::accessibility::Projection;
use serde_json::json;

fn project(nodes: &[AXNode], snapshot: Option<u32>) -> Projection<'static> {
    Projection::new(nodes.iter().map(AXNode::row), snapshot, None, None, false)
}

fn node(
    idx: Option<usize>,
    role: &str,
    title: Option<&str>,
    depth: usize,
    parent: Option<usize>,
    frame: Option<[f64; 4]>,
    actions: Vec<String>,
) -> AXNode {
    AXNode {
        element_index: idx,
        role: role.into(),
        title: title.map(|s| s.to_string()),
        value: None,
        description: None,
        placeholder: None,
        subrole: None,
        identifier: None,
        help: None,
        actions,
        custom_actions: vec![],
        element: None,
        depth,
        parent_element_index: parent,
        frame,
        value_state: None,
        value_description: None,
        min_value: None,
        max_value: None,
        enabled: None,
        selected: None,
        url: None,
        in_web_content: false,
    }
}

#[test]
fn elements_match_indexed_node_count() {
    // Mix of indexed + non-indexed nodes; only indexed should surface.
    let nodes = vec![
        node(
            Some(0),
            "AXWindow",
            Some("Doc"),
            0,
            None,
            Some([0.0, 0.0, 800.0, 600.0]),
            vec![],
        ),
        node(None, "AXStaticText", Some("hint"), 1, Some(0), None, vec![]),
        node(
            Some(1),
            "AXButton",
            Some("OK"),
            1,
            Some(0),
            Some([10.0, 20.0, 60.0, 24.0]),
            vec![],
        ),
        node(
            Some(2),
            "AXButton",
            Some("Cancel"),
            1,
            Some(0),
            Some([80.0, 20.0, 60.0, 24.0]),
            vec![],
        ),
    ];
    let elements = project(&nodes, None).elements;
    assert_eq!(
        elements.len(),
        3,
        "non-actionable rows must be filtered out"
    );
    let indices: Vec<u64> = elements
        .iter()
        .map(|e| e["element_index"].as_u64().unwrap())
        .collect();
    assert_eq!(
        indices,
        vec![0, 1, 2],
        "ordering must match DFS / element_index assignment"
    );
}

#[test]
fn display_only_rows_are_observations_without_action_handles() {
    // #2958 / #4526: a label-less static text whose content lives in
    // AXValue is not addressable, so it stays out of `elements` and is
    // published as an observation instead.
    let mut text = node(None, "AXStaticText", None, 1, Some(0), None, vec![]);
    text.value = Some("\u{200e}6".into());
    text.frame = Some([10.0, 20.0, 30.0, 40.0]);
    let mut sheet = node(None, "AXSheet", None, 1, Some(0), None, vec![]);
    sheet.title = None;
    let nodes = vec![
        node(Some(0), "AXGroup", Some("Form"), 0, None, None, vec![]),
        text,
        sheet,
        node(Some(1), "AXButton", Some("OK"), 1, Some(0), None, vec![]),
    ];

    let elements = project(&nodes, Some(3)).elements;
    assert_eq!(elements.len(), 2);
    assert!(elements.iter().all(|e| e.get("display_only").is_none()));

    let observations = project(&nodes, None).observations.unwrap();
    assert_eq!(
        observations.len(),
        1,
        "a text-less sheet row is not an observation"
    );
    let wire = serde_json::to_value(&observations[0]).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({
            "role": "AXStaticText",
            "depth": 1,
            "label": "\u{200e}6",
            "value": "\u{200e}6",
            "frame": {"x": 10.0, "y": 20.0, "w": 30.0, "h": 40.0},
            "parent_index": 0
        })
    );
}

#[test]
fn actionless_axlink_publishes_token_and_metadata_without_enabled_false() {
    let mut inline_link = node(
        Some(0),
        "AXLink",
        Some("Manage Hide My Email..."),
        2,
        None,
        Some([100.0, 200.0, 160.0, 16.0]),
        vec![],
    );
    inline_link.description = Some("Opens Hide My Email".into());
    inline_link.url =
        Some("x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane".into());
    inline_link.enabled = None;

    let mut disabled_link = node(
        Some(1),
        "AXLink",
        Some("Disabled Link"),
        2,
        None,
        Some([100.0, 230.0, 120.0, 16.0]),
        vec!["AXPress".into()],
    );
    disabled_link.enabled = Some(false);

    let zero_size_link = node(None, "AXLink", Some("Hidden Link"), 2, None, None, vec![]);

    let nodes = vec![inline_link, disabled_link, zero_size_link];
    let elements = project(&nodes, Some(5)).elements;
    assert_eq!(elements.len(), 2);
    assert!(elements[0]["element_token"].as_str().is_some());
    assert_eq!(elements[0]["role"], "AXLink");
    assert_eq!(elements[0]["title"], "Manage Hide My Email...");
    assert_eq!(elements[0]["description"], "Opens Hide My Email");
    assert_eq!(elements[0]["label"], "Manage Hide My Email...");
    assert_eq!(
        elements[0]["url"],
        "x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane"
    );
    assert!(elements[0].get("enabled").is_none());
    assert_eq!(elements[1]["enabled"], false);
    assert_eq!(elements[1]["actions"], serde_json::json!(["AXPress"]));

    let observations = project(&nodes, None).observations.unwrap();
    assert_eq!(observations.len(), 1);
    assert_eq!(observations[0].label.as_deref(), Some("Hidden Link"));
}

#[test]
fn rows_carry_their_ax_identifier_as_automation_id() {
    // Two labels that read alike apart from their text: the identifier
    // tells a caller which one is the staff id.
    let mut caption = node(
        None,
        "AXStaticText",
        Some("Agent:"),
        1,
        Some(0),
        None,
        vec![],
    );
    caption.identifier = Some(String::new());
    let mut agent = node(
        None,
        "AXStaticText",
        Some("RP-20417"),
        1,
        Some(0),
        None,
        vec![],
    );
    agent.identifier = Some("lblAgent".into());
    let mut field = node(
        Some(0),
        "AXTextField",
        Some("Return"),
        1,
        None,
        None,
        vec![],
    );
    field.identifier = Some("dtReturn".into());
    let nodes = vec![field, caption, agent];

    let elements = project(&nodes, Some(3)).elements;
    assert_eq!(elements[0]["automation_id"], "dtReturn");

    let observations = project(&nodes, None).observations.unwrap();
    assert_eq!(
        observations[0].automation_id, None,
        "an empty identifier is absent"
    );
    assert_eq!(observations[1].automation_id.as_deref(), Some("lblAgent"));
    assert_eq!(
        serde_json::to_value(&observations[1]).unwrap()["automation_id"],
        "lblAgent"
    );
}

#[test]
fn elements_shape_carries_role_label_frame_parent_depth() {
    let nodes = vec![node(
        Some(7),
        "AXButton",
        Some("Go"),
        3,
        Some(2),
        Some([1.5, 2.5, 33.0, 44.0]),
        vec![],
    )];
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(entry["element_index"], 7);
    assert_eq!(entry["role"], "AXButton");
    assert_eq!(entry["label"], "Go");
    assert_eq!(entry["depth"], 3);
    assert_eq!(entry["parent_index"], 2);
    let frame = &entry["frame"];
    assert_eq!(frame["x"], 1.5);
    assert_eq!(frame["y"], 2.5);
    assert_eq!(frame["w"], 33.0);
    assert_eq!(frame["h"], 44.0);
}

#[test]
fn non_finite_frames_and_ranges_are_omitted_so_contract_validation_succeeds() {
    let mut bad_element = node(
        Some(0),
        "AXTextArea",
        Some("Body"),
        1,
        None,
        Some([f64::NAN, 10.0, 200.0, 40.0]),
        vec![],
    );
    bad_element.min_value = Some(0.0);
    bad_element.max_value = Some(f64::INFINITY);

    let mut bad_observation = node(
        None,
        "AXStaticText",
        Some("Heading"),
        1,
        Some(0),
        Some([10.0, f64::INFINITY, 120.0, 24.0]),
        vec![],
    );
    bad_observation.value = Some("Heading".into());

    let valid_element = node(
        Some(1),
        "AXButton",
        Some("Save"),
        1,
        None,
        Some([-1200.0, 40.0, 80.0, 28.0]),
        vec![],
    );

    let nodes = vec![bad_element, bad_observation, valid_element];
    let elements = project(&nodes, Some(7)).elements;
    assert!(elements[0].get("frame").is_none());
    assert!(elements[0].get("min").is_none());
    assert!(elements[0].get("max").is_none());
    assert_eq!(
        elements[1]["frame"],
        serde_json::json!({ "x": -1200.0, "y": 40.0, "w": 80.0, "h": 28.0 })
    );

    let observations = project(&nodes, None).observations.unwrap();
    assert_eq!(observations.len(), 1);
    assert!(observations[0].frame.is_none());

    let mut structured = serde_json::json!({
        "window_id": 456,
        "pid": 123,
        "element_count": elements.len(),
        "total_element_count": elements.len(),
        "returned_element_count": elements.len(),
        "elements_complete": false,
        "tree_markdown": "",
        "elements": elements,
    });
    cua_driver_core::element_query::publish_observations(&mut structured, observations, None);
    assert_eq!(
        cua_driver_contract::validate_success_output("get_window_state", structured),
        Ok(true),
        "omitting non-finite frames must pass get_window_state output validation"
    );
}

#[test]
fn elements_surface_value_separately_from_label() {
    // A field with BOTH a title and a value (e.g. WhatsApp's "Compose
    // message" box holding typed text): label is the title, but the typed
    // value must ALSO be exposed so the caller can verify what landed.
    let mut nodes = vec![node(
        Some(0),
        "AXTextArea",
        Some("Compose message"),
        1,
        None,
        None,
        vec![],
    )];
    nodes[0].value = Some("i love u".into());
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(entry["label"], "Compose message", "label stays the title");
    assert_eq!(
        entry["value"], "i love u",
        "value must be surfaced separately"
    );
}

#[test]
fn elements_surface_control_state_fields() {
    // A slider whose AXValue is a CFNumber: `value` comes from the
    // coerced value_state, alongside value_description, min/max,
    // enabled, and selected.
    let mut nodes = vec![node(
        Some(0),
        "AXSlider",
        Some("Stationary noise suppression"),
        1,
        None,
        None,
        vec![],
    )];
    nodes[0].value_state = Some("8".into());
    nodes[0].value_description = Some("8 dB".into());
    nodes[0].min_value = Some(2.0);
    nodes[0].max_value = Some(8.0);
    nodes[0].enabled = Some(true);
    nodes[0].selected = Some(false);
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(
        entry["value"], "8",
        "numeric AXValue surfaces via value_state"
    );
    assert_eq!(entry["value_description"], "8 dB");
    assert_eq!(entry["min"], 2.0);
    assert_eq!(entry["max"], 8.0);
    assert_eq!(entry["enabled"], true);
    assert_eq!(entry["selected"], false);
}

#[test]
fn elements_publish_a_disabled_control() {
    let mut nodes = vec![node(
        Some(0),
        "AXCheckBox",
        Some("Reset"),
        1,
        None,
        Some([10.0, 20.0, 16.0, 16.0]),
        vec!["AXPress".into()],
    )];
    nodes[0].enabled = Some(false);
    let elements = project(&nodes, Some(3)).elements;
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0]["label"], "Reset");
    assert_eq!(elements[0]["enabled"], false);
    assert_eq!(elements[0]["element_token"], "s00000003:0");
    assert!(elements[0]["frame"].is_object());
}

#[test]
fn elements_surface_inherited_web_content_trust_marker() {
    let mut nodes = vec![node(
        Some(0),
        "AXButton",
        Some("Renderer button"),
        2,
        None,
        None,
        vec![],
    )];
    nodes[0].in_web_content = true;
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(entry["in_web_content"], true);
}

#[test]
fn checkbox_value_state_normalizes_to_selected() {
    let mut nodes = vec![node(
        Some(0),
        "AXCheckBox",
        Some("I agree"),
        0,
        None,
        None,
        vec![],
    )];
    nodes[0].value_state = Some("0".into());
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(entry["selected"], false);
}

#[test]
fn elements_control_state_fields_omitted_when_absent() {
    // Stock behaviour is unchanged for elements without control state.
    let nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
    let entry = &project(&nodes, None).elements[0];
    for key in [
        "value_description",
        "min",
        "max",
        "enabled",
        "selected",
        "url",
    ] {
        assert!(entry.get(key).is_none(), "{key} must be omitted");
    }
}

#[test]
fn search_field_identities_survive_protocol_conformance() {
    let mut search = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
    search.title = Some("  Search title  ".into());
    search.description = Some("\nSearch description\t".into());
    search.placeholder = Some("  Search chatrooms, participants\n".into());
    search.subrole = Some("\tAXSearchField  ".into());
    search.value = Some("Search-like AXValue".into());
    search.value_state = search.value.clone();

    let entry = search.row().element(None).unwrap();
    let wire = cua_driver_core::mcp_result::conforming_tool_result(
        "get_window_state",
        serde_json::json!({
            "content": [],
            "isError": false,
            "structuredContent": {
                "pid": 7,
                "window_id": 9,
                "elements": [entry],
            }
        }),
    );
    assert_eq!(wire["isError"], false, "{wire}");
    let element = &wire["structuredContent"]["elements"][0];
    assert_eq!(element["title"], "Search title");
    assert_eq!(element["description"], "Search description");
    assert_eq!(element["placeholder"], "Search chatrooms, participants");
    assert_eq!(element["subrole"], "AXSearchField");
    assert_eq!(element["value"], "Search-like AXValue");
}

#[test]
fn element_help_survives_protocol_conformance() {
    for help in [Some("  Open settings\n"), Some("Open"), Some(" \n\t"), None] {
        let mut button = node(Some(0), "AXButton", Some("Open"), 1, None, None, vec![]);
        button.description = Some("Open".into());
        button.help = help.map(str::to_owned);
        let wire = cua_driver_core::mcp_result::conforming_tool_result(
            "get_window_state",
            serde_json::json!({
                "content": [],
                "isError": false,
                "structuredContent": {
                    "pid": 7,
                    "window_id": 9,
                    "elements": [button.row().element(None).unwrap()],
                }
            }),
        );
        assert_eq!(wire["isError"], false, "{wire}");
        let element = &wire["structuredContent"]["elements"][0];
        match help.map(str::trim).filter(|value| !value.is_empty()) {
            Some(expected) => assert_eq!(element["help"], expected),
            None => assert!(element.get("help").is_none()),
        }
    }
}

#[test]
fn search_field_names_and_send_guard_negatives_keep_distinct_identities() {
    let placeholder_only = {
        let mut field = node(Some(0), "AXTextField", None, 1, None, None, vec![]);
        field.placeholder = Some(" Search chatrooms, participants ".into());
        field.row().element(None).unwrap()
    };
    assert_eq!(
        placeholder_only["placeholder"],
        "Search chatrooms, participants"
    );
    assert!(placeholder_only.get("title").is_none());
    assert!(placeholder_only.get("description").is_none());
    assert!(placeholder_only.get("subrole").is_none());

    let subrole_only = {
        let mut field = node(Some(1), "AXTextField", None, 1, None, None, vec![]);
        field.subrole = Some(" AXSearchField ".into());
        field.row().element(None).unwrap()
    };
    assert_eq!(subrole_only["subrole"], "AXSearchField");
    assert!(subrole_only.get("placeholder").is_none());

    let composer = {
        let mut field = node(
            Some(2),
            "AXTextArea",
            Some("Enter public message"),
            1,
            None,
            None,
            vec![],
        );
        field.placeholder = Some(" Message ".into());
        field.value = Some("Search chatrooms, participants".into());
        field.value_state = field.value.clone();
        field.row().element(None).unwrap()
    };
    assert_eq!(composer["label"], "Enter public message");
    assert_eq!(composer["title"], "Enter public message");
    assert_eq!(composer["placeholder"], "Message");
    assert_eq!(composer["value"], "Search chatrooms, participants");
    assert!(composer.get("subrole").is_none());

    let unnamed = {
        let mut field = node(Some(3), "AXTextField", None, 1, None, None, vec![]);
        field.value = Some("Search chatrooms, participants".into());
        field.value_state = field.value.clone();
        field.row().element(None).unwrap()
    };
    assert_eq!(unnamed["label"], "Search chatrooms, participants");
    assert_eq!(unnamed["value"], "Search chatrooms, participants");
    for key in ["title", "description", "placeholder", "subrole"] {
        assert!(
            unnamed.get(key).is_none(),
            "{key} must not come from AXValue"
        );
    }

    let send_button = node(
        Some(4),
        "AXButton",
        Some("Send"),
        1,
        None,
        Some([600.0, 800.0, 44.0, 32.0]),
        vec!["AXPress".into()],
    )
    .row()
    .element(None)
    .unwrap();
    assert_eq!(send_button["role"], "AXButton");
    assert_eq!(send_button["title"], "Send");
    assert_eq!(
        send_button["frame"],
        serde_json::json!({"x":600.0,"y":800.0,"w":44.0,"h":32.0})
    );
    for key in ["description", "placeholder", "subrole"] {
        assert!(send_button.get(key).is_none());
    }
}

#[test]
fn elements_omit_degenerate_min_max_range() {
    // WebKit reports AXMinValue/AXMaxValue as 0.0/0.0 on non-range
    // controls (checkboxes, radios) — a degenerate range is omitted.
    let mut nodes = vec![node(
        Some(0),
        "AXCheckBox",
        Some("On"),
        0,
        None,
        None,
        vec![],
    )];
    nodes[0].min_value = Some(0.0);
    nodes[0].max_value = Some(0.0);
    let entry = &project(&nodes, None).elements[0];
    assert!(entry.get("min").is_none(), "degenerate min must be omitted");
    assert!(entry.get("max").is_none(), "degenerate max must be omitted");
}

#[test]
fn elements_value_state_falls_back_to_string_value() {
    // String-valued elements keep their `value` even with no value_state.
    let mut nodes = vec![node(Some(0), "AXComboBox", None, 0, None, None, vec![])];
    nodes[0].value = Some("Search".into());
    let entry = &project(&nodes, None).elements[0];
    assert_eq!(entry["value"], "Search");
}

#[test]
fn elements_omit_empty_value() {
    // An empty AXValue must not emit a `value` field (matches the other
    // optional fields' omit-when-absent contract).
    let mut nodes = vec![node(Some(0), "AXButton", Some("OK"), 0, None, None, vec![])];
    nodes[0].value = Some(String::new());
    let entry = &project(&nodes, None).elements[0];
    assert!(entry.get("value").is_none(), "empty value must be omitted");
}

#[test]
fn elements_report_placeholder_apart_from_the_value() {
    // #3786: an empty field's hint is its own field, never its `value`.
    let mut nodes = vec![
        node(Some(0), "AXTextField", None, 0, None, None, vec![]),
        node(Some(1), "AXTextField", None, 0, None, None, vec![]),
    ];
    nodes[0].placeholder = Some("Type here…".into());
    nodes[1].value = Some("hello".into());
    let elements = project(&nodes, None).elements;
    assert!(
        elements[0].get("value").is_none(),
        "an empty field has no value"
    );
    assert_eq!(elements[0]["placeholder"], "Type here…");
    assert_eq!(
        elements[0]["label"], "Type here…",
        "the hint still names it"
    );
    assert_eq!(elements[1]["value"], "hello");
    assert!(elements[1].get("placeholder").is_none());
}

#[test]
fn elements_omit_optional_fields_when_missing() {
    let nodes = vec![node(Some(0), "AXUnknown", None, 0, None, None, vec![])];
    let entry = &project(&nodes, None).elements[0];
    assert!(
        entry.get("label").is_none(),
        "label must be omitted when title/value/desc/id are all empty"
    );
    assert!(
        entry.get("frame").is_none(),
        "frame must be omitted when no rect was captured"
    );
    assert!(
        entry.get("parent_index").is_none(),
        "parent_index must be omitted at the root"
    );
    assert_eq!(entry["role"], "AXUnknown");
    assert_eq!(entry["depth"], 0);
}

#[test]
fn elements_label_fallback_chain() {
    // title missing → description → value → identifier
    let nodes = vec![
        node(Some(0), "AXButton", None, 0, None, None, vec![]),
        node(Some(1), "AXButton", None, 0, None, None, vec![]),
        node(Some(2), "AXButton", None, 0, None, None, vec![]),
    ];
    let mut nodes = nodes;
    nodes[0].description = Some("from-desc".into());
    nodes[1].value = Some("from-val".into());
    nodes[2].identifier = Some("from-id".into());
    let elements = project(&nodes, None).elements;
    assert_eq!(elements[0]["label"], "from-desc");
    assert_eq!(elements[1]["label"], "from-val");
    assert_eq!(elements[2]["label"], "from-id");
}

#[test]
fn build_elements_array_with_token_emits_actions_when_present() {
    let nodes = vec![node(
        Some(0),
        "AXButton",
        Some("OK"),
        1,
        None,
        None,
        vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
    )];
    let entries = project(&nodes, None).elements;
    assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
}

#[test]
fn build_elements_array_with_token_omits_actions_when_empty() {
    let nodes = vec![node(Some(0), "AXButton", Some("OK"), 1, None, None, vec![])];
    let entries = project(&nodes, None).elements;
    assert!(entries[0].get("actions").is_none());
}

#[test]
fn build_elements_array_with_token_emits_element_token_per_row() {
    let cache = crate::ax::snapshot::Snapshots::new();
    let pid = 0x6abc_0001_i32;
    let nodes = vec![
        node(Some(0), "AXButton", Some("A"), 1, None, None, vec![]),
        node(Some(1), "AXButton", Some("B"), 1, None, None, vec![]),
        node(Some(2), "AXButton", Some("C"), 1, None, None, vec![]),
    ];
    let sid = cache.publish(pid, 9, crate::ax::snapshot::AxSnapshot::from_nodes(&nodes));
    let entries = project(&nodes, Some(sid)).elements;
    assert_eq!(entries.len(), 3);
    // Every entry must have BOTH fields (additive contract).
    for e in &entries {
        assert!(
            e.get("element_index").is_some(),
            "element_index must remain"
        );
        let tok = e
            .get("element_token")
            .and_then(|v| v.as_str())
            .expect("element_token must be a string");
        assert!(tok.starts_with('s'), "token must use the 's' prefix: {tok}");
        assert!(tok.contains(':'), "token must be `s{{hex}}:{{idx}}`: {tok}");
    }
    for e in &entries {
        let idx = e["element_index"].as_u64().unwrap() as usize;
        let tok = e["element_token"].as_str().unwrap();
        let (resolved_idx, wid, _) = cache
            .resolve(pid, &serde_json::json!({ "element_token": tok }))
            .expect("token must resolve")
            .into_parts(None);
        assert_eq!(wid, Some(9));
        assert_eq!(resolved_idx, Some(idx));
    }
}

#[test]
fn build_elements_array_with_token_observation_only_has_actions_no_token() {
    let nodes = vec![node(
        Some(0),
        "AXButton",
        Some("OK"),
        1,
        None,
        None,
        vec!["AXPress".to_owned(), "AXShowMenu".to_owned()],
    )];
    let entries = project(&nodes, None).elements;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["actions"], json!(["AXPress", "AXShowMenu"]));
    assert!(
        entries[0].get("element_token").is_none(),
        "observation-only entries must not emit unregistered element_token: {}",
        entries[0]
    );
}
