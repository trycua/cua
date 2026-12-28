//! The daemon's service passthrough hands out a token per service, never its
//! own bearer: that token opens its one route, ends when the Space stops, is
//! suspended or is deleted, and is never shown to the service. A service
//! cannot redirect a client out of its route, and `/mcp` answers nothing but
//! `initialize` without a session. Fakes, temp dirs and loopback only.

use async_trait::async_trait;
use axum::body::Body;
use cua_daemon::{
    CreateRequest, Runtime as DaemonRuntime, RuntimeConfig,
    client::{DaemonAddress, DaemonClient},
    server::{self, DaemonHandle, ServerConfig},
};
use cua_proto::daemon::v1 as pb;
use cua_sandbox_core::{
    InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
    McpConfig, PowerControl, ProviderKind, RuntimeError,
};
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::BodyExt;
use hyper_util::{client::legacy::Client, rt::TokioExecutor};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

const DAEMON_TOKEN: &str = "daemon-token";

/// Local sandboxes whose guest ports 8080 and 8081 are one loopback server.
struct FakeRuntime {
    port: u16,
    running: Mutex<BTreeMap<String, bool>>,
}

impl FakeRuntime {
    fn endpoints(&self) -> LocalEndpoints {
        LocalEndpoints {
            host: "127.0.0.1".into(),
            ports: [(8080, self.port), (8081, self.port)].into(),
            ..Default::default()
        }
    }

    fn on(&self, name: &str) -> LocalInstance {
        self.running.lock().unwrap().insert(name.into(), true);
        LocalInstance {
            name: name.into(),
            backend: "gvisor".into(),
            status: InstanceStatus::Running,
            endpoints: self.endpoints(),
        }
    }
}

#[async_trait]
impl LocalRuntime for FakeRuntime {
    fn backend(&self) -> String {
        "gvisor".into()
    }
    fn power_control(&self, _: &str) -> Option<PowerControl> {
        Some(PowerControl::Stop)
    }
    async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
        Ok(self.on(&spec.name))
    }
    async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().insert(name.into(), false);
        Ok(())
    }
    async fn suspend(&self, name: &str) -> Result<(), RuntimeError> {
        self.stop(name).await
    }
    async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
        Ok(self.on(name))
    }
    async fn list(&self) -> Result<Vec<LocalSummary>, RuntimeError> {
        Ok(vec![])
    }
    async fn status(&self, name: &str) -> Result<InstanceStatus, RuntimeError> {
        match self.running.lock().unwrap().get(name) {
            Some(true) => Ok(InstanceStatus::Running),
            Some(false) => Ok(InstanceStatus::Stopped),
            None => Err(RuntimeError::NotFound(name.into())),
        }
    }
    async fn delete(&self, name: &str) -> Result<(), RuntimeError> {
        self.running.lock().unwrap().remove(name);
        Ok(())
    }
    async fn endpoints(&self, _: &str) -> Result<LocalEndpoints, RuntimeError> {
        Ok(self.endpoints())
    }
}

/// The service in the Space: `/to/<status>` redirects to the `x-to` header;
/// anything else answers the path and the `authorization` it was sent.
async fn service(req: Request<Body>) -> Response<Body> {
    let header = |k: &str| {
        let v = req.headers().get(k);
        v.map_or("none", |v| v.to_str().unwrap()).to_string()
    };
    if let Some(status) = req.uri().path().strip_prefix("/to/") {
        return Response::builder()
            .status(status.parse::<u16>().unwrap())
            .header("location", header("x-to"))
            .body(Body::empty())
            .unwrap();
    }
    Response::new(Body::from(format!(
        "{} {}",
        req.uri().path(),
        header("authorization")
    )))
}

struct Fixture {
    runtime: DaemonRuntime,
    client: DaemonClient,
    base: String,
    dir: tempfile::TempDir,
    fake: Arc<FakeRuntime>,
    _daemon: DaemonHandle,
}

async fn fixture() -> Fixture {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let app = axum::Router::new().fallback(service);
        axum::serve(listener, app).await.unwrap();
    });
    let fake = Arc::new(FakeRuntime {
        port,
        running: Default::default(),
    });
    let dir = tempfile::tempdir().unwrap();
    let runtime = DaemonRuntime::new(RuntimeConfig {
        state_dir: Some(dir.path().join("sandboxes")),
        spaces_home: Some(dir.path().join("cua")),
        local: Some(fake.clone()),
        env_probe_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    })
    .unwrap();
    let daemon = server::start(
        runtime.clone(),
        ServerConfig {
            socket_path: None,
            loopback: Some(([127, 0, 0, 1], 0).into()),
            token: DAEMON_TOKEN.into(),
            discovery_path: None,
            bridge_ticket_ttl: Duration::from_secs(60),
        },
    )
    .await
    .unwrap();
    let base = daemon.loopback_url.clone().unwrap();
    let client = DaemonClient::new(DaemonAddress::Url {
        url: base.clone(),
        token: DAEMON_TOKEN.into(),
    })
    .unwrap();
    Fixture {
        runtime,
        client,
        base,
        dir,
        fake,
        _daemon: daemon,
    }
}

impl Fixture {
    async fn create(&self, name: &str) {
        self.runtime
            .create(CreateRequest {
                provider: Some(ProviderKind::Local),
                image: "cua-test/linux:latest".into(),
                name: Some(name.into()),
                spacesd: Some(false),
                services: [("web".to_string(), 8080), ("api".to_string(), 8081)].into(),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    /// `GetServiceEndpoint`: the URL and the token.
    async fn endpoint(&self, name: &str, service: &str) -> (String, String) {
        let e = self.client.service_endpoint(name, service).await.unwrap();
        let [(header, value)] = &e.headers[..] else {
            panic!("one header");
        };
        assert_eq!(header, "authorization");
        (e.url, value.strip_prefix("Bearer ").unwrap().to_string())
    }
}

async fn send(
    method: &str,
    url: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: impl Into<Body>,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(url)
        .header("authorization", format!("Bearer {token}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let client = Client::builder(TokioExecutor::new()).build_http();
    let r = client
        .request(req.body(body.into()).unwrap())
        .await
        .unwrap();
    let (head, body) = r.into_parts();
    let body = body.collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&body).into_owned();
    (head.status, head.headers, text)
}

async fn status(url: &str, token: &str) -> StatusCode {
    send("GET", url, token, &[], Body::empty()).await.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_token_opens_only_its_own_service() {
    let f = fixture().await;
    f.create("one").await;
    f.create("two").await;
    let (web, token) = f.endpoint("one", "web").await;
    assert_eq!(web, format!("{}/v1/sandboxes/local:one/svc/web", f.base));
    assert_ne!(token, DAEMON_TOKEN);
    let (api, api_token) = f.endpoint("one", "api").await;
    let (other, other_token) = f.endpoint("two", "web").await;
    assert!(token != api_token && token != other_token);

    // It works, and the service sees neither it nor the daemon's bearer.
    for t in [token.as_str(), DAEMON_TOKEN] {
        let (code, _, body) = send("GET", &format!("{web}/a/b"), t, &[], Body::empty()).await;
        assert_eq!((code, body.as_str()), (StatusCode::OK, "/a/b none"));
    }

    // Nothing else opens with it.
    let base = &f.base;
    for url in [
        format!("{base}/mcp"),
        format!("{api}/x"),
        format!("{other}/x"),
        format!("{base}/v1/sandboxes/local:one/env/cua.env.v1.SystemService/Health"),
        format!("{base}/v1/sandboxes/one/svc/web/x"),
        format!("{base}/v1/spaces/bG9jYWw6b25l/svc/web/x"),
        format!("{base}/v1/sandboxes/local:one/svc/webx/x"),
        format!("{base}/v1/sandboxes/local:one/svc/web"),
        format!("{base}/cua.daemon.v1.DaemonService/GetInfo"),
        format!("{base}/"),
    ] {
        assert_eq!(
            status(&url, &token).await,
            StatusCode::UNAUTHORIZED,
            "{url}"
        );
    }
    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let (code, headers, _) = send(
        "POST",
        &format!("{base}/mcp"),
        &token,
        &[],
        init.to_string(),
    )
    .await;
    assert_eq!(code, StatusCode::UNAUTHORIZED);
    assert!(!headers.contains_key("mcp-session-id"));
    let scoped = DaemonClient::new(DaemonAddress::Url {
        url: base.clone(),
        token: token.clone(),
    })
    .unwrap();
    assert!(scoped.info().await.is_err());

    // A path that climbs reaches neither the daemon nor the service.
    for rest in ["../../../../mcp", "%2e%2e/%2e%2e/mcp", "a/%2E%2E%2Fb"] {
        let code = status(&format!("{web}/{rest}"), &token).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{rest}");
    }
    assert_eq!(
        status(&format!("{web}/x"), "").await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_service_has_its_own_token_too() {
    let f = fixture().await;
    f.create("one").await;
    let r = f
        .client
        .spaces()
        .connect_space(pb::ConnectSpaceRequest {
            space: "local:one".into(),
        })
        .await
        .unwrap()
        .into_inner();
    let web = r.services.iter().find(|s| s.name == "web").unwrap();
    assert!(!web.token.is_empty() && web.token != DAEMON_TOKEN);
    let url = format!("{}/x", web.url);
    assert_eq!(status(&url, &web.token).await, StatusCode::OK);
    let mcp = format!("{}/mcp", f.base);
    assert_eq!(status(&mcp, &web.token).await, StatusCode::UNAUTHORIZED);
    f.runtime.spaces().delete("local:one").await.unwrap();
    assert_eq!(status(&url, &web.token).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_token_ends_with_the_run_of_its_space() {
    let f = fixture().await;
    f.create("box").await;
    // Another process working on the same state files.
    let other = cua_sandbox_core::Sandboxes::builder()
        .local(f.fake.clone())
        .state_dir(f.dir.path().join("sandboxes"))
        .build();
    for how in ["space stop", "sandbox suspend", "another process", "delete"] {
        let (url, token) = f.endpoint("local:box", "web").await;
        let url = format!("{url}/x");
        assert_eq!(status(&url, &token).await, StatusCode::OK, "{how}");
        match how {
            "space stop" => {
                f.runtime.spaces().stop("local:box").await.unwrap();
                f.runtime.spaces().start("local:box").await.unwrap();
            }
            "sandbox suspend" => {
                f.runtime.suspend("local:box").await.unwrap();
                f.runtime.resume("local:box").await.unwrap();
            }
            "another process" => {
                other.suspend("box").await.unwrap();
                other.resume("box").await.unwrap();
            }
            _ => {
                f.runtime.delete("local:box").await.unwrap();
                f.create("box").await;
            }
        }
        // The Space runs again: only the credential has ended.
        assert_eq!(
            status(&url, &token).await,
            StatusCode::UNAUTHORIZED,
            "{how}"
        );
        assert_eq!(status(&url, DAEMON_TOKEN).await, StatusCode::OK, "{how}");
        let (_, fresh) = f.endpoint("local:box", "web").await;
        assert_ne!(fresh, token, "{how}");
        assert_eq!(status(&url, &fresh).await, StatusCode::OK, "{how}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_cannot_redirect_out_of_its_route() {
    let f = fixture().await;
    f.create("box").await;
    let (web, token) = f.endpoint("local:box", "web").await;
    let absolute = format!("{}/mcp", f.base);
    for code in [301, 302, 303, 307, 308] {
        for to in [
            "/mcp",
            "../../../../../mcp",
            "//host/mcp",
            absolute.as_str(),
        ] {
            let url = format!("{web}/to/{code}");
            let (got, headers, body) = send("POST", &url, &token, &[("x-to", to)], "{}").await;
            assert_eq!(got, StatusCode::BAD_GATEWAY, "{code} {to}");
            assert!(!headers.contains_key("location"), "{code} {to}");
            assert!(!body.contains(to), "{body}");
        }
        let url = format!("{web}/to/{code}");
        let (got, headers, _) = send("POST", &url, &token, &[("x-to", "../ok?a=1")], "{}").await;
        assert_eq!(got.as_u16(), code);
        assert_eq!(
            headers["location"],
            "/v1/sandboxes/local:box/svc/web/ok?a=1"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemons_mcp_needs_a_session_after_initialize() {
    let f = fixture().await;
    let url = format!("{}/mcp", f.base);
    let post = |body: Value, headers: Vec<(&'static str, String)>| {
        let url = url.clone();
        async move {
            let headers: Vec<_> = headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
            send("POST", &url, DAEMON_TOKEN, &headers, body.to_string()).await
        }
    };
    let list = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"});
    for body in [
        list.clone(),
        json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "list_spaces"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!([{"jsonrpc": "2.0", "id": 1, "method": "initialize"}, list]),
    ] {
        let (code, _, text) = post(body.clone(), vec![]).await;
        assert_eq!(code, StatusCode::BAD_REQUEST, "{body}");
        let answer: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(answer["error"]["code"], -32600);
        assert_eq!(answer["id"], body.get("id").cloned().unwrap_or_default());
    }
    let session = |id: &str| vec![("mcp-session-id", id.to_string())];
    let (code, ..) = post(list.clone(), session("nope")).await;
    assert_eq!(code, StatusCode::NOT_FOUND);

    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}});
    let (code, headers, _) = post(init, vec![]).await;
    assert_eq!(code, StatusCode::OK);
    let id = headers["mcp-session-id"].to_str().unwrap().to_string();
    let (code, _, text) = post(list.clone(), session(&id)).await;
    assert_eq!(code, StatusCode::OK);
    let answer: Value = serde_json::from_str(&text).unwrap();
    assert!(!answer["result"]["tools"].as_array().unwrap().is_empty());

    // The official Rust client probes with `server/discover` before it has a
    // session, then initializes.
    let client = McpConfig {
        url: url.clone(),
        headers: vec![("authorization".into(), format!("Bearer {DAEMON_TOKEN}"))],
    }
    .connect()
    .await
    .unwrap();
    assert!(!client.peer().list_all_tools().await.unwrap().is_empty());
    client.cancel().await.unwrap();
}
