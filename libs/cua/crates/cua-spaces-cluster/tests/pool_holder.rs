// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The machine that coordinates the pool, against a stand-in relay that
//! grants it the lease: it stops for good when its daemon stops while it
//! takes over, its answers survive a relay that fails for a moment, and it
//! asks for the lease neither too often nor too seldom.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use cua_cluster::link::NodeLink;
use cua_spaces_cluster::coordinator::LinkFactory;
use cua_spaces_cluster::coordinator::journal::{Journal as _, LogReader as _};
use cua_spaces_cluster::coordinator::store::NodeRow;
use cua_spaces_cluster::pool::keys::{DeviceSigner, KeyDirectory as _};
use cua_spaces_cluster::pool::memlog::{MemKeys, MemPool};
use cua_spaces_cluster::pool::relay::{PoolAuth, RelayPool};
use cua_spaces_cluster::pool::seal::{Keyring, Member, PoolSecret, device_id};
use cua_spaces_cluster::pool::{AgentConfig, Host, PoolAgent, PoolMachine};
use serde_json::{Value, json};

const ACCOUNT: &str = "acct";

struct Signer(ring::signature::EcdsaKeyPair, String);

impl Signer {
    fn new() -> Arc<Self> {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;
        let rng = ring::rand::SystemRandom::new();
        let alg = &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(alg, &rng).unwrap();
        let pair = ring::signature::EcdsaKeyPair::from_pkcs8(alg, pkcs8.as_ref(), &rng).unwrap();
        let public =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
        Arc::new(Self(pair, public))
    }
}

impl DeviceSigner for Signer {
    fn device(&self) -> String {
        device_id(&self.1).unwrap()
    }
    fn public_key(&self) -> String {
        self.1.clone()
    }
    fn sign(&self, message: &str) -> Result<String, String> {
        use base64::Engine as _;
        let rng = ring::rand::SystemRandom::new();
        self.0
            .sign(&rng, message.as_bytes())
            .map(|s| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s.as_ref()))
            .map_err(|_| "sign".into())
    }
}

/// What the stand-in answers to a request for the lease.
#[derive(Clone, Copy, PartialEq)]
enum Lease {
    Grant,
    Held,
    Fails,
}

#[derive(Clone)]
struct Fake {
    pool: MemPool,
    keys: MemKeys,
    /// The one device: its id and key.
    device: (String, String),
    /// Answers to the next requests for the lease, then `after`.
    lease: Arc<Mutex<VecDeque<Lease>>>,
    after: Lease,
    /// When the lease was asked for (not renewed).
    asked: Arc<Mutex<Vec<Instant>>>,
    released: Arc<Mutex<Vec<u64>>>,
    log_broken: Arc<AtomicBool>,
    /// Requests for the coordinator.
    mailbox: Arc<Mutex<Vec<Value>>>,
    /// Answers to refuse with a 503 before one is taken.
    drop_replies: Arc<AtomicU64>,
    replies: Arc<Mutex<Vec<Value>>>,
}

type Answer = (StatusCode, Json<Value>);

fn ok(v: Value) -> Answer {
    (StatusCode::OK, Json(v))
}

fn refuse(status: StatusCode, code: &str) -> Answer {
    (status, Json(json!({"code": code, "error": code})))
}

fn down() -> Answer {
    refuse(StatusCode::SERVICE_UNAVAILABLE, "down")
}

async fn lease(State(f): State<Fake>, Json(b): Json<Value>) -> Answer {
    let granted = |epoch: u64| ok(json!({"epoch": epoch, "ttl_ms": b["ttl_ms"], "head": 0}));
    let epoch = b["epoch"].as_u64().unwrap();
    if epoch != 0 {
        return granted(epoch);
    }
    f.asked.lock().unwrap().push(Instant::now());
    let next = f.lease.lock().unwrap().pop_front().unwrap_or(f.after);
    match next {
        Lease::Held => refuse(StatusCode::CONFLICT, "held"),
        Lease::Fails => down(),
        Lease::Grant => {
            f.pool.expire();
            granted(f.pool.acquire("mini").unwrap())
        }
    }
}

async fn read_log(
    State(f): State<Fake>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Answer {
    if f.log_broken.load(Ordering::SeqCst) {
        return down();
    }
    let after = q["after"].parse().unwrap();
    match f.pool.log(0).read(after).await.unwrap() {
        Some((entries, head)) => ok(json!({"entries": entries, "head": head})),
        None => refuse(StatusCode::CONFLICT, "snapshot"),
    }
}

async fn append(State(f): State<Fake>, Json(b): Json<Value>) -> Answer {
    let entries = serde_json::from_value(b["entries"].clone()).unwrap();
    let log = f.pool.log(b["epoch"].as_u64().unwrap());
    match log.append(b["from"].as_u64().unwrap(), entries).await {
        Ok(head) => ok(json!({"head": head})),
        Err(_) => refuse(StatusCode::CONFLICT, "fenced"),
    }
}

async fn take(State(f): State<Fake>) -> Answer {
    let reqs = std::mem::take(&mut *f.mailbox.lock().unwrap());
    if reqs.is_empty() {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ok(json!({"requests": reqs}))
}

async fn reply(State(f): State<Fake>, Json(b): Json<Value>) -> Answer {
    let drops = &f.drop_replies;
    if drops
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        .is_ok()
    {
        return down();
    }
    let new = b["replies"].as_array().unwrap().clone();
    f.replies.lock().unwrap().extend(new);
    ok(json!({}))
}

async fn serve(f: Fake) -> String {
    let member = |State(f): State<Fake>, Json(b): Json<Value>| async move {
        let text = |k: &str| b[k].as_str().unwrap_or_default().to_string();
        let m = Member {
            device: f.device.0.clone(),
            public_key: f.device.1.clone(),
            pool_key: text("pool_key"),
            sig: text("sig"),
            name: "mini".into(),
        };
        f.keys.register(&m).await.unwrap();
        ok(json!({"registered": true}))
    };
    let put_keys = |State(f): State<Fake>, Json(b): Json<Value>| async move {
        let ring: Keyring = serde_json::from_value(b["keyring"].clone()).unwrap();
        let (version, reset) = (b["version"].as_u64().unwrap(), b["reset"] == true);
        match f.keys.put(version, &ring, reset).await {
            Ok(v) => ok(json!({"version": v})),
            Err(_) => refuse(StatusCode::CONFLICT, "keyring_changed"),
        }
    };
    let app = Router::new()
        .route("/v1/pool/member", post(member))
        .route(
            "/v1/pool/keys",
            get(|State(f): State<Fake>| async move {
                Json(serde_json::to_value(f.keys.fetch().await.unwrap()).unwrap())
            })
            .put(put_keys),
        )
        .route(
            "/v1/devices",
            get(|| async { Json(json!({"devices": []})) }),
        )
        .route("/v1/pool/lease", post(lease))
        .route(
            "/v1/pool/release",
            post(|State(f): State<Fake>, Json(b): Json<Value>| async move {
                let epoch = b["epoch"].as_u64().unwrap();
                f.released.lock().unwrap().push(epoch);
                ok(json!({}))
            }),
        )
        .route("/v1/pool/log", get(read_log).post(append))
        .route(
            "/v1/pool/snapshot",
            get(|| async { ok(json!({"data": null})) }),
        )
        .route("/v1/pool/rpc/take", post(take))
        .route("/v1/pool/rpc/reply", post(reply))
        .route(
            "/v1/pool",
            get(|| async { ok(json!({"epoch": 1, "holder": null})) }),
        )
        .with_state(f);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await });
    base
}

struct Auth;

#[async_trait]
impl PoolAuth for Auth {
    async fn headers(&self) -> Result<Vec<(String, String)>, String> {
        Ok(vec![])
    }
}

/// A machine that provides Spaces, so it always asks for the lease.
struct Mini {
    relay: RelayPool,
    signer: Arc<Signer>,
    secret: PoolSecret,
    /// Listing the account's machines takes until this is lifted.
    slow: AtomicBool,
    listing: AtomicBool,
}

#[async_trait]
impl Host for Mini {
    async fn relay(&self) -> Option<RelayPool> {
        Some(self.relay.clone())
    }
    fn name(&self) -> String {
        "mini".into()
    }
    fn machine_id(&self) -> String {
        String::new()
    }
    fn provides_spaces(&self) -> bool {
        true
    }
    async fn account_machines(&self) -> Result<Vec<PoolMachine>, String> {
        self.listing.store(true, Ordering::SeqCst);
        while self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(vec![])
    }
    async fn direct_machines(&self) -> Vec<PoolMachine> {
        vec![]
    }
    async fn local_runner(&self) -> Option<Arc<dyn NodeLink>> {
        None
    }
    fn elastic(&self) -> Option<(NodeRow, LinkFactory)> {
        None
    }
    async fn device_signer(&self, _relay: &RelayPool) -> Option<Arc<dyn DeviceSigner>> {
        Some(self.signer.clone())
    }
    fn pool_secret(&self) -> Result<PoolSecret, String> {
        Ok(self.secret.clone())
    }
}

struct Lab {
    fake: Fake,
    host: Arc<Mini>,
    agent: Arc<PoolAgent>,
    _dir: tempfile::TempDir,
}

/// A machine in a pool whose relay answers its first requests for the lease
/// with `first` and the later ones with `after`.
async fn lab(
    first: &[Lease],
    after: Lease,
    lease_ttl: Duration,
    slow: bool,
    log_broken: bool,
) -> Lab {
    let signer = Signer::new();
    let pool = MemPool::new();
    let fake = Fake {
        keys: pool.keys(ACCOUNT),
        pool,
        device: (signer.device(), signer.public_key()),
        lease: Arc::new(Mutex::new(first.iter().copied().collect())),
        after,
        asked: Arc::default(),
        released: Arc::default(),
        log_broken: Arc::new(AtomicBool::new(log_broken)),
        mailbox: Arc::default(),
        drop_replies: Arc::default(),
        replies: Arc::default(),
    };
    let base = serve(fake.clone()).await;
    let host = Arc::new(Mini {
        relay: RelayPool::new(&base, ACCOUNT, Arc::new(Auth)),
        signer,
        secret: PoolSecret::generate(),
        slow: AtomicBool::new(slow),
        listing: AtomicBool::new(false),
    });
    let dir = tempfile::tempdir().unwrap();
    let cfg = AgentConfig {
        lease_ttl,
        discover_every: Duration::from_millis(200),
        keys_grace: Duration::from_secs(10),
        ..AgentConfig::default()
    };
    let agent = PoolAgent::start(dir.path().join("pool"), host.clone(), cfg)
        .await
        .unwrap();
    Lab {
        fake,
        host,
        agent,
        _dir: dir,
    }
}

async fn eventually(what: &str, within: Duration, mut is: impl AsyncFnMut() -> bool) {
    let end = Instant::now() + within;
    while !is().await {
        assert!(Instant::now() < end, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const SOON: Duration = Duration::from_secs(20);

/// The daemon stops while its machine takes the pool over: it does not come
/// out of that as a coordinator nobody stops, holding the lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_that_stops_while_it_takes_over_does_not_coordinate() {
    let l = lab(&[], Lease::Grant, Duration::from_secs(30), true, false).await;
    eventually("the takeover never began", SOON, async || {
        l.host.listing.load(Ordering::SeqCst)
    })
    .await;
    assert!(l.agent.holder().await.is_none(), "it is still taking over");
    l.agent.shutdown().await;
    l.host.slow.store(false, Ordering::SeqCst);
    eventually("the lease was never released", SOON, async || {
        !l.fake.released.lock().unwrap().is_empty()
    })
    .await;
    assert!(
        l.agent.holder().await.is_none(),
        "it coordinates all the same"
    );
}

/// The relay fails for a moment just when the answer is sent: the request was
/// carried out, so its caller hears so, not nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_the_relay_did_not_take_is_sent_again() {
    let l = lab(&[], Lease::Grant, Duration::from_millis(600), false, false).await;
    eventually("it never coordinated", SOON, async || {
        l.agent.holder().await.is_some()
    })
    .await;
    l.fake.drop_replies.store(2, Ordering::SeqCst);
    l.fake.mailbox.lock().unwrap().push(json!({
        "id": "r1", "method": "status", "params": {},
        "caller": {"account": ACCOUNT, "device": l.fake.device.0},
    }));
    eventually("the answer was lost", SOON, async || {
        !l.fake.replies.lock().unwrap().is_empty()
    })
    .await;
    let replies = l.fake.replies.lock().unwrap().clone();
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0]["id"], "r1");
    l.agent.shutdown().await;
}

/// The pause that grew while the relay was down ends with it: a machine that
/// waits its turn asks at its usual pace again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_that_is_back_is_asked_at_the_usual_pace() {
    use Lease::{Fails, Held};
    let l = lab(
        &[Fails, Fails, Held],
        Held,
        Duration::from_millis(600),
        false,
        false,
    )
    .await;
    eventually("it was not asked", SOON, async || {
        l.fake.asked.lock().unwrap().len() >= 5
    })
    .await;
    let at = l.fake.asked.lock().unwrap().clone();
    // It paused while the relay failed (1 s, then 2 s) and not after.
    assert!(at[2] - at[1] >= Duration::from_secs(2), "{at:?}");
    for w in at[2..5].windows(2) {
        assert!(w[1] - w[0] < Duration::from_millis(1500), "{at:?}");
    }
    l.agent.shutdown().await;
}

/// A machine that cannot take the pool over (here: it cannot read the log)
/// leaves the lease to others for a while instead of taking it every tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_that_cannot_take_over_leaves_others_their_turn() {
    let l = lab(&[], Lease::Grant, Duration::from_millis(600), false, true).await;
    eventually("it never tried", SOON, async || {
        !l.fake.asked.lock().unwrap().is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let tries = l.fake.asked.lock().unwrap().len();
    assert!(tries <= 3, "took the lease {tries} times in 3 s");
    // Once it can, it does.
    l.fake.log_broken.store(false, Ordering::SeqCst);
    eventually("it never coordinated", SOON, async || {
        l.agent.holder().await.is_some()
    })
    .await;
    l.agent.shutdown().await;
}
