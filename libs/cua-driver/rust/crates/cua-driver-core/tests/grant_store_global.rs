// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! End-to-end check of the process-global grant store in an isolated test binary
//! so unit tests in `cua-driver-core` never observe mutated global grants.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use cua_driver_core::authorization::{
    active_grants, active_grants_from_status, active_launch_grants, configure_launch_grants,
    grant_covers_product, grant_live_authorization, has_any_active_grant, launch_grant_enabled,
    register_scoped_grant_change_hook, revoke_all_grants, revoke_grant, status_json, GrantScope,
    GrantSource,
};
use cua_driver_core::browser::BrowserProduct;

#[test]
fn global_grant_store_lifecycle_and_status_snapshot() {
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let hook_calls_ref = hook_calls.clone();
    let _guard = register_scoped_grant_change_hook(move || {
        // Must not deadlock when reading the store inside a hook.
        let _ = active_grants();
        hook_calls_ref.fetch_add(1, Ordering::SeqCst);
    });

    assert!(active_grants().is_empty());
    assert!(active_launch_grants().is_empty());
    assert!(!launch_grant_enabled("existing_profile"));

    // Startup grant is single-init and shows up in both launch_grants and active_grants.
    configure_launch_grants(&["existing-profile".to_owned()]).unwrap();
    assert!(configure_launch_grants(&[]).is_err());
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert!(launch_grant_enabled("existing_profile"));
    assert_eq!(active_launch_grants(), vec!["existing_profile".to_owned()]);
    let status = status_json();
    assert_eq!(
        status["launch_grants"],
        serde_json::json!(["existing_profile"])
    );
    let parsed = active_grants_from_status(&status).expect("active_grants array");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].scope, "all");
    assert_eq!(parsed[0].source, GrantSource::Startup);

    // Revoking a single product against `all` fails cleanly.
    let chrome = BTreeSet::from([BrowserProduct::GoogleChrome]);
    assert!(revoke_grant("existing-profile", Some(&chrome)).is_err());

    // Revoking all clears the grant.
    assert_eq!(revoke_all_grants(), 1);
    assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
    assert!(!has_any_active_grant("existing_profile"));

    // Scoped live grant is omitted from legacy `launch_grants` and fails closed on `None`.
    let live = grant_live_authorization(
        "existing-profile",
        GrantScope::Products(chrome.clone()),
        Some(Duration::from_secs(300)),
    )
    .unwrap();
    assert_eq!(live.scope, "products");
    assert_eq!(live.products, vec!["chrome".to_owned()]);
    assert_eq!(live.source, GrantSource::Live);
    assert!(live.expires_in_seconds.is_some());
    assert!(active_launch_grants().is_empty());
    assert!(!launch_grant_enabled("existing_profile"));
    assert!(has_any_active_grant("existing_profile"));
    assert!(!grant_covers_product("existing_profile", None));
    assert!(grant_covers_product(
        "existing_profile",
        Some(BrowserProduct::GoogleChrome)
    ));
    assert!(!grant_covers_product(
        "existing_profile",
        Some(BrowserProduct::Brave)
    ));

    // Scoped revoke removes Chrome cleanly.
    assert_eq!(revoke_grant("existing-profile", Some(&chrome)).unwrap(), 1);
    assert!(!has_any_active_grant("existing_profile"));
}
