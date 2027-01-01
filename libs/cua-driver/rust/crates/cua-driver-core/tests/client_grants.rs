// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    browser::BrowserProduct,
    driver::Permissions,
    policy::{GrantScope, GrantSource},
    Decision, Policy, Rule,
};
use std::{collections::BTreeSet, time::Duration};

#[test]
fn lifetime_and_scope_follow_the_connection_and_policy() {
    let driver = Permissions::default();
    let a = driver.client(Some("control-a"));
    let b = driver.client(Some("control-b"));
    let chrome = BrowserProduct::GoogleChrome;
    let products = BTreeSet::from([chrome]);
    let status = a
        .grant(
            GrantScope::Products(products.clone()),
            Some(Duration::from_secs(300)),
            GrantSource::Live,
        )
        .unwrap();
    assert_eq!(status.products, ["chrome"]);
    assert_eq!(status.source, GrantSource::Live);
    assert!(status.expires_in_seconds.is_some());
    assert!(a.covers(Some(chrome)));
    assert!(!a.covers(Some(BrowserProduct::Brave)));
    assert!(!b.covers(Some(chrome)));
    assert_eq!(
        driver.operator_client().unwrap_err(),
        "live grants require exactly one connected client"
    );
    b.grant(GrantScope::All, None, GrantSource::Live).unwrap();
    assert_eq!(b.revoke(Some(&products)).unwrap_err(),"cannot revoke specific browsers while an 'all' grant is active; revoke the 'all' grant first");
    a.set_policy(Policy::allow_all());
    assert!(a.active_grants().is_empty());
    assert_eq!(b.grant_count(), 1);
    driver.disconnect("control-b");
    assert!(b.active_grants().is_empty());
    assert!(driver.client(Some("control-b")).active_grants().is_empty());
}

#[test]
fn startup_grants_are_copied_once_and_revocable() {
    let driver = Permissions::default();
    driver.launch_grant();
    let a = driver.client(Some("control-a"));
    assert_eq!(a.active_grants()[0].source, GrantSource::Startup);
    a.set_policy(Policy::allow_all());
    assert_eq!(driver.client(Some("control-a")).grant_count(), 0);
    driver.revoke(None).unwrap();
    assert_eq!(driver.client(Some("control-b")).grant_count(), 0);
}

#[test]
fn decisions_are_ordered_per_document_and_combined_at_the_strictest_level() {
    use Decision::{Allow, Ask, Deny};
    let policy = |decision| Policy::new(vec![Rule::new("click", decision)]);
    for managed in [Allow, Ask, Deny] {
        for floor in [Allow, Ask, Deny] {
            let driver = Permissions::new(policy(managed), policy(floor), None);
            for client in [Allow, Ask, Deny] {
                driver.local.set_policy(policy(client));
                let view = driver.policies(&driver.local);
                assert_eq!(
                    view.decision("click", &serde_json::json!({})),
                    managed.max(floor).max(client)
                );
                assert_eq!(view.decision("hover", &serde_json::json!({})), Deny);
            }
        }
    }
}

#[test]
fn the_first_matching_rule_decides_with_delivery_and_argument_constraints() {
    use serde_json::json;
    let policy=Policy::parse(r#"{"rules":[
        {"tool":"click","delivery":"foreground","decision":"deny"},
        {"tool":"click","delivery":"background","constraints":{"pid":{"allowed":[42]}},"decision":"ask"},
        {"tool":"click","decision":"allow"},
        {"tool":"*","decision":"deny"}
    ]}"#).unwrap();
    assert_eq!(
        policy.decision("click", &json!({"pid":42,"delivery_mode":"foreground"})),
        Decision::Deny
    );
    assert_eq!(
        policy.decision("click", &json!({"pid":42,"delivery_mode":"background"})),
        Decision::Ask
    );
    assert_eq!(
        policy.decision("click", &json!({"pid":43,"delivery_mode":"background"})),
        Decision::Allow
    );
    assert_eq!(policy.decision("list_apps", &json!({})), Decision::Deny);
    assert!(policy.listable("click"));
    assert!(!policy.listable("list_apps"));
}

#[test]
fn invalid_rules_never_degrade_to_a_broader_match() {
    for (source, reason) in [
        (r#"{}"#, "missing field"),
        (r#"{"rules":[],"extra":true}"#, "unknown field"),
        (
            r#"{"rules":[{"tool":"*","deliVery":"background","decision":"allow"}]}"#,
            "unknown field",
        ),
        (
            r#"{"rules":[{"tool":"click","delivery":"sometimes","decision":"allow"}]}"#,
            "unknown variant",
        ),
        (
            r#"{"rules":[{"tool":"click","decision":"allow","constraints":{"pid":{}}}]}"#,
            "invalid policy",
        ),
        (r#"{"rules":[],"ttl":0}"#, "invalid policy"),
        (r#"{"rules":[],"idle_timeout":0}"#, "invalid policy"),
        (r#"{"rules":[],"excluded_apps":{}}"#, "empty excluded_apps"),
    ] {
        assert!(
            Policy::parse(source).unwrap_err().contains(reason),
            "{source}"
        );
    }
}
