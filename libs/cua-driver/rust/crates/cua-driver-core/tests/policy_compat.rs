// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Frozen on the pre-refactor evaluator. Each column is the same operation
//! across all documents. A = allow, ? = ask, D = deny. Keep the original
//! verdicts here so the old implementation need not ship with the new one.

use cua_driver_core::{Decision, Restrictions};
use serde_json::json;

#[test]
fn legacy_policy_and_manifest_verdicts() {
    let calls = [
        ("list_apps", json!({})),
        ("click", json!({})),
        (
            "click",
            json!({"pid":7, "window_id":11, "delivery_mode":"background"}),
        ),
        (
            "click",
            json!({"pid":7, "window_id":11, "delivery_mode":"foreground"}),
        ),
        ("click", json!({"pid":7, "window_id":12})),
        ("click", json!({"pid":9, "window_id":11})),
        ("bring_to_front", json!({"pid":7})),
        ("select_browser_tab", json!({})),
        ("type_text", json!({"pid":7, "window_id":11, "text":"ab"})),
        ("type_text", json!({"pid":7, "window_id":11, "text":"abc"})),
        ("press_key", json!({"modifiers":["shift"]})),
        ("press_key", json!({"modifiers":["ctrl","shift"]})),
        ("launch_app", json!({"bundle_id":"org.editor"})),
        (
            "launch_app",
            json!({"bundle_id":"org.editor","urls":["https://example.org"]}),
        ),
        ("kill_app", json!({"pid":7})),
        ("kill_app", json!({"pid":8})),
        ("get_desktop_state", json!({"include_screenshot":false})),
        ("get_desktop_state", json!({})),
        (
            "browser_prepare",
            json!({"strategy":{"kind":"existing_profile"},"pid":7,"window_id":11}),
        ),
        ("browser_prepare", json!({"allow_launch":true})),
        ("browser_cdp", json!({"method":"Runtime.evaluate"})),
        (
            "browser_cdp",
            json!({"method":"Page.navigate","params":{"url":"https://example.org"}}),
        ),
        ("browser_cdp", json!({"method":"Page.getNavigationHistory"})),
        ("clipboard_read", json!({})),
        ("set_config", json!({"a":1})),
        ("set_config", json!({"a":2})),
        ("extension", json!({"x":1})),
        ("extension", json!({"x":2})),
    ];
    let documents = [
        "default_decision: allow",
        "default_decision: ask\ndisabled_tools: [click, list_apps]",
        "delivery: background_only",
        "delivery: foreground_only",
        "allow: [click, list_apps]\nask: [click]\ndeny: [list_apps]",
        "rules: [{tool: '*', decision: allow}, {tool: click, decision: ask}, {tool: click, decision: deny, constraints: {pid: {allowed: [7]}}}]",
        "allow: {rules: [{tool: type_text, constraints: {text: {pattern: '^a', max_length: 2}}}, {tool: press_key, constraints: {modifiers: {items: {allowed: [shift]}}}}]}",
        "allow: [{tool: click, constraints: {pid: {min: 7, max: 8}, window_id: {optional: true, allowed: [11]}}}]",
        "allow: [{tool: extension, constraints: {x: {allowed: [1]}}}]",
        "excluded_apps: {exclude_pids: [91], password_managers: true}",
    ];
    let mut policies: Vec<_> = documents
        .iter()
        .map(|s| Restrictions::parse(s).unwrap())
        .collect();
    let file = tempfile::NamedTempFile::new().unwrap();
    for version in 1..=3 {
        let mut doc = json!({
            "version":version, "expires_after":"1h", "idle_timeout":"2m",
            "allow": ["*"], "ask": ["click", "clipboard_read"], "deny":["list_apps"],
            "resources":{
                "desktop":{"windows":[{"pid":7,"window_id":11}]},
                "apps":[{"bundle_id":"org.editor","launch":true}],
                "processes":{"terminate":[7]},
                "browser":{"existing_profiles":[{"pid":7,"window_id":11}]},
                "clipboard":{"system_clipboard":{"content_kind":["text"]}},
                "driver_configuration":{"changes":[{"key":"a","value":1}]}
            }
        });
        if version < 3 {
            doc["mode"] = json!("bounded");
        }
        std::fs::write(file.path(), doc.to_string()).unwrap();
        policies.push(Restrictions::from_manifest_file(file.path()).unwrap());
    }
    let verdicts = |policy: &Restrictions| -> String {
        calls
            .iter()
            .map(|(tool, args)| match policy.decision(tool, args) {
                Decision::Allow => 'A',
                Decision::Ask => '?',
                Decision::Deny => 'D',
            })
            .collect()
    };
    let actual: Vec<_> = policies.iter().map(verdicts).collect();
    assert_eq!(
        actual,
        [
            "AAAAAAAAAAAAAAAAAAAAAAAAAADD",
            "DDDDDD????????????????????DD",
            "AAADAADDAAAAAAAAAAAAAAAAAADD",
            "ADDADDAADDDDAAAAAAAAAAAAAADD",
            "D?????DDDDDDDDDDDDDDDDDDDDDD",
            "A?DDD?AAAAAAAAAAAAAAAAAAAADD",
            "DDDDDDDDADADDDDDDDDDDDDDDDDD",
            "DDAADDDDDDDDDDDDDDDDDDDDDDDD",
            "DDDDDDDDDDDDDDDDDDDDDDDDDDAD",
            "AAAAAAAAAAAAAAAAAAAAAAAAAADD",
            "DD??DDDDAADDADADADADDDA?ADDD",
            "DD??DDDDAADDADADADADDDA?ADDD",
            "DD??DDDDAADDADADADADDDA?ADDD",
        ]
    );
    // Cover both orders of every intersection, including opposite delivery
    // restrictions, extension admission and the advertised tool inventory.
    use sha2::{Digest, Sha256};
    let mut matrix = Sha256::new();
    for driver in &policies {
        for session in &policies {
            let effective = driver.intersect(session);
            matrix.update(verdicts(&effective));
            for (tool, _) in &calls {
                matrix.update([u8::from(effective.listable(tool))]);
            }
        }
    }
    assert_eq!(
        format!("{:x}", matrix.finalize()),
        "0e38559adfb58d033ef637dccd567bf401005dc957f05fe2a9850328f88478a5"
    );
}
