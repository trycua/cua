// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_sdk::{AskReply, AskRequest, CuaDriver, DriverError, PermissionUI};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::Notify;

// Exercise the approval path without waiting for desktop or session-bus probes.
const ASK: &str = r#"{"rules":[{"tool":"get_config","decision":"ask"}]}"#;

#[derive(Clone, Default)]
struct Host {
    asked: Arc<AtomicUsize>,
    entered: Arc<Notify>,
    ready: Arc<Notify>,
}

#[async_trait::async_trait]
impl PermissionUI for Host {
    async fn show_prompt(&self, request: AskRequest) -> AskReply {
        assert_eq!(request.tool, "get_config");
        self.entered.notify_one();
        match self.asked.fetch_add(1, Ordering::SeqCst) {
            0 => self.ready.notified().await,
            1 => return AskReply::AllowOnce,
            2 => {}
            _ => return AskReply::Deny,
        }
        AskReply::AllowFor { ttl_ms: 30_000 }
    }
}

#[tokio::test]
async fn changing_a_policy_during_an_ask_neither_executes_nor_caches_the_reply() {
    let host = Host::default();
    let driver =
        CuaDriver::create_with_permission_ui(Some(Box::new(host.clone())), None, None).unwrap();
    driver.set_policy(ASK.into()).await.unwrap();
    let call = || driver.call_tool("get_config".into(), "{}".into());
    let replace = async {
        host.entered.notified().await;
        driver.set_policy(ASK.into()).await.unwrap();
        host.ready.notify_one();
    };
    let (stale, ()) = tokio::join!(call(), replace);
    assert_eq!(
        stale.unwrap().error_code.as_deref(),
        Some("permission_denied")
    );
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 0);
    assert!(!call().await.unwrap().is_error);
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 0);
    assert!(!call().await.unwrap().is_error);
    assert!(!call().await.unwrap().is_error);
    assert_eq!(host.asked.load(Ordering::SeqCst), 3);
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 1);
    assert!(matches!(
        driver.set_policy("{}".into()).await,
        Err(DriverError::Configuration { .. })
    ));
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 1);
    driver.set_policy(ASK.into()).await.unwrap();
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 0);
    assert_eq!(
        call().await.unwrap().error_code.as_deref(),
        Some("authorization_required")
    );
    driver.shutdown().await.unwrap();
}

#[tokio::test]
async fn no_ui_fails_closed_and_managed_rules_survive_replacement() {
    use cua_driver_sdk::DriverHostOptions;
    let driver = CuaDriver::try_create_for_host(DriverHostOptions {
        managed_floor: Some(cua_driver_core::Policy::parse(ASK).unwrap()),
        ..DriverHostOptions::embedded()
    })
    .unwrap();
    driver
        .set_policy(r#"{"rules":[{"tool":"*","decision":"allow"}]}"#.into())
        .await
        .unwrap();
    for (tool, code) in [
        ("get_config", "authorization_required"),
        ("list_windows", "permission_denied"),
    ] {
        let result = driver.call_tool(tool.into(), "{}".into()).await.unwrap();
        assert_eq!(result.error_code.as_deref(), Some(code));
    }
}

#[tokio::test]
async fn idle_deadline_clears_timed_approval_before_status_or_reuse() {
    let host = Host::default();
    host.asked.store(2, Ordering::SeqCst);
    let driver = CuaDriver::create_with_permission_ui(Some(Box::new(host)), None, None).unwrap();
    driver
        .set_policy(r#"{"idle_timeout":1,"rules":[{"tool":"get_config","decision":"ask"}]}"#.into())
        .await
        .unwrap();
    let call = || driver.call_tool("get_config".into(), "{}".into());
    assert!(!call().await.unwrap().is_error);
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 1);
    tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
    assert_eq!(driver.daemon_status().await.unwrap().grant_count, 0);
    assert_eq!(
        call().await.unwrap().error_code.as_deref(),
        Some("authorization_required")
    );
    driver.shutdown().await.unwrap();
    assert!(matches!(
        driver.set_policy(ASK.into()).await,
        Err(DriverError::Shutdown)
    ));
    assert!(matches!(
        driver.daemon_status().await,
        Err(DriverError::Shutdown)
    ));
}
