// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use Decision::*;

#[test]
fn flat_metadata_is_optional_and_does_not_change_rule_order() {
    for prefix in ["", r#""version":3,"#] {
        let doc = format!(
            r#"{{{prefix}"rules":[{{"tool":"get_config","decision":"allow"}},{{"tool":"*","decision":"deny"}}]}}"#
        );
        for policy in [
            Policy::parse(&doc).unwrap(),
            input::parse(&doc, false).unwrap(),
        ] {
            assert_eq!(policy.decision("get_config", &json!({})), Allow);
            assert_eq!(policy.decision("list_apps", &json!({})), Deny);
        }
    }
    let old = input::parse(
        "rules: [{tool: '*', decision: allow}, {tool: get_config, decision: deny}]",
        false,
    )
    .unwrap();
    assert_eq!(old.decision("get_config", &json!({})), Deny);
    for (doc, error) in [
        (r#"{"version":4,"rules":[]}"#, "unsupported policy version"),
        (r#"{"version":null,"rules":[]}"#, "invalid type"),
        (r#"{"version":"3","rules":[]}"#, "invalid type"),
        (
            r#"{"version":3,"rules":[],"iddl_timeout":1}"#,
            "unknown field",
        ),
        (
            r#"{"version":3,"rules":[{"tool":"get_config","decision":"allow","constrains":{}}]}"#,
            "unknown field",
        ),
    ] {
        for message in [
            Policy::parse(doc).unwrap_err(),
            input::parse(doc, true).unwrap_err().to_string(),
        ] {
            assert!(message.contains(error), "{doc}: {message}");
        }
    }
}

#[test]
fn malformed_resource_and_tool_selectors_cannot_be_dropped() {
    let repeated = r#"{"version":3,"rules":[],"rules":[{"tool":"*","decision":"allow"}]}"#;
    assert!(input::parse(repeated, false)
        .unwrap_err()
        .to_string()
        .contains("duplicate"));
    assert!(Policy::parse(repeated).unwrap_err().contains("duplicate"));
    for (input, reason) in [
        (
            "resources: {desktop: {dispaly: false}}",
            "unknown field dispaly",
        ),
        (
            "resources: {apps: [{launch: true}]}",
            "missing application identity",
        ),
        (
            "resources: {paths: {read: [relative]}}",
            "invalid policy rule",
        ),
        (
            "resources: {origins: [file:///tmp]}",
            "invalid browser origin",
        ),
        (
            "resources: {browser: {profiles: [{kind: wrong}]}}",
            "invalid browser profile",
        ),
        (
            "resources: {files: {deny: /tmp}}",
            "expected a list for files.deny",
        ),
        (
            "deny: {rules: [{tool: '*', constraints: {x: {min: 2, max: 1}}}]}",
            "invalid policy rule",
        ),
        (
            "deny: {tools: [{tool: get_config, contraints: {}}]}",
            "unknown field contraints",
        ),
        ("deny: [get_config]\ndeny: []", "duplicate entry"),
    ] {
        let doc = format!("version: 3\nallow: ['*']\n{input}");
        let error = input::parse(&doc, false).unwrap_err().to_string();
        assert!(error.contains(reason), "{doc}: {error}");
    }
}

#[test]
fn legacy_wildcards_can_never_override_a_resource_limit() {
    let policy = input::parse(
        r#"
version: 3
resources:
  browser: {profiles: [{kind: isolated}]}
  apps: [{bundle_id: org.example.Editor, launch: true, windows: all, terminate: driver_launched}]
  desktop: {applications: [4], windows: [{pid: 7, window_id: 9}], display: false}
  clipboard: {system_clipboard: {content_kind: [types]}}
  driver_configuration: {changes: [{key: timeout, value: 3}]}
allow: ['*']
ask: [get_config]
deny: {tools: [{tool: get_config, constraints: {session: {allowed: [blocked]}}}]}
"#,
        false,
    )
    .unwrap();
    for (tool, args, expected) in [
        ("get_config", json!({}), Ask),
        (
            "browser_prepare",
            json!({"profile":{"mode":"isolated_named","name":"work"}}),
            Allow,
        ),
        (
            "browser_prepare",
            json!({"strategy":{"kind":"existing_profile"}}),
            Deny,
        ),
        ("get_config", json!({"session":"blocked"}), Deny),
        ("click", json!({"pid":4}), Allow),
        ("click", json!({"pid":7,"window_id":9}), Allow),
        ("click", json!({"pid":7,"window_id":8}), Deny),
        ("click", json!({"pid":8,"window_id":9}), Deny),
        (
            "click",
            json!({"@target":[{"pid":4}],"bundle_id":"org.example.Editor"}),
            Deny,
        ),
        ("get_desktop_state", json!({}), Deny),
        (
            "get_desktop_state",
            json!({"include_screenshot":false}),
            Deny,
        ),
        (
            "launch_app",
            json!({"bundle_id":"org.example.Editor"}),
            Allow,
        ),
        (
            "launch_app",
            json!({"bundle_id":"org.example.Editor","urls":["https://example.com"]}),
            Deny,
        ),
        ("clipboard_read", json!({"include_text":false}), Allow),
        ("clipboard_read", json!({"include_text":true}), Deny),
        ("set_config", json!({"session":"x","timeout":3}), Allow),
        (
            "set_config",
            json!({"session":"x","timeout":3,"another":true}),
            Deny,
        ),
    ] {
        assert_eq!(policy.decision(tool, &args), expected, "{tool} {args}");
    }
}
