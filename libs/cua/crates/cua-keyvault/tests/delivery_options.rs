// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The user's [`DeliveryOptions`] reach the backend that delivers, and an
//! unsealed delivery over the relay is refused unless the user accepted it.

mod common;

use std::sync::{Arc, Mutex};

use common::FakeBackend;
use cua_keyvault::broker::{
    Backend, Broker, BrokerConfig, Captured, DeliveryOptions, DeliveryOutcome, FakePresence,
    ImportSpec, InitRequest, Inventory, RuleSpec, StageSink, Target, TeleportRequest,
};
use cua_keyvault::model::{ItemPolicy, PayloadEntry, RuleCaller};
use cua_keyvault::{CallerIdentity, Error, Result};

const STRICT: DeliveryOptions = DeliveryOptions {
    close_running_app: false,
    relay_plaintext_ack: false,
};
const ACK: DeliveryOptions = DeliveryOptions {
    close_running_app: false,
    relay_plaintext_ack: true,
};
const CLOSE: DeliveryOptions = DeliveryOptions {
    close_running_app: true,
    relay_plaintext_ack: false,
};

fn refused() -> Error {
    Error::Backend("not sealed (test)".into())
}

/// A backend without the options, whose Spaces are all behind the relay and
/// cannot take a sealed delivery.
#[derive(Default)]
struct WithoutOptions(FakeBackend);

#[async_trait::async_trait]
impl Backend for WithoutOptions {
    fn resolve_target(&self, name: &str) -> Result<String> {
        self.0.resolve_target(name)
    }
    fn inventory(&self, app: &str, profile: Option<&str>) -> Result<Inventory> {
        self.0.inventory(app, profile)
    }
    fn capture(&self, spec: &ImportSpec) -> Result<Vec<Captured>> {
        self.0.capture(spec)
    }
    async fn deliver(
        &self,
        _target: &Target,
        _provider_id: &str,
        _scope: &str,
        _entries: Vec<PayloadEntry>,
        _expires_ms: u64,
    ) -> Result<DeliveryOutcome> {
        Err(refused())
    }
    async fn wipe(&self, target: &str, id: Option<&str>, import: &str) -> Result<Vec<String>> {
        self.0.wipe(target, id, import).await
    }
}

/// The same Spaces, behind a backend that honors the options.
#[derive(Default)]
struct WithOptions {
    base: WithoutOptions,
    /// (launch, options) of each delivery asked for.
    seen: Mutex<Vec<(bool, DeliveryOptions)>>,
}

#[async_trait::async_trait]
impl Backend for WithOptions {
    fn resolve_target(&self, name: &str) -> Result<String> {
        self.base.resolve_target(name)
    }
    fn inventory(&self, app: &str, profile: Option<&str>) -> Result<Inventory> {
        self.base.inventory(app, profile)
    }
    fn capture(&self, spec: &ImportSpec) -> Result<Vec<Captured>> {
        self.base.capture(spec)
    }
    async fn deliver(
        &self,
        _target: &Target,
        _provider_id: &str,
        _scope: &str,
        _entries: Vec<PayloadEntry>,
        _expires_ms: u64,
    ) -> Result<DeliveryOutcome> {
        Err(refused())
    }
    async fn deliver_with_options(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        _stage: StageSink,
        launch: bool,
        options: DeliveryOptions,
    ) -> Result<DeliveryOutcome> {
        self.seen.lock().unwrap().push((launch, options));
        if !options.relay_plaintext_ack {
            return Err(refused());
        }
        self.base
            .0
            .deliver(target, provider_id, scope, entries, expires_ms)
            .await
    }
    async fn wipe(&self, target: &str, id: Option<&str>, import: &str) -> Result<Vec<String>> {
        self.base.wipe(target, id, import).await
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    broker: Broker,
    presence: Arc<FakePresence>,
    cua: CallerIdentity,
}

async fn rig(backend: Arc<dyn Backend>) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let presence = Arc::new(FakePresence::new(true));
    let broker = Broker::new(
        BrokerConfig {
            dir: dir.path().join("keyvault"),
            keychain_path: None,
            os_protector: false,
        },
        backend,
        presence.clone(),
    )
    .unwrap();
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let init = InitRequest {
        passphrase: Some("correct horse battery".into()),
        ..Default::default()
    };
    broker.init(&cua, init).await.unwrap();
    Rig {
        _dir: dir,
        broker,
        presence,
        cua,
    }
}

fn one_file() -> ImportSpec {
    ImportSpec {
        app: "slack".into(),
        whole_app: true,
        paths: Some(vec!["app/session.json".into()]),
        ..Default::default()
    }
}

/// Saves the item, then returns a request that sends it.
async fn saved(r: &Rig) -> TeleportRequest {
    r.broker.import(&r.cua, one_file()).await.unwrap();
    let id = r.broker.list_items(&r.cua, 0, 1).await.unwrap().items[0]
        .id
        .clone();
    TeleportRequest {
        items: vec![id],
        target: "dev-1".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn both_ways_to_send_hand_the_options_to_the_backend() {
    let backend = Arc::new(WithOptions::default());
    let r = rig(backend.clone()).await;
    for options in [STRICT, CLOSE, ACK] {
        let sent = r
            .broker
            .import_and_teleport_with_options(
                &r.cua,
                one_file(),
                "dev-1".into(),
                true,
                true,
                options,
                None,
            )
            .await;
        assert_eq!(sent.is_ok(), options.relay_plaintext_ack, "{options:?}");
    }
    let req = saved(&r).await;
    for options in [STRICT, CLOSE, ACK] {
        let sent = r
            .broker
            .teleport_with_options(&r.cua, req.clone(), options)
            .await;
        assert_eq!(sent.is_ok(), options.relay_plaintext_ack, "{options:?}");
    }
    // A request that says nothing is the strict one.
    r.broker.teleport(&r.cua, req).await.unwrap_err();
    assert_eq!(
        *backend.seen.lock().unwrap(),
        [
            (true, STRICT),
            (true, CLOSE),
            (true, ACK),
            (false, STRICT),
            (false, CLOSE),
            (false, ACK),
            (false, STRICT),
        ]
    );
}

#[tokio::test]
async fn a_backend_without_the_options_still_refuses() {
    let r = rig(Arc::new(WithoutOptions::default())).await;
    let req = saved(&r).await;
    for launch in [false, true] {
        let req = TeleportRequest {
            launch,
            ..req.clone()
        };
        r.broker
            .teleport_with_options(&r.cua, req, ACK)
            .await
            .unwrap_err();
    }
    assert!(r.broker.list_deliveries(&r.cua).await.unwrap().is_empty());
}

/// A rule lets a caller send without asking. It never answers for the user
/// about the relay: that delivery asks, and a declined one sends nothing.
#[tokio::test]
async fn a_rule_does_not_skip_the_question_about_the_relay() {
    let backend = Arc::new(WithOptions::default());
    let r = rig(backend.clone()).await;
    let req = saved(&r).await;
    let open = ItemPolicy {
        unattended: true,
        ..Default::default()
    };
    r.broker
        .set_item_policy(&r.cua, &req.items[0], open)
        .await
        .unwrap();
    r.broker.remember_caller(&r.cua).await;
    let rule = RuleSpec {
        items: req.items.clone(),
        targets: vec!["dev-1".into()],
        callers: vec![RuleCaller {
            fp: r.cua.fingerprint(),
            display: String::new(),
        }],
        duration_secs: Some(3600),
        note: String::new(),
    };
    r.broker.add_rule(&r.cua, rule).await.unwrap();

    r.presence.set(false);
    // The rule sends without asking (this Space then refuses it).
    r.broker.teleport(&r.cua, req.clone()).await.unwrap_err();
    assert_eq!(backend.seen.lock().unwrap().len(), 1);
    let asked = r.presence.asked.lock().unwrap().len();
    let err = r
        .broker
        .teleport_with_options(&r.cua, req, ACK)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::PresenceFailed(_)), "{err:?}");
    assert_eq!(r.presence.asked.lock().unwrap().len(), asked + 1);
    assert_eq!(backend.seen.lock().unwrap().len(), 1, "nothing was sent");
}
