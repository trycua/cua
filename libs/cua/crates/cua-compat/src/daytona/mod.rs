//! The Daytona provider: Daytona's REST API (`/api/...`), its in-sandbox
//! toolbox (`/api/toolbox/<id>/...`), preview URLs and the Socket.IO event
//! stream, served from Cua Spaces. Unmodified `daytona` SDK code runs with
//! `DAYTONA_API_URL` and `DAYTONA_API_KEY` (see `cua compat env`).
//!
//! The wire shapes follow the Apache-2.0 Daytona SDK and its generated
//! clients; the implementation is ours (no server code was read).

#![allow(clippy::result_large_err)] // handlers return a ready `Response` as their error

mod api;
mod build;
mod charts;
mod computer;
mod create;
mod dockerfile;
mod git;
mod guestctx;
mod interpreter;
mod lsp;
mod objectstore;
pub mod prewarm;
mod secrets;
mod sigv4;
mod snapshots;
mod socketio;
mod ssh;
mod stdio;
mod stores;
mod toolbox;
mod volumes;
mod warm;

use crate::auth::{KeyEntry, Keys};
use crate::backend::{Backend, BackendError, Identity, Liveness};
use crate::e2b::TemplateTarget;
use crate::state::{Record, Store};
use crate::statefile::StateFile;
use axum::Router;
use axum::body::Body;
use http::{HeaderMap, Response, StatusCode, header};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, broadcast};

/// Daytona provider settings.
#[derive(Debug, Clone)]
pub struct DaytonaConfig {
    /// `toolboxProxyUrl` returned in every sandbox (`http://<api>/api/toolbox`).
    pub toolbox_url: String,
    /// Preview host domain (`daytona.localhost:<host port>`).
    pub preview_domain: String,
    /// The guest user for Daytona's default user.
    pub default_user: String,
    pub create_default_user: bool,
    /// Snapshot names registered with `POST /snapshots` or `templates.json`.
    pub snapshots_file: Option<PathBuf>,
    /// Where volumes and secrets are kept (next to `snapshots_file`).
    pub dir: Option<PathBuf>,
}

impl DaytonaConfig {
    /// The gateway's base URL (`http://<api>`), from the toolbox URL.
    pub fn api_base(&self) -> String {
        self.toolbox_url
            .strip_suffix("/api/toolbox")
            .unwrap_or(&self.toolbox_url)
            .to_string()
    }

    /// The object storage endpoint clients upload build contexts to: HTTPS
    /// on the host router (`s3.<domain>`), because the Python SDK's S3
    /// client refuses plain HTTP.
    pub fn object_url(&self) -> String {
        format!("https://s3.{}", self.preview_domain)
    }
}

/// A snapshot name Daytona clients use, and what it is in Cua.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SnapshotEntry {
    pub id: String,
    pub name: String,
    pub target: TemplateTarget,
    #[serde(default = "active")]
    pub state: String,
    pub created_at_ms: u64,
    #[serde(default)]
    pub source_sandbox_id: Option<String>,
    /// A snapshot made from a Dockerfile: built into image layers each time
    /// a sandbox starts from it (the core caches the build by content).
    #[serde(default)]
    pub build: Option<SnapshotBuild>,
    /// The key that made it (`None`: registered by the operator, every key
    /// sees it).
    #[serde(default)]
    pub key_id: Option<String>,
    /// Resources sandboxes started from it get (cores, GiB; 0: default).
    #[serde(default)]
    pub cpu: u32,
    #[serde(default)]
    pub memory: u32,
    #[serde(default)]
    pub disk: u32,
    #[serde(default)]
    pub gpu: u32,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    /// The image shown as `imageName` (the Dockerfile's base for a build).
    #[serde(default)]
    pub image_name: Option<String>,
    #[serde(default)]
    pub error_reason: Option<String>,
    #[serde(default)]
    pub updated_ms: Option<u64>,
    #[serde(default)]
    pub last_used_ms: Option<u64>,
}

impl SnapshotEntry {
    pub fn visible_to(&self, key_id: &str) -> bool {
        self.key_id.as_deref().is_none_or(|k| k == key_id)
    }
}

/// What a Dockerfile snapshot is built from.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SnapshotBuild {
    pub dockerfile: String,
    #[serde(default)]
    pub context_hashes: Vec<String>,
}

fn active() -> String {
    "active".into()
}

/// Why something the gateway was making when it stopped failed.
pub const GATEWAY_STOPPED: &str = "the gateway stopped before this finished";

pub struct Daytona {
    pub cfg: DaytonaConfig,
    pub backend: Arc<dyn Backend>,
    pub store: Arc<Store>,
    pub keys: Arc<RwLock<Keys>>,
    clients: Mutex<HashMap<String, cua_spacesd_client::SpacesdClient>>,
    homes: Mutex<HashMap<(String, String), String>>,
    /// `(key id, event name, payload)` for the Socket.IO stream.
    pub events: broadcast::Sender<(String, String, Value)>,
    pub sessions: toolbox::Sessions,
    pub ptys: toolbox::Ptys,
    /// Signed preview tokens: token -> (sandbox id, port, expiry unix ms).
    pub signed: Mutex<HashMap<String, (String, u16, u64)>>,
    pub snapshots: Mutex<Vec<SnapshotEntry>>,
    snapshots_file: Option<StateFile>,
    /// Held from reading the snapshots to having written them, so an older
    /// list is never written over a newer one.
    saving_snapshots: Mutex<()>,
    pub volumes: stores::Persist<stores::VolumeEntry>,
    pub secrets: stores::Persist<stores::SecretEntry>,
    pub warm_pools: stores::Persist<stores::WarmPoolEntry>,
    pub objects: objectstore::ObjectStore,
    pub build_logs: Mutex<HashMap<String, Arc<build::LogBuf>>>,
    pub interp: interpreter::Registry,
    pub lsp: lsp::Registry,
    pub computer: computer::Registry,
    pub ssh: ssh::Registry,
    /// The guest shell per sandbox (zsh, bash or sh).
    pub shells: Mutex<HashMap<String, String>>,
    /// The user each sandbox's cua-spacesd runs as.
    pub drivers: crate::guest::Drivers,
}

impl Daytona {
    pub fn new(
        cfg: DaytonaConfig,
        backend: Arc<dyn Backend>,
        store: Arc<Store>,
        keys: Arc<RwLock<Keys>>,
        seed: HashMap<String, TemplateTarget>,
    ) -> std::io::Result<Arc<Self>> {
        let (snapshots_file, mut snapshots) = match &cfg.snapshots_file {
            Some(p) => {
                let (f, snapshots) = StateFile::open::<Vec<SnapshotEntry>>(p)?;
                (Some(f), snapshots)
            }
            None => (None, Vec::new()),
        };
        // What a gateway that stopped was still making will not finish.
        for s in &mut snapshots {
            let failed = match s.state.as_str() {
                "building" => "build_failed",
                "pending" | "pulling" => "error",
                _ => continue,
            };
            s.state = failed.into();
            s.error_reason = Some(GATEWAY_STOPPED.into());
        }
        for (name, target) in seed {
            if !snapshots.iter().any(|s| s.name == name) {
                snapshots.push(SnapshotEntry {
                    id: name.clone(),
                    name,
                    target,
                    state: active(),
                    created_at_ms: crate::state::now_ms(),
                    source_sandbox_id: None,
                    build: None,
                    key_id: None,
                    cpu: 0,
                    memory: 0,
                    disk: 0,
                    gpu: 0,
                    entrypoint: None,
                    image_name: None,
                    error_reason: None,
                    updated_ms: None,
                    last_used_ms: None,
                });
            }
        }
        let cfg_dir = cfg.dir.clone();
        Ok(Arc::new(Self {
            cfg,
            backend,
            store,
            keys,
            clients: Mutex::default(),
            homes: Mutex::default(),
            events: broadcast::channel(256).0,
            sessions: toolbox::Sessions::default(),
            ptys: toolbox::Ptys::default(),
            signed: Mutex::default(),
            snapshots: Mutex::new(snapshots),
            snapshots_file,
            saving_snapshots: Mutex::new(()),
            volumes: stores::Persist::open(cfg_dir.as_ref().map(|d| d.join("volumes.json")))?,
            secrets: stores::Persist::open(cfg_dir.as_ref().map(|d| d.join("secrets.json")))?,
            warm_pools: stores::Persist::open(cfg_dir.as_ref().map(|d| d.join("warm-pools.json")))?,
            objects: objectstore::ObjectStore::new(
                cfg_dir
                    .clone()
                    .unwrap_or_else(|| {
                        std::env::temp_dir().join(format!("cua-daytona-{}", std::process::id()))
                    })
                    .join("objects-root"),
            ),
            build_logs: Mutex::default(),
            interp: Default::default(),
            lsp: Default::default(),
            computer: Default::default(),
            ssh: Default::default(),
            shells: Mutex::default(),
            drivers: Default::default(),
        }))
    }

    /// Ends the state changes the gateway was stopped in the middle of: their
    /// tasks are gone, and a sandbox left `resizing` or `pending_build` could
    /// never be used or changed again. Run once at start.
    pub async fn settle_interrupted(&self) {
        for r in self.store.all().await {
            let failed = match r.extra.get("dtState").and_then(Value::as_str) {
                Some("snapshotting") => None,
                Some("pending_build") => Some(("build_failed", GATEWAY_STOPPED.to_string())),
                // The guest may have been restarted without its rules.
                Some("resizing") if !r.paused => match api::restore_egress(self, &r).await {
                    Ok(()) => None,
                    Err(e) => {
                        let _ = self.backend.suspend(&r.identity(), &r.cua_name).await;
                        Some(("error", format!("{GATEWAY_STOPPED}: {e}")))
                    }
                },
                Some("resizing") => None,
                _ => continue,
            };
            self.store
                .update(&r.id, |r| match failed {
                    Some((state, reason)) => {
                        r.extra.insert("dtState".into(), json!(state));
                        r.extra.insert("errorReason".into(), json!(reason));
                    }
                    None => {
                        r.extra.remove("dtState");
                    }
                })
                .await;
        }
    }

    pub async fn save_snapshots(&self) {
        let Some(f) = &self.snapshots_file else {
            return;
        };
        let _saving = self.saving_snapshots.lock().await;
        let list = self.snapshots.lock().await.clone();
        if let Err(e) = f.write(&serde_json::to_vec_pretty(&list).expect("snapshots")) {
            tracing::warn!("compat: saving {}: {e}", f.path().display());
        }
    }

    /// The caller's key (`Authorization: Bearer <key>`).
    pub async fn caller(&self, headers: &HeaderMap) -> Option<KeyEntry> {
        let presented = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))?
            .trim();
        self.keys.read().await.find(presented).cloned()
    }

    pub fn identity(key: &KeyEntry) -> Identity {
        Identity {
            daemon: key.daemon.clone(),
            token: key.token.clone(),
        }
    }

    /// A record of the caller by id (exact match first) or name.
    pub async fn find(&self, key: &KeyEntry, id_or_name: &str) -> Option<Record> {
        let kid = key.id();
        if let Some(r) = self.store.get(id_or_name).await
            && r.key_id == kid
        {
            return Some(r);
        }
        self.store
            .find(|r| {
                r.key_id == kid && r.extra.get("name").and_then(Value::as_str) == Some(id_or_name)
            })
            .await
    }

    pub async fn spacesd(
        &self,
        r: &Record,
    ) -> Result<cua_spacesd_client::SpacesdClient, BackendError> {
        if let Some(c) = self.clients.lock().await.get(&r.id) {
            return Ok(c.clone());
        }
        let c = self.backend.spacesd(&r.identity(), &r.cua_name).await?;
        self.clients.lock().await.insert(r.id.clone(), c.clone());
        Ok(c)
    }

    pub async fn forget(&self, id: &str) {
        self.clients.lock().await.remove(id);
        self.homes.lock().await.retain(|(sid, _), _| sid != id);
        self.shells.lock().await.remove(id);
        self.drivers.forget(id).await;
    }

    pub async fn home(&self, r: &Record, user: &str) -> String {
        let key = (r.id.clone(), user.to_string());
        if let Some(h) = self.homes.lock().await.get(&key) {
            return h.clone();
        }
        let fallback = if user == "root" {
            "/root".to_string()
        } else {
            format!("/home/{user}")
        };
        let home = match self.spacesd(r).await {
            Ok(c) => {
                let cmd = cua_spacesd_client::Command::new("getent").args(["passwd", user]);
                match tokio::time::timeout(std::time::Duration::from_secs(10), c.run(cmd)).await {
                    Ok(Ok(out)) if out.success() => String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .next()
                        .and_then(|l| l.split(':').nth(5))
                        .filter(|h| h.starts_with('/'))
                        .map(str::to_string)
                        .unwrap_or(fallback),
                    _ => fallback,
                }
            }
            Err(_) => fallback,
        };
        self.homes.lock().await.insert(key, home.clone());
        home
    }

    /// The sandbox's user (`user` at create, default the configured one).
    pub fn user_of(&self, r: &Record) -> String {
        r.extra
            .get("user")
            .and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.cfg.default_user.clone())
    }

    pub async fn kill(&self, id: &str) -> bool {
        self.forget(id).await;
        self.sessions.drop_sandbox(id).await;
        self.interp.drop_sandbox(id).await;
        self.lsp.drop_sandbox(id).await;
        self.computer.drop_sandbox(id).await;
        self.ssh.drop_sandbox(id).await;
        crate::state::kill(&self.store, self.backend.as_ref(), id).await
    }

    /// Publishes a state change on the event stream.
    pub async fn announce(&self, r: &Record, old: &str) {
        let dto = api::sandbox_dto(self, r);
        let new = dto["state"].clone();
        let _ = self.events.send((
            r.key_id.clone(),
            "sandbox.state.updated".into(),
            json!({"sandbox": dto, "oldState": old, "newState": new}),
        ));
    }

    pub async fn check_gone(&self, r: &Record) -> bool {
        // A sandbox whose image is still building has no Cua sandbox yet.
        if matches!(
            r.extra.get("dtState").and_then(Value::as_str),
            Some("pending_build" | "building_snapshot" | "resizing")
        ) {
            return false;
        }
        if let Ok(Liveness::Gone) = self.backend.liveness(&r.identity(), &r.cua_name).await {
            self.kill(&r.id).await;
            return true;
        }
        false
    }
}

/// A new Daytona-style id (a v4 UUID).
pub fn api_uuid() -> String {
    api::uuid()
}

/// The `source` of an error from Daytona's API (the control plane).
pub const SOURCE_API: &str = "DAYTONA_API";
/// The `source` of an error from the sandbox daemon (the toolbox).
pub const SOURCE_DAEMON: &str = "DAYTONA_DAEMON";

/// Daytona's error body: `{statusCode, message, error}` from the API
/// (no machine code: the SDK maps the status).
pub fn error(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    coded(status, SOURCE_API, None, message)
}

/// An error from the sandbox daemon, with its machine-readable `code`
/// (`FILE_NOT_FOUND`, `GIT_AUTH_FAILED`, ...). The SDKs map
/// `(source, code)` to the precise exception class before the status
/// (`daytona/common/errors.py` `CODE_TO_ERROR`, SDK 0.225.0).
pub fn daemon_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response<Body> {
    coded(status, SOURCE_DAEMON, Some(code), message)
}

/// A daemon error with no machine code (the SDK maps its status).
pub fn daemon_plain(status: StatusCode, message: impl Into<String>) -> Response<Body> {
    coded(status, SOURCE_DAEMON, None, message)
}

fn coded(
    status: StatusCode,
    source: &str,
    code: Option<&str>,
    message: impl Into<String>,
) -> Response<Body> {
    let mut body = json!({
        "statusCode": status.as_u16(),
        "message": message.into(),
        "error": status.canonical_reason().unwrap_or(""),
        // The toolbox's ErrorResponse also requires these.
        "path": "",
        "timestamp": time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        "source": source,
    });
    if let Some(c) = code {
        body["code"] = json!(c);
    }
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("response")
}

pub fn ok_json(v: Value) -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(v.to_string()))
        .expect("response")
}

pub fn backend_error(e: BackendError) -> Response<Body> {
    let status = match e {
        BackendError::NotFound(_) => StatusCode::NOT_FOUND,
        BackendError::Invalid(_) | BackendError::Unsupported(_) => StatusCode::BAD_REQUEST,
        BackendError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        BackendError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
        BackendError::Other(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error(status, e.to_string())
}

/// The Daytona routes: `/api/...`, `/api/toolbox/<id>/...` and
/// `/api/socket.io/`.
pub fn router(d: Arc<Daytona>) -> Router {
    Router::new()
        .nest("/api/toolbox", toolbox::routes(d.clone()))
        .merge(socketio::routes(d.clone()))
        .merge(snapshots::routes(d.clone()))
        .merge(ssh::routes(d.clone()))
        .merge(volumes::routes(d.clone()))
        .merge(warm::routes(d.clone()))
        .merge(secrets::routes(d.clone()))
        .merge(objectstore::routes(d.clone()))
        .merge(api::routes(d))
}

/// Preview traffic: `<port>-<id>.<domain>` or `<port>-<signed token>.<domain>`.
pub struct Ports(pub Arc<Daytona>);

#[async_trait::async_trait]
impl crate::host::PortResolver for Ports {
    async fn traffic_token(&self, id: &str, _port: u16) -> Option<(String, String)> {
        if self.0.signed.lock().await.contains_key(id) {
            return None;
        }
        let r = self.0.store.get(id).await?;
        if r.extra.get("public").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        r.traffic_token
            .map(|t| ("x-daytona-preview-token".to_string(), t))
    }

    fn unauthorized_status(&self) -> StatusCode {
        StatusCode::UNAUTHORIZED
    }

    async fn alternative_credential(&self, id: &str, _port: u16, headers: &HeaderMap) -> bool {
        let Some(entry) = self.0.caller(headers).await else {
            return false;
        };
        self.0
            .store
            .get(id)
            .await
            .is_some_and(|r| r.key_id == entry.id())
    }

    async fn guest_headers(&self, _id: &str, _port: u16, headers: &mut HeaderMap) {
        headers.remove("x-daytona-preview-token");
        let keys = self.0.keys.read().await;
        crate::host::drop_secret(headers, "authorization", |t| keys.find(t).is_some());
    }

    async fn resolve(&self, id: &str, port: u16) -> Result<String, (StatusCode, String)> {
        let d = &self.0;
        let id = match d.signed.lock().await.get(id) {
            Some((sid, p, exp)) => {
                if *p != port || *exp < crate::state::now_ms() {
                    return Err((StatusCode::FORBIDDEN, "signed preview URL expired".into()));
                }
                sid.clone()
            }
            None => id.to_string(),
        };
        let Some(r) = d.store.get(&id).await else {
            return Err((StatusCode::NOT_FOUND, "sandbox not found".into()));
        };
        if r.paused {
            return Err((StatusCode::BAD_GATEWAY, "sandbox is not started".into()));
        }
        api::touch(d, &r).await;
        d.backend
            .forward(&r.identity(), &r.cua_name, port)
            .await
            .map_err(|e| {
                (
                    StatusCode::BAD_GATEWAY,
                    format!("port {port} is not reachable: {e}"),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::mock::MockBackend;
    use crate::state::OnTimeout;
    use std::collections::BTreeMap;

    fn test_key(raw: &str) -> KeyEntry {
        KeyEntry {
            key: raw.into(),
            label: "test".into(),
            daemon: None,
            token: None,
        }
    }

    fn test_record(id: &str, key: &KeyEntry, name: Option<&str>, started_at_ms: u64) -> Record {
        let mut extra = serde_json::Map::new();
        if let Some(n) = name {
            extra.insert("name".into(), json!(n));
        }
        Record {
            id: id.into(),
            cua_name: format!("daytona-{id}"),
            key_id: key.id(),
            identity_daemon: None,
            identity_token: None,
            template_id: "base".into(),
            alias: None,
            metadata: BTreeMap::new(),
            env_vars: BTreeMap::new(),
            access_token: "tok".into(),
            traffic_token: None,
            started_at_ms,
            end_at_ms: None,
            on_timeout: OnTimeout::Pause,
            delete_after_pause_ms: None,
            hard_end_at_ms: None,
            auto_resume: false,
            paused: false,
            internet: true,
            cpus: 1,
            memory_mb: 1024,
            disk_mb: 0,
            held_checkpoint: None,
            extra,
        }
    }

    fn test_daytona(dir: &std::path::Path) -> (Arc<Daytona>, Arc<Store>) {
        let store = Store::open(None).unwrap();
        let backend = Arc::new(MockBackend::new());
        let keys = Arc::new(RwLock::new(Keys::default()));
        let cfg = DaytonaConfig {
            toolbox_url: "http://127.0.0.1:0/api/toolbox".into(),
            preview_domain: "daytona.localhost:0".into(),
            default_user: "daytona".into(),
            create_default_user: false,
            snapshots_file: None,
            dir: Some(dir.to_path_buf()),
        };
        let d = Daytona::new(cfg, backend, store.clone(), keys, HashMap::new()).unwrap();
        (d, store)
    }

    #[tokio::test]
    async fn find_resolves_by_id_then_name_within_caller_key() {
        let dir = tempfile::tempdir().unwrap();
        let (d, store) = test_daytona(dir.path());
        let ka = test_key("dtn_key_a");
        let kb = test_key("dtn_key_b");

        store
            .insert(test_record("id-alpha", &ka, Some("alpha"), 10))
            .await;
        store.insert(test_record("id-unnamed", &ka, None, 20)).await;
        // Another key's sandbox whose id matches a name owned by key B.
        store
            .insert(test_record("shared-id", &ka, Some("owner-a"), 30))
            .await;
        store
            .insert(test_record("id-beta", &kb, Some("shared-id"), 40))
            .await;

        assert_eq!(d.find(&ka, "id-alpha").await.unwrap().id, "id-alpha");
        assert_eq!(d.find(&ka, "alpha").await.unwrap().id, "id-alpha");
        assert_eq!(d.find(&ka, "id-unnamed").await.unwrap().id, "id-unnamed");
        assert!(d.find(&ka, "missing").await.is_none());

        // Key B cannot see key A's sandbox by id or name.
        assert!(d.find(&kb, "id-alpha").await.is_none());
        assert!(d.find(&kb, "owner-a").await.is_none());
        // Key B's own sandbox named after key A's id is still found via fallback.
        assert_eq!(d.find(&kb, "shared-id").await.unwrap().id, "id-beta");
    }

    #[tokio::test]
    async fn find_prefers_exact_id_over_earlier_matching_name() {
        let dir = tempfile::tempdir().unwrap();
        let (d, store) = test_daytona(dir.path());
        let k = test_key("dtn_key_prec");

        store
            .insert(test_record("0001-named", &k, Some("target"), 10))
            .await;
        store
            .insert(test_record("target", &k, Some("other"), 20))
            .await;

        assert_eq!(d.find(&k, "target").await.unwrap().id, "target");

        // Duplicate names break ties by earliest (started_at_ms, id).
        store
            .insert(test_record("dup-b", &k, Some("dup"), 50))
            .await;
        store
            .insert(test_record("dup-a", &k, Some("dup"), 50))
            .await;
        store
            .insert(test_record("dup-c", &k, Some("dup"), 40))
            .await;
        assert_eq!(d.find(&k, "dup").await.unwrap().id, "dup-c");
        store.remove("dup-c").await;
        assert_eq!(d.find(&k, "dup").await.unwrap().id, "dup-a");
    }

    /// No value a client gave as a secret is in what a log line shows.
    #[test]
    fn debug_shows_no_secret_values() {
        let secret = json!({
            "id": "s", "name": "TOKEN", "key_id": "k", "value": "hunter2",
            "placeholder": "p", "created_ms": 0, "updated_ms": 0,
        });
        let secret: stores::SecretEntry = serde_json::from_value(secret).unwrap();
        let env = BTreeMap::from([("TOKEN".to_string(), "hunter2".to_string())]);
        let request = create::CreateReq {
            env: env.clone(),
            outbound_proxy_url: Some("http://u:hunter2@proxy".into()),
            ..Default::default()
        };
        let spec = crate::backend::CreateSpec {
            name: "x".into(),
            source: crate::backend::Source::Image(None),
            env: env.into_iter().collect(),
            internet: true,
            place: Default::default(),
        };
        for shown in [
            format!("{secret:?}"),
            format!("{request:?}"),
            format!("{spec:?}"),
        ] {
            assert!(!shown.contains("hunter2"), "{shown}");
        }
    }
}
