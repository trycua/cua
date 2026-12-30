// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The scale-in pass of the elastic pool only removes a host on a positive
//! answer. While the relay cannot be read, a cloud lists a host that joined
//! as `booting` (its machine is only known through the relay), and a host
//! that does not answer does not say what it runs: neither is "never
//! joined" or "idle". A host the relay confirms never joined, and one that
//! says it is empty, are still removed.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use cua_host::testing::FakeRelay;
use cua_host::{PairingCodeRequest, RelayClient};
use cua_proto::daemon::v1 as dpb;
use cua_proto::env::v1 as pb;
use cua_sandbox_core::byoc::*;
use cua_sandbox_core::{Error, Result, Sandboxes};
use cua_spaces::Spaces;
use cua_spaces::elastic::{JOIN_WAIT, LedgerLine, ledger_append};
use cua_spaces::registry::Credential;
use cua_spaces::relay::{RelayAccount, StaticToken};
use cua_spacesd_client::testing::{MockAuth, MockServer};

const TOKEN: &str = "acct-token";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A cloud whose hosts are listed as the real one lists them: by what the
/// relay says about their pairing code and machine, `booting` without it.
struct Cloud {
    relay: String,
    /// Each host with the id of its pairing code.
    hosts: Mutex<Vec<(CloudHost, String)>>,
    /// The relay does not answer the listing.
    blind: AtomicBool,
    fail_remove: AtomicBool,
}

#[async_trait::async_trait]
impl CloudManager for Cloud {
    async fn hosts(&self) -> Result<Vec<CloudHost>> {
        let client = RelayClient::new(&self.relay).unwrap();
        let (codes, machines) = if self.blind.load(SeqCst) {
            (vec![], None)
        } else {
            (
                client.pairing_codes(TOKEN).await.unwrap_or_default(),
                client.machines(TOKEN).await.ok(),
            )
        };
        let all = self.hosts.lock().unwrap().clone();
        Ok(all
            .into_iter()
            .map(|(mut h, code)| {
                h.machine = codes
                    .iter()
                    .find(|c| c.id == code)
                    .and_then(|c| c.machine.clone())
                    .unwrap_or_default();
                let entry = machines
                    .as_ref()
                    .and_then(|all| all.iter().find(|m| m.id == h.machine));
                h.state = match entry {
                    Some(m) if m.online && m.sharing => "joined",
                    Some(m) if m.online => "cordoned",
                    Some(_) => "offline",
                    None => "booting",
                }
                .into();
                h
            })
            .collect())
    }
    async fn remove_host(&self, name: &str) -> Result<()> {
        if self.fail_remove.load(SeqCst) {
            return Err(Error::Cloud("the cloud refused the delete".into()));
        }
        self.hosts.lock().unwrap().retain(|(h, _)| h.name != name);
        Ok(())
    }
    async fn cordon_host(&self, _: &str, _: bool) -> Result<()> {
        unreachable!()
    }
    async fn status(&self, _: Option<&str>) -> Result<CloudStatusReport> {
        unreachable!()
    }
    async fn test(&self, _: &CloudTarget) -> Result<CloudTestReport> {
        unreachable!()
    }
    async fn connect(&self, _: &CloudTarget, _: bool, _: Option<u32>) -> Result<CloudConnected> {
        unreachable!()
    }
    async fn disconnect(&self, _: &str, _: bool) -> Result<CloudDisconnected> {
        unreachable!()
    }
    async fn sweep(&self, _: Option<&str>, _: bool, _: bool) -> Result<CloudSweepReport> {
        unreachable!()
    }
    async fn auto_sweep(&self) -> Result<CloudSweepReport> {
        unreachable!()
    }
    async fn audit(&self, _: usize) -> Result<Vec<CloudAuditEntry>> {
        unreachable!()
    }
}

struct World {
    dir: tempfile::TempDir,
    relay: FakeRelay,
    cloud: Arc<Cloud>,
    spaces: Spaces,
}

fn spaces_on(home: &std::path::Path, relay: &str, cloud: &Arc<Cloud>) -> Spaces {
    Spaces::builder()
        .home(home)
        .sandboxes(
            Sandboxes::builder()
                .state_dir(home.join("sandboxes"))
                .clouds(cloud.clone())
                .build(),
        )
        .relay(RelayAccount::new(
            relay,
            Arc::new(StaticToken(TOKEN.into())),
        ))
        .build()
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let relay = FakeRelay::start().await;
    relay.add_account(TOKEN, "user-1", Some("ada@example.com"));
    let cloud = Arc::new(Cloud {
        relay: relay.url.clone(),
        hosts: Mutex::default(),
        blind: AtomicBool::new(false),
        fail_remove: AtomicBool::new(false),
    });
    let spaces = spaces_on(dir.path(), &relay.url, &cloud);
    World {
        dir,
        relay,
        cloud,
        spaces,
    }
}

impl World {
    fn client(&self) -> RelayClient {
        RelayClient::new(&self.relay.url).unwrap()
    }

    /// A pairing code minted for host `name`: its id and the code.
    async fn mint(&self, name: &str) -> (String, String) {
        let c = self
            .client()
            .create_pairing_code(
                TOKEN,
                &PairingCodeRequest {
                    name: Some(name.into()),
                    team: None,
                    ttl_secs: Some(3600),
                },
            )
            .await
            .unwrap();
        (c.id, c.code.unwrap())
    }

    async fn register(&self, token: &str, id: &str, host: Option<&str>) {
        self.register_as(token, id, id, host).await;
    }

    async fn register_as(&self, token: &str, id: &str, name: &str, host: Option<&str>) {
        self.client()
            .register(
                token,
                &cua_host::relay::RegisterRequest {
                    id: id.into(),
                    name: name.into(),
                    allow: vec![],
                    host: host.map(str::to_string),
                    meta: Default::default(),
                },
            )
            .await
            .unwrap();
    }

    /// Machine `id` joins with `code` and is online.
    async fn join(&self, code: &str, id: &str) {
        let token = format!(
            "{}{}",
            cua_host::pairing::PAIRING_TOKEN_PREFIX,
            code.replace('-', "")
        );
        self.register(&token, id, None).await;
        self.relay.set_online(id, true, "0.0.0");
    }

    /// A host record created a minute more than [`JOIN_WAIT`] ago.
    fn record(&self, name: &str, code_id: &str) {
        self.cloud.hosts.lock().unwrap().push((
            CloudHost {
                name: name.into(),
                provider: "fake".into(),
                type_name: "fake.large".into(),
                started: now() - JOIN_WAIT.as_secs() - 60,
                expires: now() + 3600,
                usd_per_hour: 0.1,
                billing_step_secs: 1,
                ..Default::default()
            },
            code_id.into(),
        ));
    }

    /// A live host that joined and has been up for longer than the wait.
    async fn live(&self, name: &str, machine: &str) {
        let (id, code) = self.mint(name).await;
        self.join(&code, machine).await;
        self.record(name, &id);
    }

    /// A live host named `name` whose used pairing code the relay no longer
    /// lists.
    async fn live_without_code(&self, name: &str, machine: &str) {
        self.register_as(TOKEN, machine, name, None).await;
        self.relay.set_online(machine, true, "0.0.0");
        self.record(name, "pc_forgotten");
    }

    fn expire(&self) {
        for (h, _) in self.cloud.hosts.lock().unwrap().iter_mut() {
            h.expires = now() - 60;
        }
    }

    /// A Space of this home routed through `machine`.
    fn route(&self, machine: &str) {
        let host = format!("relay:{machine}");
        let id = format!("direct:{machine}.via.cua:41000");
        let reg = self.spaces.registry();
        reg.upsert_direct_host(machine, &host).unwrap();
        reg.upsert(
            dpb::Space {
                id: id.clone(),
                name: "work".into(),
                host: host.clone(),
                ..Default::default()
            },
            Credential::default(),
        )
        .unwrap();
        reg.update_direct_hosts(|all| {
            let h = all.iter_mut().find(|h| h.space == host).unwrap();
            h.spaces.insert(id.clone(), "local:work".into());
        })
        .unwrap();
    }

    fn routed(&self) -> usize {
        let all = self.spaces.registry().direct_hosts().unwrap();
        all.iter().map(|h| h.spaces.len()).sum()
    }

    /// The ledger says `name` has been idle for an hour.
    fn long_idle(&self, name: &str) {
        ledger_append(
            self.dir.path(),
            &LedgerLine {
                at: now() - 3600,
                event: "idle".into(),
                host: name.into(),
                ..Default::default()
            },
        );
    }

    /// `machine` answers that it runs what the returned counter says.
    async fn answers(&self, machine: &str) -> (Arc<AtomicU32>, MockServer) {
        let env = MockServer::start(MockAuth::default()).await;
        env.state.advertise(&["host_spaces"]);
        self.relay.tunnel(machine, &env.url());
        let running = Arc::new(AtomicU32::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .accept_http1(true)
                .layer(tonic_web::GrpcWebLayer::new())
                .add_service(
                    pb::host_spaces_service_server::HostSpacesServiceServer::new(HostSvc(
                        running.clone(),
                    )),
                )
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        self.relay.tunnel_service(
            machine,
            "/cua.env.v1.HostSpacesService/",
            &format!("http://{addr}"),
        );
        (running, env)
    }

    async fn reconcile(&self) {
        self.spaces.elastic_reconcile().await.unwrap();
    }

    fn left(&self) -> Vec<String> {
        let all = self.cloud.hosts.lock().unwrap();
        all.iter().map(|(h, _)| h.name.clone()).collect()
    }

    fn removals(&self) -> Vec<String> {
        self.spaces
            .elastic_ledger()
            .into_iter()
            .filter(|l| l.event == "remove")
            .map(|l| l.reason)
            .collect()
    }
}

/// A host that says how many Spaces it runs.
struct HostSvc(Arc<AtomicU32>);

type Reply<T> = std::result::Result<tonic::Response<T>, tonic::Status>;

#[tonic::async_trait]
impl pb::host_spaces_service_server::HostSpacesService for HostSvc {
    async fn get_host_spaces(
        &self,
        _: tonic::Request<pb::GetHostSpacesRequest>,
    ) -> Reply<pb::GetHostSpacesResponse> {
        let n = self.0.load(SeqCst);
        Ok(tonic::Response::new(pb::GetHostSpacesResponse {
            node: Some(pb::HostNodeStatus {
                running: BTreeMap::from([("container".to_string(), n), ("vm".to_string(), n)])
                    .into_iter()
                    .collect(),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }
    async fn create_host_space(
        &self,
        _: tonic::Request<pb::CreateHostSpaceRequest>,
    ) -> Reply<pb::CreateHostSpaceResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn set_host_space_egress(
        &self,
        _: tonic::Request<pb::SetHostSpaceEgressRequest>,
    ) -> Reply<pb::SetHostSpaceEgressResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn delete_host_space(
        &self,
        _: tonic::Request<pb::DeleteHostSpaceRequest>,
    ) -> Reply<pb::DeleteHostSpaceResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn cancel_host_space(
        &self,
        _: tonic::Request<pb::CancelHostSpaceRequest>,
    ) -> Reply<pb::CancelHostSpaceResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn set_host_warm(
        &self,
        _: tonic::Request<pb::SetHostWarmRequest>,
    ) -> Reply<pb::SetHostWarmResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn set_host_space_power(
        &self,
        _: tonic::Request<pb::SetHostSpacePowerRequest>,
    ) -> Reply<pb::SetHostSpacePowerResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn delete_cloud_space(
        &self,
        _: tonic::Request<pb::DeleteCloudSpaceRequest>,
    ) -> Reply<pb::DeleteCloudSpaceResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
    async fn diagnose_host(
        &self,
        _: tonic::Request<pb::DiagnoseHostRequest>,
    ) -> Reply<pb::DiagnoseHostResponse> {
        Err(tonic::Status::unimplemented("test"))
    }
}

#[tokio::test]
async fn an_unreachable_relay_removes_no_host() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.route("host-live0001");
    w.long_idle("fake-1");
    // Nothing listens at the relay's address.
    let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", gone.local_addr().unwrap());
    drop(gone);
    w.cloud.blind.store(true, SeqCst);
    assert_eq!(w.cloud.hosts().await.unwrap()[0].state, "booting");
    let cut_off = spaces_on(w.dir.path(), &url, &w.cloud);
    for _ in 0..2 {
        cut_off.elastic_reconcile().await.unwrap();
        assert_eq!(w.left(), ["fake-1"]);
        // The second time past its TTL too: still not known to be down.
        w.expire();
    }
    assert_eq!(w.routed(), 1, "its Space was forgotten");
    assert!(w.removals().is_empty(), "{:?}", w.removals());
}

#[tokio::test]
async fn a_relay_that_answers_503_removes_no_host() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.route("host-live0001");
    let (id, _) = w.mint("fake-2").await;
    w.record("fake-2", &id);
    w.relay.set_reads_down(true);
    w.reconcile().await;
    w.expire();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1", "fake-2"]);
    assert_eq!(w.routed(), 1);
    // Once it answers again, the host that never joined goes, and only it.
    w.relay.set_reads_down(false);
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
}

/// The listing hit a blip and the relay answers again a moment later: the
/// host's used pairing code says it joined.
#[tokio::test]
async fn a_joined_host_listed_as_booting_after_a_blip_is_kept() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.route("host-live0001");
    w.cloud.blind.store(true, SeqCst);
    assert_eq!(w.cloud.hosts().await.unwrap()[0].state, "booting");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // Past its TTL, but the relay sees it connected.
    w.expire();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    assert_eq!(w.routed(), 1);
    assert!(w.removals().is_empty(), "{:?}", w.removals());
}

/// The relay lists a used pairing code only for a while: a host up for
/// longer is listed `booting` with the relay healthy.
#[tokio::test]
async fn a_host_whose_pairing_code_the_relay_no_longer_lists_is_kept() {
    let w = world().await;
    w.register(TOKEN, "host-live0001", None).await;
    w.relay.set_online("host-live0001", true, "0.0.0");
    w.record("fake-1", "pc_forgotten");
    assert_eq!(w.cloud.hosts().await.unwrap()[0].state, "booting");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // Past its TTL: the relay lists no host of its name, so it is not known
    // which machine it is, and not that it is down.
    w.expire();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
}

/// Without its pairing code, an expired host is known by its name: removed
/// only when the relay lists that host, and lists it offline.
#[tokio::test]
async fn an_expired_host_without_its_pairing_code_is_removed_only_if_listed_offline() {
    let w = world().await;
    w.live_without_code("fake-1", "host-live0001").await;
    w.route("host-live0001");
    // The relay lists no host of this name (it was renamed there).
    w.record("fake-2", "pc_forgotten");
    w.expire();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1", "fake-2"]);
    // Two of its name, one of them connected: it may be that one.
    w.register_as(TOKEN, "host-other001", "fake-1", None).await;
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1", "fake-2"]);
    assert_eq!(w.routed(), 1);
    w.relay.set_online("host-live0001", false, "0.0.0");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-2"]);
    assert_eq!(w.routed(), 0, "the Space of the removed host is left");
    let why = w.removals();
    assert!(
        why.len() == 1 && why[0].contains("past its TTL") && why[0].contains("1 Spaces"),
        "{why:?}"
    );
}

/// A code of the same name that was never used (another create of the name)
/// says nothing about a live host whose own code the relay dropped.
#[tokio::test]
async fn an_unused_code_of_the_same_name_does_not_remove_a_live_host() {
    let w = world().await;
    w.live_without_code("fake-1", "host-live0001").await;
    w.route("host-live0001");
    let (id, _) = w.mint("fake-1").await;
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    w.client().revoke_pairing_code(TOKEN, &id).await.unwrap();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    w.expire();
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    assert_eq!(w.routed(), 1);
    assert!(w.removals().is_empty(), "{:?}", w.removals());
}

/// The listing does not know the machine of an expired host, the relay's
/// pairing code does: its Spaces are forgotten with it.
#[tokio::test]
async fn an_expired_host_removed_after_a_blip_leaves_no_spaces() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.route("host-live0001");
    w.expire();
    w.relay.set_online("host-live0001", false, "0.0.0");
    w.cloud.blind.store(true, SeqCst);
    assert_eq!(w.cloud.hosts().await.unwrap()[0].machine, "");
    w.reconcile().await;
    assert_eq!((w.left().len(), w.routed()), (0, 0));
}

#[tokio::test]
async fn a_host_the_relay_confirms_never_joined_is_removed() {
    let w = world().await;
    // An earlier host of the name joined and was removed since.
    let (_, code) = w.mint("fake-1").await;
    w.join(&code, "host-old00001").await;
    w.client().delete(TOKEN, "host-old00001").await.unwrap();
    let (id, _) = w.mint("fake-1").await;
    w.record("fake-1", &id);
    // Another one, still within the wait.
    let (id, _) = w.mint("fake-2").await;
    w.record("fake-2", &id);
    w.cloud.hosts.lock().unwrap()[1].0.started = now() - 60;
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-2"]);
    let why = w.removals();
    assert!(
        why.len() == 1 && why[0].contains("never joined the pool within 15 min"),
        "{why:?}"
    );
}

#[tokio::test]
async fn a_host_that_does_not_say_what_it_runs_is_not_idle() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.long_idle("fake-1");
    // Online on the relay, but it does not answer; then offline.
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    w.long_idle("fake-1");
    w.relay.set_online("host-live0001", false, "0.0.0");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // It answers again, empty: its idle time starts now.
    w.relay.set_online("host-live0001", true, "0.0.0");
    let (running, _env) = w.answers("host-live0001").await;
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // Busy, however long the ledger says it was idle, and whatever count it
    // sends.
    running.store(u32::MAX, SeqCst);
    w.reconcile().await;
    running.store(1, SeqCst);
    w.reconcile().await;
    w.long_idle("fake-1");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // Empty by its own word and idle past the grace: removed as before.
    running.store(0, SeqCst);
    w.long_idle("fake-1");
    w.reconcile().await;
    assert!(w.left().is_empty());
    assert!(w.removals()[0].contains("idle for"), "{:?}", w.removals());
}

/// The relay refuses every call to a cordoned host: it drains by the Spaces
/// the relay and this home know on it.
#[tokio::test]
async fn a_cordoned_host_is_removed_only_once_its_spaces_are_gone() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.register(TOKEN, "space-live0001", Some("host-live0001"))
        .await;
    w.route("host-live0001");
    w.client()
        .stop_sharing(TOKEN, "host-live0001")
        .await
        .unwrap();
    assert_eq!(w.cloud.hosts().await.unwrap()[0].state, "cordoned");
    w.long_idle("fake-1");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // One of the two is gone, the routed one is left.
    w.client().delete(TOKEN, "space-live0001").await.unwrap();
    w.long_idle("fake-1");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    w.spaces
        .registry()
        .update_direct_hosts(|all| all[0].spaces.clear())
        .unwrap();
    w.long_idle("fake-1");
    w.reconcile().await;
    assert!(w.left().is_empty());
}

#[tokio::test]
async fn an_expired_host_whose_delete_fails_keeps_its_spaces() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    w.route("host-live0001");
    w.expire();
    w.relay.set_online("host-live0001", false, "0.0.0");
    w.cloud.fail_remove.store(true, SeqCst);
    w.reconcile().await;
    assert_eq!((w.left().len(), w.routed()), (1, 1));
    w.cloud.fail_remove.store(false, SeqCst);
    w.reconcile().await;
    assert_eq!((w.left().len(), w.routed()), (0, 0));
}

/// What prewarms hold where cannot be read: no host is taken for idle.
#[tokio::test]
async fn a_damaged_record_of_prewarms_scales_no_host_in() {
    let w = world().await;
    w.live("fake-1", "host-live0001").await;
    let (_running, _env) = w.answers("host-live0001").await;
    let record = w.dir.path().join("elastic/prewarm.json");
    std::fs::create_dir_all(record.parent().unwrap()).unwrap();
    std::fs::write(&record, b"[{\"id\": \"pw-a").unwrap();
    w.long_idle("fake-1");
    w.reconcile().await;
    assert_eq!(w.left(), ["fake-1"]);
    // Readable again, and nothing is held: removed as before.
    std::fs::write(&record, b"[]").unwrap();
    w.long_idle("fake-1");
    w.reconcile().await;
    assert!(w.left().is_empty());
}
