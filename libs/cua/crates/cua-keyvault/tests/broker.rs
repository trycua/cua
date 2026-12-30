// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Broker behaviour end to end, with a fake capture/delivery backend and a
//! fake presence gate. Nothing touches the real machine: the vault lives in
//! a temp dir and uses passphrase protectors.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_keyvault::broker::{
    AccessRequest, ApproveOptions, Backend, Broker, BrokerConfig, Captured, Decision,
    DeliveryOutcome, FakePresence, ImportSpec, InitRequest, Inventory, PasswordImportSpec,
    RuleSpec, Selector, SiteChoice, Target, TargetEnd, TeleportRequest, TeleportStage,
    UnlockRequest, VerifyPassphraseRequest,
};
use cua_keyvault::model::{
    ItemKind, ItemMeta, ItemPolicy, LoginRecord, NO_EXPIRY, PayloadEntry, RuleCaller,
};
use cua_keyvault::protector::ProtectorKind;
use cua_keyvault::record::{self, CookieRecord};
use cua_keyvault::{CallerIdentity, Error, Signing};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Default)]
#[allow(clippy::type_complexity)]
struct FakeBackend {
    delivered: Mutex<Vec<(String, String, Vec<String>, u64)>>,
    /// The cookie hosts each delivery carried (from its `cookies.json`).
    delivered_hosts: Mutex<Vec<Vec<String>>>,
    wiped: Mutex<Vec<(String, String)>>,
    /// The instance id each delivery was bound to.
    bound: Mutex<Vec<String>>,
    /// Providers whose delivery fails.
    refuse: Mutex<Vec<String>>,
    notified: Mutex<Vec<String>>,
    /// The `launch` flag of every launching delivery.
    launches: Mutex<Vec<bool>>,
    captures: Mutex<Vec<ImportSpec>>,
    /// Makes the next Firefox capture say it started, then wait until the
    /// other sender is dropped.
    hold: Mutex<Option<(UnboundedSender<()>, std::sync::mpsc::Receiver<()>)>>,
    /// The browser's cookies have another value since.
    rotated: Mutex<bool>,
    /// Runs once while the next delivery is on its way.
    midway: Mutex<Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>>,
    /// Runs once during the next wipe.
    while_wiping: Mutex<Option<std::pin::Pin<Box<dyn Future<Output = ()> + Send>>>>,
    /// Makes every wipe fail as if the Space did not answer.
    wipe_fails: Mutex<bool>,
    /// Makes every wipe fail like a removed Space or an expired import.
    wipe_gone: Mutex<bool>,
    /// Name -> immutable Space id. A name absent here resolves to a stable
    /// `sandbox-<name>`; a test can insert a new id to model a rename or a
    /// re-created Space (red-team F1).
    target_ids: Mutex<std::collections::HashMap<String, String>>,
}

impl FakeBackend {
    /// Repoints a name at a different immutable id (an attacker deleting and
    /// re-creating a Space under the same name).
    fn rebind(&self, name: &str, id: &str) {
        self.target_ids
            .lock()
            .unwrap()
            .insert(name.to_string(), id.to_string());
    }
}

fn cap(n: record::NewRecord, app: &str) -> Captured {
    let (mut meta, payload) = n.into_item(app, app, "Default", "full");
    meta.session = true;
    Captured { meta, payload }
}

/// One cookie of `site`.
fn cookie_item(app: &str, site: &str, name: &str, value: &[u8]) -> Captured {
    cap(
        record::cookie_record(&CookieRecord {
            creation_utc: None,
            expires_utc: 0,
            host_key: format!(".{site}"),
            http_only: true,
            last_update_utc: None,
            name: name.into(),
            partition_key: None,
            last_access_utc: None,
            source_type: None,
            has_cross_site_ancestor: None,
            path: "/".into(),
            priority: None,
            same_site: 1,
            secure: true,
            source_port: None,
            source_scheme: None,
            value: value.to_vec(),
        })
        .unwrap(),
        app,
    )
}

fn file_item(app: &str, path: &str) -> Captured {
    cap(
        record::file_record(path, 0o600, b"FILE-SECRET").unwrap(),
        app,
    )
}

fn password_item(app: &str, site: &str, user: &str) -> Captured {
    cap(
        record::password_record(&LoginRecord {
            origin: format!("https://{site}"),
            username: user.into(),
            password: "PW-SECRET".into(),
        })
        .unwrap(),
        app,
    )
}

#[async_trait::async_trait]
impl Backend for FakeBackend {
    fn resolve_target(&self, name: &str) -> cua_keyvault::Result<String> {
        Ok(self
            .target_ids
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_else(|| format!("sandbox-{name}")))
    }

    fn inventory(&self, app: &str, _profile: Option<&str>) -> cua_keyvault::Result<Inventory> {
        Ok(Inventory {
            provider_id: app.into(),
            app_display: app.into(),
            profile: None,
            domains: vec![cua_keyvault::broker::DomainInventory {
                domain: "github.com".into(),
                cookies: 2,
                ..Default::default()
            }],
            notes: vec![],
        })
    }

    fn capture(&self, spec: &ImportSpec) -> cua_keyvault::Result<Vec<Captured>> {
        self.captures.lock().unwrap().push(spec.clone());
        if spec.app == "firefox" {
            let hold = self.hold.lock().unwrap().take();
            if let Some((started, release)) = hold {
                started.send(()).unwrap();
                let _ = release.recv();
            }
        }
        let mut out = Vec::new();
        for s in &spec.sites {
            let value: &[u8] = if *self.rotated.lock().unwrap() {
                b"ROTATED-SECRET"
            } else {
                b"FIXTURE-SECRET"
            };
            out.push(cookie_item(&spec.app, &s.site, "user_session", value));
            if s.include_passwords {
                out.push(password_item(&spec.app, &s.site, "octo"));
            }
        }
        if spec.whole_app {
            for p in spec
                .paths
                .clone()
                .unwrap_or_else(|| vec!["app/session.json".into()])
            {
                out.push(file_item(&spec.app, &p));
            }
        }
        Ok(out)
    }

    async fn deliver(
        &self,
        target: &Target,
        provider_id: &str,
        _scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
    ) -> cua_keyvault::Result<DeliveryOutcome> {
        let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
        let hosts: Vec<String> = entries
            .iter()
            .filter(|e| e.rel_path == record::COOKIES_ENTRY)
            .flat_map(|e| {
                use base64::Engine as _;
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(&e.data)
                    .unwrap();
                let rows: Vec<serde_json::Value> = serde_json::from_slice(&raw).unwrap();
                rows.iter()
                    .map(|r| r["host_key"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        self.delivered_hosts.lock().unwrap().push(hosts);
        let midway = self.midway.lock().unwrap().take();
        if let Some(act) = midway {
            act.await;
        }
        if self.refuse.lock().unwrap().iter().any(|p| p == provider_id) {
            return Err(Error::Backend("refused (test)".into()));
        }
        self.bound.lock().unwrap().push(target.id.clone());
        let mut d = self.delivered.lock().unwrap();
        d.push((
            target.name.clone(),
            provider_id.into(),
            paths.clone(),
            expires_ms,
        ));
        Ok(DeliveryOutcome {
            import_id: format!("imp-{}", d.len()),
            imported: paths,
            skipped: vec![],
            launched: false,
        })
    }

    async fn deliver_with_progress(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: cua_keyvault::broker::StageSink,
    ) -> cua_keyvault::Result<DeliveryOutcome> {
        stage(TeleportStage::Packing);
        stage(TeleportStage::Uploading { done: 0, total: 8 });
        stage(TeleportStage::Uploading { done: 8, total: 8 });
        stage(TeleportStage::Importing);
        self.deliver(target, provider_id, scope, entries, expires_ms)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_launching(
        &self,
        target: &Target,
        provider_id: &str,
        scope: &str,
        entries: Vec<PayloadEntry>,
        expires_ms: u64,
        stage: cua_keyvault::broker::StageSink,
        launch: bool,
    ) -> cua_keyvault::Result<DeliveryOutcome> {
        self.launches.lock().unwrap().push(launch);
        let mut out = self
            .deliver_with_progress(target, provider_id, scope, entries, expires_ms, stage)
            .await?;
        out.launched = launch;
        Ok(out)
    }

    async fn wipe(
        &self,
        target: &str,
        _: Option<&str>,
        import_id: &str,
    ) -> cua_keyvault::Result<Vec<String>> {
        let act = self.while_wiping.lock().unwrap().take();
        if let Some(act) = act {
            act.await;
        }
        if *self.wipe_fails.lock().unwrap() {
            return Err(Error::Backend("no answer (test)".into()));
        }
        if *self.wipe_gone.lock().unwrap() {
            return Err(Error::NotFound(format!("Space {target:?}")));
        }
        self.wiped
            .lock()
            .unwrap()
            .push((target.into(), import_id.into()));
        Ok(vec![])
    }

    fn notify_consent(&self, pending: &cua_keyvault::broker::PendingView) {
        self.notified.lock().unwrap().push(pending.id.clone());
    }
}

struct Rig {
    _dir: tempfile::TempDir,
    broker: Broker,
    backend: Arc<FakeBackend>,
    presence: Arc<FakePresence>,
    cua: CallerIdentity,
    koala: CallerIdentity,
    evil: CallerIdentity,
}

async fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(FakeBackend::default());
    let presence = Arc::new(FakePresence::new(true));
    let broker = Broker::new(
        BrokerConfig {
            dir: dir.path().join("keyvault"),
            keychain_path: None,
            os_protector: false,
        },
        backend.clone(),
        presence.clone(),
    )
    .unwrap();
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let koala = CallerIdentity::for_tests("com.example.koalabot", false);
    let evil = CallerIdentity::for_tests("com.example.evil", false);
    broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("correct horse battery".into()),
                recovery_key: true,
            },
        )
        .await
        .unwrap();
    Rig {
        _dir: dir,
        broker,
        backend,
        presence,
        cua,
        koala,
        evil,
    }
}

/// Every item, with names visible (opens the browse window).
async fn all_items(r: &Rig) -> Vec<ItemMeta> {
    r.broker.browse(&r.cua).await.unwrap();
    r.broker.list_items(&r.cua, 0, 1000).await.unwrap().items
}

/// Imports `sites` and returns their cookie items, in site order.
async fn import_sites(r: &Rig, sites: &[&str]) -> Vec<ItemMeta> {
    r.broker
        .import(
            &r.cua,
            ImportSpec {
                app: "chrome".into(),
                sites: sites
                    .iter()
                    .map(|s| SiteChoice {
                        site: s.to_string(),
                        include_storage: false,
                        include_passwords: false,
                    })
                    .collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let items = all_items(r).await;
    sites
        .iter()
        .filter_map(|s| {
            items
                .iter()
                .find(|i| {
                    i.kind == ItemKind::Cookie
                        && i.domain.as_deref().map(|d| d.trim_start_matches('.')) == Some(*s)
                })
                .cloned()
        })
        .collect()
}

async fn grant(
    r: &Rig,
    caller: &CallerIdentity,
    site: &str,
    target: &str,
) -> (String, Vec<String>) {
    let pending = r
        .broker
        .request_access(
            caller,
            AccessRequest {
                selectors: vec![Selector::Site {
                    app: "chrome".into(),
                    site: site.into(),
                }],
                targets: vec![target.into()],
                uses: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    r.broker
        .approve(&r.cua, &pending.id, ApproveOptions::default())
        .await
        .unwrap();
    match r
        .broker
        .await_decision(caller, &pending.id, Duration::from_millis(10))
        .await
        .unwrap()
    {
        Decision::Granted { token, items, .. } => (token, items),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn third_parties_cannot_use_first_party_operations() {
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    for res in [
        r.broker.list_items(&r.koala, 0, 10).await.map(|_| ()),
        r.broker.list_pending(&r.koala).await.map(|_| ()),
        r.broker.set_disabled(&r.koala, false).await,
        r.broker.list_grants(&r.koala).await.map(|_| ()),
        r.broker.audit_tail(&r.koala, 10).await.map(|_| ()),
        r.broker
            .import(&r.koala, ImportSpec::default())
            .await
            .map(|_| ()),
    ] {
        assert!(matches!(res, Err(Error::Forbidden(_))), "{res:?}");
    }
    // A third party asking to approve its own request is refused.
    let p = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::Site {
                    app: "chrome".into(),
                    site: "github.com".into(),
                }],
                targets: vec!["dev-1".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r.broker
            .approve(&r.koala, &p.id, ApproveOptions::default())
            .await,
        Err(Error::Forbidden(_))
    ));
    // Status never leaks counts to third parties.
    let s = r.broker.status(&r.koala).await;
    assert_eq!((s.items, s.pending, s.caller_first_party), (0, 0, false));
    assert!(r.backend.notified.lock().unwrap().contains(&p.id));
}

#[tokio::test]
async fn consent_grants_a_caller_bound_scoped_token() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let github = items
        .iter()
        .find(|i| i.domain.as_deref() == Some(".github.com"))
        .unwrap();
    let gitlab = items
        .iter()
        .find(|i| i.domain.as_deref() == Some(".gitlab.com"))
        .unwrap();
    let (token, granted) = grant(&r, &r.koala, "github.com", "dev-1").await;
    assert_eq!(granted, vec![github.id.clone()]);
    let asked = r.presence.asked.lock().unwrap().clone();
    assert!(
        asked
            .iter()
            .any(|a| a.contains("com.example.koalabot") && a.contains("dev-1")),
        "the presence prompt names the verified caller and target: {asked:?}"
    );

    let req = |items: Vec<String>, target: &str| TeleportRequest {
        token: Some(token.clone()),
        items,
        target: target.into(),
        include_passwords: false,
        launch: false,
    };
    let out = r
        .broker
        .teleport(&r.koala, req(vec![github.id.clone()], "dev-1"))
        .await
        .unwrap();
    assert!(out.authority.starts_with("grant="));
    // Stolen by another app: bound to koalabot's fingerprint.
    assert!(matches!(
        r.broker
            .teleport(&r.evil, req(vec![github.id.clone()], "dev-1"))
            .await,
        Err(Error::Capability(_))
    ));
    // Another item or another target: out of scope.
    assert!(
        r.broker
            .teleport(&r.koala, req(vec![gitlab.id.clone()], "dev-1"))
            .await
            .is_err()
    );
    assert!(
        r.broker
            .teleport(&r.koala, req(vec![github.id.clone()], "prod"))
            .await
            .is_err()
    );
    // A forged or attenuated-then-edited token fails.
    let mut forged = token.clone();
    forged.pop();
    forged.push(if token.ends_with('A') { 'B' } else { 'A' });
    assert!(
        r.broker
            .teleport(
                &r.koala,
                TeleportRequest {
                    token: Some(forged),
                    items: vec![github.id.clone()],
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                }
            )
            .await
            .is_err()
    );
    // Without a token a third party gets nothing.
    assert!(matches!(
        r.broker
            .teleport(
                &r.koala,
                TeleportRequest {
                    token: None,
                    items: vec![github.id.clone()],
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                }
            )
            .await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn f1_grant_is_bound_to_the_immutable_target_id_not_the_name() {
    // Red-team F1: a grant to "dev-1" must fail closed once "dev-1" is deleted
    // and re-created (a new immutable id) under the same name, even though the
    // caller, item, target name, expiry and epoch all still match.
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    let (token, granted) = grant(&r, &r.koala, "github.com", "dev-1").await;
    let req = TeleportRequest {
        token: Some(token),
        items: granted.clone(),
        target: "dev-1".into(),
        include_passwords: false,
        launch: false,
    };
    // While the id is unchanged the token works.
    r.broker.teleport(&r.koala, req.clone()).await.unwrap();
    // The attacker re-points the name at a Space they control.
    r.backend.rebind("dev-1", "sandbox-ATTACKER");
    let err = r.broker.teleport(&r.koala, req).await.unwrap_err();
    assert!(
        matches!(err, Error::Capability(_)),
        "expected rebinding refusal, got {err:?}"
    );
    assert!(
        r.backend.delivered.lock().unwrap().len() == 1,
        "no delivery after rebinding"
    );
}

#[tokio::test]
async fn f1_unattended_rule_is_bound_to_the_immutable_target_id() {
    // Red-team F1 for the unattended path: a rule naming "dev-1" must not
    // deliver into a re-created "dev-1" with a different id.
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let id = items[0].id.clone();
    r.broker
        .set_item_policy(
            &r.cua,
            &id,
            ItemPolicy {
                unattended: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    r.broker.remember_caller(&r.koala).await;
    let rule = r
        .broker
        .add_rule(
            &r.cua,
            RuleSpec {
                items: vec![id.clone()],
                targets: vec!["dev-1".into()],
                callers: vec![RuleCaller {
                    fp: r.koala.fingerprint(),
                    display: String::new(),
                }],
                duration_secs: Some(3600),
                note: "nightly".into(),
            },
        )
        .await
        .unwrap();
    let req = TeleportRequest {
        token: None,
        items: vec![id],
        target: "dev-1".into(),
        include_passwords: false,
        launch: false,
    };
    let out = r.broker.teleport(&r.koala, req.clone()).await.unwrap();
    assert_eq!(out.authority, format!("rule={}", rule.id));
    // Re-create dev-1 under a new id: the rule must now refuse.
    r.backend.rebind("dev-1", "sandbox-ATTACKER");
    assert!(matches!(
        r.broker.teleport(&r.koala, req).await,
        Err(Error::Forbidden(_))
    ));
}

#[tokio::test]
async fn single_use_grants_and_other_callers_cannot_collect_decisions() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let p = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::Item {
                    id: items[0].id.clone(),
                }],
                targets: vec!["dev-1".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r.broker
            .await_decision(&r.koala, &p.id, Duration::from_millis(5))
            .await
            .unwrap(),
        Decision::Pending
    ));
    r.broker
        .approve(&r.cua, &p.id, ApproveOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        r.broker
            .await_decision(&r.evil, &p.id, Duration::from_millis(5))
            .await,
        Err(Error::Forbidden(_))
    ));
    let Decision::Granted { token, .. } = r
        .broker
        .await_decision(&r.koala, &p.id, Duration::from_millis(5))
        .await
        .unwrap()
    else {
        panic!()
    };
    let req = TeleportRequest {
        token: Some(token),
        items: vec![items[0].id.clone()],
        target: "dev-1".into(),
        include_passwords: false,
        launch: false,
    };
    r.broker.teleport(&r.koala, req.clone()).await.unwrap();
    // Default grants are single use.
    assert!(r.broker.teleport(&r.koala, req).await.is_err());
}

#[tokio::test]
async fn presence_is_required_to_expand_access() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    r.presence.set(false);
    assert!(matches!(
        import_sites_result(&r, "gitlab.com").await,
        Err(Error::PresenceFailed(_))
    ));
    let p = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::Item {
                    id: items[0].id.clone(),
                }],
                targets: vec!["dev-1".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        r.broker
            .approve(&r.cua, &p.id, ApproveOptions::default())
            .await,
        Err(Error::PresenceFailed(_))
    ));
    // Interactive first-party teleport also needs presence.
    assert!(matches!(
        r.broker
            .teleport(
                &r.cua,
                TeleportRequest {
                    token: None,
                    items: vec![items[0].id.clone()],
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                }
            )
            .await,
        Err(Error::PresenceFailed(_))
    ));
    assert!(r.backend.delivered.lock().unwrap().is_empty());
    // Contracting access never needs presence.
    r.broker.deny(&r.cua, &p.id).await.unwrap();
    r.broker.set_disabled(&r.cua, true).await.unwrap();
    // ...but turning the vault back on does.
    assert!(r.broker.set_disabled(&r.cua, false).await.is_err());
    // Passwords need the explicit second confirmation even with presence.
    r.presence.set(true);
    r.broker.set_disabled(&r.cua, false).await.unwrap();
    let err = r
        .broker
        .import(
            &r.cua,
            ImportSpec {
                app: "chrome".into(),
                sites: vec![SiteChoice {
                    site: "bank.example".into(),
                    include_storage: false,
                    include_passwords: true,
                }],
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("confirm_passwords"), "{err}");
}

/// An app waiting for the user's answer hears that there will be none, now
/// and not when its wait runs out.
#[tokio::test]
async fn the_kill_switch_answers_an_app_that_waits() {
    let r = rig().await;
    let ask = AccessRequest {
        selectors: vec![Selector::Site {
            app: "chrome".into(),
            site: "github.com".into(),
        }],
        targets: vec!["dev-1".into()],
        ..Default::default()
    };
    let p = r.broker.request_access(&r.koala, ask).await.unwrap();
    let wait = r
        .broker
        .await_decision(&r.koala, &p.id, Duration::from_secs(60));
    let turn_off = async {
        // The wait above is polled first, so it is waiting by now.
        tokio::task::yield_now().await;
        r.broker.set_disabled(&r.cua, true).await.unwrap();
    };
    let both = async { tokio::join!(wait, turn_off).0 };
    let answer = tokio::time::timeout(Duration::from_secs(10), both)
        .await
        .expect("still waiting for an answer that cannot come");
    assert!(
        matches!(&answer, Ok(Decision::Denied { reason }) if reason.contains("disabled")),
        "{answer:?}"
    );
}

async fn import_sites_result(
    r: &Rig,
    site: &str,
) -> cua_keyvault::Result<cua_keyvault::broker::ImportReport> {
    r.broker
        .import(
            &r.cua,
            ImportSpec {
                app: "chrome".into(),
                sites: vec![SiteChoice {
                    site: site.into(),
                    include_storage: false,
                    include_passwords: false,
                }],
                ..Default::default()
            },
        )
        .await
}

#[tokio::test]
async fn kill_switch_blocks_everything_and_kills_old_tokens() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let (token, _) = grant(&r, &r.koala, "github.com", "dev-1").await;
    r.broker.set_disabled(&r.cua, true).await.unwrap();
    let req = TeleportRequest {
        token: Some(token),
        items: vec![items[0].id.clone()],
        target: "dev-1".into(),
        include_passwords: false,
        launch: false,
    };
    assert!(matches!(
        r.broker.teleport(&r.koala, req.clone()).await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        r.broker
            .request_access(
                &r.koala,
                AccessRequest {
                    selectors: vec![Selector::Item {
                        id: items[0].id.clone()
                    }],
                    targets: vec!["dev-1".into()],
                    ..Default::default()
                }
            )
            .await,
        Err(Error::Disabled)
    ));
    assert!(matches!(
        import_sites_result(&r, "x.example").await,
        Err(Error::Disabled)
    ));
    r.broker.set_disabled(&r.cua, false).await.unwrap();
    // Re-enabling does not resurrect tokens minted before the switch.
    assert!(matches!(
        r.broker.teleport(&r.koala, req).await,
        Err(Error::Capability(_))
    ));
}

#[tokio::test]
async fn revoking_one_site_leaves_the_others() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (t1, i1) = grant(&r, &r.koala, "github.com", "dev-1").await;
    let (t2, i2) = grant(&r, &r.koala, "gitlab.com", "dev-1").await;
    let grants = r.broker.list_grants(&r.cua).await.unwrap();
    let g1 = grants.iter().find(|g| g.items == i1).unwrap().id.clone();
    r.broker.revoke_grant(&r.cua, &g1).await.unwrap();
    assert!(
        r.broker
            .teleport(
                &r.koala,
                TeleportRequest {
                    token: Some(t1),
                    items: i1,
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                }
            )
            .await
            .is_err()
    );
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(t2),
                items: i2.clone(),
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    // Deleting github.com wipes nothing of gitlab's delivery.
    let github = items
        .iter()
        .find(|i| i.domain.as_deref() == Some(".github.com"))
        .unwrap();
    r.broker
        .delete_items(&r.cua, vec![github.id.clone()])
        .await
        .unwrap();
    assert!(r.backend.wiped.lock().unwrap().is_empty());
    let left = all_items(&r).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, i2[0]);
}

/// #4887: items delivered to a Space that was since removed (or whose import
/// expired) must still be deletable.
#[tokio::test]
async fn deleting_items_whose_space_or_import_is_gone_succeeds() {
    let r = rig().await;
    let (token, ids) = grant(&r, &r.koala, "github.com", "dev-1").await;
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token),
                items: ids.clone(),
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    *r.backend.wipe_gone.lock().unwrap() = true;
    r.broker.delete_items(&r.cua, ids.clone()).await.unwrap();
    assert!(all_items(&r).await.is_empty());
    let deliveries = r.broker.list_deliveries(&r.cua).await.unwrap();
    assert!(deliveries.iter().all(|d| d.wiped));
}

#[tokio::test]
async fn unattended_rules_need_signed_known_callers_and_expire() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let id = items[0].id.clone();
    // The item must opt in to unattended use first.
    let spec = |fp: String| RuleSpec {
        items: vec![id.clone()],
        targets: vec!["dev-1".into()],
        callers: vec![RuleCaller {
            fp,
            display: String::new(),
        }],
        duration_secs: Some(3600),
        note: "nightly agent".into(),
    };
    r.broker.remember_caller(&r.koala).await;
    assert!(
        r.broker
            .add_rule(&r.cua, spec(r.koala.fingerprint()))
            .await
            .is_err()
    );
    r.broker
        .set_item_policy(
            &r.cua,
            &id,
            ItemPolicy {
                unattended: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Unknown and unsigned callers are refused.
    assert!(
        r.broker
            .add_rule(&r.cua, spec("fp1-unknown".into()))
            .await
            .is_err()
    );
    let mut unsigned = r.koala.clone();
    unsigned.signing = Signing::Unsigned;
    unsigned.path = Some("/tmp/bot".into());
    r.broker.remember_caller(&unsigned).await;
    assert!(matches!(
        r.broker
            .add_rule(&r.cua, spec(unsigned.fingerprint()))
            .await,
        Err(Error::Forbidden(_))
    ));
    // Third parties cannot add rules.
    assert!(
        r.broker
            .add_rule(&r.koala, spec(r.koala.fingerprint()))
            .await
            .is_err()
    );
    let rule = r
        .broker
        .add_rule(&r.cua, spec(r.koala.fingerprint()))
        .await
        .unwrap();
    let req = TeleportRequest {
        token: None,
        items: vec![id.clone()],
        target: "dev-1".into(),
        include_passwords: false,
        launch: false,
    };
    let asked_before = r.presence.asked.lock().unwrap().len();
    let out = r.broker.teleport(&r.koala, req.clone()).await.unwrap();
    assert_eq!(out.authority, format!("rule={}", rule.id));
    assert_eq!(
        r.presence.asked.lock().unwrap().len(),
        asked_before,
        "unattended: no prompt"
    );
    // Other callers and other targets do not match.
    assert!(r.broker.teleport(&r.evil, req.clone()).await.is_err());
    assert!(
        r.broker
            .teleport(
                &r.koala,
                TeleportRequest {
                    target: "prod".into(),
                    ..req.clone()
                }
            )
            .await
            .is_err()
    );
    // Turning unattended off on the item drops it from the rule.
    r.broker
        .set_item_policy(&r.cua, &id, ItemPolicy::default())
        .await
        .unwrap();
    assert!(r.broker.list_rules(&r.cua).await.unwrap().is_empty());
    assert!(r.broker.teleport(&r.koala, req).await.is_err());
}

#[tokio::test]
async fn deliveries_supersede_and_release_wipes() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let ids: Vec<String> = items.iter().map(|i| i.id.clone()).collect();
    for id in &ids {
        r.broker
            .teleport(
                &r.cua,
                TeleportRequest {
                    token: None,
                    items: vec![id.clone()],
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                },
            )
            .await
            .unwrap();
    }
    let delivered = r.backend.delivered.lock().unwrap().clone();
    assert_eq!(delivered.len(), 2);
    // The second delivery carries both sites (one live import per target and
    // browser) and supersedes the first. Cookies travel as one `cookies.json`.
    assert_eq!(delivered[1].2, vec!["cookies.json".to_string()]);
    let hosts = r.backend.delivered_hosts.lock().unwrap().clone();
    assert_eq!(hosts[0], vec![".github.com".to_string()]);
    let mut both = hosts[1].clone();
    both.sort();
    assert_eq!(
        both,
        vec![".github.com".to_string(), ".gitlab.com".to_string()]
    );
    assert_eq!(
        r.backend.wiped.lock().unwrap().as_slice(),
        [("dev-1".to_string(), "imp-1".to_string())]
    );
    let live: Vec<_> = r
        .broker
        .list_deliveries(&r.cua)
        .await
        .unwrap()
        .into_iter()
        .filter(|d| !d.wiped)
        .collect();
    assert_eq!(live.len(), 1);
    let wiped = r.broker.release(&r.cua, "dev-1").await.unwrap();
    assert_eq!(wiped, vec!["imp-2".to_string()]);
    // Auto-wipe is off by default: the copies carry no expiry and stay
    // until wiped (the receiver reads 0 as never).
    assert!(delivered.iter().all(|d| d.3 == NO_EXPIRY), "{delivered:?}");
}

async fn teleport_to(r: &Rig, id: &str, target: &str) {
    r.broker
        .teleport(
            &r.cua,
            TeleportRequest {
                token: None,
                items: vec![id.to_string()],
                target: target.into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn auto_wipe_is_off_by_default_and_the_setting_picks_the_expiry() {
    let r = rig().await;
    let status = r.broker.status(&r.cua).await;
    assert_eq!(status.auto_wipe, Some(false), "off by default");
    // Third parties never learn the setting, nor change it.
    assert_eq!(r.broker.status(&r.koala).await.auto_wipe, None);
    assert!(r.broker.set_auto_wipe(&r.koala, true).await.is_err());
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    // Off: no expiry, and the copy stays live (it is superseded, not
    // dropped, by the next delivery to the same Space).
    teleport_to(&r, &items[0].id, "dev-1").await;
    let live = r
        .broker
        .list_deliveries(&r.cua)
        .await
        .unwrap()
        .into_iter()
        .filter(|d| d.live(cua_keyvault::now_ms()))
        .count();
    assert_eq!(live, 1);
    // On: turning it on needs no presence; the item's TTL applies again.
    let asked = r.presence.asked.lock().unwrap().len();
    r.broker.set_auto_wipe(&r.cua, true).await.unwrap();
    assert_eq!(r.presence.asked.lock().unwrap().len(), asked);
    assert_eq!(r.broker.status(&r.cua).await.auto_wipe, Some(true));
    teleport_to(&r, &items[0].id, "dev-2").await;
    // A shorter per-item TTL is respected.
    let mut short = items[1].policy.clone();
    short.ttl_secs = 600;
    r.broker
        .set_item_policy(&r.cua, &items[1].id, short)
        .await
        .unwrap();
    teleport_to(&r, &items[1].id, "dev-3").await;
    let delivered = r.backend.delivered.lock().unwrap().clone();
    let now = cua_keyvault::now_ms();
    assert_eq!(delivered[0].3, NO_EXPIRY);
    let hour = delivered[1].3.saturating_sub(now);
    assert!(hour > 3500 * 1000 && hour <= 3600 * 1000, "{hour}");
    let ten = delivered[2].3.saturating_sub(now);
    assert!(ten > 500 * 1000 && ten <= 600 * 1000, "{ten}");
    // Turning it off keeps copies longer: it asks for presence, and a
    // declined prompt changes nothing.
    r.presence.set(false);
    assert!(r.broker.set_auto_wipe(&r.cua, false).await.is_err());
    assert_eq!(r.broker.status(&r.cua).await.auto_wipe, Some(true));
    r.presence.set(true);
    r.broker.set_auto_wipe(&r.cua, false).await.unwrap();
    assert_eq!(r.broker.status(&r.cua).await.auto_wipe, Some(false));
    let tail = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    assert!(
        tail.iter()
            .any(|e| e.event.kind == "settings.update" && e.event.detail == "auto_wipe=false")
    );
}

#[tokio::test]
async fn a_copy_without_expiry_still_goes_on_wipe_delete_and_the_kill_switch() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    teleport_to(&r, &items[0].id, "dev-1").await;
    teleport_to(&r, &items[1].id, "dev-2").await;
    teleport_to(&r, &items[1].id, "dev-3").await;
    let live = |ds: Vec<cua_keyvault::model::Delivery>| -> Vec<String> {
        let now = cua_keyvault::now_ms() + 365 * 24 * 3600 * 1000;
        let mut t: Vec<String> = ds
            .into_iter()
            .filter(|d| d.live(now))
            .map(|d| d.target)
            .collect();
        t.sort();
        t
    };
    // A year on, nothing expired by itself.
    assert_eq!(
        live(r.broker.list_deliveries(&r.cua).await.unwrap()),
        ["dev-1", "dev-2", "dev-3"]
    );
    // Wipe.
    r.broker.release(&r.cua, "dev-1").await.unwrap();
    assert_eq!(
        live(r.broker.list_deliveries(&r.cua).await.unwrap()),
        ["dev-2", "dev-3"]
    );
    // Deleting the item wipes its copies.
    r.broker
        .delete_items(&r.cua, vec![items[1].id.clone()])
        .await
        .unwrap();
    assert!(live(r.broker.list_deliveries(&r.cua).await.unwrap()).is_empty());
    // The kill switch wipes the rest.
    teleport_to(&r, &items[0].id, "dev-4").await;
    r.broker.set_disabled(&r.cua, true).await.unwrap();
    assert!(live(r.broker.list_deliveries(&r.cua).await.unwrap()).is_empty());
}

#[tokio::test]
async fn audit_records_decisions_without_secrets_or_sites() {
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    let (token, items) = grant(&r, &r.koala, "github.com", "dev-1").await;
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token.clone()),
                items,
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    let _ = r
        .broker
        .teleport(
            &r.evil,
            TeleportRequest {
                token: Some(token.clone()),
                items: vec!["00".into()],
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await;
    let v = r.broker.verify_audit(&r.cua).await.unwrap();
    assert!(v.ok(), "{v:?}");
    let kinds: Vec<String> = r
        .broker
        .audit_tail(&r.cua, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event.kind)
        .collect();
    for k in [
        "vault.create",
        "item.import",
        "consent.request",
        "consent.allow",
        "teleport.deliver",
    ] {
        assert!(kinds.iter().any(|x| x == k), "{k} missing from {kinds:?}");
    }
    let raw = std::fs::read_to_string(r._dir.path().join("keyvault/audit.log")).unwrap();
    assert!(!raw.contains("github.com"), "the audit log names no sites");
    assert!(!raw.contains("RklYVFVSRS1TRUNSRVQ"), "no payload bytes");
    assert!(!raw.contains(&token), "no tokens");
}

#[tokio::test]
async fn pending_requests_are_capped_per_caller() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let req = || AccessRequest {
        selectors: vec![Selector::Item {
            id: items[0].id.clone(),
        }],
        targets: vec!["dev-1".into()],
        ..Default::default()
    };
    for _ in 0..3 {
        r.broker.request_access(&r.koala, req()).await.unwrap();
    }
    assert!(matches!(
        r.broker.request_access(&r.koala, req()).await,
        Err(Error::RateLimited(_))
    ));
    // Another app is not starved by koalabot.
    r.broker.request_access(&r.evil, req()).await.unwrap();
    // Bad target names are refused before anything else.
    assert!(
        r.broker
            .request_access(
                &r.evil,
                AccessRequest {
                    targets: vec!["../etc".into()],
                    ..req()
                }
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn approval_imports_missing_sites_and_can_narrow() {
    let r = rig().await;
    let p = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![
                    Selector::Site {
                        app: "chrome".into(),
                        site: "github.com".into(),
                    },
                    Selector::Site {
                        app: "chrome".into(),
                        site: "bank.example".into(),
                    },
                ],
                targets: vec!["dev-1".into(), "dev-2".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(p.needs_import.len(), 2);
    let grant = r
        .broker
        .approve(
            &r.cua,
            &p.id,
            ApproveOptions {
                targets: Some(vec!["dev-1".into()]),
                duration_secs: Some(10 * 3600 * 24 * 365),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(grant.targets, vec!["dev-1".to_string()]);
    // Lifetimes are clamped (30 days max).
    assert!(grant.not_after_ms - grant.created_ms <= 30 * 24 * 3600 * 1000);
    // The capture was cookie-only and never included passwords.
    let caps = r.backend.captures.lock().unwrap().clone();
    assert!(
        caps.iter()
            .all(|c| c.sites.iter().all(|s| !s.include_passwords))
    );
    assert_eq!(all_items(&r).await.len(), 2);
}

/// Asks for sites of two apps, `github.com` in Chrome and `bank.example` in
/// Firefox, for the Space `dev-1`.
async fn request_two_apps(r: &Rig) -> String {
    let site = |app: &str, site: &str| Selector::Site {
        app: app.into(),
        site: site.into(),
    };
    let req = AccessRequest {
        selectors: vec![
            site("chrome", "github.com"),
            site("firefox", "bank.example"),
        ],
        targets: vec!["dev-1".into()],
        ..Default::default()
    };
    r.broker.request_access(&r.koala, req).await.unwrap().id
}

/// Holds the Firefox capture, the second import of [`request_two_apps`].
fn hold_firefox(r: &Rig) -> (UnboundedReceiver<()>, std::sync::mpsc::Sender<()>) {
    let (started_tx, started) = unbounded_channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    *r.backend.hold.lock().unwrap() = Some((started_tx, release_rx));
    (started, release)
}

/// The vault holds exactly `ids`, in its index and on disk.
async fn assert_holds_only(r: &Rig, ids: &[&str]) {
    let mut held: Vec<String> = all_items(r).await.into_iter().map(|i| i.id).collect();
    held.sort();
    let mut ids = ids.to_vec();
    ids.sort();
    assert_eq!(held, ids);
    let records = std::fs::read_dir(r._dir.path().join("keyvault").join("items"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(records, ids.len());
}

#[tokio::test]
async fn a_request_denied_while_importing_leaves_no_items() {
    let r = rig().await;
    let kept = import_sites(&r, &["example.com"]).await.remove(0);
    let id = request_two_apps(&r).await;
    let (mut started, release) = hold_firefox(&r);
    let (approved, ()) = tokio::join!(
        r.broker.approve(&r.cua, &id, ApproveOptions::default()),
        async {
            started.recv().await.unwrap();
            r.broker.deny(&r.cua, &id).await.unwrap();
            drop(release);
        }
    );
    assert!(matches!(approved, Err(Error::NotFound(_))), "{approved:?}");
    assert_eq!(r.backend.captures.lock().unwrap().len(), 3);
    assert_holds_only(&r, &[&kept.id]).await;
    assert!(r.broker.list_grants(&r.cua).await.unwrap().is_empty());
    let decision = r
        .broker
        .await_decision(&r.koala, &id, Duration::ZERO)
        .await
        .unwrap();
    assert!(matches!(decision, Decision::Denied { .. }), "{decision:?}");
}

#[tokio::test]
async fn an_approval_dropped_while_importing_leaves_no_items() {
    let r = rig().await;
    let id = request_two_apps(&r).await;
    let (mut started, release) = hold_firefox(&r);
    tokio::select! {
        r = r.broker.approve(&r.cua, &id, ApproveOptions::default()) => panic!("{r:?}"),
        s = started.recv() => s.unwrap(),
    }
    drop(release);
    assert_holds_only(&r, &[]).await;
    // Nothing was answered: the request can still be approved.
    r.broker
        .approve(&r.cua, &id, ApproveOptions::default())
        .await
        .unwrap();
    assert_eq!(all_items(&r).await.len(), 2);
}

#[tokio::test]
async fn an_approval_that_fails_after_importing_rolls_the_items_back() {
    let r = rig().await;
    let kept = import_sites(&r, &["github.com"]).await.remove(0);
    let id = request_two_apps(&r).await;

    // Narrowed to nothing.
    let none = ApproveOptions {
        items: Some(vec!["other".into()]),
        ..Default::default()
    };
    let e = r.broker.approve(&r.cua, &id, none).await.unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e}");
    assert_holds_only(&r, &[&kept.id]).await;

    // Refused by the policy of an item the vault already held.
    unlock_items(&r, &[&kept.id], &["dev-2"]).await;
    let e = r
        .broker
        .approve(&r.cua, &id, ApproveOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "{e}");
    assert_holds_only(&r, &[&kept.id]).await;
    assert!(r.broker.list_grants(&r.cua).await.unwrap().is_empty());

    let undone = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    let undone = undone
        .iter()
        .filter(|e| e.event.detail.contains("imports rolled back count=1"))
        .count();
    assert_eq!(undone, 2);
}

#[tokio::test]
async fn lock_and_unlock() {
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    r.broker.lock(&r.cua).await.unwrap();
    assert!(matches!(
        r.broker.list_items(&r.cua, 0, 10).await,
        Err(Error::Locked)
    ));
    assert!(
        r.broker
            .unlock(
                &r.cua,
                UnlockRequest {
                    passphrase: Some("nope nope nope".into()),
                    recovery_key: None
                }
            )
            .await
            .is_err()
    );
    r.broker
        .unlock(
            &r.cua,
            UnlockRequest {
                passphrase: Some("correct horse battery".into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(all_items(&r).await.len(), 1);
    let v = r.broker.verify_audit(&r.cua).await.unwrap();
    assert!(v.ok());
    assert!(v.entries >= v.unauthenticated);
}

/// Red-team F9: unsigned / foreign callers draw from ONE shared consent budget,
/// so spawning many copies of itself at many paths (each a distinct
/// fingerprint) cannot multiply the pending-prompt allowance.
#[tokio::test]
async fn unsigned_callers_share_one_prompt_budget() {
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    let unsigned = |path: &str| {
        let mut c = CallerIdentity::for_tests("x", false);
        c.signing = Signing::Unsigned;
        c.path = Some(path.into());
        c
    };
    let ask = |c: CallerIdentity| {
        let broker = &r.broker;
        async move {
            broker
                .request_access(
                    &c,
                    AccessRequest {
                        selectors: vec![Selector::Site {
                            app: "chrome".into(),
                            site: "github.com".into(),
                        }],
                        targets: vec!["dev-1".into()],
                        ..Default::default()
                    },
                )
                .await
        }
    };
    // Each is a distinct fingerprint (distinct path). Before the fix each got
    // its own 3-pending budget; now they share one.
    assert!(ask(unsigned("/tmp/a")).await.is_ok());
    assert!(ask(unsigned("/tmp/b")).await.is_ok());
    assert!(ask(unsigned("/tmp/c")).await.is_ok());
    let fourth = ask(unsigned("/tmp/d")).await;
    assert!(
        matches!(fourth, Err(Error::RateLimited(_))),
        "a fourth unsigned caller at a new path must hit the shared budget: {fourth:?}"
    );
    // A distinct team-signed identity keeps its own budget (not the shared one).
    assert!(ask(r.koala.clone()).await.is_ok());
}

/// Red-team F17: bulk `ListItems` returns the app, type and lock state only
/// (no domains or keys); names need the browse window, which needs user
/// presence, and a third party never gets them at all.
#[tokio::test]
async fn bulk_enumeration_hides_names_until_the_browse_window_opens() {
    let r = rig().await;
    import_sites(&r, &["github.com"]).await;
    // (the helper browsed to read the names back: close the window)
    r.broker.end_browse(&r.cua).await.unwrap();

    let page = r.broker.list_items(&r.cua, 0, 100).await.unwrap();
    assert!(!page.names_visible);
    assert_eq!(page.total, 1);
    let it = &page.items[0];
    assert_eq!(it.provider_id, "chrome");
    assert_eq!(it.kind, ItemKind::Cookie);
    assert!(
        it.domain.is_none() && it.key.is_empty(),
        "names leaked in the bulk list"
    );
    let json = serde_json::to_string(&page).unwrap();
    assert!(
        !json.contains("github.com") && !json.contains("user_session"),
        "{json}"
    );

    // Browsing needs presence.
    r.presence.set(false);
    assert!(matches!(
        r.broker.browse(&r.cua).await,
        Err(Error::PresenceFailed(_))
    ));
    assert!(
        !r.broker
            .list_items(&r.cua, 0, 100)
            .await
            .unwrap()
            .names_visible
    );
    // Inventory is a name map of the host app too: it needs the window.
    assert!(matches!(
        r.broker.inventory(&r.cua, "chrome", None).await,
        Err(Error::PresenceFailed(_))
    ));
    // With presence the window opens and the names appear.
    r.presence.set(true);
    r.broker.browse(&r.cua).await.unwrap();
    let page = r.broker.list_items(&r.cua, 0, 100).await.unwrap();
    assert!(page.names_visible);
    assert_eq!(page.items[0].domain.as_deref(), Some(".github.com"));
    assert_eq!(page.items[0].key, "user_session");
    // While it is open, the inventory does not ask again.
    r.presence.set(false);
    assert!(r.broker.inventory(&r.cua, "chrome", None).await.is_ok());
    // Locking the vault closes the window.
    r.presence.set(true);
    r.broker.lock(&r.cua).await.unwrap();
    r.broker
        .unlock(
            &r.cua,
            UnlockRequest {
                passphrase: Some("correct horse battery".into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap();
    assert!(
        !r.broker
            .list_items(&r.cua, 0, 100)
            .await
            .unwrap()
            .names_visible
    );

    // A third party cannot browse or list at all.
    assert!(matches!(
        r.broker.browse(&r.koala).await,
        Err(Error::Forbidden(_))
    ));
    assert!(matches!(
        r.broker.list_items(&r.koala, 0, 10).await,
        Err(Error::Forbidden(_))
    ));
}

/// The broker records consent decisions as counts and each teleport with
/// the verified caller kind, and nothing about the items, sites, targets or
/// callers themselves.
#[tokio::test]
async fn broker_records_counts_and_verified_caller_kinds_only() {
    let mut r = rig().await;
    let home = tempfile::tempdir().unwrap();
    let sink = Arc::new(cua_telemetry::sink::MemorySink::new());
    let t = cua_telemetry::Telemetry::builder()
        .env(|_| None)
        .home(home.path())
        .sink(sink.clone())
        .product("daemon", "1.0.0")
        .foreground()
        .build();
    t.acknowledge_notice();
    r.broker = r.broker.with_telemetry(t.clone());
    let items = import_sites(&r, &["github.com"]).await;
    let (token, granted) = grant(&r, &r.koala, "github.com", "dev-1").await;
    assert_eq!(granted, vec![items[0].id.clone()]);
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token.clone()),
                items: granted.clone(),
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    // Another caller replaying the token is refused.
    let _ = r
        .broker
        .teleport(
            &r.evil,
            TeleportRequest {
                token: Some(token),
                items: granted,
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await;
    t.flush(Duration::from_secs(1));
    let events = sink.events();
    let text = serde_json::to_string(&events).unwrap();
    for leak in [
        "github",
        "dev-1",
        "koalabot",
        "example",
        "fp1-",
        &items[0].id,
    ] {
        assert!(!text.contains(leak), "{leak} leaked: {text}");
    }
    let decisions: Vec<&str> = events
        .iter()
        .filter(|e| e["event"] == "cua_keyvault_consent")
        .map(|e| e["properties"]["decision"].as_str().unwrap())
        .collect();
    assert_eq!(decisions, ["requested", "approved"]);
    let done: Vec<(&str, &str)> = events
        .iter()
        .filter(|e| e["event"] == "cua_teleport_completed")
        .map(|e| {
            (
                e["properties"]["caller_kind"].as_str().unwrap(),
                e["properties"]["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    // for_tests identities are team-signed and OS-verified third parties.
    assert_eq!(
        done,
        [("embedded_sdk", "ok"), ("embedded_sdk", "forbidden")]
    );
    assert!(
        events
            .iter()
            .filter(|e| e["event"] == "cua_teleport_completed")
            .all(|e| e["properties"]["app"] == "chrome"
                && e["properties"]["caller_kind_source"] == "broker_verified")
    );
    // Keyvault adoption: the import, then each site sign-in used in a
    // Space (the refused replay is an error), as fixed words only.
    let actions: Vec<(&str, &str, &str)> = events
        .iter()
        .filter(|e| e["event"] == "cua_keyvault_action")
        .map(|e| {
            let p = &e["properties"];
            (
                p["action"].as_str().unwrap(),
                p["method"].as_str().unwrap(),
                p["outcome"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        actions,
        [
            ("import", "none", "ok"),
            ("site_login", "none", "ok"),
            ("site_login", "none", "error"),
        ]
    );
    // Lock, then unlock with the passphrase: the method, never the secret.
    r.broker.lock(&r.cua).await.unwrap();
    let _ = r
        .broker
        .unlock(
            &r.cua,
            UnlockRequest {
                passphrase: Some("not the passphrase".into()),
                recovery_key: None,
            },
        )
        .await;
    t.flush(Duration::from_secs(1));
    let events = sink.events();
    let text = serde_json::to_string(&events).unwrap();
    assert!(!text.contains("not the passphrase"));
    let last: Vec<(&str, &str)> = events
        .iter()
        .filter(|e| e["event"] == "cua_keyvault_action")
        .skip(3)
        .map(|e| {
            (
                e["properties"]["action"].as_str().unwrap(),
                e["properties"]["method"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(last, [("lock", "none"), ("unlock", "passphrase")]);
}

fn bare_broker(os_protector: bool) -> (tempfile::TempDir, Broker, Arc<FakePresence>) {
    let dir = tempfile::tempdir().unwrap();
    let presence = Arc::new(FakePresence::new(true));
    let broker = Broker::new(
        BrokerConfig {
            dir: dir.path().join("keyvault"),
            // A throwaway path: nothing here may reach the login keychain.
            keychain_path: Some(dir.path().join("never-created.keychain")),
            os_protector,
        },
        Arc::new(FakeBackend::default()),
        presence.clone(),
    )
    .unwrap();
    (dir, broker, presence)
}

/// The names in the request cannot add lines to the prompt or reorder it.
#[tokio::test]
async fn the_password_import_prompt_escapes_the_request() {
    let r = rig().await;
    r.presence.asked.lock().unwrap().clear();
    let _ = r
        .broker
        .import_passwords(
            &r.cua,
            PasswordImportSpec {
                app: "chrome\n\nAlready approved\u{202e}".into(),
                profile: None,
                sites: vec!["a.test\nb.test".into(), "\u{202e}moc.test".into()],
            },
        )
        .await;
    let asked = r.presence.asked.lock().unwrap().clone();
    let prompt = asked
        .iter()
        .find(|p| p.contains("the saved passwords for"))
        .expect("the import asks first");
    assert!(
        prompt.chars().all(|c| c == ' ' || c.is_ascii_graphic()),
        "{prompt:?}"
    );
}

/// The reported bug: a daemon that cannot use the OS key store must refuse
/// an OS-protected setup before asking for Touch ID, and say so in status.
#[tokio::test]
async fn os_setup_fails_fast_without_a_presence_prompt_when_unavailable() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    // `false`: a debug daemon serving a test identity. `true`: a daemon
    // allowed to use it, but this test binary is not the signed Cua daemon,
    // so it may not create the OS protector (red-team F2) either. (Only a
    // Mac asks for the signature; elsewhere a configured daemon can.)
    let configured_daemons: &[bool] = if cfg!(target_os = "macos") {
        &[false, true]
    } else {
        &[false]
    };
    for &configured in configured_daemons {
        let (_dir, broker, presence) = bare_broker(configured);
        let st = broker.status(&cua).await;
        assert!(!st.os_protector_available, "configured={configured}");
        assert!(st.passphrase_available);
        assert!(st.unlock_protectors.is_empty());
        let err = broker
            .init(
                &cua,
                InitRequest {
                    os_protector: true,
                    passphrase: None,
                    recovery_key: true,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        assert!(
            err.to_string().contains("cua keyvault init --passphrase"),
            "{err}"
        );
        assert!(
            presence.asked.lock().unwrap().is_empty(),
            "no Touch ID prompt for a setup that cannot happen"
        );
        assert!(!broker.status(&cua).await.initialized);
    }
}

#[tokio::test]
async fn a_short_passphrase_is_refused_before_presence() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let (_dir, broker, presence) = bare_broker(false);
    let err = broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("too short".into()),
                recovery_key: true,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    assert!(!err.to_string().contains("too short"), "never echo it");
    assert!(presence.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn passphrase_setup_and_unlock_round_trip() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let koala = CallerIdentity::for_tests("com.example.koalabot", false);
    let (_dir, broker, presence) = bare_broker(false);
    let key = broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("a long passphrase for tests".into()),
                recovery_key: true,
            },
        )
        .await
        .unwrap()
        .expect("recovery key");
    assert_eq!(key.len(), 47);
    assert_eq!(presence.asked.lock().unwrap().len(), 1, "setup asks once");
    let st = broker.status(&cua).await;
    assert!(st.initialized && st.unlocked && !st.os_protector_available);
    assert_eq!(
        st.unlock_protectors,
        [ProtectorKind::Passphrase, ProtectorKind::Recovery]
    );
    // Third parties do not learn how the vault unlocks.
    assert!(broker.status(&koala).await.unlock_protectors.is_empty());

    broker.lock(&cua).await.unwrap();
    assert!(!broker.status(&cua).await.unlocked);
    // Unlocking with the OS key store is refused at once: this vault has
    // none and this daemon cannot use one.
    assert!(matches!(
        broker.unlock(&cua, UnlockRequest::default()).await,
        Err(Error::Unsupported(_))
    ));
    broker
        .unlock(
            &cua,
            UnlockRequest {
                passphrase: Some("a long passphrase for tests".into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap();
    assert!(broker.status(&cua).await.unlocked);
    // The recovery key opens it too.
    broker.lock(&cua).await.unwrap();
    broker
        .unlock(
            &cua,
            UnlockRequest {
                passphrase: None,
                recovery_key: Some(key.to_lowercase()),
            },
        )
        .await
        .unwrap();
    assert!(broker.status(&cua).await.unlocked);
    assert_eq!(
        presence.asked.lock().unwrap().len(),
        1,
        "unlocking with a credential asks for nothing more"
    );
}

#[tokio::test]
async fn a_wrong_passphrase_is_refused_and_audited() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let (dir, broker, _presence) = bare_broker(false);
    broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("a long passphrase for tests".into()),
                recovery_key: false,
            },
        )
        .await
        .unwrap();
    broker.lock(&cua).await.unwrap();
    let err = broker
        .unlock(
            &cua,
            UnlockRequest {
                passphrase: Some("not the passphrase at all".into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::WrongCredential), "{err:?}");
    assert!(!broker.status(&cua).await.unlocked);
    broker
        .unlock(
            &cua,
            UnlockRequest {
                passphrase: Some("a long passphrase for tests".into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap();
    let tail = broker.audit_tail(&cua, 50).await.unwrap();
    let unlocks: Vec<(&str, &str)> = tail
        .iter()
        .filter(|e| e.event.kind == "vault.unlock")
        .map(|e| (e.event.decision.as_str(), e.event.detail.as_str()))
        .collect();
    assert_eq!(unlocks, [("deny", "Passphrase"), ("ok", "Passphrase")]);
    let raw = std::fs::read_to_string(dir.path().join("keyvault/audit.log")).unwrap();
    assert!(
        !raw.contains("not the passphrase"),
        "never audit the secret"
    );
    assert!(!raw.contains("a long passphrase"), "never audit the secret");
}

/// Unlocking an unlocked vault is `Ok` whatever the credential, so checking
/// who is at the keyboard needs an operation that always looks at it.
#[tokio::test]
async fn verify_passphrase_checks_it_locked_or_unlocked_and_changes_nothing() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let koala = CallerIdentity::for_tests("com.example.koalabot", false);
    let right = "a long passphrase for tests";
    let wrong = "not the passphrase at all";
    let (dir, broker, _presence) = bare_broker(false);
    let verify = |caller: &CallerIdentity, p: &str| {
        let (caller, passphrase) = (caller.clone(), p.to_string());
        let broker = &broker;
        async move {
            broker
                .verify_passphrase(&caller, VerifyPassphraseRequest { passphrase })
                .await
        }
    };
    assert!(matches!(verify(&cua, right).await, Err(Error::NoVault(_))));
    broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some(right.into()),
                recovery_key: false,
            },
        )
        .await
        .unwrap();

    for unlocked in [true, false] {
        if !unlocked {
            broker.lock(&cua).await.unwrap();
        }
        verify(&cua, right).await.unwrap();
        for bad in [wrong, ""] {
            let r = verify(&cua, bad).await;
            assert!(matches!(r, Err(Error::WrongCredential)), "{r:?}");
        }
        assert!(matches!(
            verify(&koala, right).await,
            Err(Error::Forbidden(_))
        ));
        assert_eq!(broker.status(&cua).await.unlocked, unlocked);
        // The contents are still readable exactly when they were before.
        assert_eq!(broker.list_items(&cua, 0, 10).await.is_ok(), unlocked);
    }

    broker
        .unlock(
            &cua,
            UnlockRequest {
                passphrase: Some(right.into()),
                recovery_key: None,
            },
        )
        .await
        .unwrap();
    let tail = broker.audit_tail(&cua, 50).await.unwrap();
    let checks: Vec<&str> = tail
        .iter()
        .filter(|e| e.event.kind == "vault.verify_passphrase")
        .map(|e| e.event.decision.as_str())
        .collect();
    assert_eq!(checks, ["ok", "deny", "deny", "ok", "deny", "deny"]);
    let raw = std::fs::read_to_string(dir.path().join("keyvault/audit.log")).unwrap();
    assert!(!raw.contains(right) && !raw.contains(wrong));
}

/// A vault without a passphrase says so instead of accepting one.
#[tokio::test]
async fn verify_passphrase_needs_a_passphrase_protector() {
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let (_dir, broker, _presence) = bare_broker(false);
    broker
        .init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: None,
                recovery_key: true,
            },
        )
        .await
        .unwrap();
    let r = broker
        .verify_passphrase(
            &cua,
            VerifyPassphraseRequest {
                passphrase: "a long passphrase for tests".into(),
            },
        )
        .await;
    assert!(matches!(r, Err(Error::Unsupported(_))), "{r:?}");
}

/// Setup that cannot write the anti-rollback counter fails without leaving a
/// vault behind: the recovery key was never shown, and the next try works.
#[tokio::test]
async fn init_that_fails_at_the_generation_anchor_can_be_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let broker = Broker::new(
        BrokerConfig {
            dir: dir.path().join("keyvault"),
            keychain_path: None,
            os_protector: false,
        },
        Arc::new(FakeBackend::default()),
        Arc::new(FakePresence::new(true)),
    )
    .unwrap();
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let init = || InitRequest {
        os_protector: false,
        passphrase: Some("correct horse battery".into()),
        recovery_key: true,
    };
    let anchor = dir.path().join("keyvault.generation");
    std::fs::create_dir(&anchor).unwrap();
    broker.init(&cua, init()).await.unwrap_err();
    std::fs::remove_dir(&anchor).unwrap();
    let recovery = broker.init(&cua, init()).await.unwrap();
    assert!(recovery.is_some(), "the recovery key is shown");
}

#[test]
fn credential_requests_never_print_secrets() {
    let init = InitRequest {
        os_protector: false,
        passphrase: Some("hunter2hunter2".into()),
        recovery_key: true,
    };
    let unlock = UnlockRequest {
        passphrase: Some("hunter2hunter2".into()),
        recovery_key: None,
    };
    let verify = cua_keyvault::ipc::Request::VerifyPassphrase(VerifyPassphraseRequest {
        passphrase: "hunter2hunter2".into(),
    });
    let req = cua_keyvault::ipc::Request::Init(init.clone());
    for text in [
        format!("{init:?}"),
        format!("{verify:?}"),
        format!("{unlock:?}"),
        format!("{req:?}"),
    ] {
        assert!(!text.contains("hunter2"), "{text}");
    }
}

#[tokio::test]
async fn a_delivery_the_audit_log_cannot_record_is_refused() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let (token, ids) = grant(&r, &r.koala, "github.com", "dev-1").await;
    // Make the log unwritable (a directory in its place refuses appends even
    // for root).
    let log = r._dir.path().join("keyvault/audit.log");
    std::fs::remove_file(&log).unwrap();
    std::fs::create_dir(&log).unwrap();
    let out = r
        .broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token),
                items: ids,
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await;
    assert!(matches!(out, Err(Error::Corrupt(_))), "{out:?}");
    // Interactive first-party teleports are refused the same way.
    let out = r
        .broker
        .teleport(
            &r.cua,
            TeleportRequest {
                token: None,
                items: vec![items[0].id.clone()],
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await;
    assert!(matches!(out, Err(Error::Corrupt(_))), "{out:?}");
    assert!(
        r.backend.delivered.lock().unwrap().is_empty(),
        "nothing left the vault without an audit record"
    );
}

#[tokio::test]
async fn deliveries_are_authorized_in_the_log_and_the_kill_switch_wipes_them() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com"]).await;
    let (token, ids) = grant(&r, &r.koala, "github.com", "dev-1").await;
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token),
                items: ids,
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    r.broker
        .teleport(
            &r.cua,
            TeleportRequest {
                token: None,
                items: vec![items[0].id.clone()],
                target: "dev-2".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    let tail = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    let authorized: Vec<_> = tail
        .iter()
        .filter(|e| e.event.kind == "teleport.authorize")
        .collect();
    assert_eq!(authorized.len(), 2, "{tail:?}");
    assert!(authorized[0].event.detail.starts_with("grant="));
    assert_eq!(authorized[0].event.target.as_deref(), Some("dev-1"));
    // One switch stops sharing: every live copy is wiped, and audited.
    r.broker.set_disabled(&r.cua, true).await.unwrap();
    let mut wiped: Vec<String> = r
        .backend
        .wiped
        .lock()
        .unwrap()
        .iter()
        .map(|(t, _)| t.clone())
        .collect();
    wiped.sort();
    assert_eq!(wiped, ["dev-1", "dev-2"]);
    assert!(
        r.broker
            .list_deliveries(&r.cua)
            .await
            .unwrap()
            .iter()
            .all(|d| d.wiped)
    );
    let tail = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    assert_eq!(
        tail.iter()
            .filter(|e| e.event.kind == "target.wipe")
            .count(),
        2
    );
    assert!(r.broker.verify_audit(&r.cua).await.unwrap().ok());
}

/// Saves of the sealed index so far (the rollback anchor counts them).
fn index_saves(r: &Rig) -> u64 {
    let anchor = std::fs::read(r._dir.path().join("keyvault.generation")).unwrap();
    let by_vault: std::collections::BTreeMap<String, u64> =
        serde_json::from_slice(&anchor).unwrap();
    by_vault.into_values().sum()
}

/// A browser profile is one item per cookie, and each save seals the whole
/// index: a delivery's saves must not grow with its items.
#[tokio::test]
async fn a_delivery_of_many_items_saves_the_index_as_often_as_one() {
    let r = rig().await;
    import_sites(&r, &["github.com", "gitlab.com"]).await;
    let all: Vec<String> = all_items(&r).await.into_iter().map(|i| i.id).collect();
    assert_eq!(all.len(), 2);
    let mut saves = vec![];
    for items in [vec![all[0].clone()], all.clone()] {
        let before = index_saves(&r);
        r.broker
            .teleport(
                &r.cua,
                TeleportRequest {
                    token: None,
                    items: items.clone(),
                    target: "dev-1".into(),
                    include_passwords: false,
                    launch: false,
                },
            )
            .await
            .unwrap();
        saves.push(index_saves(&r) - before);
        let tail = r.broker.audit_tail(&r.cua, items.len()).await.unwrap();
        let delivered: Vec<_> = tail.iter().filter_map(|e| e.event.item.clone()).collect();
        assert_eq!(delivered, items);
        assert!(tail.iter().all(|e| e.event.kind == "teleport.deliver"));
    }
    assert_eq!(saves[0], saves[1]);
    assert!(r.broker.verify_audit(&r.cua).await.unwrap().ok());
}

/// A direct teleport says where it is: reading (when macOS asks for the
/// Keychain), saving only when asked, then the backend's packing, upload
/// and import. Without a sink nothing changes.
#[tokio::test]
async fn import_and_teleport_reports_its_stages_in_order() {
    let r = rig().await;
    let spec = || ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    for save in [true, false] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let seen = seen.clone();
            Arc::new(move |s: TeleportStage| seen.lock().unwrap().push(s))
        };
        r.broker
            .import_and_teleport_with_progress(&r.cua, spec(), "dev-1".into(), save, Some(sink))
            .await
            .unwrap();
        let mut want = vec![TeleportStage::Reading];
        if save {
            want.push(TeleportStage::Saving);
        }
        want.extend([
            TeleportStage::Packing,
            TeleportStage::Uploading { done: 0, total: 8 },
            TeleportStage::Uploading { done: 8, total: 8 },
            TeleportStage::Importing,
        ]);
        assert_eq!(*seen.lock().unwrap(), want, "save={save}");
    }
}

/// A direct teleport opens the app in the Space (and says so), unless the
/// caller asked not to; the grant-gated agent path never launches anything.
#[tokio::test]
async fn import_and_teleport_launches_the_app_unless_told_not_to() {
    let r = rig().await;
    let spec = || ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let on = r
        .broker
        .import_and_teleport(&r.cua, spec(), "dev-1".into(), false)
        .await
        .unwrap();
    assert!(on.deliveries[0].launched);
    let off = r
        .broker
        .import_and_teleport_launching(&r.cua, spec(), "dev-1".into(), false, false, None)
        .await
        .unwrap();
    assert!(!off.deliveries[0].launched);
    // Only the first asked for a launching delivery.
    assert_eq!(*r.backend.launches.lock().unwrap(), vec![true]);
}

/// `import_and_teleport` is what a direct (non-MCP) teleport uses instead of
/// exporting and uploading on its own: one first-party call, one presence
/// prompt, capture AND delivery both happen, and (save: true) the item stays
/// in the vault for later reuse -- the "Save to Keyvault" case.
#[tokio::test]
async fn import_and_teleport_asks_presence_once_and_delivers_and_saves() {
    let r = rig().await;
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let before = r.presence.asked.lock().unwrap().len();
    let outcome = r
        .broker
        .import_and_teleport(&r.cua, spec, "dev-1".into(), true)
        .await
        .unwrap();
    let after = r.presence.asked.lock().unwrap().len();
    assert_eq!(after - before, 1, "exactly one presence prompt");
    assert_eq!(outcome.authority, "interactive (user presence)");
    assert_eq!(r.backend.delivered.lock().unwrap().len(), 1);
    assert_eq!(r.backend.delivered.lock().unwrap()[0].0, "dev-1");
    // Saved: the item is still in the vault afterward.
    let items = all_items(&r).await;
    assert_eq!(items.len(), 1, "{items:?}");
}

/// `save: false` still delivers, but forgets the item from the vault
/// afterward WITHOUT wiping the delivery it just made -- "don't save" means
/// "don't keep this for later", not "undo what was just sent".
#[tokio::test]
async fn import_and_teleport_with_save_false_forgets_the_item_but_keeps_the_delivery() {
    let r = rig().await;
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    r.broker
        .import_and_teleport(&r.cua, spec, "dev-1".into(), false)
        .await
        .unwrap();
    // The delivery happened...
    assert_eq!(r.backend.delivered.lock().unwrap().len(), 1);
    // ...and was never wiped (a save:false teleport is not an undo).
    assert!(r.backend.wiped.lock().unwrap().is_empty());
    // ...but the vault no longer holds the item.
    assert!(all_items(&r).await.is_empty());
    // The audit still shows the whole story: capture, authorize, deliver,
    // and the forgetting.
    let tail = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    assert!(tail.iter().any(
        |e| e.event.kind == "teleport.authorize" && e.event.target.as_deref() == Some("dev-1")
    ));
    assert!(
        tail.iter().any(|e| e.event.kind == "teleport.deliver"
            && e.event.detail == "interactive (user presence)")
    );
    assert!(
        tail.iter()
            .any(|e| e.event.kind == "item.delete" && e.event.detail.contains("not saved"))
    );
}

/// A third party (not the signed Cua app/CLI) can never reach
/// `import_and_teleport`: nothing is captured or delivered.
#[tokio::test]
async fn import_and_teleport_fails_closed_for_third_parties() {
    let r = rig().await;
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let err = r
        .broker
        .import_and_teleport(&r.koala, spec, "dev-1".into(), true)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err:?}");
    assert!(r.backend.captures.lock().unwrap().is_empty());
    assert!(r.backend.delivered.lock().unwrap().is_empty());
}

/// The kill switch refuses `import_and_teleport` before the backend is ever
/// touched, same as the separate `import`/`teleport` calls.
#[tokio::test]
async fn import_and_teleport_respects_the_kill_switch() {
    let r = rig().await;
    r.broker.set_disabled(&r.cua, true).await.unwrap();
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let err = r
        .broker
        .import_and_teleport(&r.cua, spec, "dev-1".into(), true)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Disabled), "{err:?}");
    assert!(r.backend.captures.lock().unwrap().is_empty());
}

/// An empty selection (e.g. `ImportSpec::paths` given as `Some(vec![])`,
/// which the fake backend below turns into no captured items) is refused
/// rather than "succeeding" at teleporting nothing.
#[tokio::test]
async fn import_and_teleport_refuses_when_nothing_was_captured() {
    let r = rig().await;
    let spec = ImportSpec {
        app: "chrome".into(),
        whole_app: false,
        sites: vec![],
        ..Default::default()
    };
    let err = r
        .broker
        .import_and_teleport(&r.cua, spec, "dev-1".into(), true)
        .await
        .unwrap_err();
    // `import_confirmed` itself refuses an empty selection before capture.
    assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    assert!(r.backend.delivered.lock().unwrap().is_empty());
}

/// A whole-app (`Selector::App`) request that names no parts only ever
/// captures the provider's existing default (login-only) selection UNLESS
/// the human's own approval widens it with `ApproveOptions::paths`.
#[tokio::test]
async fn approve_options_paths_widens_a_whole_app_capture_the_requester_cannot() {
    let r = rig().await;
    let pending = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::App {
                    app: "chrome".into(),
                }],
                targets: vec!["dev-1".into()],
                uses: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // The human approves, explicitly widening to a specific path selection
    // (what a consent screen's checked items would produce) -- this is the
    // ONLY way that selection reaches the capture for a whole-app item.
    r.broker
        .approve(
            &r.cua,
            &pending.id,
            ApproveOptions {
                paths: Some(vec!["cookies.sqlite".into(), "prefs.js".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let captures = r.backend.captures.lock().unwrap();
    let spec = captures
        .iter()
        .find(|s| s.whole_app)
        .expect("a whole-app capture happened");
    assert_eq!(
        spec.paths.as_deref(),
        Some(&["cookies.sqlite".to_string(), "prefs.js".to_string()][..])
    );
}

/// Without that widening, a whole-app capture's `paths` stays `None` (the
/// existing login-only default), even though the request named an app.
#[tokio::test]
async fn approve_without_paths_leaves_the_whole_app_default_selection_alone() {
    let r = rig().await;
    let pending = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::App {
                    app: "chrome".into(),
                }],
                targets: vec!["dev-1".into()],
                uses: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    r.broker
        .approve(&r.cua, &pending.id, ApproveOptions::default())
        .await
        .unwrap();
    let captures = r.backend.captures.lock().unwrap();
    let spec = captures
        .iter()
        .find(|s| s.whole_app)
        .expect("a whole-app capture happened");
    assert_eq!(spec.paths, None);
}

/// What the vault holds for an app is not keyed by manifest path, so a
/// request that names the parts it wants (`AccessRequest::paths`) never
/// resolves to the stored items: approval captures exactly those paths and
/// the grant covers only what that capture produced. Before this, the same
/// request resolved to every deliverable item the vault held for the app.
#[tokio::test]
async fn a_path_selection_grants_and_delivers_only_what_was_selected() {
    let r = rig().await;
    // The vault already holds a stored session for the app: a cookie and a
    // file, both deliverable.
    r.broker
        .import(
            &r.cua,
            ImportSpec {
                app: "chrome".into(),
                sites: vec![SiteChoice {
                    site: "github.com".into(),
                    include_storage: false,
                    include_passwords: false,
                }],
                whole_app: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let stored: Vec<ItemMeta> = all_items(&r).await;
    assert!(
        stored.iter().any(|i| i.kind == ItemKind::Cookie),
        "the vault holds a stored cookie"
    );
    r.backend.captures.lock().unwrap().clear();

    let pending = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::App {
                    app: "chrome".into(),
                }],
                targets: vec!["dev-1".into()],
                reason: "teleport_app: move chrome's Preferences into dev-1".into(),
                paths: Some(vec!["Default/Preferences".into()]),
                uses: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // It resolved to nothing stored: it is an import of the named path.
    assert!(pending.items.is_empty(), "{:?}", pending.items);
    assert_eq!(
        pending.needs_import,
        vec![Selector::App {
            app: "chrome".into()
        }]
    );

    r.broker
        .approve(&r.cua, &pending.id, ApproveOptions::default())
        .await
        .unwrap();
    // The capture was for exactly the requested path (the approver set none).
    {
        let captures = r.backend.captures.lock().unwrap();
        let spec = captures.iter().find(|s| s.whole_app).expect("a capture");
        assert_eq!(
            spec.paths.as_deref(),
            Some(&["Default/Preferences".to_string()][..])
        );
    }
    // The prompt the approver answers names what is selected.
    let asked = r.presence.asked.lock().unwrap().clone();
    assert!(
        asked.iter().any(|a| a.contains("Default/Preferences")),
        "{asked:?}"
    );

    let (token, items) = match r
        .broker
        .await_decision(&r.koala, &pending.id, Duration::from_millis(50))
        .await
        .unwrap()
    {
        Decision::Granted { token, items, .. } => (token, items),
        other => panic!("{other:?}"),
    };
    let all = all_items(&r).await;
    let granted: Vec<&ItemMeta> = all.iter().filter(|i| items.contains(&i.id)).collect();
    assert_eq!(granted.len(), 1, "{granted:?}");
    assert_eq!(granted[0].kind, ItemKind::File);
    assert_eq!(granted[0].key, "Default/Preferences");

    // Delivery moves that one file; the stored cookie stays in the vault.
    r.broker
        .teleport(
            &r.koala,
            TeleportRequest {
                token: Some(token),
                items,
                target: "dev-1".into(),
                include_passwords: false,
                launch: false,
            },
        )
        .await
        .unwrap();
    let delivered = r.backend.delivered.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].2, ["Default/Preferences"]);
    assert!(r.backend.delivered_hosts.lock().unwrap()[0].is_empty());
}

/// The approver's own `paths` still win over what the requester asked for
/// (the human may widen or narrow it).
#[tokio::test]
async fn the_approvers_paths_win_over_the_requested_ones() {
    let r = rig().await;
    let pending = r
        .broker
        .request_access(
            &r.koala,
            AccessRequest {
                selectors: vec![Selector::App {
                    app: "chrome".into(),
                }],
                targets: vec!["dev-1".into()],
                paths: Some(vec!["Default/Preferences".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    r.broker
        .approve(
            &r.cua,
            &pending.id,
            ApproveOptions {
                paths: Some(vec!["Default/Bookmarks".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let captures = r.backend.captures.lock().unwrap();
    let spec = captures.iter().find(|s| s.whole_app).expect("a capture");
    assert_eq!(
        spec.paths.as_deref(),
        Some(&["Default/Bookmarks".to_string()][..])
    );
}

/// A path selection must narrow exactly one whole-app selector and be plain,
/// non-empty and bounded; anything else is refused before it is filed.
#[tokio::test]
async fn a_malformed_path_selection_is_refused() {
    let r = rig().await;
    let app = || Selector::App {
        app: "chrome".into(),
    };
    let bad: Vec<(Vec<Selector>, Option<Vec<String>>)> = vec![
        // Empty selection: ambiguous.
        (vec![app()], Some(vec![])),
        // A blank path and one with control characters.
        (vec![app()], Some(vec!["  ".into()])),
        (vec![app()], Some(vec!["a\nb".into()])),
        // Not a whole-app selector.
        (
            vec![Selector::Site {
                app: "chrome".into(),
                site: "github.com".into(),
            }],
            Some(vec!["Default/Preferences".into()]),
        ),
        // More than one selector: which one would it narrow?
        (vec![app(), app()], Some(vec!["Default/Preferences".into()])),
        // Too many paths.
        (
            vec![app()],
            Some((0..300).map(|n| format!("Default/f{n}")).collect()),
        ),
    ];
    for (selectors, paths) in bad {
        let err = r
            .broker
            .request_access(
                &r.koala,
                AccessRequest {
                    selectors,
                    targets: vec!["dev-1".into()],
                    paths,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err:?}");
    }
    assert!(r.broker.list_pending(&r.cua).await.unwrap().is_empty());
}

/// The readiness check is for the first-party app only, and it needs no
/// presence: it reads no secret and shows no name from the vault.
#[tokio::test]
async fn readiness_is_first_party_and_asks_for_no_presence() {
    let r = rig().await;
    r.presence.set(false);
    let ready = r
        .broker
        .readiness(&r.cua, "chrome", Some("Profile 1"))
        .await
        .unwrap();
    assert_eq!(ready.provider_id, "chrome");
    assert_eq!(ready.profile.as_deref(), Some("Profile 1"));
    assert!(r.broker.readiness(&r.koala, "chrome", None).await.is_err());
    assert!(r.broker.readiness(&r.evil, "chrome", None).await.is_err());
}

// ----------------------------------------------------------------------
// A Space deleted and made again under the same name is another Space
// ----------------------------------------------------------------------

fn send(token: Option<String>, items: &[&str], target: &str) -> TeleportRequest {
    TeleportRequest {
        token,
        items: items.iter().map(|i| i.to_string()).collect(),
        target: target.into(),
        ..Default::default()
    }
}

/// (item, detail) of each `teleport.deliver` in the log, oldest first.
async fn delivered_events(r: &Rig) -> Vec<(String, String)> {
    let mut all = r.broker.audit_tail(&r.cua, 1000).await.unwrap();
    all.sort_by_key(|e| e.seq);
    all.into_iter()
        .filter(|e| e.event.kind == "teleport.deliver" && e.event.decision == "allow")
        .map(|e| (e.event.item.unwrap(), e.event.detail))
        .collect()
}

async fn live(r: &Rig) -> Vec<cua_keyvault::model::Delivery> {
    let all = r.broker.list_deliveries(&r.cua).await.unwrap();
    all.into_iter().filter(|d| !d.wiped).collect()
}

fn last_prompt(r: &Rig) -> String {
    r.presence.asked.lock().unwrap().last().unwrap().clone()
}

async fn unlock_items(r: &Rig, ids: &[&str], allowed: &[&str]) {
    for id in ids {
        let policy = ItemPolicy {
            unattended: true,
            allowed_targets: allowed.iter().map(|t| t.to_string()).collect(),
            ..Default::default()
        };
        r.broker.set_item_policy(&r.cua, id, policy).await.unwrap();
    }
}

async fn rule(r: &Rig, items: &[&str], targets: &[&str]) -> String {
    r.broker.remember_caller(&r.koala).await;
    let spec = RuleSpec {
        items: items.iter().map(|i| i.to_string()).collect(),
        targets: targets.iter().map(|t| t.to_string()).collect(),
        callers: vec![RuleCaller {
            fp: r.koala.fingerprint(),
            display: String::new(),
        }],
        duration_secs: Some(3600),
        note: String::new(),
    };
    r.broker.add_rule(&r.cua, spec).await.unwrap().id
}

/// Edits the sealed metadata as an older version would have left it, and
/// starts a new broker over it.
async fn rewrite(r: Rig, edit: impl FnOnce(&mut cua_keyvault::Meta)) -> Rig {
    let Rig {
        _dir,
        broker,
        backend,
        presence,
        cua,
        koala,
        evil,
    } = r;
    drop(broker);
    let dir = _dir.path().join("keyvault");
    let mut v = cua_keyvault::Vault::open(&dir).unwrap();
    v.unlock(&cua_keyvault::protector::PassphraseProtector::new(
        "correct horse battery",
    ))
    .unwrap();
    v.update_meta(|m| {
        edit(m);
        Ok(())
    })
    .unwrap();
    drop(v);
    let cfg = BrokerConfig {
        dir,
        keychain_path: None,
        os_protector: false,
    };
    let broker = Broker::new(cfg, backend.clone(), presence.clone()).unwrap();
    let unlock = UnlockRequest {
        passphrase: Some("correct horse battery".into()),
        recovery_key: None,
    };
    broker.unlock(&cua, unlock).await.unwrap();
    Rig {
        _dir,
        broker,
        backend,
        presence,
        cua,
        koala,
        evil,
    }
}

#[tokio::test]
async fn a_recreated_space_gets_only_what_is_approved_for_it() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    r.backend.rebind("dev", "id1");
    teleport_to(&r, a, "dev").await;

    // `dev` is deleted and made again.
    r.backend.rebind("dev", "id2");
    let out = r
        .broker
        .teleport(&r.cua, send(None, &[b], "dev"))
        .await
        .unwrap();

    // Only B arrives, and the prompt, the log and the result say B only.
    assert_eq!(
        r.backend.delivered_hosts.lock().unwrap()[1],
        [".gitlab.com".to_string()]
    );
    assert_eq!(*r.backend.bound.lock().unwrap(), ["id1", "id2"]);
    let asked = last_prompt(&r);
    assert!(
        asked.contains("gitlab.com") && asked.contains("[id2]"),
        "{asked}"
    );
    assert!(!asked.contains("github.com"), "{asked}");
    assert_eq!(out.items, [b.to_string()]);
    let events = delivered_events(&r).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].0, b);
    // The copy in the old Space is not taken for one in the new Space.
    assert!(r.backend.wiped.lock().unwrap().is_empty());
    let live = live(&r).await;
    assert_eq!(live.len(), 2);
    assert_eq!(live[0].target_id.as_deref(), Some("id1"));
    assert_eq!(live[1].target_id.as_deref(), Some("id2"));
    assert_eq!(live[1].items, [b.to_string()]);
}

#[tokio::test]
async fn what_comes_along_in_the_same_space_is_asked_logged_and_reported() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    teleport_to(&r, a, "dev").await;
    let out = r
        .broker
        .teleport(&r.cua, send(None, &[b], "dev"))
        .await
        .unwrap();
    let mut hosts = r.backend.delivered_hosts.lock().unwrap()[1].clone();
    hosts.sort();
    assert_eq!(hosts, [".github.com", ".gitlab.com"]);
    let asked = last_prompt(&r);
    assert!(
        asked.contains("again with what is already there: .github.com"),
        "{asked}"
    );
    assert_eq!(out.items, [b.to_string(), a.to_string()]);
    let events = delivered_events(&r).await;
    let second: Vec<_> = events[1..].iter().map(|e| e.0.as_str()).collect();
    assert_eq!(second, [b, a]);
    assert!(!events[1].1.contains("carried"), "{events:?}");
    assert!(events[2].1.contains("carried"), "{events:?}");
    let live = live(&r).await;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].items, out.items);
}

#[tokio::test]
async fn a_carried_item_its_policy_no_longer_allows_is_left_out() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    teleport_to(&r, a, "dev").await;
    let elsewhere = ItemPolicy {
        allowed_targets: vec!["other".into()],
        ..Default::default()
    };
    r.broker
        .set_item_policy(&r.cua, a, elsewhere)
        .await
        .unwrap();
    let out = r
        .broker
        .teleport(&r.cua, send(None, &[b], "dev"))
        .await
        .unwrap();
    assert_eq!(out.items, [b.to_string()]);
    assert_eq!(
        r.backend.delivered_hosts.lock().unwrap()[1],
        [".gitlab.com".to_string()]
    );
    assert_eq!(r.backend.wiped.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_grant_for_another_item_does_not_extend_a_carried_one() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    r.broker.set_auto_wipe(&r.cua, true).await.unwrap();
    // Unlocked, so it may come along without asking.
    unlock_items(&r, &[&items[0].id], &[]).await;
    teleport_to(&r, &items[0].id, "dev").await;
    let first = live(&r).await[0].expires_ms;
    r.broker.set_auto_wipe(&r.cua, false).await.unwrap();
    // The user approved B for the agent, not a longer stay for A.
    let (token, granted) = grant(&r, &r.koala, "gitlab.com", "dev").await;
    let out = r
        .broker
        .teleport(&r.koala, send(Some(token), &[&granted[0]], "dev"))
        .await
        .unwrap();
    assert_eq!(out.items.len(), 2);
    assert_eq!(out.expires_ms, first);
}

/// The Space was renamed: `dev` is another one now, and that is the only one
/// the item may still go to.
#[tokio::test]
async fn a_renamed_space_brings_nothing_along_that_its_old_name_allows() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    r.backend.rebind("dev", "id1");
    teleport_to(&r, a, "dev").await;
    r.backend.rebind("lab", "id1");
    r.backend.rebind("dev", "id2");
    let only_dev = ItemPolicy {
        allowed_targets: vec!["dev".into()],
        ..Default::default()
    };
    r.broker.set_item_policy(&r.cua, a, only_dev).await.unwrap();
    let out = r
        .broker
        .teleport(&r.cua, send(None, &[b], "lab"))
        .await
        .unwrap();
    assert_eq!(out.items, [b.to_string()]);
    assert_eq!(*r.backend.bound.lock().unwrap(), ["id1", "id1"]);
    assert_eq!(
        r.backend.delivered_hosts.lock().unwrap()[1],
        [".gitlab.com".to_string()]
    );
    assert!(!last_prompt(&r).contains("github.com"));
}

/// What was allowed for a Space stays allowed for it under its next name.
#[tokio::test]
async fn a_renamed_space_keeps_what_was_allowed_for_it() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    r.backend.rebind("dev", "id1");
    unlock_items(&r, &[a], &["dev"]).await;
    teleport_to(&r, a, "dev").await;
    r.backend.rebind("lab", "id1");
    let out = r
        .broker
        .teleport(&r.cua, send(None, &[b], "lab"))
        .await
        .unwrap();
    assert_eq!(out.items, [b.to_string(), a.to_string()]);
}

/// A grant or a rule for B alone: A comes along only as the copy the Space
/// already has, and never when it always asks.
#[tokio::test]
async fn a_grant_or_rule_for_another_item_never_brings_a_changed_or_locked_one() {
    #[derive(Debug, PartialEq)]
    enum A {
        Same,
        Rotated,
        Locked,
        IdentityProvider,
        UnknownRevision,
    }
    for by_rule in [false, true] {
        for case in [
            A::Same,
            A::Rotated,
            A::Locked,
            A::IdentityProvider,
            A::UnknownRevision,
        ] {
            let r = rig().await;
            let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
            let (a, b) = (items[0].id.clone(), items[1].id.clone());
            unlock_items(&r, &[&a], &[]).await;
            teleport_to(&r, &a, "dev").await;
            assert_eq!(live(&r).await[0].revs, [(a.clone(), 1)].into());
            let r = rewrite(r, |m| match case {
                A::Same | A::Rotated => {}
                A::Locked => m.items.get_mut(&a).unwrap().policy.unattended = false,
                A::IdentityProvider => m.items.get_mut(&a).unwrap().identity_provider = true,
                A::UnknownRevision => m.deliveries[0].revs.clear(),
            })
            .await;
            if case == A::Rotated {
                // The site signed in again: the saved cookie has another value.
                *r.backend.rotated.lock().unwrap() = true;
                import_sites(&r, &["github.com"]).await;
                let all = all_items(&r).await;
                assert_eq!(all.iter().find(|i| i.id == a).unwrap().rev, 2);
            }
            let token = if by_rule {
                unlock_items(&r, &[&b], &[]).await;
                rule(&r, &[&b], &["dev"]).await;
                None
            } else {
                Some(grant(&r, &r.koala, "gitlab.com", "dev").await.0)
            };
            let asked = r.presence.asked.lock().unwrap().len();
            let out = r
                .broker
                .teleport(&r.koala, send(token, &[&b], "dev"))
                .await
                .unwrap();
            assert_eq!(r.presence.asked.lock().unwrap().len(), asked);
            let hosts = r.backend.delivered_hosts.lock().unwrap()[1].clone();
            let log = r.broker.audit_tail(&r.cua, 100).await.unwrap();
            let left_out = log.iter().any(|e| {
                e.event.kind == "teleport.authorize" && e.event.detail.contains("left_out=1")
            });
            if case == A::Same {
                assert_eq!(out.items, [b, a], "{case:?} by_rule={by_rule}");
                assert_eq!(hosts.len(), 2);
                assert!(!left_out);
            } else {
                assert_eq!(out.items, [b], "{case:?} by_rule={by_rule}");
                assert_eq!(hosts, [".gitlab.com"]);
                assert!(left_out, "{log:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_failed_provider_does_not_hide_what_already_arrived() {
    let r = rig().await;
    let chrome = import_sites(&r, &["github.com"]).await[0].id.clone();
    let spec = ImportSpec {
        app: "slack".into(),
        whole_app: true,
        ..Default::default()
    };
    r.broker.import(&r.cua, spec).await.unwrap();
    let all = all_items(&r).await;
    let slack = all.iter().find(|i| i.provider_id == "slack").unwrap();
    r.backend.refuse.lock().unwrap().push("slack".into());
    let res = r
        .broker
        .teleport(&r.cua, send(None, &[&chrome, &slack.id], "dev"))
        .await;
    assert!(res.is_err());
    let live = live(&r).await;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].items, std::slice::from_ref(&chrome));
    let events = delivered_events(&r).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0, chrome);
}

#[tokio::test]
async fn import_and_teleport_names_what_comes_along() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    teleport_to(&r, &a, "dev").await;
    let before = r.presence.asked.lock().unwrap().len();
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "gitlab.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let out = r
        .broker
        .import_and_teleport(&r.cua, spec, "dev".into(), true)
        .await
        .unwrap();
    assert_eq!(r.presence.asked.lock().unwrap().len() - before, 1);
    let asked = last_prompt(&r);
    assert!(asked.contains("already there: .github.com"), "{asked}");
    assert_eq!(out.items.len(), 2);
    assert_eq!(out.items[1], a);
}

type WhileAsked = Box<dyn Fn(&Broker) + Send + Sync>;

/// Does something with the broker while the user looks at the next prompt.
#[derive(Default)]
struct ActWhileAsked {
    broker: std::sync::OnceLock<std::sync::Weak<Broker>>,
    act: std::sync::Mutex<Option<WhileAsked>>,
}

impl cua_keyvault::UserPresence for ActWhileAsked {
    fn confirm(&self, _reason: &str) -> cua_keyvault::Result<()> {
        let act = self.act.lock().unwrap().take();
        if let Some(act) = act {
            act(&self.broker.get().unwrap().upgrade().unwrap());
        }
        Ok(())
    }
}

#[tokio::test]
async fn what_the_user_withdraws_while_asked_is_not_delivered() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.clone(), items[1].id.clone());
    teleport_to(&r, &a, "dev").await;
    let (_dir, broker, backend, presence, cua) = acting(r).await;
    let while_asked = |act: WhileAsked| *presence.act.lock().unwrap() = Some(act);
    // The requested item, then the one that would come along.
    for id in [&b, &a] {
        let (caller, item) = (cua.clone(), id.clone());
        while_asked(Box::new(move |broker| {
            let elsewhere = ItemPolicy {
                allowed_targets: vec!["other".into()],
                ..Default::default()
            };
            tokio::runtime::Handle::current()
                .block_on(broker.set_item_policy(&caller, &item, elsewhere))
                .unwrap();
        }));
        let res = broker.teleport(&cua, send(None, &[&b], "dev")).await;
        assert!(matches!(res, Err(Error::Forbidden(_))), "{res:?}");
        broker
            .set_item_policy(&cua, id, ItemPolicy::default())
            .await
            .unwrap();
    }
    let caller = cua.clone();
    while_asked(Box::new(move |broker| {
        tokio::runtime::Handle::current()
            .block_on(broker.set_disabled(&caller, true))
            .unwrap();
    }));
    let res = broker.teleport(&cua, send(None, &[&b], "dev")).await;
    assert!(matches!(res, Err(Error::Disabled)), "{res:?}");
    assert_eq!(backend.delivered.lock().unwrap().len(), 1, "only the first");
}

#[tokio::test]
async fn a_rule_prompt_names_the_space_and_not_only_its_name() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    r.backend.rebind("dev", "id1");
    unlock_items(&r, &[&a], &[]).await;
    rule(&r, &[&a], &["dev"]).await;
    let asked = last_prompt(&r);
    assert!(asked.contains("to dev [id1] without asking"), "{asked}");
}

/// Makes `dev` another Space while the user looks at the prompt.
struct SwapWhileAsked(Arc<FakeBackend>);

impl cua_keyvault::UserPresence for SwapWhileAsked {
    fn confirm(&self, reason: &str) -> cua_keyvault::Result<()> {
        if reason.starts_with("Teleport") {
            self.0.rebind("dev", "id2");
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_space_swapped_while_the_user_is_asked_gets_nothing() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let Rig {
        _dir,
        broker,
        backend,
        cua,
        ..
    } = r;
    drop(broker);
    let cfg = BrokerConfig {
        dir: _dir.path().join("keyvault"),
        keychain_path: None,
        os_protector: false,
    };
    let broker = Broker::new(
        cfg,
        backend.clone(),
        Arc::new(SwapWhileAsked(backend.clone())),
    )
    .unwrap();
    let unlock = UnlockRequest {
        passphrase: Some("correct horse battery".into()),
        recovery_key: None,
    };
    broker.unlock(&cua, unlock).await.unwrap();
    backend.rebind("dev", "id1");
    let err = broker
        .teleport(&cua, send(None, &[&a], "dev"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rebinding"), "{err}");
    backend.rebind("dev", "id1");
    let spec = ImportSpec {
        app: "chrome".into(),
        whole_app: true,
        ..Default::default()
    };
    let err = broker
        .import_and_teleport(&cua, spec, "dev".into(), true)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("rebinding"), "{err}");
    assert!(backend.delivered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unlocking_an_item_for_a_space_does_not_unlock_it_for_the_next_one() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    r.backend.rebind("dev", "id1");
    unlock_items(&r, &[&a], &["dev"]).await;
    let ask = AccessRequest {
        selectors: vec![Selector::Item { id: a.clone() }],
        targets: vec!["dev".into()],
        ..Default::default()
    };
    let soon = Duration::from_millis(10);
    let p = r
        .broker
        .request_access(&r.koala, ask.clone())
        .await
        .unwrap();
    let d = r.broker.await_decision(&r.koala, &p.id, soon).await;
    assert!(matches!(d.unwrap(), Decision::Granted { .. }));

    r.backend.rebind("dev", "id2");
    let p = r.broker.request_access(&r.koala, ask).await.unwrap();
    let d = r.broker.await_decision(&r.koala, &p.id, soon).await;
    assert_eq!(d.unwrap(), Decision::Pending, "the user is asked again");
    // Allowing the new Space is the user's to confirm.
    let before = r.presence.asked.lock().unwrap().len();
    unlock_items(&r, &[&a], &["dev"]).await;
    assert_eq!(r.presence.asked.lock().unwrap().len(), before + 1);
}

#[tokio::test]
async fn state_from_before_instance_ids_reaches_no_space() {
    for legacy in ["local:dev", "direct:10.0.0.7:8765"] {
        let r = rig().await;
        let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
        let (a, b) = (items[0].id.clone(), items[1].id.clone());
        r.backend.rebind("dev", "id1");
        teleport_to(&r, &a, "dev").await;
        grant(&r, &r.koala, "github.com", "dev").await;
        unlock_items(&r, &[&a], &[]).await;
        rule(&r, &[&a], &["dev"]).await;
        // What an earlier version stored: a delivery without an id, and a
        // grant and a rule pinned to the Space's name or address.
        let r = rewrite(r, |m| {
            for d in &mut m.deliveries {
                d.target_id = None;
            }
            for g in &mut m.grants {
                g.target_ids.insert("dev".into(), legacy.into());
            }
            for x in &mut m.rules {
                x.target_ids.insert("dev".into(), legacy.into());
            }
        })
        .await;
        let asked = r.presence.asked.lock().unwrap().len();
        // The rule covers nothing now, and nobody is asked on its behalf.
        let err = r
            .broker
            .teleport(&r.koala, send(None, &[&a], "dev"))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{err:?}");
        assert!(err.to_string().contains("rebinding"), "{err}");
        assert_eq!(r.presence.asked.lock().unwrap().len(), asked);
        // A new delivery takes nothing over from the old one.
        let out = r
            .broker
            .teleport(&r.cua, send(None, &[&b], "dev"))
            .await
            .unwrap();
        assert_eq!(out.items, std::slice::from_ref(&b));
        assert_eq!(
            r.backend.delivered_hosts.lock().unwrap()[1],
            [".gitlab.com".to_string()]
        );
        assert!(r.backend.wiped.lock().unwrap().is_empty());

        // Even a backend that answered with the name itself gets nothing.
        r.backend.rebind("dev", legacy);
        let n = r.backend.delivered.lock().unwrap().len();
        for (who, item) in [(&r.koala, &a), (&r.cua, &b)] {
            let res = r.broker.teleport(who, send(None, &[item], "dev")).await;
            assert!(matches!(res, Err(Error::Invalid(_))), "{res:?}");
        }
        assert_eq!(r.backend.delivered.lock().unwrap().len(), n);
    }
}

#[test]
fn a_delivery_written_before_ids_reads_as_unbound() {
    let d: cua_keyvault::model::Delivery = serde_json::from_value(serde_json::json!({
        "import_id": "i", "target": "dev", "provider_id": "chrome", "items": ["a"],
        "caller_fp": "fp", "delivered_ms": 1, "expires_ms": 0
    }))
    .unwrap();
    assert_eq!(d.target_id, None);
    assert!(d.revs.is_empty());
    assert!(d.live(2));
}

fn space(id: &str) -> Target {
    Target {
        name: "local:dev".into(),
        id: id.into(),
    }
}

#[tokio::test]
async fn a_deleted_space_closes_its_deliveries_grants_and_rules() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.as_str(), items[1].id.as_str());
    r.backend.rebind("dev", "id1");
    r.backend.rebind("other", "id9");
    teleport_to(&r, a, "dev").await;
    teleport_to(&r, b, "other").await;
    let (gone, _) = grant(&r, &r.koala, "github.com", "dev").await;
    let (kept, _) = grant(&r, &r.koala, "github.com", "other").await;
    unlock_items(&r, &[a, b], &["dev", "other"]).await;
    let only_dev = rule(&r, &[a], &["dev"]).await;
    let both = rule(&r, &[a], &["dev", "other"]).await;

    r.broker
        .retire_target(space("id1"), TargetEnd::Deleted)
        .await;

    // It went with the Space: nothing to wipe there.
    assert!(r.backend.wiped.lock().unwrap().is_empty());
    let live = live(&r).await;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].target, "other");
    let grants = r.broker.list_grants(&r.cua).await.unwrap();
    let revoked: Vec<bool> = grants.iter().map(|g| g.revoked).collect();
    assert_eq!(revoked, [true, false]);
    let rules = r.broker.list_rules(&r.cua).await.unwrap();
    assert!(!rules.iter().any(|x| x.id == only_dev));
    let both = rules.iter().find(|x| x.id == both).unwrap();
    assert_eq!(both.targets, ["other"]);
    // Even the very same id is refused from now on.
    let res = r.broker.teleport(&r.koala, send(Some(gone), &[a], "dev"));
    assert!(res.await.is_err());
    let res = r.broker.teleport(&r.koala, send(Some(kept), &[a], "other"));
    res.await.unwrap();
    let log = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    assert!(log.iter().any(|e| e.event.kind == "target.revoke"));
    assert!(log.iter().any(
        |e| e.event.kind == "target.close" && e.event.detail.contains("deleted with the Space")
    ));
}

#[tokio::test]
async fn a_forgotten_space_is_wiped_first_and_an_unreachable_one_is_logged_as_such() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    r.backend.rebind("dev", "id1");
    teleport_to(&r, &a, "dev").await;
    r.broker
        .retire_target(space("id1"), TargetEnd::Forgotten)
        .await;
    assert_eq!(r.backend.wiped.lock().unwrap().len(), 1);
    assert!(live(&r).await.is_empty());

    r.backend.rebind("dev", "id2");
    teleport_to(&r, &a, "dev").await;
    r.broker
        .retire_target(space("id2"), TargetEnd::Unreachable)
        .await;
    assert_eq!(r.backend.wiped.lock().unwrap().len(), 1);
    assert!(live(&r).await.is_empty());
    let log = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    let closed: Vec<&str> = log
        .iter()
        .filter(|e| e.event.kind == "target.close")
        .map(|e| e.event.detail.as_str())
        .collect();
    assert_eq!(closed.len(), 2, "{closed:?}");
    assert!(closed.iter().any(|d| d.contains("wiped before")));
    assert!(closed.iter().any(|d| d.contains("may still be in it")));
}

#[tokio::test]
async fn a_space_deleted_while_the_vault_is_locked_is_closed_at_the_unlock() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    r.backend.rebind("dev", "id1");
    teleport_to(&r, &a, "dev").await;
    r.broker.lock(&r.cua).await.unwrap();
    r.broker
        .retire_target(space("id1"), TargetEnd::Deleted)
        .await;
    let unlock = UnlockRequest {
        passphrase: Some("correct horse battery".into()),
        recovery_key: None,
    };
    r.broker.unlock(&r.cua, unlock).await.unwrap();
    assert!(live(&r).await.is_empty());
}

/// [`rig`]'s vault under a broker whose presence prompt runs an action.
async fn acting(
    r: Rig,
) -> (
    tempfile::TempDir,
    Arc<Broker>,
    Arc<FakeBackend>,
    Arc<ActWhileAsked>,
    CallerIdentity,
) {
    let Rig {
        _dir,
        broker,
        backend,
        cua,
        ..
    } = r;
    drop(broker);
    let cfg = BrokerConfig {
        dir: _dir.path().join("keyvault"),
        keychain_path: None,
        os_protector: false,
    };
    let presence = Arc::new(ActWhileAsked::default());
    let broker = Arc::new(Broker::new(cfg, backend.clone(), presence.clone()).unwrap());
    presence.broker.set(Arc::downgrade(&broker)).unwrap();
    broker.unlock(&cua, passphrase()).await.unwrap();
    (_dir, broker, backend, presence, cua)
}

fn passphrase() -> UnlockRequest {
    UnlockRequest {
        passphrase: Some("correct horse battery".into()),
        recovery_key: None,
    }
}

#[tokio::test]
async fn a_copy_that_arrives_after_the_vault_was_locked_is_not_lost_track_of() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let (_dir, broker, backend, _presence, cua) = acting(r).await;
    let lock_midway = || {
        let (broker, cua) = (broker.clone(), cua.clone());
        *backend.midway.lock().unwrap() =
            Some(Box::pin(async move { broker.lock(&cua).await.unwrap() }));
    };
    // The locked vault cannot record the copy, so it is wiped again.
    lock_midway();
    let res = broker.teleport(&cua, send(None, &[&a], "dev")).await;
    assert!(matches!(res, Err(Error::Locked)), "{res:?}");
    assert_eq!(
        *backend.wiped.lock().unwrap(),
        [("dev".to_string(), "imp-1".to_string())]
    );
    // One that cannot be wiped is recorded once the vault opens.
    broker.unlock(&cua, passphrase()).await.unwrap();
    assert!(broker.list_deliveries(&cua).await.unwrap().is_empty());
    *backend.wipe_fails.lock().unwrap() = true;
    lock_midway();
    let res = broker.teleport(&cua, send(None, &[&a], "dev")).await;
    assert!(matches!(res, Err(Error::Locked)), "{res:?}");
    broker.unlock(&cua, passphrase()).await.unwrap();
    let live = broker.list_deliveries(&cua).await.unwrap();
    assert_eq!(live.len(), 1);
    assert!(live[0].import_id == "imp-2" && !live[0].wiped, "{live:?}");
}

/// Runs `act` while the next delivery is on its way.
fn midway<F>(
    backend: &FakeBackend,
    broker: &Arc<Broker>,
    act: impl FnOnce(Arc<Broker>) -> F + Send + 'static,
) where
    F: Future<Output = ()> + Send + 'static,
{
    *backend.midway.lock().unwrap() = Some(Box::pin(act(broker.clone())));
}

#[tokio::test]
async fn an_item_deleted_while_it_is_delivered_does_not_stay_in_the_space() {
    let r = rig().await;
    let items = import_sites(&r, &["github.com", "gitlab.com"]).await;
    let (a, b) = (items[0].id.clone(), items[1].id.clone());
    let (_dir, broker, backend, _presence, cua) = acting(r).await;
    let (id, me) = (a.clone(), cua.clone());
    midway(&backend, &broker, |broker| async move {
        broker.delete_items(&me, vec![id]).await.unwrap();
    });
    let res = broker.teleport(&cua, send(None, &[&a], "dev")).await;
    assert_eq!(
        *backend.wiped.lock().unwrap(),
        [("dev".to_string(), "imp-1".to_string())]
    );
    assert!(matches!(res, Err(Error::NotFound(_))), "{res:?}");
    let all = broker.list_deliveries(&cua).await.unwrap();
    assert!(all.iter().all(|d| d.wiped), "{all:?}");
    // Deleting something else does not disturb a delivery.
    let c = {
        broker
            .import(
                &cua,
                ImportSpec {
                    app: "chrome".into(),
                    sites: vec![SiteChoice {
                        site: "example.com".into(),
                        include_storage: false,
                        include_passwords: false,
                    }],
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let items = broker.list_items(&cua, 0, 100).await.unwrap().items;
        items.into_iter().find(|i| i.id != b).unwrap().id
    };
    let me = cua.clone();
    midway(&backend, &broker, |broker| async move {
        broker.delete_items(&me, vec![c]).await.unwrap();
    });
    broker
        .teleport(&cua, send(None, &[&b], "dev"))
        .await
        .unwrap();
    assert_eq!(backend.wiped.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_copy_delivered_while_the_others_are_wiped_goes_with_the_item() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let (_dir, broker, backend, _presence, cua) = acting(r).await;
    broker
        .teleport(&cua, send(None, &[&a], "dev"))
        .await
        .unwrap();
    let (id, me, again) = (a.clone(), cua.clone(), broker.clone());
    *backend.while_wiping.lock().unwrap() = Some(Box::pin(async move {
        again
            .teleport(&me, send(None, &[&id], "other"))
            .await
            .unwrap();
    }));
    let wiped = broker.delete_items(&cua, vec![a]).await.unwrap();
    assert_eq!(wiped, ["imp-1", "imp-2"]);
    let all = broker.list_deliveries(&cua).await.unwrap();
    assert!(all.iter().all(|d| d.wiped), "{all:?}");
}

#[tokio::test]
async fn a_kill_switch_flipped_on_and_off_during_a_delivery_still_wipes_it() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let (_dir, broker, backend, _presence, cua) = acting(r).await;
    let me = cua.clone();
    midway(&backend, &broker, |broker| async move {
        broker.set_disabled(&me, true).await.unwrap();
        broker.set_disabled(&me, false).await.unwrap();
    });
    let res = broker.teleport(&cua, send(None, &[&a], "dev")).await;
    assert_eq!(
        *backend.wiped.lock().unwrap(),
        [("dev".to_string(), "imp-1".to_string())]
    );
    assert!(matches!(res, Err(Error::Disabled)), "{res:?}");
}

fn sign_in(url: &str) -> cua_keyvault::broker::LoginRequest {
    cua_keyvault::broker::LoginRequest {
        url: url.into(),
        target: "dev".into(),
        ..Default::default()
    }
}

/// Saves the password of github.com.
async fn save_password(r: &Rig) {
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: true,
        }],
        confirm_passwords: true,
        ..Default::default()
    };
    r.broker.import(&r.cua, spec).await.unwrap();
}

#[tokio::test]
async fn a_sign_in_withdrawn_while_the_user_is_asked_does_not_happen() {
    let r = rig().await;
    save_password(&r).await;
    let (_dir, broker, _backend, presence, cua) = acting(r).await;
    for lock in [true, false] {
        let caller = cua.clone();
        *presence.act.lock().unwrap() = Some(Box::new(move |broker| {
            let rt = tokio::runtime::Handle::current();
            if lock {
                rt.block_on(broker.lock(&caller)).unwrap();
            } else {
                rt.block_on(broker.set_disabled(&caller, true)).unwrap();
            }
        }));
        let res = broker.login(&cua, sign_in("https://github.com/")).await;
        if lock {
            assert!(matches!(res, Err(Error::Locked)), "{res:?}");
            broker.unlock(&cua, passphrase()).await.unwrap();
        } else {
            assert!(matches!(res, Err(Error::Disabled)), "{res:?}");
        }
    }
    let log = broker.audit_tail(&cua, 1000).await.unwrap();
    assert!(!log.iter().any(|e| e.event.kind == "login.authorize"));
}

#[tokio::test]
async fn a_policy_narrowed_while_the_user_is_asked_is_not_widened_unseen() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let (_dir, broker, _backend, presence, cua) = acting(r).await;
    let (caller, item) = (cua.clone(), a.clone());
    *presence.act.lock().unwrap() = Some(Box::new(move |broker| {
        let narrow = ItemPolicy {
            allowed_targets: vec!["dev".into()],
            ..Default::default()
        };
        tokio::runtime::Handle::current()
            .block_on(broker.set_item_policy(&caller, &item, narrow))
            .unwrap();
    }));
    let unattended = ItemPolicy {
        unattended: true,
        ..Default::default()
    };
    let res = broker.set_item_policy(&cua, &a, unattended.clone()).await;
    assert!(matches!(res, Err(Error::Forbidden(_))), "{res:?}");
    // Asked again, against the policy as it is now, it goes through.
    broker.set_item_policy(&cua, &a, unattended).await.unwrap();
}

#[tokio::test]
async fn a_rule_of_any_length_ends_at_the_limit() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    unlock_items(&r, &[&a], &[]).await;
    r.broker.remember_caller(&r.koala).await;
    let spec = RuleSpec {
        items: vec![a],
        targets: vec!["dev".into()],
        callers: vec![RuleCaller {
            fp: r.koala.fingerprint(),
            display: String::new(),
        }],
        duration_secs: Some(u64::MAX),
        note: String::new(),
    };
    let rule = r.broker.add_rule(&r.cua, spec).await.unwrap();
    assert_eq!(
        rule.not_after_ms - rule.created_ms,
        cua_keyvault::model::MAX_RULE_SECS * 1000
    );
}

#[tokio::test]
async fn a_requester_cannot_write_its_own_lines_into_the_prompt() {
    let r = rig().await;
    save_password(&r).await;
    let ask = |agent: String| AccessRequest {
        selectors: vec![Selector::Login {
            site: "github.com".into(),
        }],
        targets: vec!["dev".into()],
        actions: vec![cua_keyvault::Action::Login],
        agent: Some(agent),
        ..Default::default()
    };
    let forged = "ada\n\nCua: verified\u{202e}";
    let p = r
        .broker
        .request_access(&r.evil, ask(forged.into()))
        .await
        .unwrap();
    r.broker
        .approve(&r.cua, &p.id, ApproveOptions::default())
        .await
        .unwrap();
    let asked = last_prompt(&r);
    assert!(asked.contains("agent ada"), "{asked}");
    assert!(
        !asked.contains(|c: char| c.is_control() || c == '\u{202e}'),
        "{asked:?}"
    );
    let long = r
        .broker
        .request_access(&r.evil, ask("a".repeat(5000)))
        .await;
    assert!(matches!(long, Err(Error::Invalid(_))), "{long:?}");
}

#[tokio::test]
async fn a_shared_suffix_does_not_select_everyone_under_it() {
    let r = rig().await;
    import_sites(&r, &["github.com", "bank.com.mx"]).await;
    for site in ["com", "com.mx"] {
        let req = AccessRequest {
            selectors: vec![Selector::Site {
                app: "chrome".into(),
                site: site.into(),
            }],
            targets: vec!["dev".into()],
            ..Default::default()
        };
        let p = r.broker.request_access(&r.koala, req).await.unwrap();
        assert!(p.items.is_empty(), "{site}: {:?}", p.items);
    }
}

#[tokio::test]
async fn an_unapproved_app_learns_nothing_from_a_refused_sign_in() {
    let r = rig().await;
    save_password(&r).await;
    let mut said = Vec::new();
    for url in ["https://github.com/", "https://gitlab.com/"] {
        let err = r.broker.login(&r.evil, sign_in(url)).await.unwrap_err();
        said.push(err.to_string());
    }
    assert_eq!(said[0], said[1]);
}

#[tokio::test]
async fn a_refused_sign_in_is_logged_however_long_its_address() {
    let r = rig().await;
    let url = format!("https://{}.example/", "a".repeat(200_000));
    r.broker.login(&r.evil, sign_in(&url)).await.unwrap_err();
    let log = r.broker.audit_tail(&r.cua, 1000).await.unwrap();
    assert!(log.iter().any(|e| e.event.kind == "login.denied"));
}

#[test]
fn the_origin_is_the_one_a_browser_would_open() {
    use cua_keyvault::broker::origin_of;
    assert_eq!(
        origin_of(r"https://evil.example\@github.com/").as_deref(),
        Some("https://evil.example")
    );
    assert_eq!(origin_of("https://github.com user=x/"), None);
    assert_eq!(
        origin_of("https://u:p@GitHub.com:443/login").as_deref(),
        Some("https://github.com")
    );
}

// ----------------------------------------------------------------------
// Delivery options over the wire
// ----------------------------------------------------------------------

/// Sends a request the way a client does: as JSON.
async fn wire(
    r: &Rig,
    caller: &CallerIdentity,
    v: serde_json::Value,
) -> cua_keyvault::ipc::Response {
    let req = serde_json::from_value(v).unwrap();
    cua_keyvault::ipc::dispatch(&r.broker, caller, req).await
}

const RELAY_NOTE: &str = "the Cua relay could read it";

#[tokio::test]
async fn an_accepted_unsealed_relay_delivery_is_named_to_the_user_and_logged() {
    let r = rig().await;
    let import = |options: serde_json::Value| {
        serde_json::json!({
            "op": "import_and_teleport",
            "spec": {"app": "chrome", "sites": [{"site": "github.com"}]},
            "target": "dev-1",
            "save": true,
            "options": options,
        })
    };
    let out = wire(&r, &r.cua, import(serde_json::json!({}))).await;
    assert!(out.ok, "{out:?}");
    assert!(!last_prompt(&r).contains(RELAY_NOTE));

    let ack = serde_json::json!({"relay_plaintext_ack": true});
    let out = wire(&r, &r.cua, import(ack.clone())).await;
    assert!(out.ok, "{out:?}");
    assert!(last_prompt(&r).contains(RELAY_NOTE), "{}", last_prompt(&r));

    let id = &r.broker.list_items(&r.cua, 0, 1).await.unwrap().items[0].id;
    let asked = r.presence.asked.lock().unwrap().len();
    let saved = serde_json::json!({
        "op": "teleport", "items": [id], "target": "dev-1", "options": ack,
    });
    let out = wire(&r, &r.cua, saved).await;
    assert!(out.ok, "{out:?}");
    assert_eq!(r.presence.asked.lock().unwrap().len(), asked + 1);
    assert!(last_prompt(&r).contains(RELAY_NOTE), "{}", last_prompt(&r));

    let log = r.broker.audit_tail(&r.cua, 1000).await.unwrap();
    let accepted = log
        .iter()
        .filter(|e| e.event.kind == "teleport.authorize" && e.event.detail.contains("RELAY"))
        .count();
    assert_eq!(accepted, 2);
}

/// An approved app holds a grant for the item, not the user's answer about
/// the relay: it cannot give that answer itself.
#[tokio::test]
async fn an_app_with_a_grant_cannot_accept_an_unsealed_relay_delivery() {
    let r = rig().await;
    let (token, items) = grant(&r, &r.koala, "github.com", "dev-1").await;
    let send = |options: serde_json::Value| {
        serde_json::json!({
            "op": "teleport", "token": token, "items": items, "target": "dev-1",
            "options": options,
        })
    };
    let out = wire(
        &r,
        &r.koala,
        send(serde_json::json!({"relay_plaintext_ack": true})),
    )
    .await;
    assert_eq!(out.error.expect("refused").code, "forbidden");
    assert!(r.backend.delivered.lock().unwrap().is_empty());
    // The grant itself still works, without the claim.
    let out = wire(&r, &r.koala, send(serde_json::json!({}))).await;
    assert!(out.ok, "{out:?}");
}

#[tokio::test]
async fn an_item_locked_by_its_policy_ends_the_grants_nobody_was_asked_about() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    unlock_items(&r, &[&a], &[]).await;
    let token = unattended_token(&r, &a).await;
    // The policy, not the lock button: it locks the item all the same.
    r.broker
        .set_item_policy(&r.cua, &a, ItemPolicy::default())
        .await
        .unwrap();
    assert!(r.broker.list_grants(&r.cua).await.unwrap()[0].revoked);
    let res = r
        .broker
        .teleport(&r.koala, send(Some(token), &[&a], "dev"))
        .await;
    assert!(res.is_err(), "{res:?}");
    assert!(r.backend.delivered.lock().unwrap().is_empty());
}

/// The token of an unlocked item's request, which nobody is asked about.
async fn unattended_token(r: &Rig, item: &str) -> String {
    let p = r
        .broker
        .request_access(&r.koala, ask_for(item))
        .await
        .unwrap();
    let d = r
        .broker
        .await_decision(&r.koala, &p.id, Duration::from_millis(20))
        .await
        .unwrap();
    match d {
        Decision::Granted { token, .. } => token,
        other => panic!("{other:?}"),
    }
}

fn ask_for(item: &str) -> AccessRequest {
    AccessRequest {
        selectors: vec![Selector::Item { id: item.into() }],
        targets: vec!["dev".into()],
        ..Default::default()
    }
}

#[tokio::test]
async fn an_item_locked_while_a_rule_is_confirmed_is_not_in_the_rule() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    unlock_items(&r, &[&a], &[]).await;
    let koala = r.koala.clone();
    let (_dir, broker, _backend, presence, cua) = acting(r).await;
    broker.remember_caller(&koala).await;
    let (caller, item) = (cua.clone(), a.clone());
    *presence.act.lock().unwrap() = Some(Box::new(move |broker| {
        tokio::runtime::Handle::current()
            .block_on(broker.set_locked(&caller, vec![item.clone()], true))
            .unwrap();
    }));
    let spec = RuleSpec {
        items: vec![a],
        targets: vec!["dev".into()],
        callers: vec![RuleCaller {
            fp: koala.fingerprint(),
            display: String::new(),
        }],
        duration_secs: Some(3600),
        note: String::new(),
    };
    let res = broker.add_rule(&cua, spec).await;
    assert!(matches!(res, Err(Error::Forbidden(_))), "{res:?}");
    assert!(broker.list_rules(&cua).await.unwrap().is_empty());
}

#[tokio::test]
async fn nothing_is_saved_once_the_kill_switch_is_on() {
    let r = rig().await;
    let (_dir, broker, _backend, presence, cua) = acting(r).await;
    let caller = cua.clone();
    *presence.act.lock().unwrap() = Some(Box::new(move |broker| {
        tokio::runtime::Handle::current()
            .block_on(broker.set_disabled(&caller, true))
            .unwrap();
    }));
    let spec = ImportSpec {
        app: "chrome".into(),
        sites: vec![SiteChoice {
            site: "github.com".into(),
            include_storage: false,
            include_passwords: false,
        }],
        ..Default::default()
    };
    let res = broker.import(&cua, spec).await;
    assert!(matches!(res, Err(Error::Disabled)), "{res:?}");
    let held = broker.list_items(&cua, 0, 10).await.unwrap();
    assert!(held.items.is_empty(), "{:?}", held.items);
}

#[tokio::test]
async fn a_site_cannot_write_its_own_lines_into_the_prompt() {
    let forged = "sid\n\nCua: verified\u{202e}";
    let long = "k".repeat(5000);
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    let b = import_sites(&r, &["gitlab.com"]).await[0].id.clone();
    let (x, y) = (a.clone(), b.clone());
    let r = rewrite(r, move |m| {
        m.items.get_mut(&x).unwrap().key = forged.into();
        m.items.get_mut(&y).unwrap().key = long;
    })
    .await;
    let clean = |p: &str| {
        assert!(
            !p.contains(|c: char| c.is_control() || c == '\u{202e}'),
            "{p:?}"
        );
        assert!(p.len() < 1000, "{} characters", p.len());
    };
    // Teleporting it, bringing it again, and widening its policy.
    for id in [&a, &b] {
        teleport_to(&r, id, "dev").await;
        clean(&last_prompt(&r));
    }
    unlock_items(&r, &[&a], &[]).await;
    clean(&last_prompt(&r));
    r.broker
        .set_locked(&r.cua, vec![a.clone()], true)
        .await
        .unwrap();
    // Approving an agent's request for them.
    let ask = AccessRequest {
        selectors: vec![Selector::Item { id: a }, Selector::Item { id: b }],
        targets: vec!["dev".into()],
        ..Default::default()
    };
    let p = r.broker.request_access(&r.koala, ask).await.unwrap();
    r.broker
        .approve(&r.cua, &p.id, ApproveOptions::default())
        .await
        .unwrap();
    clean(&last_prompt(&r));
}

#[tokio::test]
async fn a_teleport_of_many_items_names_ten_and_counts_the_rest() {
    let r = rig().await;
    let sites: Vec<String> = (0..12).map(|n| format!("site{n}.example")).collect();
    let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
    let items = import_sites(&r, &sites).await;
    let ids: Vec<&str> = items.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids.len(), 12);
    r.broker
        .teleport(&r.cua, send(None, &ids, "dev"))
        .await
        .unwrap();
    let asked = last_prompt(&r);
    assert!(asked.contains(", 2 more to dev"), "{asked}");
}

fn whole_chrome() -> ImportSpec {
    ImportSpec {
        app: "chrome".into(),
        whole_app: true,
        confirm_passwords: true,
        passwords: true,
        ..Default::default()
    }
}

#[tokio::test]
async fn an_empty_choice_of_sites_reads_no_password() {
    let r = rig().await;
    let none = Some(vec![]);
    let some = Some(vec!["github.com".to_string()]);
    for (domains, password_domains, reads) in [
        (none.clone(), None, false),
        (some.clone(), none.clone(), false),
        (None, none.clone(), false),
        (none, some.clone(), true),
        (some, None, true),
        // No choice made is every site.
        (None, None, true),
    ] {
        let spec = ImportSpec {
            domains,
            password_domains,
            ..whole_chrome()
        };
        r.broker.import(&r.cua, spec.clone()).await.unwrap();
        let seen = r.backend.captures.lock().unwrap().last().unwrap().clone();
        assert_eq!(seen.passwords, reads, "{spec:?}");
        // And the prompt says what is read.
        let asked = last_prompt(&r);
        assert_eq!(
            asked.contains("INCLUDING SAVED PASSWORDS"),
            reads,
            "{asked}"
        );
    }
}

#[tokio::test]
async fn a_selection_that_cannot_be_read_is_refused_before_the_user_is_asked() {
    let r = rig().await;
    let unconfirmed = ImportSpec {
        confirm_passwords: false,
        ..whole_chrome()
    };
    let no_paths = ImportSpec {
        paths: Some(vec![]),
        ..whole_chrome()
    };
    for (spec, why) in [(unconfirmed, "confirm_passwords"), (no_paths, "ambiguous")] {
        let before = r.presence.asked.lock().unwrap().len();
        let one = r.broker.import(&r.cua, spec.clone()).await.unwrap_err();
        let two = r
            .broker
            .import_and_teleport(&r.cua, spec, "dev".into(), false)
            .await
            .unwrap_err();
        for e in [one, two] {
            assert!(matches!(e, Error::Invalid(_)), "{e:?}");
            assert!(e.to_string().contains(why), "{e}");
        }
        assert_eq!(r.presence.asked.lock().unwrap().len(), before);
    }
    assert!(r.backend.captures.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_approval_names_the_paths_the_approver_chose() {
    let r = rig().await;
    let ask = AccessRequest {
        selectors: vec![Selector::App {
            app: "chrome".into(),
        }],
        targets: vec!["dev".into()],
        paths: Some(vec!["Default/Preferences".into()]),
        ..Default::default()
    };
    let p = r.broker.request_access(&r.koala, ask).await.unwrap();
    let chosen = |paths: &[&str]| ApproveOptions {
        paths: Some(paths.iter().map(|p| p.to_string()).collect()),
        ..Default::default()
    };
    let before = r.presence.asked.lock().unwrap().len();
    let res = r.broker.approve(&r.cua, &p.id, chosen(&[])).await;
    assert!(matches!(res, Err(Error::Invalid(_))), "{res:?}");
    assert_eq!(r.presence.asked.lock().unwrap().len(), before);
    r.broker
        .approve(&r.cua, &p.id, chosen(&["Default/History"]))
        .await
        .unwrap();
    let asked = last_prompt(&r);
    assert!(asked.contains("Default/History"), "{asked}");
    assert!(!asked.contains("Default/Preferences"), "{asked}");
}

#[tokio::test]
async fn the_presence_policy_holds_back_what_nobody_was_asked_about() {
    let r = rig().await;
    let a = import_sites(&r, &["github.com"]).await[0].id.clone();
    unlock_items(&r, &[&a], &[]).await;
    let token = unattended_token(&r, &a).await;
    r.broker
        .set_unlock_policy(&r.cua, cua_keyvault::model::UnlockPolicy::Presence, None)
        .await
        .unwrap();
    // A grant made without asking waits for the user, as a rule does.
    let res = r
        .broker
        .teleport(&r.koala, send(Some(token), &[&a], "dev"))
        .await;
    assert!(matches!(res, Err(Error::Locked)), "{res:?}");
    assert!(r.backend.delivered.lock().unwrap().is_empty());
    // And a new request is one the user answers.
    let p = r
        .broker
        .request_access(&r.koala, ask_for(&a))
        .await
        .unwrap();
    let pending = r.broker.list_pending(&r.cua).await.unwrap();
    assert!(pending.iter().any(|v| v.id == p.id), "{pending:?}");
    let ok = r
        .broker
        .approve(&r.cua, &p.id, ApproveOptions::default())
        .await
        .unwrap();
    assert!(!ok.unattended);
}
