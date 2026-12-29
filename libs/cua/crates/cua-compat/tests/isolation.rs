//! What one client must not be able to do to another, to the gateway or to
//! its state, at the wire over mock Spaces: keys apart, numbers at their
//! limits, requests that arrive together, and a gateway started again.

use cua_compat::backend::mock::MockBackend;
use cua_compat::backend::{Backend, Identity, Source};
use cua_compat::{Gateway, GatewayOptions, Provider};
use reqwest::Method;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const A: &str = "e2b_aaaaaaaa";
const B: &str = "e2b_bbbbbbbb";

struct Gw {
    gw: Gateway,
    mock: Arc<MockBackend>,
    http: reqwest::Client,
    dir: tempfile::TempDir,
}

/// A gateway on `dir` with the keys [`A`] and [`B`].
async fn open(
    p: Provider,
    dir: &Path,
    mock: Arc<MockBackend>,
) -> Result<Gateway, cua_compat::GatewayError> {
    let keys = json!({"keys": [{"key": A}, {"key": B}]});
    std::fs::write(dir.join("keys.json"), keys.to_string()).unwrap();
    let mut o = GatewayOptions::new(p);
    o.listen = "127.0.0.1:0".parse().unwrap();
    o.host_port = 0;
    o.dir = Some(dir.to_path_buf());
    o.create_default_user = false;
    Gateway::start(o, Some(mock)).await
}

async fn start(p: Provider) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockBackend::new());
    let gw = open(p, dir.path(), mock.clone()).await.unwrap();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .unwrap();
    Gw {
        gw,
        mock,
        http,
        dir,
    }
}

impl Gw {
    fn req(&self, key: &str, m: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(m, format!("http://{}{path}", self.gw.api_addr))
            .header("x-api-key", key)
            .bearer_auth(key)
    }

    async fn call(&self, key: &str, m: Method, path: &str, body: Value) -> (u16, Value) {
        let mut r = self.req(key, m, path);
        if !body.is_null() {
            r = r.json(&body);
        }
        let r = r.send().await.unwrap();
        let status = r.status().as_u16();
        let text = r.text().await.unwrap();
        let v = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, v)
    }

    async fn get(&self, key: &str, path: &str) -> (u16, Value) {
        self.call(key, Method::GET, path, Value::Null).await
    }

    async fn post(&self, key: &str, path: &str, body: Value) -> (u16, Value) {
        self.call(key, Method::POST, path, body).await
    }

    /// A new E2B sandbox of `key`.
    async fn e2b(&self, key: &str, body: Value) -> Value {
        let (s, v) = self.post(key, "/sandboxes", body).await;
        assert_eq!(s, 201, "{v}");
        v
    }

    /// The id of a new Daytona sandbox of `key`.
    async fn daytona(&self, key: &str, body: Value) -> String {
        let (s, v) = self.post(key, "/api/sandbox", body).await;
        assert_eq!(s, 200, "{v}");
        v["id"].as_str().unwrap().to_string()
    }
}

/// Waits until `ok` holds (10 s at most).
async fn eventually(what: &str, mut ok: impl AsyncFnMut() -> bool) {
    let t = Instant::now();
    while !ok().await {
        assert!(t.elapsed() < Duration::from_secs(10), "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

// ---- keys apart ------------------------------------------------------------

#[tokio::test]
async fn an_e2b_snapshot_belongs_to_the_key_that_made_it() {
    let g = start(Provider::E2b).await;
    let ids = [A, B].map(|k| g.e2b(k, json!({"templateID": "base", "timeout": 600})));
    let [a, b] = ids;
    let (a, b) = (a.await, b.await);
    let snap = |sb: &Value| format!("/sandboxes/{}/snapshots", sb["sandboxID"].as_str().unwrap());
    let named = json!({"name": "world"});
    assert_eq!(g.post(A, &snap(&a), named.clone()).await.0, 201);

    let from = json!({"templateID": "world", "timeout": 600});
    let (s, v) = g.post(B, "/sandboxes", from.clone()).await;
    assert_eq!(s, 404, "another key started from it: {v}");
    assert_eq!(g.get(B, "/snapshots").await.1, json!([]));
    let (s, v) = g.post(B, &snap(&b), named).await;
    assert_eq!(s, 409, "another key replaced it: {v}");
    let gone = g
        .call(B, Method::DELETE, "/templates/world", Value::Null)
        .await;
    assert_eq!(gone.0, 404, "another key deleted it");

    assert_eq!(g.get(A, "/snapshots").await.1.as_array().unwrap().len(), 1);
    assert_eq!(g.post(A, "/sandboxes", from).await.0, 201);
}

#[tokio::test]
async fn a_daytona_snapshot_belongs_to_the_key_that_made_it() {
    let g = start(Provider::Daytona).await;
    let a = g.daytona(A, json!({})).await;
    let b = g.daytona(B, json!({})).await;
    let snap = |id: &str| format!("/api/sandbox/{id}/snapshot");
    let named = json!({"name": "world"});
    let (s, v) = g.post(A, &snap(&a), named.clone()).await;
    assert!(s < 300, "{s} {v}");
    let from = json!({"snapshot": "world"});
    let who = Identity::default();
    eventually("the snapshot is taken", async || {
        let cps = g.mock.checkpoints(&who).await.unwrap();
        cps.iter().any(|c| c.name == "world")
    })
    .await;
    let (s, v) = g.post(B, "/api/sandbox", from.clone()).await;
    assert!(s >= 400, "another key started from it: {v}");
    let (s, v) = g.post(B, &snap(&b), named).await;
    assert_eq!(s, 409, "another key replaced it: {v}");
    eventually("its owner starts from it", async || {
        g.post(A, "/api/sandbox", from.clone()).await.0 == 200
    })
    .await;
}

/// The booted base every create forks from is nobody's to use or delete.
#[tokio::test]
async fn the_booted_base_is_not_a_clients_snapshot() {
    let g = start(Provider::E2b).await;
    g.mock.fast_forks.store(true, Relaxed);
    g.e2b(A, json!({"templateID": "base", "timeout": 600}))
        .await;
    let created = g.mock.created.lock().await.clone();
    let base = created.iter().find_map(|c| match &c.source {
        Source::Checkpoint(cp) => Some(cp.clone()),
        _ => None,
    });
    let base = base.expect("the sandbox was forked from a base");
    let path = format!("/templates/{base}");
    let (s, _) = g.call(B, Method::DELETE, &path, Value::Null).await;
    assert_eq!(s, 404);
    let cps = g.mock.checkpoints(&Identity::default()).await.unwrap();
    assert!(cps.iter().any(|c| c.name == base), "the base was deleted");
    let from = json!({"templateID": base, "timeout": 600});
    assert_eq!(g.post(B, "/sandboxes", from).await.0, 404);
}

/// The checkpoint a fork is made from is its key's alone, and is gone with
/// the last fork.
#[tokio::test]
async fn a_forks_checkpoint_belongs_to_the_key_that_forked() {
    let who = Identity::default();
    for p in [Provider::E2b, Provider::Daytona] {
        let g = start(p).await;
        let e2b = matches!(p, Provider::E2b);
        let fork = if e2b {
            let a = g
                .e2b(A, json!({"templateID": "base", "timeout": 600}))
                .await;
            format!("/sandboxes/{}/fork", a["sandboxID"].as_str().unwrap())
        } else {
            format!("/api/sandbox/{}/fork", g.daytona(A, json!({})).await)
        };
        let (s, v) = g.post(A, &fork, json!({})).await;
        assert!(s < 300, "{s} {v}");
        let cps = g.mock.checkpoints(&who).await.unwrap();
        assert_eq!(cps.len(), 1);
        let cp = &cps[0].name;
        let (s, v) = if e2b {
            let from = json!({"templateID": cp, "timeout": 600});
            g.post(B, "/sandboxes", from).await
        } else {
            g.post(B, "/api/sandbox", json!({"snapshot": cp})).await
        };
        assert!(s >= 400, "another key started from the fork's memory: {v}");
        let mine = if e2b {
            for name in [cp.clone(), format!("x/{cp}")] {
                let path = format!("/templates/{}", name.replace('/', "%2F"));
                let (s, v) = g.call(A, Method::DELETE, &path, Value::Null).await;
                assert_eq!(s, 409, "deleted under a running fork: {v}");
            }
            let id = v_id(&g.get(A, "/v2/sandboxes").await.1, "sandboxID", &fork);
            format!("/sandboxes/{id}")
        } else {
            let list = g.get(A, "/api/sandbox").await.1;
            let list = list.get("items").cloned().unwrap_or(list);
            format!("/api/sandbox/{}", v_id(&list, "id", &fork))
        };
        let (s, v) = g.call(A, Method::DELETE, &mine, Value::Null).await;
        assert!(s < 300, "{s} {v}");
        eventually("the checkpoint is deleted", async || {
            g.mock.checkpoints(&who).await.unwrap().is_empty()
        })
        .await;

        let refused = cua_compat::backend::BackendError::Invalid("no".into());
        *g.mock.create_fails.lock().await = Some(refused);
        g.post(A, &fork, json!({})).await;
        let left = g.mock.checkpoints(&who).await.unwrap();
        assert!(left.is_empty(), "a fork that failed left {left:?}");
    }
}

/// The id in `list` that is not the one named in the path `not`.
fn v_id(list: &Value, field: &str, not: &str) -> String {
    let ids = list.as_array().unwrap().iter();
    let mut ids = ids.map(|s| s[field].as_str().unwrap());
    ids.find(|id| !not.contains(id)).unwrap().to_string()
}

/// A `COPY` step names an uploaded context, never another file of the machine
/// the gateway runs on.
#[tokio::test]
async fn a_build_does_not_copy_the_gateways_files() {
    let g = start(Provider::E2b).await;
    let secret = g.dir.path().join("secret");
    std::fs::write(&secret, "host secret").unwrap();
    for (i, hash) in [secret.to_str().unwrap(), "../../secret"]
        .iter()
        .enumerate()
    {
        let name = json!({"name": format!("tpl{i}")});
        let (_, t) = g.post(A, "/v3/templates", name).await;
        let tid = t["templateID"].as_str().unwrap();
        std::fs::create_dir_all(g.dir.path().join("template-uploads").join(tid)).unwrap();
        let path = format!(
            "/v2/templates/{tid}/builds/{}",
            t["buildID"].as_str().unwrap()
        );
        let step = json!({"type": "COPY", "args": ["a", "/a"], "filesHash": hash});
        let body = json!({"fromImage": "e2bdev/base", "steps": [step]});
        let (s, v) = g.post(A, &path, body).await;
        for _ in 0..200 {
            for name in g.mock.names().await {
                let files = g.mock.state(&name).await.map(|s| s.files());
                let leaked = files.iter().flatten().any(|(_, d)| d == b"host secret");
                assert!(!leaked, "the guest got the host's file through {hash}");
            }
            if s >= 400 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(s, 400, "{v}");
    }
}

/// A template whose checkpoint could not be deleted leaves it to its key:
/// without an owner, every key could start from it.
#[tokio::test]
async fn a_checkpoint_that_could_not_be_deleted_keeps_its_owner() {
    let g = start(Provider::E2b).await;
    let (_, t) = g.post(A, "/v3/templates", json!({"name": "tpl"})).await;
    let tid = t["templateID"].as_str().unwrap();
    let bid = t["buildID"].as_str().unwrap();
    let from = json!({"fromImage": "e2bdev/base"});
    let (s, v) = g
        .post(A, &format!("/v2/templates/{tid}/builds/{bid}"), from)
        .await;
    assert_eq!(s, 202, "{v}");
    let status = format!("/templates/{tid}/builds/{bid}/status");
    eventually("the template is built", async || {
        g.get(A, &status).await.1["status"] == "ready"
    })
    .await;
    let cps = g.mock.checkpoints(&Identity::default()).await.unwrap();
    assert_eq!(cps.len(), 1);
    g.mock
        .checkpoint_delete_fails
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let path = format!("/templates/{tid}");
    let (s, v) = g.call(A, Method::DELETE, &path, Value::Null).await;
    assert!(s < 300, "{s} {v}");
    let from = json!({"templateID": cps[0].name, "timeout": 600});
    let (s, v) = g.post(B, "/sandboxes", from).await;
    assert_eq!(s, 404, "another key started from the template: {v}");
}

/// A paused sandbox has no lifetime: setting one does not have it deleted.
#[tokio::test]
async fn a_timeout_does_not_delete_a_paused_sandbox() {
    let g = start(Provider::E2b).await;
    let sb = g
        .e2b(A, json!({"templateID": "base", "timeout": 600}))
        .await;
    let path = format!("/sandboxes/{}", sb["sandboxID"].as_str().unwrap());
    let (s, v) = g.post(A, &format!("{path}/pause"), json!({})).await;
    assert_eq!(s, 204, "{v}");
    let now = json!({"timeout": 0, "duration": 1});
    let mut answers = Vec::new();
    for op in ["refreshes", "timeout"] {
        answers.push(g.post(A, &format!("{path}/{op}"), now.clone()).await.0);
    }
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let (s, v) = g.get(A, &path).await;
    assert_eq!((s, &v["state"]), (200, &json!("paused")), "{v}");
    assert_eq!(answers, [404, 404]);
}

/// What the operator registered is every key's to use and no key's to change.
#[tokio::test]
async fn an_operators_snapshot_is_not_a_clients_to_change() {
    let dir = tempfile::tempdir().unwrap();
    let templates = json!({"shared": {"image": "ubuntu:24.04"}});
    std::fs::write(dir.path().join("templates.json"), templates.to_string()).unwrap();
    let mock = Arc::new(MockBackend::new());
    let g = Gw {
        gw: open(Provider::Daytona, dir.path(), mock.clone())
            .await
            .unwrap(),
        mock,
        http: reqwest::Client::new(),
        dir,
    };
    let path = "/api/snapshots/shared";
    let off = g.post(A, &format!("{path}/deactivate"), Value::Null).await;
    assert_eq!(off.0, 403, "{}", off.1);
    let gone = g.call(A, Method::DELETE, path, Value::Null).await;
    assert_eq!(gone.0, 403, "{}", gone.1);
    let (s, v) = g.get(B, path).await;
    assert_eq!((s, &v["state"]), (200, &json!("active")));
}

/// One key cannot expire another's signed preview link.
#[tokio::test]
async fn a_signed_preview_is_expired_by_its_owner_only() {
    let g = start(Provider::Daytona).await;
    let a = g.daytona(A, json!({})).await;
    let b = g.daytona(B, json!({})).await;
    let ports = |id: &str| format!("/api/sandbox/{id}/ports/8080/signed-preview-url");
    let (_, v) = g.get(A, &ports(&a)).await;
    let token = v["token"].as_str().unwrap().to_string();
    let expire = |id: &str| format!("{}/{token}/expire", ports(id));
    // What the host router answers for the link.
    let probe = async || {
        let mut c = tokio::net::TcpStream::connect(g.gw.host_addrs[0])
            .await
            .unwrap();
        let head = format!(
            "GET / HTTP/1.1\r\nHost: 8080-{token}.daytona.localhost\r\nConnection: close\r\n\r\n"
        );
        c.write_all(head.as_bytes()).await.unwrap();
        let mut b = [0; 12];
        c.read_exact(&mut b).await.unwrap();
        String::from_utf8(b.to_vec()).unwrap()
    };
    let live = probe().await;
    assert_eq!(g.post(B, &expire(&b), Value::Null).await.0, 200);
    assert_eq!(probe().await, live, "another key expired the link");
    assert_eq!(g.post(A, &expire(&a), Value::Null).await.0, 200);
    assert_ne!(probe().await, live, "its owner expired it");
}

// ---- numbers at their limits -------------------------------------------------

#[tokio::test]
async fn huge_e2b_numbers_are_taken_as_far_away() {
    let g = start(Provider::E2b).await;
    let sb = g
        .e2b(A, json!({"templateID": "base", "timeout": u64::MAX}))
        .await;
    let id = sb["sandboxID"].as_str().unwrap();
    let max = json!({"timeout": u64::MAX, "duration": u64::MAX});
    for op in ["timeout", "refreshes", "connect"] {
        let (s, v) = g
            .post(A, &format!("/sandboxes/{id}/{op}"), max.clone())
            .await;
        assert!(s < 300, "{op}: {s} {v}");
    }
    let (s, v) = g.get(A, &format!("/sandboxes/{id}")).await;
    assert_eq!((s, &v["state"]), (200, &json!("running")));

    let next = format!("limit={}&nextToken={}", usize::MAX, usize::MAX);
    for list in ["/snapshots", "/secrets", "/v2/sandboxes"] {
        let (s, v) = g.get(A, &format!("{list}?{next}")).await;
        assert!(s < 500, "{list}: {s} {v}");
    }

    let body = br#"{"process":{"cmd":"/bin/bash","args":["-c","echo hi"],"envs":{}}}"#;
    let mut framed = vec![0u8];
    framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
    framed.extend_from_slice(body);
    let r = g
        .req(A, Method::POST, "/process.Process/Start")
        .header("e2b-sandbox-id", id)
        .header("x-access-token", sb["envdAccessToken"].as_str().unwrap())
        .header("content-type", "application/connect+json")
        .header("connect-timeout-ms", u64::MAX.to_string())
        .body(framed)
        .send()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&r.bytes().await.unwrap()).into_owned();
    assert!(text.contains("exit status 0"), "{text}");
}

#[tokio::test]
async fn huge_daytona_numbers_are_taken_as_far_away() {
    let g = start(Provider::Daytona).await;
    let id = g.daytona(A, json!({"ttlMinutes": u64::MAX})).await;
    let (s, v) = g
        .post(A, &format!("/api/sandbox/{id}/ttl/{}", u64::MAX), json!({}))
        .await;
    assert_eq!(s, 200, "{v}");
    let link = format!(
        "/api/sandbox/{id}/ports/80/signed-preview-url?expiresInSeconds={}",
        u64::MAX
    );
    assert_eq!(g.get(A, &link).await.0, 200);
    let (s, v) = g.get(A, &format!("/api/sandbox/{id}")).await;
    assert_eq!((s, &v["state"]), (200, &json!("started")));
}

/// A file name in the guest cannot break the answer's headers.
#[tokio::test]
async fn a_file_name_with_a_newline_downloads() {
    let g = start(Provider::E2b).await;
    let sb = g.e2b(A, json!({"templateID": "base"})).await;
    let name = g.mock.names().await[0].clone();
    let state = g.mock.state(&name).await.unwrap();
    state.put_file("/tmp/a\nb\"c", b"data".to_vec());
    let r = g
        .req(A, Method::GET, "/files")
        .query(&[("path", "/tmp/a\nb\"c"), ("username", "root")])
        .header("e2b-sandbox-id", sb["sandboxID"].as_str().unwrap())
        .header("x-access-token", sb["envdAccessToken"].as_str().unwrap())
        .send()
        .await
        .expect("an answer");
    assert_eq!(r.status(), 200);
    assert_eq!(r.text().await.unwrap(), "data");
}

// ---- requests that arrive together ---------------------------------------------

/// Two uploads of one build context: the one that finished is what is kept,
/// whatever the other, slower one does afterwards.
#[tokio::test]
async fn a_slow_upload_does_not_write_into_a_finished_one() {
    let g = start(Provider::E2b).await;
    let (s, t) = g.post(A, "/v3/templates", json!({"name": "tpl"})).await;
    assert!(s < 300, "{t}");
    let tid = t["templateID"].as_str().unwrap();
    let hash = "a".repeat(64);
    let path = format!("/templates/{tid}/upload/{hash}");
    let mut slow = tokio::net::TcpStream::connect(g.gw.api_addr).await.unwrap();
    let head = format!("PUT {path} HTTP/1.1\r\nhost: x\r\ncontent-length: 1000\r\n\r\n");
    slow.write_all(head.as_bytes()).await.unwrap();
    slow.write_all(&[b's'; 500]).await.unwrap();
    let dir = g.dir.path().join("template-uploads").join(tid);
    eventually("the slow upload has begun", async || {
        std::fs::read_dir(&dir).is_ok_and(|d| {
            d.flatten()
                .any(|e| e.metadata().is_ok_and(|m| m.len() == 500))
        })
    })
    .await;
    let r = g
        .req(A, Method::PUT, &path)
        .body("complete")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    slow.write_all(&[b's'; 400]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(slow);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read(dir.join(&hash)).unwrap(), b"complete");
    let left = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(left, 1, "the abandoned upload is still there");
}

/// Of many requests to start one build, one starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_starts_once() {
    let g = start(Provider::E2b).await;
    for round in 0..10 {
        let name = json!({"name": format!("tpl{round}")});
        let (_, t) = g.post(A, "/v3/templates", name).await;
        let path = format!(
            "/v2/templates/{}/builds/{}",
            t["templateID"].as_str().unwrap(),
            t["buildID"].as_str().unwrap()
        );
        let from = json!({"fromImage": "ubuntu:24.04"});
        // Other templates made meanwhile keep the store busy, so that the
        // requests to start wait for it together.
        let all = (0..64).map(async |i| {
            if i % 2 == 0 {
                let name = json!({"name": format!("other{round}-{i}")});
                g.post(A, "/v3/templates", name).await;
                return None;
            }
            Some(g.post(A, &path, from.clone()).await.0)
        });
        let all = futures_util::future::join_all(all).await;
        let started = all.iter().flatten().filter(|s| **s == 202).count();
        assert_eq!(started, 1, "round {round}: {all:?}");
    }
}

/// A sandbox that a request woke ends again: five minutes later, not at once
/// and not never.
#[tokio::test]
async fn an_auto_resumed_sandbox_gets_a_new_deadline() {
    let g = start(Provider::E2b).await;
    let sb = g
        .e2b(
            A,
            json!({
                "templateID": "base", "timeout": 1, "autoPause": true,
                "autoResume": {"enabled": true},
            }),
        )
        .await;
    let id = sb["sandboxID"].as_str().unwrap();
    let info = format!("/sandboxes/{id}");
    eventually("the sandbox pauses", async || {
        g.get(A, &info).await.1["state"] == "paused"
    })
    .await;
    let name = g.mock.names().await[0].clone();
    let list = async || {
        g.req(A, Method::POST, "/filesystem.Filesystem/ListDir")
            .header("e2b-sandbox-id", id)
            .header("x-access-token", sb["envdAccessToken"].as_str().unwrap())
            .json(&json!({"path": "/"}))
            .send()
            .await
            .unwrap()
    };
    list().await;
    assert_eq!(g.get(A, &info).await.1["state"], "running");
    // The deadline is also the daemon's, should the gateway go away.
    eventually("the sandbox has an end", async || {
        let l = g.mock.lifetimes.lock().await;
        let left = l
            .get(&name)
            .map(|(t, _)| t.saturating_duration_since(Instant::now()));
        left.is_some_and(|d| (200..=300).contains(&d.as_secs()))
    })
    .await;
}

// ---- the gateway's state ---------------------------------------------------------

/// A paused sandbox that only its user resumes is not deleted by the
/// deadline pushed to the daemon before.
#[tokio::test]
async fn a_pause_takes_the_pushed_deadline_back() {
    let g = start(Provider::E2b).await;
    let sb = g
        .e2b(
            A,
            json!({"templateID": "base", "timeout": 60, "autoPause": true}),
        )
        .await;
    let name = g.mock.names().await[0].clone();
    let left = async || {
        let l = g.mock.lifetimes.lock().await;
        l.get(&name)
            .map(|(t, _)| t.saturating_duration_since(Instant::now()))
    };
    eventually("a deadline is pushed", async || left().await.is_some()).await;
    let pause = format!("/sandboxes/{}/pause", sb["sandboxID"].as_str().unwrap());
    let (s, v) = g.post(A, &pause, json!({})).await;
    assert!(s < 300, "{v}");
    eventually("the deadline is taken back", async || {
        left()
            .await
            .is_none_or(|d| d > Duration::from_secs(365 * 24 * 3600))
    })
    .await;
}

/// State that cannot be read is refused, not started over (the next save
/// would replace it).
#[tokio::test]
async fn damaged_state_is_not_started_over() {
    let e2b = ["state.json", "secrets.json", "built-templates.json"];
    let daytona = [
        "state.json",
        "secrets.json",
        "volumes.json",
        "warm-pools.json",
        "snapshots.json",
    ];
    let all = e2b.iter().map(|f| (Provider::E2b, *f));
    let all = all.chain(daytona.iter().map(|f| (Provider::Daytona, *f)));
    for (p, file) in all {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(file);
        std::fs::write(&path, "[{\"id\": \"half a rec").unwrap();
        let r = open(p, dir.path(), Arc::new(MockBackend::new())).await;
        assert!(r.is_err(), "{file} was started over");
        assert_eq!(std::fs::read(&path).unwrap(), b"[{\"id\": \"half a rec");
    }
}

/// `g` started again on its state, in which the sandboxes have `key: value`
/// among their provider's fields.
async fn restarted_with(g: Gw, id: &str, key: &str, value: Value) -> Gw {
    fn set(v: &mut Value, key: &str, value: &Value) {
        match v {
            Value::Object(o) => {
                if let Some(Value::Object(x)) = o.get_mut("extra") {
                    x.insert(key.into(), value.clone());
                }
                o.values_mut().for_each(|v| set(v, key, value));
            }
            Value::Array(a) => a.iter_mut().for_each(|v| set(v, key, value)),
            _ => {}
        }
    }
    let file = g.dir.path().join("state.json");
    let saved = || std::fs::read_to_string(&file).unwrap_or_default();
    eventually("the sandbox is saved", async || saved().contains(id)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    g.gw.stop();
    let mut state: Value = serde_json::from_str(&saved()).unwrap();
    set(&mut state, key, &value);
    std::fs::write(&file, state.to_string()).unwrap();
    let gw = open(Provider::Daytona, g.dir.path(), g.mock.clone())
        .await
        .unwrap();
    Gw { gw, ..g }
}

/// A change the gateway was stopped in is over when it starts again.
#[tokio::test]
async fn an_interrupted_change_does_not_hold_a_sandbox_forever() {
    let g = start(Provider::Daytona).await;
    let id = g.daytona(A, json!({})).await;
    let g = restarted_with(g, &id, "dtState", json!("resizing")).await;
    let (s, v) = g.get(A, &format!("/api/sandbox/{id}")).await;
    assert_eq!((s, &v["state"]), (200, &json!("started")), "{v}");
}

/// A fork named like its deleted parent's id is not its own ancestor.
#[tokio::test]
async fn a_line_of_forks_has_an_end() {
    let g = start(Provider::Daytona).await;
    let id = g.daytona(A, json!({})).await;
    let fork = format!("/api/sandbox/{id}/fork");
    let (s, f) = g.post(A, &fork, json!({"name": id})).await;
    assert_eq!(s, 200, "{f}");
    let gone = format!("/api/sandbox/{id}");
    assert_eq!(g.call(A, Method::DELETE, &gone, Value::Null).await.0, 200);
    let path = format!("/api/sandbox/{}/ancestors", f["id"].as_str().unwrap());
    let got = tokio::time::timeout(Duration::from_secs(5), g.get(A, &path)).await;
    let (s, v) = got.expect("the line ends");
    assert_eq!(s, 200, "{v}");
}

/// A fork has the network its parent was limited to, or there is no fork
/// (the mock guest has no firewall to set the limits in).
#[tokio::test]
async fn a_fork_never_runs_without_the_network_limits() {
    let g = start(Provider::Daytona).await;
    let id = g.daytona(A, json!({})).await;
    let g = restarted_with(g, &id, "networkAllowList", json!("10.0.0.0/8")).await;
    let (s, f) = g
        .post(A, &format!("/api/sandbox/{id}/fork"), json!({}))
        .await;
    if s == 200 {
        assert_eq!(f["networkAllowList"], "10.0.0.0/8", "{f}");
    } else {
        let left = g.mock.names().await;
        assert_eq!(left.len(), 1, "the refused fork runs: {left:?}");
    }
}
