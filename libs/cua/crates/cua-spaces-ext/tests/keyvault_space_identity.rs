// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the Keyvault binds to a Space ends with that Space. The daemon's real
//! delivery `Backend` over a real Spaces registry and sandbox store: a Space
//! deleted and made again under its name, forked, or added again at its
//! address has another instance id, so nothing approved for the earlier one
//! reaches it, and ending a Space closes its deliveries, grants and rules.
//!
//! Host-safe: temp dirs, a fake local runtime, loopback mock spacesds, a
//! fixed in-memory session.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cua_keyvault::broker::{
    AccessRequest, ApproveOptions, Backend, Broker, Decision, FakePresence, ImportSpec,
    InitRequest, RuleSpec, Selector, Target, TeleportRequest,
};
use cua_keyvault::model::{ItemPolicy, RuleCaller};
use cua_keyvault::{CallerIdentity, Error as KvError};
use cua_sandbox_core::placement::On;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    RuntimeError, Sandboxes,
};
use cua_spaces::instance::{SpaceEnd, SpaceRetirement};
use cua_spaces::{SpaceCreate, SpaceId, Spaces};
use cua_spaces_ext::daemon::keyvault::{DaemonBackend, Keyvault};
use cua_spaces_ext::teleport::AppSessions;
use cua_spacesd_client::testing::{MockAuth, MockServer};
use cua_teleport::bundle::BundleWriter;
use cua_teleport::{
    AppRef, ExportProvider, ExportRegistry, FakeHost, HostEffects, ManifestItem, Platform,
    TransferManifest, TransferScope, WindowRef,
};

/// The files the fake app offers, each with a value of its own.
const FILES: [(&str, &[u8]); 2] = [
    ("Default/Cookies", b"SEKRIT-session-a"),
    ("Default/Bookmarks", b"SEKRIT-session-b"),
];

struct FixedProvider(Arc<dyn HostEffects>);

impl ExportProvider for FixedProvider {
    fn id(&self) -> &str {
        "fixed"
    }
    fn display_name(&self) -> &str {
        "Fixed app (test)"
    }
    fn host(&self) -> &dyn HostEffects {
        self.0.as_ref()
    }
    fn platform_supported(&self, _: Platform) -> bool {
        true
    }
    fn matches(&self, app: &AppRef) -> bool {
        app.app_id == "fixed"
    }
    fn app_ids(&self) -> &[&str] {
        &["fixed"]
    }
    fn manifest(
        &self,
        _: &AppRef,
        _: Option<&WindowRef>,
        scope: TransferScope,
    ) -> cua_teleport::Result<TransferManifest> {
        let items: Vec<ManifestItem> = FILES
            .iter()
            .map(|(path, bytes)| ManifestItem {
                label: path.to_string(),
                rel_path: path.to_string(),
                est_bytes: bytes.len() as u64,
                count: None,
                count_noun: None,
                sensitive: false,
                default_checked: true,
            })
            .collect();
        Ok(TransferManifest {
            provider_id: "fixed".into(),
            app_display_name: "Fixed app (test)".into(),
            scope,
            total_est_bytes: items.iter().map(|i| i.est_bytes).sum(),
            items,
            notes: vec![],
        })
    }
    fn capture_selected(
        &self,
        _: &AppRef,
        scope: TransferScope,
        include: Option<&HashSet<String>>,
        out: &mut dyn Write,
    ) -> cua_teleport::Result<()> {
        let mut w = BundleWriter::new(out, "fixed", "Fixed app (test)", scope);
        for (path, bytes) in FILES {
            if include.is_none_or(|i| i.contains(path)) {
                w.add_bytes(path, 0o600, bytes)?;
            }
        }
        w.finish()?;
        Ok(())
    }
}

/// A local runtime whose instances all answer at the current mock spacesd.
#[derive(Default)]
struct FakeRuntime {
    port: Mutex<u16>,
    running: Mutex<BTreeSet<String>>,
}

impl FakeRuntime {
    fn up(&self, name: &str) -> LocalInstance {
        self.running.lock().unwrap().insert(name.into());
        LocalInstance {
            name: name.into(),
            backend: "fake".into(),
            status: InstanceStatus::Running,
            endpoints: self.at(),
        }
    }
    fn at(&self) -> LocalEndpoints {
        LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: BTreeMap::from([(3211, *self.port.lock().unwrap())]),
            ..Default::default()
        }
    }
}

#[async_trait::async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "fake".into()
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        Ok(self.up(&spec.name))
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        Ok(self.up(name))
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        if self.running.lock().unwrap().contains(name) {
            Ok(InstanceStatus::Running)
        } else {
            Err(RuntimeError::NotFound(name.into()))
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(self.at())
    }
    async fn fork(&self, _: &str, _: &str) -> Result<(), RuntimeError> {
        Ok(())
    }
}

struct Rig {
    home: tempfile::TempDir,
    rt: Arc<FakeRuntime>,
    spaces: Spaces,
    backend: Arc<DaemonBackend>,
    broker: Arc<Broker>,
    cua: CallerIdentity,
    koala: CallerIdentity,
}

async fn rig() -> Rig {
    let home = tempfile::tempdir().unwrap();
    let rt = Arc::new(FakeRuntime::default());
    let spaces = Spaces::builder()
        .home(home.path())
        .operator_display(Arc::new(cua_spaces::operator::NoDisplay))
        .probe_timeout(Duration::from_secs(20))
        .sandboxes(
            Sandboxes::builder()
                .local(rt.clone())
                .state_dir(home.path().join("sandboxes"))
                .build(),
        )
        .build();
    let mut registry = ExportRegistry::new();
    registry.register(Box::new(FixedProvider(Arc::new(FakeHost::new()))));
    let sessions = Arc::new(AppSessions::from_registry(registry));
    let backend = Arc::new(DaemonBackend::new(spaces.clone(), sessions));
    let kv = Keyvault::new(
        home.path().join("keyvault"),
        backend.clone(),
        Arc::new(FakePresence::new(true)),
        false,
    )
    .unwrap();
    // As the daemon does at start.
    spaces.set_space_retirement(Some(kv.retirement()));
    let broker = kv.broker();
    let cua = CallerIdentity::for_tests("com.trycua.cua", true);
    let init = InitRequest {
        passphrase: Some("correct horse battery".into()),
        ..Default::default()
    };
    broker.init(&cua, init).await.unwrap();
    Rig {
        home,
        rt,
        spaces,
        backend,
        broker,
        cua,
        koala: CallerIdentity::for_tests("com.example.koalabot", false),
    }
}

async fn mock() -> MockServer {
    MockServer::start(MockAuth::default()).await
}

impl Rig {
    /// Makes local Space `name`, answered by `at`.
    async fn create(&self, name: &str, at: &MockServer) {
        *self.rt.port.lock().unwrap() = at.addr.port();
        let req = SpaceCreate {
            on: Some(On::Local),
            image: Some("ghcr.io/trycua/linux:24.04".into()),
            spacesd: Some(true),
            name: Some(name.into()),
            timeout: Some(Duration::from_secs(30)),
            ..Default::default()
        };
        self.spaces.create(req).await.unwrap().ready().unwrap();
    }

    fn id_of(&self, target: &str) -> String {
        let id = self.backend.resolve_target(target).unwrap();
        assert_eq!(id.len(), 32, "{id}");
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()), "{id}");
        id
    }

    /// Saves both files; returns their item ids in `FILES` order.
    async fn import(&self) -> Vec<String> {
        let spec = ImportSpec {
            app: "fixed".into(),
            whole_app: true,
            ..Default::default()
        };
        self.broker.import(&self.cua, spec).await.unwrap();
        self.broker.browse(&self.cua).await.unwrap();
        let page = self.broker.list_items(&self.cua, 0, 10).await.unwrap();
        FILES
            .iter()
            .map(|(p, _)| page.items.iter().find(|i| i.key == *p).unwrap().id.clone())
            .collect()
    }

    async fn send(
        &self,
        who: &CallerIdentity,
        token: Option<String>,
        item: &str,
        target: &str,
    ) -> Result<Vec<String>, KvError> {
        let req = TeleportRequest {
            token,
            items: vec![item.into()],
            target: target.into(),
            ..Default::default()
        };
        self.broker.teleport(who, req).await.map(|o| o.items)
    }

    /// A many-use grant of `item` into `target` for the third party.
    async fn grant(&self, item: &str, target: &str) -> String {
        let ask = AccessRequest {
            selectors: vec![Selector::Item { id: item.into() }],
            targets: vec![target.into()],
            uses: Some(0),
            ..Default::default()
        };
        let p = self.broker.request_access(&self.koala, ask).await.unwrap();
        self.broker
            .approve(&self.cua, &p.id, ApproveOptions::default())
            .await
            .unwrap();
        let soon = Duration::from_millis(50);
        match self
            .broker
            .await_decision(&self.koala, &p.id, soon)
            .await
            .unwrap()
        {
            Decision::Granted { token, .. } => token,
            other => panic!("expected a grant, got {other:?}"),
        }
    }

    async fn rule(&self, item: &str, target: &str) {
        let policy = ItemPolicy {
            unattended: true,
            ..Default::default()
        };
        self.broker
            .set_item_policy(&self.cua, item, policy)
            .await
            .unwrap();
        self.broker.remember_caller(&self.koala).await;
        let spec = RuleSpec {
            items: vec![item.into()],
            targets: vec![target.into()],
            callers: vec![RuleCaller {
                fp: self.koala.fingerprint(),
                display: String::new(),
            }],
            ..Default::default()
        };
        self.broker.add_rule(&self.cua, spec).await.unwrap();
    }

    async fn live_deliveries(&self) -> usize {
        let all = self.broker.list_deliveries(&self.cua).await.unwrap();
        all.iter().filter(|d| !d.wiped).count()
    }

    async fn assert_closed(&self) {
        assert_eq!(self.live_deliveries().await, 0);
        let grants = self.broker.list_grants(&self.cua).await.unwrap();
        assert!(!grants.is_empty() && grants.iter().all(|g| g.revoked));
        assert!(self.broker.list_rules(&self.cua).await.unwrap().is_empty());
    }
}

fn holds(at: &MockServer, needle: &[u8]) -> bool {
    at.state
        .teleport_imports()
        .iter()
        .any(|i| i.bundle.windows(needle.len()).any(|w| w == needle))
}

#[tokio::test]
async fn a_local_space_made_again_under_its_name_inherits_nothing() {
    let r = rig().await;
    let (first, second) = (mock().await, mock().await);
    let items = r.import().await;
    r.create("dev", &first).await;
    let old = r.id_of("dev");
    assert_eq!(r.id_of("local:dev"), old, "one Space, one id");
    r.send(&r.cua, None, &items[0], "dev").await.unwrap();
    assert!(holds(&first, FILES[0].1));
    let token = r.grant(&items[0], "dev").await;
    r.rule(&items[0], "dev").await;

    // Deleting it closes everything that was bound to it.
    r.spaces.delete("dev").await.unwrap();
    r.assert_closed().await;

    r.create("dev", &second).await;
    assert_ne!(r.id_of("dev"), old);
    for token in [Some(token), None] {
        let res = r.send(&r.koala, token, &items[0], "dev").await;
        assert!(res.is_err(), "{res:?}");
    }
    assert!(second.state.teleport_imports().is_empty());
    // Only what is approved for the new Space arrives there.
    let sent = r.send(&r.cua, None, &items[1], "dev").await.unwrap();
    assert_eq!(sent, [items[1].clone()]);
    assert!(holds(&second, FILES[1].1));
    assert!(!holds(&second, FILES[0].1));
}

/// The cleanup is not what keeps the next Space out: here nothing runs when
/// the Space goes (`cua sb delete` in another process, a crash).
#[tokio::test]
async fn without_the_cleanup_the_next_space_still_inherits_nothing() {
    let r = rig().await;
    r.spaces.set_space_retirement(None);
    let (first, second) = (mock().await, mock().await);
    let items = r.import().await;
    r.create("dev", &first).await;
    let old = Target {
        name: "dev".into(),
        id: r.id_of("dev"),
    };
    r.send(&r.cua, None, &items[0], "dev").await.unwrap();
    let token = r.grant(&items[0], "dev").await;
    r.rule(&items[0], "dev").await;
    r.spaces.delete("dev").await.unwrap();
    r.create("dev", &second).await;

    for token in [Some(token), None] {
        let res = r.send(&r.koala, token, &items[0], "dev").await;
        assert!(res.is_err(), "{res:?}");
    }
    let sent = r.send(&r.cua, None, &items[1], "dev").await.unwrap();
    assert_eq!(sent, [items[1].clone()]);
    assert!(!holds(&second, FILES[0].1));
    // A delivery authorized before the swap is refused at the door, and a
    // wipe of the old copy never touches the new Space.
    let res = r.backend.deliver(&old, "fixed", "full", vec![], 0).await;
    assert!(matches!(res, Err(KvError::Forbidden(_))), "{res:?}");
    let res = r.backend.wipe("dev", Some(&old.id), "cua-kv-x").await;
    assert!(matches!(res, Err(KvError::NotFound(_))), "{res:?}");
    assert!(second.state.teleport_wipes().is_empty());
}

#[tokio::test]
async fn a_fork_is_another_space() {
    let r = rig().await;
    let at = mock().await;
    let items = r.import().await;
    r.create("dev", &at).await;
    let token = r.grant(&items[0], "dev").await;
    r.spaces.fork("dev", "copy").await.unwrap();
    let (dev, copy) = (r.id_of("dev"), r.id_of("copy"));
    assert_ne!(dev, copy);
    assert!(
        r.send(&r.koala, Some(token), &items[0], "copy")
            .await
            .is_err()
    );
    // A checkpoint's forks too.
    r.spaces.fork("copy", "copy-2").await.unwrap();
    assert!(![dev, copy].contains(&r.id_of("copy-2")));
}

#[tokio::test]
async fn a_direct_space_added_again_at_its_address_is_another_space() {
    let r = rig().await;
    let at = mock().await;
    let items = r.import().await;
    let add = |token: Option<&str>| {
        let (url, token) = (at.url(), token.map(str::to_string));
        let spaces = r.spaces.clone();
        async move {
            spaces
                .add(&url, token, Some("box".into()))
                .await
                .unwrap()
                .id
        }
    };
    let id = add(Some("t1")).await;
    let first = r.id_of(&id);
    r.send(&r.cua, None, &items[0], &id).await.unwrap();
    r.grant(&items[0], &id).await;
    r.rule(&items[0], &id).await;

    // Adding the same computer again (the same token) changes nothing.
    assert_eq!(add(Some("t1")).await, id);
    assert_eq!(r.id_of(&id), first);
    assert_eq!(r.live_deliveries().await, 1);

    // Removing it wipes the copy while it is reachable, and closes the rest.
    r.spaces.remove(&id).await.unwrap();
    r.assert_closed().await;
    assert_eq!(at.state.teleport_wipes().len(), 1);
    assert!(matches!(
        r.backend.resolve_target(&id),
        Err(KvError::NotFound(_))
    ));
    assert_eq!(add(Some("t1")).await, id);
    let second = r.id_of(&id);
    assert_ne!(second, first);

    // Another token at the address: another computer.
    add(Some("t2")).await;
    let third = r.id_of(&id);
    assert_ne!(third, second);
    // With no token nothing says it is the same one.
    add(None).await;
    let fourth = r.id_of(&id);
    assert_ne!(fourth, third);
    add(None).await;
    assert_ne!(r.id_of(&id), fourth);
}

/// The daemon's retirement hook, noting what it was told.
struct Noted(Arc<dyn SpaceRetirement>, Mutex<Vec<(String, SpaceEnd)>>);

#[async_trait::async_trait]
impl SpaceRetirement for Noted {
    async fn retire(&self, space: &str, instance: &str, end: SpaceEnd) {
        self.1.lock().unwrap().push((instance.to_string(), end));
        self.0.retire(space, instance, end).await;
    }

    fn removed(&self, space: &str, instance: Option<&str>) {
        self.0.removed(space, instance);
    }
}

#[tokio::test]
async fn deleting_a_space_added_by_address_ends_it_once_and_wipes_it() {
    let r = rig().await;
    let hook = cua_spaces_ext::daemon::keyvault::KeyvaultRetirement(r.broker.clone());
    let noted = Arc::new(Noted(Arc::new(hook), Mutex::default()));
    r.spaces.set_space_retirement(Some(noted.clone()));
    let items = r.import().await;
    for locked in [false, true] {
        let at = mock().await;
        let id = r.spaces.add(&at.url(), None, None).await.unwrap().id;
        let instance = r.id_of(&id);
        r.send(&r.cua, None, &items[0], &id).await.unwrap();
        if locked {
            r.broker.lock(&r.cua).await.unwrap();
        }
        noted.1.lock().unwrap().clear();
        r.spaces.delete(&id).await.unwrap();
        assert_eq!(
            *noted.1.lock().unwrap(),
            [(instance, SpaceEnd::Forgotten)],
            "locked={locked}"
        );
        // A locked vault can't say what to wipe; it closes at the unlock.
        assert_eq!(at.state.teleport_wipes().len(), usize::from(!locked));
    }
    let unlock = cua_keyvault::broker::UnlockRequest {
        passphrase: Some("correct horse battery".into()),
        recovery_key: None,
    };
    r.broker.unlock(&r.cua, unlock).await.unwrap();
    assert_eq!(r.live_deliveries().await, 0);
    let log = r.broker.audit_tail(&r.cua, 100).await.unwrap();
    let closed = log.iter().filter(|e| e.event.kind == "target.close");
    assert_eq!(closed.count(), 2, "each delivery is closed once");
}

#[tokio::test]
async fn spaces_from_before_instance_ids_get_a_random_one_that_stays() {
    let r = rig().await;
    let at = mock().await;
    r.create("dev", &at).await;
    let direct = r.spaces.add(&at.url(), None, None).await.unwrap().id;
    // The records an earlier version wrote have no instance id.
    let state = r.home.path().join("sandboxes/dev.json");
    let meta = r.home.path().join("space-meta.json");
    let mut s: serde_json::Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    assert!(s.as_object_mut().unwrap().remove("instance_id").is_some());
    std::fs::write(&state, s.to_string()).unwrap();
    let mut m: serde_json::Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    let entry = m[&direct].as_object_mut().unwrap();
    assert!(entry.remove("instance_id").is_some());
    std::fs::write(&meta, m.to_string()).unwrap();

    let (a, b) = (r.id_of("dev"), r.id_of(&direct));
    assert_ne!(a, b);
    assert_eq!((r.id_of("dev"), r.id_of(&direct)), (a.clone(), b));
    assert_eq!(
        r.spaces.space_of_instance(&a),
        Some(SpaceId::Local { name: "dev".into() })
    );
}
