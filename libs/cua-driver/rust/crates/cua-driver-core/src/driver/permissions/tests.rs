// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    command::Pixels,
    driver::Driver,
    protocol::ToolResult,
    restrictions::{Decision, Rule, UserFloor},
    wire::{Bound, ConsentAction, ConsentRequest, ProviderDecision, ToolDef},
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use tokio::sync::Notify;
type Fake = crate::engine::observe::window::tests::Fake<'l'>;

#[derive(Default)]
struct Host {
    prompts: AtomicUsize,
    dispatched: AtomicUsize,
    entered: Notify,
    answer: Notify,
    once: bool,
    ttl_ms: Option<u64>,
}

#[async_trait::async_trait]
impl ProtectedConsentProvider for Host {
    fn provider_id(&self) -> &'static str {
        "test"
    }

    async fn request_consent(&self, request: &ConsentRequest) -> Result<ProviderDecision, String> {
        self.prompts.fetch_add(1, SeqCst);
        self.entered.notify_one();
        self.answer.notified().await;
        Ok(ProviderDecision {
            action: if self.once {
                ConsentAction::AllowOnce
            } else {
                ConsentAction::AllowFor {
                    ttl_ms: self.ttl_ms.unwrap_or(60_000),
                }
            },
            request_digest: request.request_digest.clone(),
        })
    }
}

fn policy(decision: Decision) -> Policy {
    Policy {
        rules: vec![Rule::new("probe", decision)],
        ..Default::default()
    }
}

fn driver(host: Arc<Host>, user: UserFloor) -> Arc<Driver<Fake>> {
    let mut driver = Driver::new(Fake::default(), Restrictions::default());
    driver.user_floor = Arc::new(user);
    driver.services.provider = Some(host.clone());
    driver.services.register_handler(
        ToolDef {
            name: "probe".into(),
            description: String::new(),
            input_schema: json!({"type":"object"}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        move |_| {
            host.dispatched.fetch_add(1, SeqCst);
            async { ToolResult::text("ran") }
        },
    );
    Arc::new(driver)
}

async fn invoke(session: &Session<Fake>) -> ToolResult {
    session
        .invoke("probe", json!({}), Pixels::Screenshot, false)
        .await
}

fn denied(result: ToolResult) {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    assert_eq!(
        result.structured_content.unwrap()["refusal"]["code"],
        "permission_denied"
    );
}

fn grants(session: &Session<Fake>) -> usize {
    session.life.state.lock().unwrap().grants.approvals.len()
}

#[tokio::test]
async fn stop_replacement_and_expiry_revoke_outstanding_asks_before_dispatch() {
    for stop in ["stop", "replace", "expiry"] {
        let host = Arc::new(Host::default());
        let session = driver(host.clone(), UserFloor::default()).session(Default::default());
        let mut ask = policy(Decision::Ask);
        if stop == "expiry" {
            ask.ttl = Some(Duration::from_millis(100));
        }
        session.set_policy(ask.clone()).unwrap();
        let client = session.clone();
        let task = tokio::spawn(async move { invoke(&client).await });
        host.entered.notified().await;
        match stop {
            "stop" => session.end(),
            "replace" => session.set_policy(ask).unwrap(), // Even an identical document revokes.
            _ => (),
        }
        denied(
            tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(host.dispatched.load(SeqCst), 0);
        assert_eq!(grants(&session), 0);
        if stop == "stop" {
            assert!(session.life.finished());
        }
    }
}

#[tokio::test]
async fn local_file_edits_recheck_pending_asks_and_revoke_every_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    let allow = r#"{"default_decision":"allow"}"#;
    std::fs::write(&path, allow).unwrap();
    let host = Arc::new(Host::default());
    let driver = driver(host.clone(), UserFloor::at(&path));
    let first = driver.session(policy(Decision::Ask).into());
    let second = driver.session(policy(Decision::Ask).into());
    host.answer.notify_one();
    assert_ne!(invoke(&first).await.is_error, Some(true));
    assert_ne!(invoke(&first).await.is_error, Some(true));
    assert_eq!(grants(&first), 1);
    assert_eq!(host.prompts.load(SeqCst), 1);
    host.entered.notified().await;
    let client = second.clone();
    let in_flight = tokio::spawn(async move { invoke(&client).await });
    host.entered.notified().await;
    std::fs::write(&path, r#"{"default_decision":"deny" }"#).unwrap();
    host.answer.notify_one();
    denied(in_flight.await.unwrap());
    assert_eq!(host.prompts.load(SeqCst), 2);
    assert_eq!(host.dispatched.load(SeqCst), 2);
    assert_eq!(grants(&first) + grants(&second), 0);
    first.set_policy(policy(Decision::Allow)).unwrap();
    denied(invoke(&first).await);
    for broken in ["", "{}", r#"{"default_decision":"allow",}"#] {
        std::fs::write(&path, broken).unwrap();
        denied(invoke(&first).await);
    }
    std::fs::remove_file(&path).unwrap();
    denied(invoke(&first).await);
    std::fs::write(&path, allow).unwrap();
    assert_ne!(invoke(&first).await.is_error, Some(true));
}

#[tokio::test]
async fn allow_once_never_enters_the_cache_and_live_idle_expiry_clears_it_without_a_call() {
    for once in [true, false] {
        let host = Arc::new(Host {
            once,
            ..Default::default()
        });
        let session = driver(host.clone(), UserFloor::default()).session(Default::default());
        let mut ask = policy(Decision::Ask);
        ask.idle_timeout = Some(Duration::from_millis(100));
        session.set_policy(ask).unwrap();
        for _ in 0..2 {
            host.answer.notify_one();
            assert_ne!(invoke(&session).await.is_error, Some(true));
        }
        assert_eq!(host.prompts.load(SeqCst), if once { 2 } else { 1 });
        assert_eq!(grants(&session), usize::from(!once));
        let mut revoked = session.life.state.lock().unwrap().grants.revocation();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), revoked.changed())
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(grants(&session), 0);
        denied(invoke(&session).await);
    }
}

#[tokio::test]
async fn grant_expiry_evicts_only_the_approval_and_initial_policy_expiry_revokes_the_session() {
    let host = Arc::new(Host {
        ttl_ms: Some(100),
        ..Default::default()
    });
    let driver = driver(host.clone(), UserFloor::default());
    let session = driver.session(policy(Decision::Ask).into());
    host.answer.notify_one();
    assert_ne!(invoke(&session).await.is_error, Some(true));
    assert_eq!(grants(&session), 1);
    // No more calls until the timer has removed the cached decision.
    tokio::time::timeout(Duration::from_secs(3), async {
        while grants(&session) != 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    host.answer.notify_one();
    assert_ne!(invoke(&session).await.is_error, Some(true));
    assert_eq!(host.prompts.load(SeqCst), 2);

    let mut initially_timed = policy(Decision::Ask);
    initially_timed.ttl = Some(Duration::from_millis(100));
    let timed = driver.session(initially_timed.into());
    let mut revoked = timed.life.state.lock().unwrap().grants.revocation();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), revoked.changed())
            .await
            .unwrap()
            .is_err()
    );
    denied(invoke(&timed).await);
    assert_eq!(host.prompts.load(SeqCst), 2);
    assert_eq!(host.dispatched.load(SeqCst), 2);
}
