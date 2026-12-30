// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The Keyvault broker behind the MCP `teleport_browser_session` tool (see
//! `cua_cli::teleport_session` for the tool and its contract): a fresh IPC
//! connection per call to the Keyvault the daemon hosts.

use std::time::Duration;

use cua_cli::teleport_session::{
    AccessRequest, Broker, BrokerError, Decision, GrantedItem, requires_cua_app,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// The real Keyvault broker (unix): a fresh IPC connection per call. The grant
// and its capability token are bound to the caller's verified fingerprint, not
// to a connection, so reconnecting is sound.
// ---------------------------------------------------------------------------

/// The Keyvault IPC broker: converts between the tool's own vocabulary and
/// `cua_keyvault::broker::*`, and never mints consent itself.
pub struct KeyvaultBroker;

#[async_trait::async_trait]
impl Broker for KeyvaultBroker {
    async fn request_access(&self, request: &AccessRequest) -> Result<String, BrokerError> {
        let mut client = connect().await?;
        let pending = client
            .request_access(to_kv_access_request(request))
            .await
            .map_err(kv_error)?;
        Ok(pending.id)
    }

    async fn await_decision(&self, id: &str, timeout: Duration) -> Result<Decision, BrokerError> {
        let mut client = connect().await?;
        let decision = client.await_decision(id, timeout).await.map_err(kv_error)?;
        // A grant returns only item ids. Pair each with its registrable domain
        // from the vault metadata so `complete` can keep delivering only the
        // requested sites; unknown ids fall back to the id (fail closed: they
        // will not match any requested site).
        let site_of = match &decision {
            cua_keyvault::broker::Decision::Granted { .. } => {
                // Names (domains) are only listed inside the browse window,
                // which the daemon opens with Touch ID.
                client.browse().await.map_err(kv_error)?;
                let page = client.list_items().await.map_err(kv_error)?;
                site_map(page.items)
            }
            _ => std::collections::HashMap::new(),
        };
        Ok(cli_decision(decision, &site_of))
    }

    async fn teleport(
        &self,
        token: &str,
        items: &[String],
        target: &str,
    ) -> Result<Value, BrokerError> {
        let mut client = connect().await?;
        let outcome = client
            .teleport(to_kv_teleport_request(token, items, target))
            .await
            .map_err(kv_error)?;
        Ok(serde_json::to_value(outcome).unwrap_or(Value::Null))
    }
}

/// Connects to the default Keyvault socket; any connect failure means there is
/// no reachable, verified Keyvault, so the tool asks for the Cua app.
async fn connect() -> Result<cua_keyvault::client::KeyvaultClient, BrokerError> {
    cua_keyvault::client::KeyvaultClient::connect_default()
        .await
        .map_err(connect_error)
}

/// A [`SiteSelector`] request becomes a Keyvault `Site`-selector request for the
/// teleport action, asking for a single use: a site may expand to many per-secret
/// items (cookies and storage entries), and `complete` delivers every matched
/// item in one teleport call.
fn to_kv_access_request(request: &AccessRequest) -> cua_keyvault::broker::AccessRequest {
    cua_keyvault::broker::AccessRequest {
        selectors: request
            .selectors
            .iter()
            .map(|s| cua_keyvault::broker::Selector::Site {
                app: s.app.clone(),
                site: s.site.clone(),
            })
            .collect(),
        targets: request.targets.clone(),
        actions: vec![cua_keyvault::capability::Action::Teleport],
        duration_secs: Some(request.duration.as_secs()),
        uses: Some(1),
        reason: request.reason.clone(),
        claimed_name: None,
        agent: None,
        paths: None,
    }
}

/// Builds one Keyvault [`cua_keyvault::broker::TeleportRequest`] covering all
/// matched item ids so a single grant use delivers the entire approved selection.
fn to_kv_teleport_request(
    token: &str,
    items: &[String],
    target: &str,
) -> cua_keyvault::broker::TeleportRequest {
    cua_keyvault::broker::TeleportRequest {
        token: Some(token.to_string()),
        items: items.to_vec(),
        target: target.to_string(),
        include_passwords: false,
        launch: false,
    }
}

/// Pairs each vault item id with its registrable domain from browse metadata.
fn site_map(
    items: Vec<cua_keyvault::model::ItemMeta>,
) -> std::collections::HashMap<String, String> {
    items
        .into_iter()
        .filter_map(|m| {
            m.domain
                .as_deref()
                .map(cua_keyvault::record::site_of)
                .map(|s| (m.id, s))
        })
        .collect()
}

/// Converts a Keyvault decision into the tool's own [`Decision`], pairing each
/// granted item id with its site from `site_of`.
fn cli_decision(
    decision: cua_keyvault::broker::Decision,
    site_of: &std::collections::HashMap<String, String>,
) -> Decision {
    match decision {
        cua_keyvault::broker::Decision::Pending => Decision::Pending,
        cua_keyvault::broker::Decision::Denied { reason } => Decision::Denied(reason),
        cua_keyvault::broker::Decision::Granted { token, items, .. } => Decision::Granted {
            token,
            items: items
                .into_iter()
                .map(|id| {
                    let site = site_of.get(&id).cloned().unwrap_or_else(|| id.clone());
                    GrantedItem { id, site }
                })
                .collect(),
        },
    }
}

/// Every connect failure (nothing listening, an impostor, or any other error)
/// means no reachable/verified Keyvault: ask for the Cua app.
fn connect_error(_e: cua_keyvault::client::ConnectError) -> BrokerError {
    requires_cua_app()
}

/// A live Keyvault returned an error: surface its wire code and message.
fn kv_error(e: cua_keyvault::Error) -> BrokerError {
    BrokerError::Keyvault {
        code: cua_keyvault::ipc::error_code(&e).to_string(),
        message: e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_cli::teleport_session::{DEFAULT_DURATION, SiteSelector, complete, request};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        requests: Mutex<Vec<AccessRequest>>,
        decision: Mutex<Option<Decision>>,
        delivered: Mutex<Vec<(String, Vec<String>, String)>>,
    }

    #[async_trait::async_trait]
    impl Broker for Fake {
        async fn request_access(&self, r: &AccessRequest) -> Result<String, BrokerError> {
            self.requests.lock().unwrap().push(r.clone());
            Ok("req-1".into())
        }
        async fn await_decision(&self, id: &str, _: Duration) -> Result<Decision, BrokerError> {
            assert_eq!(id, "req-1");
            Ok(self
                .decision
                .lock()
                .unwrap()
                .clone()
                .unwrap_or(Decision::Pending))
        }
        async fn teleport(
            &self,
            token: &str,
            items: &[String],
            target: &str,
        ) -> Result<Value, BrokerError> {
            self.delivered
                .lock()
                .unwrap()
                .push((token.into(), items.to_vec(), target.into()));
            Ok(json!({"import_id": format!("imp-{}", items.join(","))}))
        }
    }

    /// The Keyvault conversion layer: a keyvault-style granted decision pairs
    /// each item id with its site, and `complete` then delivers every matched
    /// item for the requested sites in one teleport call and none for an
    /// unrequested site.
    #[tokio::test]
    async fn keyvault_grant_delivers_only_requested_sites() {
        use std::collections::HashMap;
        // The vault knows all three items' sites, but only github.com was requested.
        let site_of = HashMap::from([
            ("i-gh-1".to_string(), "github.com".to_string()),
            ("i-gh-2".to_string(), "github.com".to_string()),
            ("i-x".to_string(), "example.org".to_string()),
        ]);
        let kv = cua_keyvault::broker::Decision::Granted {
            token: "cuakv1.tok".into(),
            grant_id: "g-1".into(),
            items: vec!["i-gh-1".into(), "i-gh-2".into(), "i-x".into()],
            targets: vec!["local:web".into()],
            not_after_ms: 0,
        };
        // Conversion pairs id -> site.
        let converted = cli_decision(kv, &site_of);
        assert_eq!(
            converted,
            Decision::Granted {
                token: "cuakv1.tok".into(),
                items: vec![
                    GrantedItem {
                        id: "i-gh-1".into(),
                        site: "github.com".into()
                    },
                    GrantedItem {
                        id: "i-gh-2".into(),
                        site: "github.com".into()
                    },
                    GrantedItem {
                        id: "i-x".into(),
                        site: "example.org".into()
                    },
                ],
            }
        );
        // Run it through `complete` with only github.com requested.
        let fake = Fake::default();
        *fake.decision.lock().unwrap() = Some(converted);
        let requested = vec!["github.com".to_string()];
        let done = complete(&fake, "local:web", "chrome", &requested, "req-1")
            .await
            .unwrap();
        assert_eq!(done["moved"], true);
        // Exactly one teleport, covering both github.com items, none for example.org.
        assert_eq!(
            *fake.delivered.lock().unwrap(),
            [(
                "cuakv1.tok".to_string(),
                vec!["i-gh-1".to_string(), "i-gh-2".to_string()],
                "local:web".to_string()
            )]
        );
        assert!(!done.to_string().contains("cuakv1"), "token never leaves");
    }

    /// A connect failure maps to `requires_cua_app`, and a live-Keyvault error
    /// keeps its wire code.
    #[test]
    fn connect_and_keyvault_errors_map() {
        use cua_keyvault::client::ConnectError;
        for e in [
            ConnectError::NotRunning("/x/keyvault.sock".into()),
            ConnectError::Impostor {
                path: "/x/keyvault.sock".into(),
                who: "some other process".into(),
            },
            ConnectError::Other("boom".into()),
        ] {
            let mapped = connect_error(e);
            assert_eq!(mapped.kind(), "requires_cua_app");
            assert!(mapped.message().contains("https://cua.ai/download"));
        }
        match kv_error(cua_keyvault::Error::Denied("the user declined".into())) {
            BrokerError::Keyvault { code, .. } => assert_eq!(code, "denied"),
            other => panic!("expected a keyvault error, got {other:?}"),
        }
    }

    /// The tool's site selectors become Keyvault `Site` selectors for the
    /// teleport action, asking for a single use because `complete` delivers
    /// every matched item across all requested sites in one teleport call.
    #[test]
    fn access_request_conversion() {
        let req = AccessRequest {
            selectors: vec![
                SiteSelector {
                    app: "chrome".into(),
                    site: "github.com".into(),
                },
                SiteSelector {
                    app: "chrome".into(),
                    site: "news.ycombinator.com".into(),
                },
            ],
            targets: vec!["local:web".into()],
            duration: DEFAULT_DURATION,
            reason: "log in".into(),
        };
        let kv = to_kv_access_request(&req);
        assert_eq!(kv.targets, ["local:web"]);
        assert_eq!(kv.uses, Some(1));
        assert_eq!(kv.duration_secs, Some(DEFAULT_DURATION.as_secs()));
        assert_eq!(kv.actions, vec![cua_keyvault::capability::Action::Teleport]);
        assert_eq!(
            kv.selectors,
            vec![
                cua_keyvault::broker::Selector::Site {
                    app: "chrome".into(),
                    site: "github.com".into(),
                },
                cua_keyvault::broker::Selector::Site {
                    app: "chrome".into(),
                    site: "news.ycombinator.com".into(),
                },
            ]
        );
    }

    #[derive(Default)]
    struct TestBackend {
        delivered: Mutex<Vec<(String, Vec<cua_keyvault::model::PayloadEntry>)>>,
    }

    fn cookie_item(
        app: &str,
        host: &str,
        name: &str,
        value: &str,
    ) -> cua_keyvault::broker::Captured {
        let rec = cua_keyvault::record::cookie_record(&cua_keyvault::record::CookieRecord {
            creation_utc: None,
            expires_utc: 0,
            host_key: host.into(),
            http_only: true,
            last_update_utc: None,
            name: name.into(),
            partition_key: None,
            last_access_utc: None,
            source_type: None,
            has_cross_site_ancestor: None,
            path: "/".into(),
            priority: None,
            same_site: -1,
            secure: true,
            source_port: None,
            source_scheme: None,
            value: value.as_bytes().to_vec(),
        })
        .unwrap();
        let (meta, payload) = rec.into_item(app, "Chrome", "Default", "full");
        cua_keyvault::broker::Captured { meta, payload }
    }

    fn storage_item(
        app: &str,
        origin: &str,
        key: &str,
        value: &str,
    ) -> cua_keyvault::broker::Captured {
        let rec =
            cua_keyvault::record::local_storage_record(&cua_keyvault::record::LocalStorageRecord {
                origin: origin.into(),
                key: key.into(),
                value: value.into(),
                key_raw: None,
                value_raw: None,
            })
            .unwrap();
        let (meta, payload) = rec.into_item(app, "Chrome", "Default", "full");
        cua_keyvault::broker::Captured { meta, payload }
    }

    #[async_trait::async_trait]
    impl cua_keyvault::broker::Backend for TestBackend {
        fn resolve_target(&self, name: &str) -> cua_keyvault::Result<String> {
            Ok(format!("instance-of-{name}"))
        }

        fn inventory(
            &self,
            app: &str,
            _profile: Option<&str>,
        ) -> cua_keyvault::Result<cua_keyvault::broker::Inventory> {
            Ok(cua_keyvault::broker::Inventory {
                provider_id: app.into(),
                app_display: app.into(),
                ..Default::default()
            })
        }

        fn capture(
            &self,
            spec: &cua_keyvault::broker::ImportSpec,
        ) -> cua_keyvault::Result<Vec<cua_keyvault::broker::Captured>> {
            let mut out = Vec::new();
            for s in &spec.sites {
                match s.site.as_str() {
                    "x.com" => {
                        out.push(cookie_item(&spec.app, ".x.com", "auth_token", "tok-1"));
                        out.push(cookie_item(&spec.app, ".x.com", "ct0", "csrf-1"));
                        out.push(cookie_item(&spec.app, ".api.x.com", "guest_id", "g-1"));
                        if s.include_storage {
                            out.push(storage_item(&spec.app, "https://x.com", "theme", "dark"));
                        }
                    }
                    "github.com" => {
                        out.push(cookie_item(
                            &spec.app,
                            ".github.com",
                            "user_session",
                            "gh-1",
                        ));
                        out.push(cookie_item(&spec.app, ".github.com", "logged_in", "yes"));
                    }
                    other => {
                        out.push(cookie_item(&spec.app, &format!(".{other}"), "sid", "v"));
                    }
                }
            }
            Ok(out)
        }

        fn capture_passwords(
            &self,
            spec: &cua_keyvault::broker::PasswordImportSpec,
        ) -> cua_keyvault::Result<Vec<cua_keyvault::broker::Captured>> {
            let rec = cua_keyvault::record::password_record(&cua_keyvault::model::LoginRecord {
                origin: "https://x.com".into(),
                username: "alice".into(),
                password: "pw".into(),
            })
            .unwrap();
            let (meta, payload) = rec.into_item(&spec.app, "Chrome", "Default", "full");
            Ok(vec![cua_keyvault::broker::Captured { meta, payload }])
        }

        async fn deliver(
            &self,
            target: &cua_keyvault::broker::Target,
            _provider_id: &str,
            _scope: &str,
            entries: Vec<cua_keyvault::model::PayloadEntry>,
            _expires_ms: u64,
        ) -> cua_keyvault::Result<cua_keyvault::broker::DeliveryOutcome> {
            let paths: Vec<String> = entries.iter().map(|e| e.rel_path.clone()).collect();
            let mut d = self.delivered.lock().unwrap();
            d.push((target.name.clone(), entries));
            Ok(cua_keyvault::broker::DeliveryOutcome {
                import_id: format!("imp-{}", d.len()),
                imported: paths,
                ..Default::default()
            })
        }

        async fn wipe(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
        ) -> cua_keyvault::Result<Vec<String>> {
            Ok(vec![])
        }
    }

    /// Drives a real [`cua_keyvault::broker::Broker`] through the exact
    /// request/decision/teleport helpers that [`KeyvaultBroker`] uses.
    struct InProcessBroker {
        broker: Arc<cua_keyvault::broker::Broker>,
        caller: cua_keyvault::CallerIdentity,
        last_token: Mutex<Option<String>>,
    }

    #[async_trait::async_trait]
    impl Broker for InProcessBroker {
        async fn request_access(&self, req: &AccessRequest) -> Result<String, BrokerError> {
            let pending = self
                .broker
                .request_access(&self.caller, to_kv_access_request(req))
                .await
                .map_err(kv_error)?;
            Ok(pending.id)
        }

        async fn await_decision(
            &self,
            id: &str,
            timeout: Duration,
        ) -> Result<Decision, BrokerError> {
            let decision = self
                .broker
                .await_decision(&self.caller, id, timeout)
                .await
                .map_err(kv_error)?;
            if let cua_keyvault::broker::Decision::Granted { token, .. } = &decision {
                *self.last_token.lock().unwrap() = Some(token.clone());
            }
            let site_of = match &decision {
                cua_keyvault::broker::Decision::Granted { .. } => {
                    self.broker.browse(&self.caller).await.map_err(kv_error)?;
                    let page = self
                        .broker
                        .list_items(&self.caller, 0, 1000)
                        .await
                        .map_err(kv_error)?;
                    site_map(page.items)
                }
                _ => std::collections::HashMap::new(),
            };
            Ok(cli_decision(decision, &site_of))
        }

        async fn teleport(
            &self,
            token: &str,
            items: &[String],
            target: &str,
        ) -> Result<Value, BrokerError> {
            let outcome = self
                .broker
                .teleport(&self.caller, to_kv_teleport_request(token, items, target))
                .await
                .map_err(kv_error)?;
            Ok(serde_json::to_value(outcome).unwrap_or(Value::Null))
        }
    }

    fn decoded_cookie_names(entries: &[cua_keyvault::model::PayloadEntry]) -> Vec<String> {
        use base64::Engine as _;
        let mut names: Vec<String> = entries
            .iter()
            .filter(|e| e.rel_path == cua_keyvault::record::COOKIES_ENTRY)
            .flat_map(|e| {
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(&e.data)
                    .unwrap();
                let rows: Vec<Value> = serde_json::from_slice(&raw).unwrap();
                rows.into_iter()
                    .map(|r| r["name"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .collect();
        names.sort();
        names
    }

    /// Reproduces #5717 against a real Keyvault broker: requesting one site
    /// (`x.com`) whose session spans multiple per-secret items delivers all of
    /// them in a single grant use (both on cold import and from a warm vault),
    /// while refusing unauthorized items, saved passwords and post-delivery replay.
    #[tokio::test]
    async fn single_site_multi_item_delivery_succeeds_and_refuses_replay_or_extra_items() {
        use cua_keyvault::broker::{
            ApproveOptions, Broker as KvBroker, BrokerConfig, FakePresence, ImportSpec,
            InitRequest, PasswordImportSpec, SiteChoice,
        };

        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(TestBackend::default());
        let presence = Arc::new(FakePresence::new(true));
        let kv = Arc::new(
            KvBroker::new(
                BrokerConfig {
                    dir: dir.path().join("keyvault"),
                    keychain_path: None,
                    os_protector: false,
                },
                backend.clone(),
                presence,
            )
            .unwrap(),
        );
        let cua = cua_keyvault::CallerIdentity::for_tests("com.trycua.cua", true);
        kv.init(
            &cua,
            InitRequest {
                os_protector: false,
                passphrase: Some("correct horse battery".into()),
                recovery_key: false,
            },
        )
        .await
        .unwrap();

        let adapter = InProcessBroker {
            broker: kv.clone(),
            caller: cua.clone(),
            last_token: Mutex::new(None),
        };
        let x_sites = vec!["x.com".to_string()];

        // 1. Cold import on approval: 3 cookies under x.com (.x.com + .api.x.com).
        let ask = request(
            &adapter,
            "local:x-timeline",
            "chrome",
            &x_sites,
            DEFAULT_DURATION,
            "",
        )
        .await
        .unwrap();
        let req_id = ask["request_id"].as_str().unwrap().to_string();
        let grant = kv
            .approve(&cua, &req_id, ApproveOptions::default())
            .await
            .unwrap();
        assert_eq!(grant.uses_left, Some(1));
        assert_eq!(grant.items.len(), 3);

        let done = complete(&adapter, "local:x-timeline", "chrome", &x_sites, &req_id)
            .await
            .unwrap();
        assert_eq!(done["moved"], true);
        assert!(!done.to_string().contains("cuakv1"), "token never leaves");
        {
            let deliveries = backend.delivered.lock().unwrap();
            assert_eq!(deliveries.len(), 1, "all 3 items delivered in one call");
            assert_eq!(deliveries[0].0, "local:x-timeline");
            assert_eq!(
                decoded_cookie_names(&deliveries[0].1),
                vec!["auth_token", "ct0", "guest_id"]
            );
        }
        let audit = kv.audit_tail(&cua, 50).await.unwrap();
        assert!(
            audit
                .iter()
                .any(|e| e.event.kind == "teleport.authorize" && e.event.detail.contains("items=3")),
            "expected teleport.authorize with items=3: {audit:?}"
        );
        assert_eq!(
            audit
                .iter()
                .filter(|e| e.event.kind == "teleport.deliver")
                .count(),
            3
        );
        assert!(
            !audit.iter().any(|e| e.event.kind == "teleport.deny"),
            "no deny events during valid delivery"
        );

        // Replay of the consumed token (single item or full batch) is refused.
        let tok1 = adapter.last_token.lock().unwrap().clone().unwrap();
        for replay_items in [vec![grant.items[0].clone()], grant.items.clone()] {
            let err = kv
                .teleport(
                    &cua,
                    to_kv_teleport_request(&tok1, &replay_items, "local:x-timeline"),
                )
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("revoked or expired"),
                "expected exhausted grant refusal, got: {err}"
            );
        }
        assert_eq!(
            complete(&adapter, "local:x-timeline", "chrome", &x_sites, &req_id)
                .await
                .unwrap_err()
                .kind(),
            "not_found"
        );

        // 2. Warm vault: add x.com localStorage, an x.com password (must stay
        //    sealed), and unrelated github.com cookies (must stay out).
        kv.import(
            &cua,
            ImportSpec {
                app: "chrome".into(),
                sites: vec![
                    SiteChoice {
                        site: "x.com".into(),
                        include_storage: true,
                        include_passwords: false,
                    },
                    SiteChoice {
                        site: "github.com".into(),
                        include_storage: false,
                        include_passwords: false,
                    },
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        kv.import_passwords(
            &cua,
            PasswordImportSpec {
                app: "chrome".into(),
                profile: None,
                sites: vec!["x.com".into()],
            },
        )
        .await
        .unwrap();
        kv.browse(&cua).await.unwrap();
        let all = kv.list_items(&cua, 0, 1000).await.unwrap().items;
        let gh_id = all
            .iter()
            .find(|i| i.domain.as_deref() == Some(".github.com"))
            .unwrap()
            .id
            .clone();
        let pw_id = all
            .iter()
            .find(|i| i.kind == cua_keyvault::model::ItemKind::Password)
            .unwrap()
            .id
            .clone();

        // Extra unauthorized items (github.com cookie, x.com password) are
        // refused on the live x.com grant without delivering anything.
        let ask_probe = request(
            &adapter,
            "local:x-timeline",
            "chrome",
            &x_sites,
            DEFAULT_DURATION,
            "",
        )
        .await
        .unwrap();
        let probe_id = ask_probe["request_id"].as_str().unwrap().to_string();
        let probe_grant = kv
            .approve(&cua, &probe_id, ApproveOptions::default())
            .await
            .unwrap();
        assert_eq!(probe_grant.uses_left, Some(1));
        assert_eq!(probe_grant.items.len(), 4, "3 cookies + 1 localStorage");
        assert!(!probe_grant.items.contains(&gh_id));
        assert!(!probe_grant.items.contains(&pw_id));
        let cua_keyvault::broker::Decision::Granted {
            token: probe_tok,
            items: probe_items,
            ..
        } = kv
            .await_decision(&cua, &probe_id, Duration::from_secs(1))
            .await
            .unwrap()
        else {
            panic!("expected grant");
        };
        for forbidden in [&gh_id, &pw_id] {
            let mut batch = probe_items.clone();
            batch.push(forbidden.clone());
            let err = kv
                .teleport(
                    &cua,
                    to_kv_teleport_request(&probe_tok, &batch, "local:x-timeline"),
                )
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("does not cover this item"),
                "expected unauthorized item refusal, got: {err}"
            );
        }
        assert_eq!(backend.delivered.lock().unwrap().len(), 1);
        kv.revoke_grant(&cua, &probe_grant.id).await.unwrap();

        // Warm-vault x.com delivery via `complete` delivers all 3 cookies +
        // localStorage in one call to a fresh sandbox and excludes github.com.
        let ask2 = request(
            &adapter,
            "local:x-timeline-2",
            "chrome",
            &x_sites,
            DEFAULT_DURATION,
            "",
        )
        .await
        .unwrap();
        let req2 = ask2["request_id"].as_str().unwrap().to_string();
        kv.approve(&cua, &req2, ApproveOptions::default())
            .await
            .unwrap();
        let done2 = complete(&adapter, "local:x-timeline-2", "chrome", &x_sites, &req2)
            .await
            .unwrap();
        assert_eq!(done2["moved"], true);
        {
            let deliveries = backend.delivered.lock().unwrap();
            assert_eq!(deliveries.len(), 2);
            assert_eq!(
                decoded_cookie_names(&deliveries[1].1),
                vec!["auth_token", "ct0", "guest_id"]
            );
            assert!(
                deliveries[1]
                    .1
                    .iter()
                    .any(|e| e.rel_path == cua_keyvault::record::LOCAL_STORAGE_ENTRY),
                "x.com localStorage delivered in the same batch"
            );
            assert!(
                !deliveries[1]
                    .1
                    .iter()
                    .any(|e| e.rel_path == cua_keyvault::record::LOGINS_ENTRY),
                "saved password never delivered"
            );
        }

        // 3. Multi-site request (x.com + github.com) still uses a single-use
        //    grant and delivers all 6 deliverable items in one call.
        let both = vec!["x.com".to_string(), "github.com".to_string()];
        let ask3 = request(
            &adapter,
            "local:both",
            "chrome",
            &both,
            DEFAULT_DURATION,
            "",
        )
        .await
        .unwrap();
        let req3 = ask3["request_id"].as_str().unwrap().to_string();
        let grant3 = kv
            .approve(&cua, &req3, ApproveOptions::default())
            .await
            .unwrap();
        assert_eq!(grant3.uses_left, Some(1));
        assert_eq!(grant3.items.len(), 6);
        let done3 = complete(&adapter, "local:both", "chrome", &both, &req3)
            .await
            .unwrap();
        assert_eq!(done3["moved"], true);
        assert_eq!(done3["delivered"].as_array().unwrap().len(), 2);
        {
            let deliveries = backend.delivered.lock().unwrap();
            assert_eq!(deliveries.len(), 3);
            assert_eq!(
                decoded_cookie_names(&deliveries[2].1),
                vec!["auth_token", "ct0", "guest_id", "logged_in", "user_session"]
            );
        }
        let tok3 = adapter.last_token.lock().unwrap().clone().unwrap();
        assert!(
            kv.teleport(
                &cua,
                to_kv_teleport_request(&tok3, &grant3.items, "local:both")
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("revoked or expired")
        );
    }
}
