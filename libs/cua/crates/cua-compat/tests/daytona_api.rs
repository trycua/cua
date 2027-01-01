//! The Daytona gateway's control plane over mock Spaces, at the wire: the
//! error envelope, create validation and parameters, list filters and
//! cursors, the lifecycle rules, snapshots, volumes, secrets, warm pools,
//! network settings, the build-context object store and Dockerfile builds.
//! The unmodified Python and TypeScript SDKs are driven against the same
//! gateway by tests/compat/daytona.

use cua_compat::backend::mock::MockBackend;
use cua_compat::{Gateway, GatewayOptions, Provider};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Gw {
    gw: Gateway,
    mock: Arc<MockBackend>,
    http: reqwest::Client,
    api: String,
    _dir: tempfile::TempDir,
}

async fn start() -> Gw {
    start_with_keys(&[]).await
}

/// A gateway with these API keys (none: the one it makes).
async fn start_with_keys(keys: &[&str]) -> Gw {
    let dir = tempfile::tempdir().unwrap();
    if !keys.is_empty() {
        let keys: Vec<Value> = keys.iter().map(|k| json!({"key": k})).collect();
        std::fs::write(
            dir.path().join("keys.json"),
            json!({"keys": keys}).to_string(),
        )
        .unwrap();
    }
    let mock = Arc::new(MockBackend::new());
    let mut o = GatewayOptions::new(Provider::Daytona);
    o.listen = "127.0.0.1:0".parse().unwrap();
    o.host_port = 0;
    o.dir = Some(dir.path().to_path_buf());
    o.create_default_user = false;
    let gw = Gateway::start(o, Some(mock.clone())).await.unwrap();
    let api = format!("http://{}/api", gw.api_addr);
    Gw {
        gw,
        mock,
        http: reqwest::Client::new(),
        api,
        _dir: dir,
    }
}

impl Gw {
    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(m, format!("{}{path}", self.api))
            .bearer_auth(&self.gw.api_key)
    }
    async fn call(&self, m: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut r = self.req(m, path);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        self.call(reqwest::Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(reqwest::Method::POST, path, Some(body)).await
    }
    async fn create(&self, body: Value) -> Value {
        let (s, v) = self.post("/sandbox", body).await;
        assert_eq!(s, 200, "{v}");
        v
    }
}

#[tokio::test]
async fn errors_carry_the_envelope_the_sdks_translate() {
    let g = start().await;
    let r = g
        .http
        .get(format!("{}/sandbox", g.api))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["statusCode"], 401);
    assert_eq!(b["source"], "DAYTONA_API");
    assert!(b["message"].is_string() && b["error"].is_string());
    let (s, b) = g.get("/sandbox/nope").await;
    assert_eq!(s, 404);
    assert_eq!(b["source"], "DAYTONA_API");
    assert!(b["message"].as_str().unwrap().contains("nope"));
}

#[tokio::test]
async fn the_sandbox_dto_has_every_required_field() {
    let g = start().await;
    let sb = g.create(json!({"name": "dto"})).await;
    // daytona_api_client 0.225.0 models/sandbox.py: required fields.
    for k in [
        "id",
        "organizationId",
        "name",
        "user",
        "env",
        "labels",
        "public",
        "networkBlockAll",
        "kvm",
        "target",
        "cpu",
        "gpu",
        "memory",
        "disk",
        "toolboxProxyUrl",
    ] {
        assert!(!sb[k].is_null(), "{k} is missing from {sb}");
    }
    assert_eq!(sb["state"], "started");
    assert_eq!(sb["desiredState"], "started");
    assert_eq!(sb["autoStopInterval"], 15);
    assert_eq!(sb["autoArchiveInterval"], 10080);
    assert_eq!(sb["autoDeleteInterval"], -1);
}

#[tokio::test]
async fn create_validation_is_enforced_server_side() {
    let g = start().await;
    for (why, body) in [
        ("negative stop", json!({"autoStopInterval": -1})),
        (
            "stop and pause",
            json!({"autoStopInterval": 5, "autoPauseInterval": 5}),
        ),
        (
            "pause with ephemeral",
            json!({"autoPauseInterval": 5, "autoDeleteInterval": 0}),
        ),
        ("queue timeout", json!({"queueTimeout": 0})),
        ("zero cpu", json!({"cpu": 0})),
        ("shell in user", json!({"user": "bob; id"})),
        ("bad cidr", json!({"networkAllowList": "10.0.0.0/33"})),
        ("bad proxy", json!({"outboundProxyUrl": "ftp://x"})),
        (
            "snapshot and build",
            json!({"snapshot": "a", "buildInfo": {"dockerfileContent": "FROM x"}}),
        ),
        (
            "relative mount",
            json!({"volumes": [{"volumeId": "v", "mountPath": "x"}]}),
        ),
        ("not an object", json!([1])),
    ] {
        let (s, b) = g.post("/sandbox", body).await;
        assert_eq!(s, 400, "{why}: {b}");
        assert_eq!(b["source"], "DAYTONA_API");
    }
    let (s, _) = g.post("/sandbox", json!({"name": "dup"})).await;
    assert_eq!(s, 200);
    let (s, b) = g.post("/sandbox", json!({"name": "dup"})).await;
    assert_eq!(s, 409, "{b}");
    assert!(b["message"].as_str().unwrap().contains("dup"));
}

#[tokio::test]
async fn create_parameters_reach_the_record_and_the_backend() {
    let g = start().await;
    let sb = g
        .create(json!({
            "name": "p", "user": "alice", "env": {"A": "1"}, "labels": {"k": "v", "cua.kind": "container"},
            "public": true, "cpu": 3, "memory": 6, "disk": 12,
            "outboundProxyUrl": "http://proxy:3128", "otelEndpointOverride": "http://otel:4318",
            "autoStopInterval": 0, "autoDeleteInterval": 30, "ttlMinutes": 90, "queueTimeout": 5,
        }))
        .await;
    assert_eq!(sb["user"], "alice");
    assert_eq!(sb["public"], true);
    assert_eq!(
        (sb["cpu"].as_u64(), sb["memory"].as_u64()),
        (Some(3), Some(6))
    );
    assert_eq!(sb["env"]["A"], "1");
    assert_eq!(sb["env"]["HTTPS_PROXY"], "http://proxy:3128");
    assert_eq!(sb["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"], "http://otel:4318");
    assert_eq!(sb["outboundProxyUrl"], "http://proxy:3128");
    assert_eq!(sb["autoStopInterval"], 0);
    assert_eq!(sb["autoDeleteInterval"], 30);
    assert_eq!(sb["queueTimeout"], 5);
    assert!(sb["autoDestroyAt"].is_string(), "ttl gives an end: {sb}");
    let spec = g.mock.created.lock().await.last().cloned().unwrap();
    assert_eq!(spec.place.kind.as_deref(), Some("container"));
    assert_eq!(spec.place.cpus, Some(3));
    assert_eq!(spec.place.memory_mb, Some(6144));
    let extras = g.mock.extras.lock().await.last().cloned().unwrap();
    assert_eq!(extras.disk_gb, Some(12));
}

#[tokio::test]
async fn list_filters_sort_and_cursor() {
    let g = start().await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let sb = g
            .create(json!({"name": format!("n{i}"), "labels": {"grp": "x", "i": i.to_string()}, "public": i % 2 == 0, "cpu": i + 1}))
            .await;
        ids.push(sb["id"].as_str().unwrap().to_string());
    }
    let labels = "labels=%7B%22grp%22%3A%22x%22%7D";
    let (s, b) = g
        .get(&format!("/sandbox?{labels}&limit=2&sort=name&order=asc"))
        .await;
    assert_eq!(s, 200);
    let names: Vec<_> = b["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["n0", "n1"]);
    let mut cursor = b["nextCursor"].as_str().map(str::to_string);
    let mut all = names;
    while let Some(c) = cursor {
        let (_, b) = g
            .get(&format!(
                "/sandbox?{labels}&limit=2&sort=name&order=asc&cursor={c}"
            ))
            .await;
        all.extend(
            b["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x["name"].as_str().unwrap().to_string()),
        );
        cursor = b["nextCursor"].as_str().map(str::to_string);
    }
    assert_eq!(all, ["n0", "n1", "n2", "n3", "n4"]);
    let (_, b) = g
        .get(&format!("/sandbox?{labels}&sort=cpu&order=desc"))
        .await;
    assert_eq!(b["items"][0]["name"], "n4");
    let (_, b) = g.get(&format!("/sandbox?{labels}&isPublic=true")).await;
    assert_eq!(b["items"].as_array().unwrap().len(), 3);
    let (_, b) = g.get(&format!("/sandbox?{labels}&minCpu=2&maxCpu=3")).await;
    assert_eq!(b["items"].as_array().unwrap().len(), 2);
    let (_, b) = g.get(&format!("/sandbox?{labels}&states=stopped")).await;
    assert_eq!(b["items"].as_array().unwrap().len(), 0);
    let (_, b) = g.get("/sandbox?name=N3").await;
    assert_eq!(b["items"].as_array().unwrap().len(), 1);
    for bad in [
        "limit=0",
        "limit=500",
        "states=bogus",
        "sort=x",
        "cursor=!!",
        "minCpu=a",
        "labels=%5B%5D",
    ] {
        let (s, _) = g.get(&format!("/sandbox?{bad}")).await;
        assert_eq!(s, 400, "{bad}");
    }
}

#[tokio::test]
async fn lifecycle_follows_the_documented_rules() {
    let g = start().await;
    let id = g.create(json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let call = |op: &'static str| {
        let g = &g;
        let id = id.clone();
        async move { g.post(&format!("/sandbox/{id}/{op}"), json!({})).await }
    };
    assert_eq!(
        call("archive").await.0,
        400,
        "archive needs a stopped sandbox"
    );
    assert_eq!(call("recover").await.0, 400, "recover needs an error state");
    assert_eq!(call("start").await.1["state"], "started");
    let (s, b) = call("stop").await;
    assert_eq!((s, b["state"].as_str()), (200, Some("stopped")));
    assert_eq!(call("stop").await.0, 200);
    assert_eq!(call("pause").await.0, 400);
    let (s, b) = call("archive").await;
    assert_eq!((s, b["state"].as_str()), (200, Some("archived")));
    let (s, b) = call("start").await;
    assert_eq!((s, b["state"].as_str()), (200, Some("started")));
    let (s, b) = call("pause").await;
    assert_eq!((s, b["state"].as_str()), (200, Some("paused")));
    assert_eq!(call("start").await.1["state"], "started");
    let (s, _) = g
        .call(reqwest::Method::DELETE, &format!("/sandbox/{id}"), None)
        .await;
    assert_eq!(s, 200);
    assert_eq!(g.get(&format!("/sandbox/{id}")).await.0, 404);
}

/// The auto-delete interval counts from the stop: changed on a stopped
/// sandbox it moves the deadline, and `-1` keeps the sandbox.
#[tokio::test]
async fn auto_delete_changes_apply_to_a_stopped_sandbox() {
    let g = start().await;
    let sb = g.create(json!({"autoDeleteInterval": 30})).await;
    let path = format!("/sandbox/{}", sb["id"].as_str().unwrap());
    let (s, stopped) = g.post(&format!("{path}/stop"), json!({})).await;
    assert_eq!(s, 200, "{stopped}");
    let first = stopped["autoDestroyAt"].as_str().unwrap().to_string();
    let (_, later) = g.post(&format!("{path}/autodelete/90"), json!({})).await;
    assert!(later["autoDestroyAt"].as_str().unwrap() > first.as_str());
    let (_, kept) = g.post(&format!("{path}/autodelete/-1"), json!({})).await;
    assert!(kept["autoDestroyAt"].is_null(), "still deleted: {kept}");
    let (_, again) = g.post(&format!("{path}/autodelete/0"), json!({})).await;
    assert!(again["autoDestroyAt"].is_string(), "{again}");
}

#[tokio::test]
async fn build_info_becomes_an_image_or_layers() {
    let g = start().await;
    // A bare FROM is just an image.
    let sb = g
        .create(json!({"buildInfo": {"dockerfileContent": "FROM python:3.12\n"}}))
        .await;
    assert_eq!(sb["state"], "started");
    let spec = g.mock.created.lock().await.last().cloned().unwrap();
    assert!(
        matches!(spec.source, cua_compat::backend::Source::Image(Some(ref i)) if i == "python:3.12")
    );
    assert!(g.mock.extras.lock().await.last().unwrap().build.is_none());
    // Layers build, in the background: pending_build, then started.
    let sb = g
        .create(json!({"buildInfo": {"dockerfileContent": "FROM python:3.12\nRUN pip install x\nENV A=b PASSWORD='pa$word' PATH=/opt/bin:$PATH\nWORKDIR '/my app'\nSHELL [\"/bin/bash\", \"-c\"]\nRUN source env\nCMD serve $A\n"}}))
        .await;
    assert_eq!(sb["state"], "pending_build");
    let id = sb["id"].as_str().unwrap().to_string();
    let mut state = String::new();
    for _ in 0..100 {
        state = g.get(&format!("/sandbox/{id}")).await.1["state"]
            .as_str()
            .unwrap()
            .to_string();
        if state != "pending_build" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(state, "started");
    let b = g
        .mock
        .extras
        .lock()
        .await
        .last()
        .cloned()
        .unwrap()
        .build
        .unwrap();
    assert_eq!(b.env["A"], "b");
    assert_eq!(b.env["PASSWORD"], "pa$word");
    assert_eq!(
        b.env["PATH"],
        "/opt/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    );
    assert!(b.layers.len() >= 2);
    // SHELL runs what comes after it, in the build and in the sandbox.
    let Some(cua_sdk::ImageLayer::Run { command }) = b.layers.last() else {
        panic!("{:?}", b.layers)
    };
    assert!(command.ends_with("/bin/bash -c 'source env'"), "{command}");
    let extras = g.mock.extras.lock().await.last().cloned().unwrap();
    assert_eq!(extras.command.unwrap(), ["/bin/bash", "-c", "serve $A"]);
    let (s, u) = g.get(&format!("/sandbox/{id}/build-logs-url")).await;
    assert_eq!(s, 200);
    let logs = g
        .http
        .get(u["url"].as_str().unwrap())
        .bearer_auth(&g.gw.api_key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(logs.contains("Sandbox started"), "{logs}");
    // What cannot be built is refused with the instruction.
    let (s, b) = g
        .post(
            "/sandbox",
            json!({"buildInfo": {"dockerfileContent": "FROM a\nONBUILD RUN x\n"}}),
        )
        .await;
    assert_eq!(s, 400);
    assert!(b["message"].as_str().unwrap().contains("ONBUILD"));
}

#[tokio::test]
async fn snapshots_pull_build_and_report_failures() {
    let g = start().await;
    let (s, b) = g
        .post(
            "/snapshots",
            json!({"name": "s1", "imageName": "python:3.12", "cpu": 2, "memory": 4, "disk": 9}),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["state"], "pending");
    let id = b["id"].as_str().unwrap().to_string();
    let mut st = String::new();
    for _ in 0..100 {
        st = g.get(&format!("/snapshots/{id}")).await.1["state"]
            .as_str()
            .unwrap()
            .to_string();
        if st == "active" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(st, "active");
    assert_eq!(g.get("/snapshots/s1").await.1["imageName"], "python:3.12");
    assert_eq!(
        g.post("/snapshots", json!({"name": "s1", "imageName": "x"}))
            .await
            .0,
        409
    );
    assert_eq!(
        g.post("/snapshots", json!({"name": "bad name", "imageName": "x"}))
            .await
            .0,
        400
    );
    assert_eq!(g.post("/snapshots", json!({"name": "n"})).await.0, 400);
    assert_eq!(
        g.post(
            "/snapshots",
            json!({"name": "n", "imageName": "x", "buildInfo": {"dockerfileContent": "FROM x"}})
        )
        .await
        .0,
        400
    );
    // Resources of the snapshot are the defaults of its sandboxes.
    let sb = g.create(json!({"snapshot": "s1"})).await;
    assert_eq!(
        (
            sb["cpu"].as_u64(),
            sb["memory"].as_u64(),
            sb["disk"].as_u64()
        ),
        (Some(2), Some(4), Some(9))
    );
    // A Dockerfile that cannot be built ends build_failed with the reason.
    let (_, b) = g
        .post(
            "/snapshots",
            json!({"name": "bad", "buildInfo": {"dockerfileContent": "FROM a\nONBUILD RUN x\n"}}),
        )
        .await;
    let bid = b["id"].as_str().unwrap().to_string();
    let mut bad = Value::Null;
    for _ in 0..100 {
        bad = g.get(&format!("/snapshots/{bid}")).await.1;
        if bad["state"] != "pending" && bad["state"] != "building" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(bad["state"], "build_failed");
    assert!(
        bad["errorReason"].as_str().unwrap().contains("ONBUILD"),
        "{bad}"
    );
    // activate / deactivate
    assert_eq!(
        g.post("/snapshots/s1/activate", json!({})).await.0,
        400,
        "already active"
    );
    assert_eq!(g.post("/snapshots/s1/deactivate", json!({})).await.0, 204);
    assert_eq!(g.post("/snapshots/s1/deactivate", json!({})).await.0, 400);
    assert_eq!(
        g.post("/snapshots", json!({"name": "x", "imageName": "i"}))
            .await
            .0,
        200
    );
    let (s, _) = g.post("/sandbox", json!({"snapshot": "s1"})).await;
    assert_eq!(s, 400, "an inactive snapshot cannot start sandboxes");
    assert_eq!(g.post("/snapshots/s1/activate", json!({})).await.0, 200);
    // pages
    let (_, p) = g.get("/snapshots?page=1&limit=1").await;
    assert_eq!(p["items"].as_array().unwrap().len(), 1);
    assert!(p["total"].as_u64().unwrap() >= 3 && p["totalPages"].as_u64().unwrap() >= 3);
    assert_eq!(g.get("/snapshots?page=0").await.0, 400);
    assert_eq!(
        g.call(reqwest::Method::DELETE, "/snapshots/s1", None)
            .await
            .0,
        200
    );
    assert_eq!(g.get("/snapshots/s1").await.0, 404);
}

#[tokio::test]
async fn volumes_and_secrets_manage_their_objects() {
    let g = start().await;
    let (s, v) = g.post("/volumes", json!({"name": "data"})).await;
    assert_eq!((s, v["state"].as_str()), (200, Some("ready")));
    assert_eq!(g.post("/volumes", json!({"name": "data"})).await.0, 409);
    assert_eq!(
        g.post("/volumes", json!({"name": "bad name!"})).await.0,
        400
    );
    assert_eq!(g.get("/volumes/by-name/data").await.1["id"], v["id"]);
    assert_eq!(g.get("/volumes/by-name/zzz").await.0, 404);
    assert_eq!(g.get("/volumes").await.1.as_array().unwrap().len(), 1);
    // The mock Space has no Cua Volume: a create that mounts one says so and leaves nothing behind.
    let (s, b) = g
        .post(
            "/sandbox",
            json!({"labels": {"v": "1"}, "volumes": [{"volumeId": v["id"], "mountPath": "/data"}]}),
        )
        .await;
    assert_eq!(s, 400);
    assert!(b["message"].as_str().unwrap().contains("Cua Volume"), "{b}");
    assert_eq!(
        g.get("/sandbox?labels=%7B%22v%22%3A%221%22%7D").await.1["items"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        g.post(
            "/sandbox",
            json!({"volumes": [{"volumeId": "nope", "mountPath": "/d"}]})
        )
        .await
        .0,
        404
    );
    assert_eq!(
        g.call(
            reqwest::Method::DELETE,
            &format!("/volumes/{}", v["id"].as_str().unwrap()),
            None
        )
        .await
        .0,
        200
    );
    assert_eq!(g.get("/volumes").await.1.as_array().unwrap().len(), 0);

    let (s, sec) = g
        .post(
            "/secret",
            json!({"name": "api_key", "value": "hunter2", "hosts": ["api.example.com"]}),
        )
        .await;
    assert_eq!(s, 201, "{sec}");
    assert!(sec.get("value").is_none() && !sec.to_string().contains("hunter2"));
    assert_eq!(
        g.post("/secret", json!({"name": "api_key", "value": "x"}))
            .await
            .0,
        409
    );
    assert_eq!(
        g.post("/secret", json!({"name": "9", "value": "x"}))
            .await
            .0,
        400
    );
    assert_eq!(
        g.post(
            "/secret",
            json!({"name": "h", "value": "x", "hosts": ["a:1"]})
        )
        .await
        .0,
        400
    );
    let (_, page) = g.get("/secret/paginated?limit=10").await;
    assert_eq!(page["total"], 1);
    let (s, _) = g
        .post("/sandbox", json!({"secrets": [{"KEY": "api_key"}]}))
        .await;
    assert_eq!(s, 400, "no plaintext label, no mount");
    let sb = g
        .create(json!({"secrets": [{"KEY": "api_key"}], "labels": {"cua.secrets": "plaintext"}}))
        .await;
    assert_eq!(sb["env"]["KEY"], "hunter2");
    let (s, up) = g
        .call(
            reqwest::Method::PUT,
            &format!("/sandbox/{}/secrets", sb["id"].as_str().unwrap()),
            Some(json!({"secrets": []})),
        )
        .await;
    assert_eq!(s, 200);
    assert!(up["env"].get("KEY").is_none(), "detached: {up}");
}

#[tokio::test]
async fn warm_pools_map_to_cua_pools() {
    let g = start().await;
    let (_, s) = g
        .post(
            "/snapshots",
            json!({"name": "wp", "imageName": "python:3.12"}),
        )
        .await;
    for _ in 0..100 {
        if g.get("/snapshots/wp").await.1["state"] == "active" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let _ = s;
    let (st, p) = g
        .post("/warm-pools", json!({"snapshot": "wp", "pool": 2}))
        .await;
    assert_eq!(st, 201, "{p}");
    assert_eq!(p["pool"], 2);
    assert_eq!(p["currentSize"], 2);
    assert_eq!(g.mock.pools.lock().await.len(), 1);
    assert_eq!(
        g.post("/warm-pools", json!({"snapshot": "wp", "pool": 1}))
            .await
            .0,
        409
    );
    assert_eq!(
        g.post("/warm-pools", json!({"snapshot": "nope", "pool": 1}))
            .await
            .0,
        404
    );
    assert_eq!(
        g.post("/warm-pools", json!({"snapshot": "wp", "pool": 0}))
            .await
            .0,
        400
    );
    let id = p["id"].as_str().unwrap();
    let (st, up) = g
        .call(
            reqwest::Method::PATCH,
            &format!("/warm-pools/{id}"),
            Some(json!({"pool": 4})),
        )
        .await;
    assert_eq!((st, up["pool"].as_u64()), (200, Some(4)));
    // a create from the snapshot draws on the pool
    g.create(json!({"snapshot": "wp"})).await;
    assert!(g.mock.extras.lock().await.last().unwrap().pool.is_some());
    assert_eq!(
        g.call(reqwest::Method::DELETE, &format!("/warm-pools/{id}"), None)
            .await
            .0,
        204
    );
    assert!(g.mock.pools.lock().await.is_empty());
}

#[tokio::test]
async fn network_settings_validate_before_touching_the_guest() {
    let g = start().await;
    let id = g.create(json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let path = format!("/sandbox/{id}/network-settings");
    assert_eq!(
        g.post(&path, json!({})).await.0,
        400,
        "something must be set"
    );
    assert_eq!(
        g.post(&path, json!({"networkAllowList": "999.1.1.1/8"}))
            .await
            .0,
        400
    );
    assert_eq!(
        g.post(&path, json!({"domainAllowList": "a b"})).await.0,
        400
    );
}

/// An S3 client with the storage credentials one API key was given.
struct S3 {
    http: reqwest::Client,
    acc: Value,
}

impl S3 {
    async fn new(g: &Gw, key: &str) -> S3 {
        // The storage endpoint is HTTPS under the gateway's CA.
        let ca = std::fs::read(g.gw.dir.join("tls").join("ca.pem")).unwrap();
        let http = reqwest::Client::builder()
            .add_root_certificate(reqwest::Certificate::from_pem(&ca).unwrap())
            .build()
            .unwrap();
        let acc = g
            .http
            .get(format!("{}/object-storage/push-access", g.api))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        S3 { http, acc }
    }

    fn text(&self, k: &str) -> &str {
        self.acc[k].as_str().unwrap()
    }

    /// The key of the context `hash` in this client's namespace.
    fn key(&self, hash: &str) -> String {
        format!("{}/{hash}/context.tar", self.text("organizationId"))
    }

    /// Sends a request signed with Signature Version 4; `path` follows the
    /// bucket, its query sorted and encoded.
    async fn send(
        &self,
        method: &str,
        path: &str,
        payload: Option<&str>,
        body: Vec<u8>,
    ) -> (u16, String) {
        use hmac::Mac;
        use sha2::{Digest, Sha256};
        let hmac = |key: &[u8], data: &str| {
            let mut m = hmac::Hmac::<Sha256>::new_from_slice(key).unwrap();
            m.update(data.as_bytes());
            m.finalize().into_bytes().to_vec()
        };
        let base = self.text("storageUrl");
        let host = base.strip_prefix("https://").unwrap();
        let path = format!("/{}{path}", self.text("bucket"));
        let (p, q) = path.split_once('?').unwrap_or((&path, ""));
        let now = time::OffsetDateTime::now_utc();
        let day = format!(
            "{:04}{:02}{:02}",
            now.year(),
            u8::from(now.month()),
            now.day()
        );
        let date = format!(
            "{day}T{:02}{:02}{:02}Z",
            now.hour(),
            now.minute(),
            now.second()
        );
        let payload = payload.map_or_else(|| hex::encode(Sha256::digest(&body)), str::to_string);
        let signed = "host;x-amz-content-sha256;x-amz-date";
        let canonical = format!(
            "{method}\n{p}\n{q}\nhost:{host}\nx-amz-content-sha256:{payload}\nx-amz-date:{date}\n\n{signed}\n{payload}"
        );
        let scope = format!("{day}/us-east-1/s3/aws4_request");
        let mut key = format!("AWS4{}", self.text("secret")).into_bytes();
        for part in scope.split('/') {
            key = hmac(&key, part);
        }
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
            hex::encode(Sha256::digest(canonical))
        );
        let r = self
            .http
            .request(method.parse().unwrap(), format!("{base}{path}"))
            .header(
                "authorization",
                format!(
                    "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={}",
                    self.text("accessKey"),
                    hex::encode(hmac(&key, &to_sign))
                ),
            )
            .header("x-amz-date", date)
            .header("x-amz-content-sha256", payload)
            .body(body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    async fn put(&self, key: &str, body: &[u8]) -> (u16, String) {
        self.send("PUT", &format!("/{key}"), None, body.to_vec())
            .await
    }
}

/// A tar with the one file `home/u/f.txt`.
fn context(data: &[u8]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(data.len() as u64);
    h.set_mode(0o644);
    b.append_data(&mut h, "home/u/f.txt", data).unwrap();
    b.into_inner().unwrap()
}

fn copying(hash: &str) -> Value {
    json!({"buildInfo": {"dockerfileContent": "FROM x\nCOPY home/u/f.txt /w/f.txt\n", "contextHashes": [hash]}})
}

/// The one file in the archive a build hands to the core.
fn archived(b: &cua_sdk::ImageBuild) -> Vec<u8> {
    use std::io::Read;
    assert_eq!(b.files.len(), 1);
    let file = std::fs::File::open(&b.files[0].source).unwrap();
    let mut out = Vec::new();
    let mut archive = tar::Archive::new(file);
    let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
    entry.read_to_end(&mut out).unwrap();
    out
}

#[tokio::test]
async fn the_object_store_takes_the_uploads_both_sdks_make() {
    let g = start().await;
    let s3 = S3::new(&g, &g.gw.api_key).await;
    let key = s3.key("abc123");
    let at = format!("/{key}");
    assert_eq!(s3.send("HEAD", &at, None, vec![]).await.0, 404);
    // multipart (what obstore and lib-storage send), the last part aws-chunked
    let tarball = context(b"hello");
    let (s, init) = s3
        .send("POST", &format!("{at}?uploads="), None, vec![])
        .await;
    assert_eq!(s, 200, "{init}");
    let upload = init
        .split("<UploadId>")
        .nth(1)
        .unwrap()
        .split("</UploadId>")
        .next()
        .unwrap();
    let (a, b) = tarball.split_at(100);
    let part = |n: u32| format!("{at}?partNumber={n}&uploadId={upload}");
    let r = s3
        .send("PUT", &part(1), Some("UNSIGNED-PAYLOAD"), a.to_vec())
        .await;
    assert_eq!(r.0, 200, "{}", r.1);
    let mut chunked = format!("{:x}\r\n", b.len()).into_bytes();
    chunked.extend_from_slice(b);
    chunked.extend_from_slice(b"\r\n0\r\nx-amz-checksum-crc32:AAAA\r\n\r\n");
    let trailer = Some("STREAMING-UNSIGNED-PAYLOAD-TRAILER");
    let r = s3.send("PUT", &part(2), trailer, chunked).await;
    assert_eq!(r.0, 200, "{}", r.1);
    let finish = format!("{at}?uploadId={upload}");
    let r = s3
        .send(
            "POST",
            &finish,
            None,
            b"<CompleteMultipartUpload/>".to_vec(),
        )
        .await;
    assert_eq!(r.0, 200, "{}", r.1);
    assert_eq!(s3.send("HEAD", &at, None, vec![]).await.0, 200);
    let prefix = format!("{}%2Fabc123%2F", s3.text("organizationId"));
    let list = format!("?list-type=2&max-keys=1&prefix={prefix}");
    for bucket in ["", "/"] {
        let (s, list) = s3
            .send("GET", &format!("{bucket}{list}"), None, vec![])
            .await;
        assert_eq!(s, 200, "{list}");
        assert!(list.contains(&format!("<Key>{key}</Key>")), "{list}");
    }
    // a Dockerfile COPYing from it
    let (s, sb) = g.post("/sandbox", copying("abc123")).await;
    assert_eq!(s, 200, "{sb}");
    for _ in 0..100 {
        if g.get(&format!("/sandbox/{}", sb["id"].as_str().unwrap()))
            .await
            .1["state"]
            != "pending_build"
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let extras = g.mock.extras.lock().await.last().cloned().unwrap();
    let b = extras.build.unwrap();
    assert!(b.files[0].destination.starts_with("/tmp/.cua-ctx-"));
    assert_eq!(archived(&b), b"hello");
    // an unknown context hash is a clear error
    let (s, e) = g.post("/sandbox", copying("missing")).await;
    assert_eq!(s, 400);
    assert!(
        e["message"].as_str().unwrap().contains("was not uploaded"),
        "{e}"
    );
}

/// Each API key's storage is its own: another key cannot list, read, write or
/// delete in it, nor build from it.
#[tokio::test]
async fn keys_cannot_reach_each_others_contexts() {
    let g = start_with_keys(&["daytona_a", "daytona_b"]).await;
    let a = S3::new(&g, "daytona_a").await;
    let b = S3::new(&g, "daytona_b").await;
    for k in ["accessKey", "secret", "organizationId"] {
        assert_ne!(a.acc[k], b.acc[k], "{k}");
    }
    let key = a.key("abc123");
    let tarball = context(b"of a");
    assert_eq!(a.put(&key, &tarball).await.0, 200);
    let at = format!("/{key}");
    for (method, path) in [
        ("HEAD", at.clone()),
        ("GET", at.clone()),
        ("PUT", at.clone()),
        ("DELETE", at.clone()),
        ("POST", format!("{at}?uploads=")),
        (
            "GET",
            format!("?list-type=2&prefix={}%2F", a.text("organizationId")),
        ),
        ("GET", "?list-type=2".to_string()),
    ] {
        let r = b.send(method, &path, None, vec![]).await;
        assert_eq!(r.0, 403, "{method} {path}: {}", r.1);
    }
    let (s, got) = a.send("GET", &at, None, vec![]).await;
    assert_eq!((s, got.as_bytes()), (200, &tarball[..]));
    // b's namespace has no such context, and b's builds do not see it.
    assert_eq!(
        b.send("HEAD", &format!("/{}", b.key("abc123")), None, vec![])
            .await
            .0,
        404
    );
    let r = g
        .http
        .post(format!("{}/sandbox", g.api))
        .bearer_auth("daytona_b")
        .json(&copying("abc123"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("was not uploaded"));

    // Nor a snapshot of a's, which would build from a's context.
    let snap = json!({"name": "of-a", "imageName": "python:3.12"});
    assert_eq!(g.post("/snapshots", snap).await.0, 200);
    let r = g
        .http
        .post(format!("{}/sandbox", g.api))
        .bearer_auth("daytona_b")
        .json(&json!({"snapshot": "of-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 404);

    // The owner's access key with another secret does not sign for it.
    let mut acc = a.acc.clone();
    acc["secret"] = b.acc["secret"].clone();
    let forged = S3 {
        http: a.http.clone(),
        acc,
    };
    for method in ["GET", "PUT", "DELETE"] {
        let r = forged.send(method, &at, None, vec![]).await;
        assert_eq!(r.0, 403, "{method}");
        assert!(r.1.contains("SignatureDoesNotMatch"), "{}", r.1);
    }
    // Neither does the access key alone, or a body other than the signed one.
    let bare = format!("{}/{}{at}", a.text("storageUrl"), a.text("bucket"));
    assert_eq!(a.http.get(&bare).send().await.unwrap().status(), 403);
    let other = Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    let fresh = format!("/{}", a.key("def456"));
    let r = a.send("PUT", &fresh, other, b"x".to_vec()).await;
    assert_eq!(r.0, 400, "{}", r.1);
    assert_eq!(a.send("HEAD", &fresh, None, vec![]).await.0, 404);
}

#[tokio::test]
async fn a_completed_context_cannot_be_overwritten() {
    let g = start().await;
    let s3 = S3::new(&g, &g.gw.api_key).await;
    let key = s3.key("abc123");
    let one = context(b"one");
    assert_eq!(s3.put(&key, &one).await.0, 200);
    let r = s3.put(&key, &context(b"two")).await;
    assert_eq!(r.0, 412, "{}", r.1);
    // The same content again is no change (two clients may race).
    assert_eq!(s3.put(&key, &one).await.0, 200);
    let (_, got) = s3.send("GET", &format!("/{key}"), None, vec![]).await;
    assert_eq!(got.as_bytes(), one);
}

/// Two builds at once, each with a COPY as its first step: neither sees the
/// other's archive.
#[tokio::test]
async fn concurrent_builds_keep_their_own_archives() {
    let g = start().await;
    let s3 = S3::new(&g, &g.gw.api_key).await;
    for name in ["aaa", "bbb"] {
        let r = s3.put(&s3.key(name), &context(name.as_bytes())).await;
        assert_eq!(r.0, 200, "{}", r.1);
    }
    let (a, b) = tokio::join!(
        g.post("/sandbox", copying("aaa")),
        g.post("/sandbox", copying("bbb"))
    );
    assert_eq!((a.0, b.0), (200, 200), "{} {}", a.1, b.1);
    for _ in 0..100 {
        if g.mock.extras.lock().await.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let builds: Vec<_> = g.mock.extras.lock().await.drain(..).collect();
    let mut got: Vec<_> = builds
        .iter()
        .map(|e| archived(e.build.as_ref().unwrap()))
        .collect();
    got.sort();
    assert_eq!(got, [b"aaa", b"bbb"]);
    let files: Vec<_> = builds
        .iter()
        .map(|e| std::path::PathBuf::from(&e.build.as_ref().unwrap().files[0].source))
        .collect();
    assert_ne!(files[0], files[1]);
    #[cfg(unix)]
    for f in &files {
        use std::os::unix::fs::PermissionsExt;
        let mode = f.parent().unwrap().metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    // They go with the last user of the build.
    drop(builds);
    for f in &files {
        assert!(!f.parent().unwrap().exists(), "{}", f.display());
    }
}

/// A guest server that answers each request with the head it received.
async fn echo_guest() -> String {
    let guest = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = guest.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = guest.accept().await.unwrap();
            tokio::spawn(async move {
                while let Some(head) = read_head(&mut s).await {
                    let r = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{head}",
                        head.len()
                    );
                    s.write_all(r.as_bytes()).await.unwrap();
                }
            });
        }
    });
    addr
}

async fn read_head(s: &mut tokio::net::TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(s.read_u8().await.ok()?);
    }
    Some(String::from_utf8(head).unwrap())
}

/// One request on an open connection: the status and the body.
async fn request(s: &mut tokio::net::TcpStream, host: &str, headers: &str) -> (u16, String) {
    let r = format!("GET /p HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n");
    s.write_all(r.as_bytes()).await.unwrap();
    let head = read_head(s).await.unwrap();
    let len = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length: ")?
                .parse()
                .ok()
        })
        .unwrap();
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).await.unwrap();
    (
        head.split(' ').nth(1).unwrap().parse().unwrap(),
        String::from_utf8(body).unwrap(),
    )
}

/// A preview takes the credential that authorized a request out of it, and
/// asks for one on every request of a connection.
#[tokio::test]
async fn previews_check_and_strip_credentials_on_every_request() {
    let g = start_with_keys(&["daytona_a", "daytona_b"]).await;
    g.mock.ports.lock().await.insert(8080, echo_guest().await);
    let sb = g.create(json!({})).await;
    let id = sb["id"].as_str().unwrap();
    let (_, link) = g
        .get(&format!("/sandbox/{id}/ports/8080/preview-url"))
        .await;
    let token = link["token"].as_str().unwrap();
    let host = format!("8080-{id}.daytona.localhost");
    let mut conn = tokio::net::TcpStream::connect(g.gw.host_addrs[0])
        .await
        .unwrap();
    let by_key = "Authorization: Bearer daytona_a\r\nX-App: 1\r\n".to_string();
    let by_token = format!("X-Daytona-Preview-Token: {token}\r\nAuthorization: Basic YXBw\r\n");
    let both = format!("{by_key}X-Daytona-Preview-Token: {token}\r\n");
    for (headers, want) in [
        (by_key.as_str(), 200),
        ("", 401),
        (&by_token, 200),
        ("Authorization: Bearer daytona_b\r\n", 401),
        ("X-Daytona-Preview-Token: wrong\r\n", 401),
        (&both, 200),
    ] {
        let (status, body) = request(&mut conn, &host, headers).await;
        assert_eq!(status, want, "{headers:?}: {body}");
        assert!(!body.contains("daytona_a"), "{headers:?}: {body}");
        assert!(!body.contains(token), "{headers:?}: {body}");
        if want == 200 {
            // What is the application's own passes, as it was written.
            assert!(body.starts_with("GET /p HTTP/1.1\r\n"), "{body}");
            assert!(body.contains(&format!("Host: {host}\r\n")), "{body}");
            assert_eq!(body.contains("X-App: 1"), headers.contains("X-App"));
            assert_eq!(body.contains("Basic YXBw"), headers.contains("Basic"));
        }
    }
    // A request sent before the answer to the one ahead of it.
    let two = format!(
        "GET /1 HTTP/1.1\r\nHost: {host}\r\n{by_key}\r\nGET /2 HTTP/1.1\r\nHost: {host}\r\n\r\n"
    );
    conn.write_all(two.as_bytes()).await.unwrap();
    let first = read_head(&mut conn).await.unwrap();
    assert!(first.starts_with("HTTP/1.1 200"), "{first}");
    assert!(read_head(&mut conn).await.unwrap().starts_with("GET /1"));
    let second = read_head(&mut conn).await.unwrap();
    assert!(second.starts_with("HTTP/1.1 401"), "{second}");
}

/// A WebSocket on a preview: the upgrade is authorized and stripped, then
/// bytes flow both ways.
#[tokio::test]
async fn previews_carry_upgraded_connections() {
    let guest = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = guest.local_addr().unwrap().to_string();
    let served = tokio::spawn(async move {
        let (mut s, _) = guest.accept().await.unwrap();
        let head = read_head(&mut s).await.unwrap();
        s.write_all(
            b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n",
        )
        .await
        .unwrap();
        let mut b = [0u8; 4];
        s.read_exact(&mut b).await.unwrap();
        s.write_all(&b).await.unwrap();
        head
    });
    let g = start().await;
    g.mock.ports.lock().await.insert(8080, addr);
    let sb = g.create(json!({})).await;
    let host = format!("8080-{}.daytona.localhost", sb["id"].as_str().unwrap());
    let mut conn = tokio::net::TcpStream::connect(g.gw.host_addrs[0])
        .await
        .unwrap();
    let r = format!(
        "GET /ws HTTP/1.1\r\nHost: {host}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nAuthorization: Bearer {}\r\n\r\n",
        g.gw.api_key
    );
    conn.write_all(r.as_bytes()).await.unwrap();
    let head = read_head(&mut conn).await.unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    conn.write_all(b"ping").await.unwrap();
    let mut b = [0u8; 4];
    conn.read_exact(&mut b).await.unwrap();
    assert_eq!(&b, b"ping");
    let seen = served.await.unwrap();
    assert!(seen.contains("Upgrade: websocket"), "{seen}");
    assert!(!seen.contains(&g.gw.api_key), "{seen}");
}

#[tokio::test]
async fn unbuildable_requests_are_refused_with_their_reason_not_accepted() {
    let g = start().await;
    let (s, b) = g.post("/sandbox", json!({"linkedSandbox": "x"})).await;
    assert_eq!(s, 400);
    assert!(
        b["message"]
            .as_str()
            .unwrap()
            .contains("separate guest networks"),
        "{b}"
    );
    let id = g.create(json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    // resize goes to the core: the mock accepts it and the DTO shows the new shape
    let path = format!("/sandbox/{id}/resize");
    let (s, b) = g.post(&path, json!({"cpu": 4, "memory": 8})).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        (b["cpu"].as_u64(), b["memory"].as_u64(), b["state"].as_str()),
        (Some(4), Some(8), Some("started"))
    );
    assert_eq!(
        g.mock.resized.lock().await.last().unwrap().1.memory_mb,
        Some(8192)
    );
    assert_eq!(
        g.post(&path, json!({"cpu": 1})).await.0,
        400,
        "no hot shrink"
    );
    assert_eq!(
        g.post(&path, json!({"disk": 50})).await.0,
        400,
        "disk only when stopped"
    );
    assert_eq!(g.post(&path, json!({})).await.0, 400);
    g.post(&format!("/sandbox/{id}/stop"), json!({})).await;
    assert_eq!(g.post(&path, json!({"disk": 50})).await.0, 200);
    g.post(&format!("/sandbox/{id}/start"), json!({})).await;
    // SSH needs a running sshd; the mock guest has none.
    let (s, b) = g
        .post(
            &format!("/sandbox/{id}/ssh-access?expiresInMinutes=5"),
            json!({}),
        )
        .await;
    assert_eq!(s, 400, "{b}");
    assert!(b["message"].as_str().unwrap().contains("sshd"), "{b}");
    assert_eq!(
        g.get("/sandbox/ssh-access/validate?token=nope").await.1["valid"],
        false
    );
    assert_eq!(
        g.post(
            &format!("/sandbox/{id}/ssh-access?expiresInMinutes=0"),
            json!({})
        )
        .await
        .0,
        400
    );
    // a registry image string is a bare FROM, not a Dockerfile build
    let sb = g.create(json!({"buildInfo": {"dockerfileContent": "FROM python:3.9.23-slim\n"}, "cpu": 1, "memory": 1, "disk": 3})).await;
    assert_eq!(sb["state"], "started");
    assert_eq!(sb["disk"], 3);
}

/// An account at its computers-in-use limit gets Daytona's rate-limit error
/// (HTTP 429), with the plan-limit sentence and its upgrade path verbatim.
#[tokio::test]
async fn the_live_session_limit_is_a_429_with_its_sentence() {
    let g = start().await;
    *g.mock.create_fails.lock().await = Some(cua_compat::backend::BackendError::RateLimited(
        "You have 2 of 2 computers in use at once on the free plan. Close one or upgrade to Pro."
            .into(),
    ));
    let (s, b) = g.post("/sandbox", json!({"name": "over"})).await;
    assert_eq!(s, 429, "{b}");
    assert!(
        b.to_string().contains(
            "You have 2 of 2 computers in use at once on the free plan. Close one or upgrade to Pro."
        ),
        "{b}"
    );
}

/// Multi-node gang membership routes added in Daytona SDK 0.233.0 answer with
/// Daytona's native 400 error explaining that each sandbox is a single Cua Space.
#[tokio::test]
async fn multi_node_sandbox_routes_return_native_error() {
    let g = start().await;
    let sb = g.create(json!({})).await;
    let id = sb["id"].as_str().unwrap();

    // Unauthenticated requests still get 401.
    let unauth = g
        .http
        .post(format!("{}/sandbox/{id}/nodes", g.api))
        .json(&json!({"nodes": [{"cpu": 1, "memory": 1, "disk": 1}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    // Unknown sandboxes still get 404.
    let (s, b) = g
        .post(
            "/sandbox/no-such-sandbox/nodes",
            json!({"nodes": [{"cpu": 1, "memory": 1, "disk": 1}]}),
        )
        .await;
    assert_eq!(s, 404, "{b}");

    for (s, b, label) in [
        (
            g.post(
                &format!("/sandbox/{id}/nodes"),
                json!({"nodes": [{"cpu": 1, "memory": 1, "disk": 1}]}),
            )
            .await,
            "add",
        ),
        (
            g.post(&format!("/sandbox/{id}/nodes/remove"), json!({"count": 1}))
                .await,
            "remove",
        ),
        (
            g.post(&format!("/sandbox/{id}/nodes/0/replace"), json!({}))
                .await,
            "replace",
        ),
        (
            g.get(&format!("/sandbox/{id}/membership-operations/op-1"))
                .await,
            "operation",
        ),
    ]
    .into_iter()
    .map(|((s, b), label)| (s, b, label))
    {
        assert_eq!(s, 400, "{label}: {b}");
        assert_eq!(b["statusCode"], 400, "{label}: {b}");
        assert_eq!(b["source"], "DAYTONA_API", "{label}: {b}");
        let msg = b["message"].as_str().unwrap_or("");
        assert!(msg.contains("Multi-node"), "{label}: {b}");
    }
}
