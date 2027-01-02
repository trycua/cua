//! OCI container backend over the Docker Engine API (`bollard`).
//!
//! Runs rootfs images such as the gVisor `docker-*` tags. Isolation is
//! chosen per engine:
//!
//! 1. `runsc` (gVisor) when the engine has it registered;
//! 2. otherwise, when [`ContainerConfig::allow_install_runsc`] is set and the
//!    engine is provisionable (Colima VM, native Linux), install it and retry;
//! 3. otherwise `runc`, reported as [`Isolation::Runc`] so callers can surface
//!    the weaker sandbox (or fail when [`ContainerConfig::require_gvisor`]).
//!
//! [`DockerExec`] is the agentless guest-exec path for containers.

pub mod egress;
pub mod engine;
pub mod gvisor;
pub mod rebind;
pub mod snapshot;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::Docker;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig, PortBinding};
use bollard::query_parameters::{
    CommitContainerOptions, CreateContainerOptions, CreateImageOptions, ListContainersOptions,
    RemoveContainerOptions, StopContainerOptions, TagImageOptions,
};
use futures::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::error::{Result, VmmError};
use crate::exec::{ExecOutput, ExecRequest, GuestExec, MAX_COLLECTED_OUTPUT, output_too_large};
use crate::host;
use crate::runtime::Runtime;
use crate::stack::boxed;
use crate::types::*;

pub use engine::{EngineEndpoint, EngineKind};

const LABEL_SANDBOX: &str = "cua.sandbox";
const LABEL_NAME: &str = "cua.sandbox.name";
const LABEL_BACKEND: &str = "cua.vmm.backend";
/// On sidecar containers: the sandbox whose network namespace they share.
/// Sidecars carry no [`LABEL_BACKEND`], so they are not listed as sandboxes.
const LABEL_SIDECAR_OF: &str = "cua.sandbox.sidecar-of";
/// Sidecar defaults (500m / 512Mi).
const SIDECAR_NANO_CPUS: i64 = 500_000_000;
pub(crate) const SIDECAR_MEMORY_BYTES: i64 = 512 * 1024 * 1024;
/// Engine repository of `ensure_base` images (pulled images re-tagged).
pub const BASE_REPO: &str = "cua-vmm/base";
/// Engine repository of checkpoints and of the intermediate images this
/// backend commits for forks.
pub const CKPT_REPO: &str = "cua-vmm/checkpoint";
/// Engine repository of the filesystems of prepared warm-pool members
/// ([`Runtime::save_prepared`]): the image a prepared member starts from.
pub const PREPARED_REPO: &str = "cua-vmm/prepared";

/// On every container, image and volume the SDK creates: `true`. Garbage
/// collection only ever touches objects that carry it (plus the images the
/// SDK itself pulled, see [`ledger`]).
pub const LABEL_MANAGED: &str = "ai.cua.managed";
/// What the object is: `sandbox`, `sidecar`, `build` (build containers),
/// `checkpoint`, `intermediate` (port rebinds and fork sources),
/// `build-image` (local image builds) or `base`.
pub const LABEL_KIND: &str = "ai.cua.kind";
/// Unix seconds the container was created.
pub const LABEL_CREATED: &str = "ai.cua.created";
/// `true` on the container of an ephemeral sandbox.
pub const LABEL_EPHEMERAL: &str = "ai.cua.ephemeral";
/// On a warm-pool member's container ([`StartSpec::pool_member`]): `true`,
/// or [`POOL_KEEP`] for a member of a shape the host keeps warm on purpose,
/// which holds the built-in runtime's VM up. Labels are fixed at create, so
/// a claimed Space keeps it; only the [`crate::POOL_MEMBER_PREFIX`] name
/// tells an unclaimed member.
pub const LABEL_POOL: &str = "ai.cua.pool";
/// [`LABEL_POOL`] of a member the host keeps warm on purpose.
pub const POOL_KEEP: &str = "keep";

/// Environment variables a Spaces token may arrive in.
const TOKEN_ENV: [&str; 2] = ["CUA_ENV_TOKEN", "CUA_SPACESD_TOKEN"];
/// Which cua home created the object ([`home_tag`]): several homes
/// (`CUA_HOME`) can share one engine, and each one's garbage collection
/// only touches its own objects.
pub const LABEL_HOME: &str = "ai.cua.home";
/// Per-create attempt ownership label ([`crate::LABEL_CREATE`]): a failed or
/// cancelled create deletes a container only when this label matches its id.
pub use crate::LABEL_CREATE;

/// A short stable tag of a cua home directory (12 hex of its SHA-256).
pub fn home_tag_for(home: &std::path::Path) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(home.to_string_lossy().as_bytes());
    d.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// [`home_tag_for`] of this process's cua home.
pub fn home_tag() -> String {
    home_tag_for(&host::cua_home())
}

/// The `ai.cua.kind` of an image this backend writes into `repo:tag`.
pub fn image_kind(repo: &str, tag: &str) -> &'static str {
    match repo {
        CKPT_REPO if tag.ends_with("-rebind") || tag.starts_with("fork-") => "intermediate",
        CKPT_REPO => "checkpoint",
        rebind::REBIND_REPO => "intermediate",
        BASE_REPO => "base",
        PREPARED_REPO => "prepared",
        _ => "build-image",
    }
}

/// The Dockerfile `LABEL` instruction that marks an image the SDK wrote.
fn managed_label_change(repo: &str, tag: &str) -> String {
    format!(
        "LABEL {LABEL_MANAGED}=true {LABEL_KIND}={} {LABEL_HOME}={}",
        image_kind(repo, tag),
        home_tag()
    )
}

pub mod ledger;

/// Configuration for [`ContainerRuntime`].
#[derive(Clone, Debug)]
pub struct ContainerConfig {
    /// Engine URI override; discovered like the docker CLI when `None`.
    pub endpoint: Option<String>,
    /// Use gVisor when possible.
    pub prefer_gvisor: bool,
    /// Install `runsc` into the engine when it is missing and provisionable.
    pub allow_install_runsc: bool,
    /// Fail instead of falling back to `runc`.
    pub require_gvisor: bool,
    /// Seconds `stop` waits before SIGKILL.
    pub stop_timeout: i32,
    /// Warm starts of gVisor Spaces from golden memory checkpoints, where
    /// the engine supports them ([`snapshot`]). On unless
    /// `CUA_GVISOR_WARM=0`.
    pub warm: bool,
    /// A gVisor Space keeps its files across `stop` and `start`: a fresh start
    /// runs on plain `runsc` registered with `--overlay2=none`, not under the
    /// `cua-runsc` wrapper (whose root overlay is gone when the sandbox exits).
    /// That gives up warm starts and memory checkpoints of its own. A restore
    /// of a memory checkpoint always runs under the wrapper. On unless
    /// `CUA_GVISOR_FILES=discard`, and only where the engine registers `runsc`
    /// that way; otherwise Spaces run as before.
    pub keep_files: bool,
}

/// Set to `1` (shared pool hosts do): a Space never runs on `runc` when
/// gVisor is missing; creating it fails with the reason instead.
pub const REQUIRE_GVISOR_ENV: &str = "CUA_REQUIRE_GVISOR";

/// Whether `value` of [`REQUIRE_GVISOR_ENV`] turns the requirement on.
pub fn require_gvisor_from(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "yes" | "on"))
}

impl Default for ContainerConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            prefer_gvisor: true,
            allow_install_runsc: false,
            require_gvisor: require_gvisor_from(std::env::var(REQUIRE_GVISOR_ENV).ok().as_deref()),
            stop_timeout: 10,
            warm: std::env::var(snapshot::WARM_ENV).map_or(true, |v| v != "0"),
            keep_files: keep_files_from(std::env::var(snapshot::FILES_ENV).ok().as_deref()),
        }
    }
}

/// The container backend.
pub struct ContainerRuntime {
    docker: Docker,
    endpoint: EngineEndpoint,
    cfg: ContainerConfig,
    /// Resolved OCI runtime name (`runsc`/`runc`), decided once per process.
    oci_runtime: Mutex<Option<String>>,
    /// CPUs the engine reports (`docker info` NCPU), read once per process.
    engine_cpus: Mutex<Option<i64>>,
    /// Memory checkpoints on this engine ([`snapshot`]), probed once.
    snap: tokio::sync::OnceCell<snapshot::Support>,
    /// Whether the engine's `runsc` keeps a Space's files ([`gvisor::keeps_files`]), probed once.
    runsc_files: tokio::sync::OnceCell<bool>,
    /// If the engine is Podman, its `major.minor.patch` libpod API version,
    /// cached once `GET /version` succeeds (or defaulted when the socket path
    /// names Podman). `None` for Docker and other engines.
    podman_version: tokio::sync::OnceCell<Option<String>>,
    /// What the engine host's nftables supports, with when it was asked
    /// ([`egress::EngineCaps`]).
    engine_caps: tokio::sync::Mutex<Option<(std::time::Instant, egress::EngineCaps)>>,
    /// Create attempt ids of warm-pool containers claimed in this process
    /// (`container_id -> create_id`), since container labels are fixed at create.
    claimed_creates: std::sync::Mutex<HashMap<String, String>>,
}

/// Whether saving a container's root filesystem needs it streamed out through
/// `exec tar`: a running gVisor container whose writes a `docker commit`
/// cannot see (not a plain `runsc` that keeps its root on the engine's disk).
fn stream_rootfs(gvisor: bool, running: bool, commit_sees_writes: bool) -> bool {
    gvisor && running && !commit_sees_writes
}

/// Whether a computer keeps a container Space's files by default: unless the
/// value of `CUA_GVISOR_FILES` is `discard`.
pub fn keep_files_from(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "discard")
}

/// Whether a gVisor Space runs under the `cua-runsc` wrapper (memory
/// checkpoints, warm starts; its root overlay is gone when the sandbox exits)
/// rather than plain `runsc`: always to restore a memory checkpoint, else only
/// when its files are not kept.
fn wants_wrapper(restoring: bool, keeps_files: bool) -> bool {
    restoring || !keeps_files
}

/// The OOM score adjustment of a Space's container (higher dies first).
pub const SPACE_OOM_SCORE_ADJ: i64 = 500;

/// The lock that keeps one pull of `reference` at a time in this process.
fn pull_gate(reference: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    static GATES: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
    > = std::sync::LazyLock::new(Default::default);
    GATES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(reference.to_string())
        .or_default()
        .clone()
}

/// Env var that overrides the checkpoint/import request budget (seconds).
pub const BULK_TIMEOUT_ENV: &str = "CUA_CHECKPOINT_TIMEOUT_SECS";
const BULK_TIMEOUT_DEFAULT_SECS: u64 = 1800;

/// Request budget for checkpoint commit/import: `CUA_CHECKPOINT_TIMEOUT_SECS`
/// when set to a positive integer, else 30 minutes (a 4.5 GB rootfs takes
/// about a minute, so this leaves a wide margin on slow disks).
fn bulk_timeout() -> Duration {
    bulk_timeout_from(std::env::var(BULK_TIMEOUT_ENV).ok().as_deref())
}

fn bulk_timeout_from(v: Option<&str>) -> Duration {
    let secs = v
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(BULK_TIMEOUT_DEFAULT_SECS);
    Duration::from_secs(secs)
}

/// An engine error from a bulk request; a timeout names the knob.
fn bulk_err(what: &str, e: bollard::errors::Error) -> VmmError {
    let msg = e.to_string();
    if msg.to_ascii_lowercase().contains("timeout") {
        VmmError::Engine(format!(
            "{what}: the engine did not finish within {} s ({msg}); raise {BULK_TIMEOUT_ENV} for a larger rootfs",
            bulk_timeout().as_secs()
        ))
    } else {
        VmmError::Engine(format!("{what}: {msg}"))
    }
}

fn engine_err(e: bollard::errors::Error) -> VmmError {
    VmmError::Engine(e.to_string())
}

fn is_not_found(e: &bollard::errors::Error) -> bool {
    matches!(
        e,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404,
            ..
        }
    )
}

fn is_conflict(e: &bollard::errors::Error) -> bool {
    matches!(
        e,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 409,
            ..
        }
    )
}

/// The id the engine gave container `name` it just created. An answer without
/// one is an error: no later request could be sure to reach that container.
pub(crate) fn created_id(
    name: &str,
    resp: bollard::models::ContainerCreateResponse,
) -> Result<String> {
    if resp.id.is_empty() {
        return Err(VmmError::Engine(format!(
            "the engine created container '{name}' but gave no id for it"
        )));
    }
    Ok(resp.id)
}

/// Whether container `i` is named exactly `name`. Engines also resolve a
/// container id, or any unique prefix of one, wherever they take a name.
fn is_named(i: &bollard::models::ContainerInspectResponse, name: &str) -> bool {
    i.name
        .as_deref()
        .is_some_and(|n| n.strip_prefix('/').unwrap_or(n) == name)
}

/// Whether the labels show that the cua home tagged `home` created container
/// `name` as a sandbox or as an image build's container.
///
/// [`LABEL_MANAGED`] proves nothing: images this backend writes carry it (and
/// the labels of the container they were committed from), and every container
/// run from an image inherits them. Such an image's [`LABEL_KIND`] says
/// `checkpoint`, `intermediate` and so on, so the kind tells them apart.
fn labels_owned(name: &str, labels: &HashMap<String, String>, home: &str) -> bool {
    let get = |k: &str| labels.get(k).map(String::as_str);
    // Labels are fixed at create: a claimed warm-pool member still has the
    // name it was created with.
    let named = get(LABEL_NAME).is_some_and(|n| {
        n == name || (labels.contains_key(LABEL_POOL) && crate::is_pool_member(n))
    });
    get(LABEL_SANDBOX) == Some("true")
        && named
        && !labels.contains_key(LABEL_SIDECAR_OF)
        && get(LABEL_KIND).is_none_or(|k| matches!(k, "sandbox" | "build"))
        && get(LABEL_HOME).is_none_or(|h| h == home)
}

/// Whether the labels show that the cua home tagged `home` created a
/// container as a sidecar of `sandbox`.
fn sidecar_labels_owned(sandbox: &str, labels: &HashMap<String, String>, home: &str) -> bool {
    let get = |k: &str| labels.get(k).map(String::as_str);
    get(LABEL_SANDBOX) == Some("true")
        && get(LABEL_SIDECAR_OF) == Some(sandbox)
        && get(LABEL_KIND).is_none_or(|k| k == "sidecar")
        && get(LABEL_HOME).is_none_or(|h| h == home)
}

/// A container this cua home created ([`ContainerRuntime::verify_owned_container`]).
struct OwnedContainer {
    /// The full container id: what every change to it is addressed to, so a
    /// container that takes the name meanwhile is never touched.
    id: String,
    info: bollard::models::ContainerInspectResponse,
}

impl ContainerRuntime {
    /// Connect to the engine (discovering it when no endpoint is configured).
    pub async fn connect(cfg: ContainerConfig) -> Result<Self> {
        let endpoint = match &cfg.endpoint {
            Some(uri) => EngineEndpoint {
                kind: engine::classify(uri),
                uri: uri.clone(),
                source: "config".into(),
            },
            None => match engine::discover() {
                Some(ep) => ep,
                // Docker Desktop quit (its context's socket is gone): start
                // it, rather than install one.
                None => match engine::stopped_context() {
                    Some(ep) => {
                        return Err(VmmError::NotRunning {
                            what: format!("container engine at {}", ep.uri),
                            hint: engine::start_hint(&ep.kind).into(),
                        });
                    }
                    None => {
                        return Err(VmmError::missing(
                            "a container engine",
                            format!(
                                "no Docker-API socket found (DOCKER_HOST, docker context, \
                                 ~/.colima, ~/.orbstack, ~/.docker/run, /var/run/docker.sock); {}",
                                engine::install_hint()
                            ),
                        ));
                    }
                },
            },
        };
        let at = format!("container engine at {}", endpoint.uri);
        let check = engine::check_socket(&endpoint.uri).await;
        match &check {
            Some(engine::SocketCheck::PermissionDenied) => {
                return Err(VmmError::PermissionDenied(engine::permission_hint(
                    &endpoint.uri,
                )));
            }
            Some(engine::SocketCheck::Missing | engine::SocketCheck::NotListening) => {
                return Err(VmmError::NotRunning {
                    what: at,
                    hint: engine::start_hint(&endpoint.kind).into(),
                });
            }
            _ => {}
        }
        let docker = connect_uri(&endpoint.uri).await?;
        // An engine that is still starting (Colima's VM, Docker Desktop)
        // accepts on its socket before it answers the API: give it a few
        // seconds instead of failing the create at once.
        let patience = match check {
            Some(engine::SocketCheck::Accepting) => PING_ATTEMPTS,
            _ => 1,
        };
        ping_patiently(|| docker.ping(), patience, PING_PAUSE)
            .await
            .map_err(|e| match check {
                // Something accepts on the socket but does not speak the
                // Docker API as expected: an engine error, not a stopped one.
                Some(engine::SocketCheck::Accepting) => {
                    VmmError::Engine(format!("{at} did not answer ping: {e}"))
                }
                _ => VmmError::NotRunning {
                    what: at,
                    hint: format!(
                        "it did not answer ({e}); {}",
                        engine::start_hint(&endpoint.kind)
                    ),
                },
            })?;
        Ok(Self::with(docker, endpoint, cfg))
    }

    /// The runtime of an engine it has a client for, with nothing asked yet.
    fn with(docker: Docker, endpoint: EngineEndpoint, cfg: ContainerConfig) -> Self {
        Self {
            docker,
            endpoint,
            cfg,
            oci_runtime: Mutex::new(None),
            engine_cpus: Mutex::new(None),
            snap: tokio::sync::OnceCell::new(),
            engine_caps: tokio::sync::Mutex::new(None),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version: tokio::sync::OnceCell::new(),
            claimed_creates: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// This runtime, with what it knows of its engine, for a task that
    /// outlives the call that starts it.
    async fn detached(&self) -> Self {
        Self {
            oci_runtime: Mutex::new(self.oci_runtime.lock().await.clone()),
            engine_cpus: Mutex::new(*self.engine_cpus.lock().await),
            snap: self.snap.clone(),
            engine_caps: tokio::sync::Mutex::new(*self.engine_caps.lock().await),
            runsc_files: self.runsc_files.clone(),
            podman_version: self.podman_version.clone(),
            ..Self::with(self.docker.clone(), self.endpoint.clone(), self.cfg.clone())
        }
    }

    pub fn endpoint(&self) -> &EngineEndpoint {
        &self.endpoint
    }

    /// If the connected engine is Podman, returns its `major.minor.patch`
    /// libpod API version (cached once `GET /version` succeeds; transient
    /// errors return the endpoint-kind fallback without poisoning the cache).
    /// Works even when Podman serves a Docker-compatible `/var/run/docker.sock`.
    pub(crate) async fn podman_api_version(&self) -> Option<&str> {
        let is_podman_kind = self.endpoint.kind == engine::EngineKind::Podman;
        match self
            .podman_version
            .get_or_try_init(|| async {
                let v = self.docker.version().await?;
                Ok::<Option<String>, bollard::errors::Error>(
                    engine::podman_api_version(&v)
                        .or_else(|| is_podman_kind.then(|| "4.0.0".to_string())),
                )
            })
            .await
        {
            Ok(cached) => cached.as_deref(),
            Err(e) => {
                tracing::debug!(error = %e, "GET /version failed; not caching Podman detection");
                is_podman_kind.then_some("4.0.0")
            }
        }
    }

    /// Whether the connected engine is Podman (including on a Docker-compatible
    /// socket such as `/var/run/docker.sock`).
    pub async fn is_podman(&self) -> bool {
        self.podman_api_version().await.is_some()
    }

    /// Pulls belong to the engine that received them.
    pub fn pull_ledger(&self) -> ledger::PullLedger {
        ledger::PullLedger::default().for_endpoint(&self.endpoint.uri)
    }

    pub fn docker(&self) -> &Docker {
        &self.docker
    }

    /// Every container on this engine (sandboxes and their sidecars), its
    /// status and its memory limit in MiB (a container with no limit counts
    /// as the default 2 GiB). For sizing the built-in runtime's VM, which
    /// runs nothing else.
    pub async fn memory_reservations(&self) -> Result<Vec<(String, Status, u64)>> {
        let rows = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                ..Default::default()
            }))
            .await
            .map_err(engine_err)?;
        let mut out = Vec::new();
        for c in rows {
            let Some(name) = c
                .names
                .as_ref()
                .and_then(|n| n.first())
                .map(|n| n.trim_start_matches('/').to_string())
            else {
                continue;
            };
            let Some(i) = self.inspect(&name).await? else {
                continue;
            };
            let bytes = i
                .host_config
                .as_ref()
                .and_then(|h| h.memory)
                .filter(|b| *b > 0)
                .unwrap_or(2048 << 20);
            out.push((name, Self::status_from(&i), (bytes as u64) >> 20));
        }
        Ok(out)
    }

    /// NVIDIA GPUs for containers under `runtime` (`container` for runc,
    /// `gvisor`) on this host ([`crate::gpu::container_support`]).
    pub async fn gpu_support_for(&self, runtime: &str) -> crate::gpu::GpuSupport {
        let os = std::env::consts::OS;
        let nvidia = (os == "linux" || os == "windows")
            && self
                .runtimes()
                .await
                .is_ok_and(|r| r.iter().any(|r| r == "nvidia"));
        crate::gpu::container_support_wsl(os, runtime, nvidia, self.wsl_gpu().await)
    }

    /// The engine is a WSL 2 distribution on a PC with an NVIDIA driver: its
    /// containers reach the GPU through `/dev/dxg` and `/usr/lib/wsl`
    /// ([`apply_wsl_gpu`]) when the engine has no `nvidia` runtime.
    pub async fn wsl_gpu(&self) -> bool {
        if std::env::consts::OS != "windows" || host::which("nvidia-smi").is_none() {
            return false;
        }
        if self
            .runtimes()
            .await
            .is_ok_and(|r| r.iter().any(|r| r == "nvidia"))
        {
            return false;
        }
        self.docker.info().await.is_ok_and(|i| {
            i.kernel_version
                .is_some_and(|k| k.to_lowercase().contains("microsoft"))
        })
    }

    /// OCI runtimes the engine has registered.
    pub async fn runtimes(&self) -> Result<Vec<String>> {
        let info = self.docker.info().await.map_err(engine_err)?;
        let mut v: Vec<String> = info.runtimes.unwrap_or_default().into_keys().collect();
        v.sort();
        Ok(v)
    }

    /// The extra arguments the engine runs runtime `name` with (`None` when
    /// it is not registered).
    pub async fn runtime_args(&self, name: &str) -> Result<Option<Vec<String>>> {
        let info = self.docker.info().await.map_err(engine_err)?;
        Ok(info
            .runtimes
            .unwrap_or_default()
            .remove(name)
            .map(|r| r.runtime_args.unwrap_or_default()))
    }

    /// Whether a fresh gVisor Space starts on plain `runsc` so its files
    /// survive a stop: wanted ([`ContainerConfig::keep_files`]) and the engine
    /// registers `runsc` with `--overlay2=none`.
    pub(crate) async fn keeps_files(&self, spec: &StartSpec) -> bool {
        if !spec.keep_files.unwrap_or(self.cfg.keep_files) {
            return false;
        }
        self.runsc_keeps_files().await
    }

    /// Whether the engine registers `runsc` with `--overlay2=none`.
    async fn runsc_keeps_files(&self) -> bool {
        *self
            .runsc_files
            .get_or_init(|| async {
                self.runtime_args("runsc")
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|a| gvisor::keeps_files(&a))
            })
            .await
    }

    /// Whether a running gVisor container's root filesystem has to be
    /// streamed out through `exec tar` to be saved, because `docker commit`
    /// cannot see its writes: under the `cua-runsc` wrapper, or `runsc` with
    /// its default `--overlay2=root:self`, they are in a private filestore. A
    /// plain `runsc` registered with `--overlay2=none` (a Space that keeps its
    /// files) has its root on the engine's disk, and a commit saves it in a
    /// fraction of the time: minutes for a desktop image otherwise.
    async fn needs_rootfs_stream(&self, i: &bollard::models::ContainerInspectResponse) -> bool {
        let plain_runsc =
            i.host_config.as_ref().and_then(|h| h.runtime.as_deref()) == Some("runsc");
        stream_rootfs(
            Self::isolation_from(i) == Isolation::Gvisor,
            Self::status_from(i) == Status::Running,
            plain_runsc && self.runsc_keeps_files().await,
        )
    }

    /// Decide `runsc` vs `runc`, provisioning gVisor when permitted.
    pub async fn resolve_oci_runtime(&self) -> Result<String> {
        let mut cached = self.oci_runtime.lock().await;
        if let Some(r) = cached.as_ref() {
            return Ok(r.clone());
        }
        let chosen = self.decide_runtime().await?;
        *cached = Some(chosen.clone());
        Ok(chosen)
    }

    async fn decide_runtime(&self) -> Result<String> {
        if !self.cfg.prefer_gvisor && !self.cfg.require_gvisor {
            return Ok("runc".into());
        }
        if self.runtimes().await?.iter().any(|r| r == "runsc") {
            return Ok("runsc".into());
        }
        let kind = if self.endpoint.kind != EngineKind::Podman && self.is_podman().await {
            EngineKind::Podman
        } else {
            self.endpoint.kind.clone()
        };
        let plan = gvisor::install_plan(&kind);
        if self.cfg.allow_install_runsc {
            match &plan {
                Ok(plan) => {
                    tracing::info!("{}", plan.description);
                    self.install_runsc(plan).await?;
                    return Ok("runsc".into());
                }
                Err(hint) if self.cfg.require_gvisor => {
                    return Err(VmmError::missing("gVisor (runsc)", hint.clone()));
                }
                Err(hint) => tracing::warn!("cannot install runsc: {hint}; falling back to runc"),
            }
        } else if self.cfg.require_gvisor {
            let hint = match plan {
                Ok(p) => format!("set allow_install_runsc to let cua {}", p.description),
                Err(h) => h,
            };
            return Err(VmmError::missing("gVisor (runsc)", hint));
        }
        tracing::warn!(
            "gVisor (runsc) not available on {}; using runc",
            self.endpoint.uri
        );
        Ok("runc".into())
    }

    async fn install_runsc(&self, plan: &gvisor::InstallPlan) -> Result<()> {
        for step in &plan.steps {
            match step {
                gvisor::Step::Run { argv } => {
                    let prog = host::which(&argv[0]).ok_or_else(|| {
                        VmmError::missing(argv[0].clone(), "needed to install runsc")
                    })?;
                    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
                    host::run(prog, &args).await?;
                }
                gvisor::Step::ColimaRuntime { config } => {
                    let changed = gvisor::register_in_colima_config(config).map_err(|e| {
                        VmmError::other(format!("cannot update {}: {e}", config.display()))
                    })?;
                    tracing::info!(config = %config.display(), changed, "registered runsc in colima config");
                }
            }
        }
        // dockerd restarts; wait for it to come back with runsc registered.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        while tokio::time::Instant::now() < deadline {
            if let Ok(rts) = connect_uri(&self.endpoint.uri)
                .await?
                .info()
                .await
                .map(|i| {
                    i.runtimes
                        .unwrap_or_default()
                        .into_keys()
                        .collect::<Vec<_>>()
                })
                && rts.iter().any(|r| r == "runsc")
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Err(VmmError::other(
            "runsc installed but the engine did not register it within 300s",
        ))
    }

    /// Pull `reference` for `platform` unless already present.
    pub async fn ensure_image(&self, reference: &str, platform: Option<&str>) -> Result<()> {
        self.ensure_image_with(reference, platform, None).await
    }

    /// [`Self::ensure_image`] with explicit registry credentials (used when
    /// they apply to the reference's registry; otherwise the `CUA_REGISTRY_*`
    /// environment when it is for that registry, then anonymous).
    pub async fn ensure_image_with(
        &self,
        reference: &str,
        platform: Option<&str>,
        creds: Option<&RegistryCredentials>,
    ) -> Result<()> {
        self.ensure_image_sized(reference, platform, creds, &[])
            .await
    }

    /// [`Runtime::fork`]; `apart` leaves the source's tree
    /// ([`Runtime::fork_apart`]).
    async fn fork_with(&self, source: &str, new_name: &str, apart: bool) -> Result<()> {
        validate_name(new_name)?;
        // It names record files and an image too.
        validate_name(source).map_err(|_| VmmError::NotFound(source.into()))?;
        if self.inspect_named(new_name).await?.is_some() {
            return Err(VmmError::AlreadyExists(new_name.into()));
        }
        let src = self.find_owned_container(source).await?;
        let mut labels = HashMap::new();
        labels.insert("cua.vmm.source".to_string(), source.to_string());
        // A fork inherits its source's egress policy and network settings
        // (applied at its start), and stays in its tree unless it is
        // another account's. They are kept for it once it has the name.
        let kept = match &src {
            Some(_) => egress::kept(source)?,
            None => egress::kept_for_checkpoint(source)?,
        }
        .map(|k| k.copied(apart));
        // Memory: a running gVisor Space (checkpointed now) or a memory
        // checkpoint; the fork restores it when it starts.
        if let Some(OwnedContainer { info: i, .. }) = &src
            && Self::under_wrapper(i)
            && Self::status_from(i) == Status::Running
            && self.support().await.ok()
        {
            let rec = self
                .mem_checkpoint(source, i, &format!("fork-{new_name}"))
                .await?;
            return self.create_restoring(new_name, &rec, labels, kept).await;
        }
        if src.is_none()
            && let Some(rec) = snapshot::read_record("checkpoints", source)
            && rec.engine == self.endpoint.uri
        {
            return self.create_restoring(new_name, &rec, labels, kept).await;
        }
        let mut spec = StartSpec::new(new_name, ImageSource::Existing);
        let image = if let Some(OwnedContainer { id, info: i }) = src {
            let tag = format!("fork-{new_name}");
            if self.needs_rootfs_stream(&i).await {
                self.export_import(&id, &i, &tag).await?;
            } else {
                self.commit(&id, CKPT_REPO, &tag, true).await?;
            }
            if let Some(cfg) = &i.config {
                spec.env = cfg
                    .env
                    .iter()
                    .flatten()
                    .filter_map(|kv| {
                        kv.split_once('=')
                            .map(|(k, v)| (k.to_string(), v.to_string()))
                    })
                    .collect();
            }
            spec.ports = Self::published(&i);
            format!("{CKPT_REPO}:{tag}")
        } else if self
            .docker
            .inspect_image(&format!("{CKPT_REPO}:{source}"))
            .await
            .is_ok()
        {
            format!("{CKPT_REPO}:{source}")
        } else if self
            .docker
            .inspect_image(&format!("{BASE_REPO}:{source}"))
            .await
            .is_ok()
        {
            format!("{BASE_REPO}:{source}")
        } else {
            return Err(VmmError::NotFound(source.into()));
        };
        let _ = self
            .create(
                new_name,
                &image,
                &spec,
                labels,
                None,
                None,
                CreateEgress::Planned(kept),
            )
            .await?;
        Ok(())
    }

    /// [`Self::ensure_image_with`], knowing the image's layers `(digest,
    /// size)` from its manifest, so the pull's progress has its total, and
    /// counts the layers the engine already has, from the start.
    pub async fn ensure_image_sized(
        &self,
        reference: &str,
        platform: Option<&str>,
        creds: Option<&RegistryCredentials>,
        layers: &[(String, u64)],
    ) -> Result<()> {
        if self.docker.inspect_image(reference).await.is_ok() {
            self.pull_ledger().touch(reference);
            return Ok(());
        }
        // One pull per image at a time in this process: the engine does not
        // share concurrent pulls of one image, so 200 creates on a fresh
        // host each downloaded and unpacked it (64 GB written for a 1.2 GB
        // image, the disk saturated for minutes). The rest wait and find it.
        let gate = pull_gate(reference);
        let _one = gate.lock().await;
        if self.docker.inspect_image(reference).await.is_ok() {
            self.pull_ledger().touch(reference);
            return Ok(());
        }
        // The engine writes images under its own data root. For dockerd
        // directly on this Linux host that root is a host path, so its
        // filesystem is the one checked. An engine in a VM (Colima, Lima,
        // Docker Desktop, OrbStack) reports a root inside the VM that is no
        // host path; the image then grows the VM's disk image on the host
        // volume holding CUA_HOME, so that volume stays the one checked.
        let root = self
            .docker
            .info()
            .await
            .ok()
            .and_then(|i| i.docker_root_dir);
        let target = pull_space_path(
            &self.endpoint.kind,
            std::env::consts::OS,
            root.as_deref(),
            &crate::disk::SystemProbe,
            crate::host::cua_home(),
        );
        let cfg = crate::disk::CacheConfig::load();
        crate::disk::ensure_space_in(
            &crate::disk::GlobalProbe,
            &target,
            crate::disk::CONTAINER_PULL_ESTIMATE,
            &format!("pull {reference}"),
            cfg.min_free,
            cfg.warn_free,
        )?;
        // The engine sends what it is given to the reference's registry
        // (it reads no docker config for API pulls).
        let creds =
            crate::registry_auth::pull_credentials(reference, creds, |k| std::env::var(k).ok())
                .map(|c| bollard::auth::DockerCredentials {
                    username: Some(c.username),
                    password: Some(c.password),
                    serveraddress: c.registry,
                    ..Default::default()
                });
        let (from_image, tag) = split_tag(reference);
        let opts = CreateImageOptions {
            from_image: Some(from_image),
            tag: (!tag.is_empty()).then_some(tag),
            platform: platform.unwrap_or_default().to_string(),
            ..Default::default()
        };
        tracing::info!(image = reference, "pulling image");
        use crate::progress::{Phase, Progress};
        crate::progress::report(Progress::phase(Phase::Pulling).detail(reference));
        // One fraction over downloading and extracting the layers, each by
        // bytes (the engine reports both).
        let mut bytes = crate::progress::Bytes::default();
        let mut extracted = crate::progress::Bytes::default();
        let mut last = -1.0f64;
        let mut meter = crate::progress::Meter::new();
        // The engine names a layer by the first 12 hex digits of its digest.
        let seeded: Vec<String> = layers.iter().map(|(d, _)| layer_id(d)).collect();
        for ((_, size), id) in layers.iter().zip(&seeded) {
            bytes.update(id, 0, *size);
            extracted.update(id, 0, *size);
        }
        // Layers the engine already has get no event at all: once it says
        // what it pulls ("Pulling fs layer" for each, up front), the seeded
        // layers it never named are there already.
        let mut named = std::collections::HashSet::new();
        let mut existing_settled = seeded.is_empty();
        let mut attempt = 1u32;
        'attempts: loop {
            let mut stream = self
                .docker
                .create_image(Some(opts.clone()), None, creds.clone());
            while let Some(item) = stream.next().await {
                // The engine's message never carries the credentials. A network
                // drop mid-pull is tried again (the engine keeps the layers it
                // finished); anything else fails at once.
                let info = match item {
                    Ok(info) => info,
                    Err(e) => {
                        let message = e.to_string();
                        if attempt < PULL_ATTEMPTS && pull_error_is_transient(&message) {
                            tracing::warn!(image = reference, attempt, error = %message, "image pull broke; trying again");
                            tokio::time::sleep(pull_retry_delay(attempt)).await;
                            attempt += 1;
                            continue 'attempts;
                        }
                        let hint = if cua_create_failure::untrusted_certificate(&message) {
                            format!(". {}", cua_create_failure::UNTRUSTED_CERTIFICATE_HINT)
                        } else {
                            String::new()
                        };
                        return Err(VmmError::Engine(format!(
                            "pull {reference}: {message}{hint}"
                        )));
                    }
                };
                if let Some(id) = info.id.as_deref() {
                    named.insert(id.to_string());
                }
                let announcing = matches!(
                    info.status.as_deref(),
                    Some("Pulling fs layer" | "Waiting") | None
                ) || info
                    .status
                    .as_deref()
                    .is_some_and(|s| s.starts_with("Pulling from"));
                if !existing_settled && !announcing {
                    existing_settled = true;
                    for id in seeded.iter().filter(|id| !named.contains(*id)) {
                        bytes.complete(id);
                        extracted.complete(id);
                    }
                }
                // Layer byte counts: "Downloading" carries (current, total),
                // and so does "Extracting" on the classic image store (the
                // containerd store reports seconds instead, so a layer counts as
                // extracted at "Pull complete"); "Download complete" finishes a
                // download, "Pull complete" / "Already exists" a layer.
                let layer = info.id.as_deref().unwrap_or_default();
                let size = |d: &bollard::models::ProgressDetail| {
                    (
                        d.current.unwrap_or(0).max(0) as u64,
                        d.total.unwrap_or(0).max(0) as u64,
                    )
                };
                let changed = match (info.status.as_deref(), info.progress_detail.as_ref()) {
                    (Some("Downloading"), Some(d)) => {
                        let (c, t) = size(d);
                        bytes.update(layer, c, t);
                        // The layer's extraction, still to come, weighs its size.
                        if extracted.fraction_of(layer).is_none() {
                            extracted.update(layer, 0, t);
                        }
                        true
                    }
                    (Some("Extracting"), Some(d)) if d.total.unwrap_or(0) > 0 => {
                        let (c, t) = size(d);
                        bytes.complete(layer);
                        extracted.update(layer, c, t);
                        true
                    }
                    (Some("Download complete"), _) => {
                        bytes.complete(layer);
                        true
                    }
                    (Some("Pull complete" | "Already exists"), _) => {
                        bytes.complete(layer);
                        extracted.complete(layer);
                        true
                    }
                    _ => false,
                };
                if !changed {
                    continue;
                }
                let (done, total) = bytes.totals();
                let fraction = pull_fraction(bytes.fraction(), extracted.fraction());
                // The download's bytes, a few reports a second (the meter's
                // throttle); a percent of the fraction always reports too.
                let transfer = (total > 0).then(|| meter.sample(done, total)).flatten();
                let moved = fraction.is_some_and(|f| (f - last).abs() >= 0.01);
                if transfer.is_some() || moved {
                    let mut p = Progress::phase(Phase::Pulling).detail(reference);
                    if let Some(f) = fraction {
                        last = f;
                        p = p.fraction(f);
                    }
                    if total > 0 {
                        p = p.bytes(transfer.unwrap_or_else(|| meter.peek(done, total)));
                    }
                    crate::progress::report(p);
                }
            }
            break;
        }
        // Remember that the SDK pulled it (it was not here before), so the
        // cache GC may remove it again once nothing uses it.
        if let Ok(i) = self.docker.inspect_image(reference).await
            && let Some(id) = i.id
        {
            self.pull_ledger().record(reference, &id);
        }
        Ok(())
    }

    async fn inspect(
        &self,
        name: &str,
    ) -> Result<Option<bollard::models::ContainerInspectResponse>> {
        match self.docker.inspect_container(name, None).await {
            Ok(i) => Ok(Some(i)),
            Err(e) if is_not_found(&e) => Ok(None),
            Err(e) => Err(engine_err(e)),
        }
    }

    /// The container named exactly `name`, whoever made it.
    async fn inspect_named(
        &self,
        name: &str,
    ) -> Result<Option<bollard::models::ContainerInspectResponse>> {
        Ok(self.inspect(name).await?.filter(|i| is_named(i, name)))
    }

    /// `i` as this cua home's container `name`, or `None` when its labels do
    /// not say so ([`labels_owned`]) or the engine gave no id for it.
    fn owned(name: &str, i: bollard::models::ContainerInspectResponse) -> Option<OwnedContainer> {
        let ours = is_named(&i, name)
            && i.config
                .as_ref()
                .and_then(|c| c.labels.as_ref())
                .is_some_and(|l| labels_owned(name, l, &home_tag()));
        match i.id.clone() {
            Some(id) if ours && !id.is_empty() => Some(OwnedContainer { id, info: i }),
            _ => {
                tracing::debug!(
                    container = name,
                    "a container has this name, but this cua home did not create it; leaving it alone"
                );
                None
            }
        }
    }

    /// The one check in front of everything that changes a container by its
    /// sandbox name: the container named exactly `name`, which this cua home
    /// created. Any other container (the user's own, another cua home's, a
    /// sidecar, one whose id merely starts with `name`) is
    /// [`VmmError::NotFound`]: it is no sandbox of this home.
    async fn verify_owned_container(&self, name: &str) -> Result<OwnedContainer> {
        self.find_owned_container(name)
            .await?
            .ok_or_else(|| VmmError::NotFound(name.into()))
    }

    /// [`Self::verify_owned_container`], `None` when there is none.
    async fn find_owned_container(&self, name: &str) -> Result<Option<OwnedContainer>> {
        Ok(self
            .inspect_named(name)
            .await?
            .and_then(|i| Self::owned(name, i)))
    }

    fn status_from(i: &bollard::models::ContainerInspectResponse) -> Status {
        use bollard::models::ContainerStateStatusEnum as S;
        match i.state.as_ref().and_then(|s| s.status) {
            Some(S::RUNNING) | Some(S::RESTARTING) => Status::Running,
            Some(S::PAUSED) => Status::Paused,
            Some(S::CREATED) | Some(S::EXITED) | Some(S::DEAD) => Status::Stopped,
            Some(S::REMOVING) | Some(S::STOPPING) => Status::Unknown("stopping".into()),
            _ => Status::Unknown("unknown".into()),
        }
    }

    /// How the container `name` ended, when it has stopped: the engine's
    /// exit code and whether the kernel killed it for memory
    /// (`State.OOMKilled`). `None` while it runs, when it never ran, or
    /// when this home has no such container.
    pub async fn exit_of(&self, name: &str) -> Result<Option<ExitRecord>> {
        Ok(self
            .find_owned_container(name)
            .await?
            .and_then(|c| Self::exit_from(&c.info)))
    }

    fn exit_from(i: &bollard::models::ContainerInspectResponse) -> Option<ExitRecord> {
        use bollard::models::ContainerStateStatusEnum as S;
        let s = i.state.as_ref()?;
        if !matches!(s.status, Some(S::EXITED) | Some(S::DEAD)) {
            return None;
        }
        // Docker's zero time: created, never started.
        if s.finished_at
            .as_deref()
            .is_none_or(|t| t.starts_with("0001-"))
        {
            return None;
        }
        Some(ExitRecord {
            exit_code: s.exit_code.unwrap_or(0),
            oom_killed: s.oom_killed.unwrap_or(false),
        })
    }

    fn endpoints_from(i: &bollard::models::ContainerInspectResponse) -> Endpoints {
        let mut ports = BTreeMap::new();
        if let Some(map) = i.network_settings.as_ref().and_then(|n| n.ports.as_ref()) {
            for (k, v) in map {
                let Some((port, proto)) = k.split_once('/') else {
                    continue;
                };
                if proto != "tcp" {
                    continue;
                }
                let (Ok(guest), Some(bindings)) = (port.parse::<u16>(), v) else {
                    continue;
                };
                if let Some(hp) = bindings
                    .iter()
                    .filter(|b| b.host_ip.as_deref().is_none_or(|ip| !ip.contains(':')))
                    .find_map(|b| b.host_port.as_deref()?.parse::<u16>().ok())
                {
                    ports.insert(guest, hp);
                }
            }
        }
        Endpoints {
            host: "127.0.0.1".into(),
            ports,
            container_id: i.id.clone(),
            ..Default::default()
        }
    }

    fn isolation_from(i: &bollard::models::ContainerInspectResponse) -> Isolation {
        match i.host_config.as_ref().and_then(|h| h.runtime.as_deref()) {
            Some("runsc") | Some(snapshot::WRAPPER_RUNTIME) => Isolation::Gvisor,
            _ => Isolation::Runc,
        }
    }

    fn instance_from(&self, name: &str, i: &bollard::models::ContainerInspectResponse) -> Instance {
        Instance {
            name: name.to_string(),
            backend: BackendKind::Container,
            status: Self::status_from(i),
            endpoints: Self::endpoints_from(i),
            isolation: Self::isolation_from(i),
            arch: None,
        }
    }

    fn published(i: &bollard::models::ContainerInspectResponse) -> Vec<u16> {
        i.host_config
            .as_ref()
            .and_then(|h| h.port_bindings.as_ref())
            .map(|m| {
                m.keys()
                    .filter_map(|k| k.split('/').next()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The engine's CPU count, or 0 when it does not say. The engine may be a
    /// VM (Docker Desktop, Colima) with fewer CPUs than the host.
    async fn engine_cpus(&self) -> i64 {
        let mut cached = self.engine_cpus.lock().await;
        if let Some(n) = *cached {
            return n;
        }
        let n = match self.docker.info().await {
            Ok(info) => info.ncpu.unwrap_or(0),
            Err(_) => return 0,
        };
        *cached = Some(n);
        n
    }

    /// Create (not start) a container, returning its engine container id and
    /// any newly written resolv.conf file key (for cleanup on failure/delete).
    /// `restore`: a memory checkpoint directory it restores on start instead
    /// of booting.
    #[allow(clippy::too_many_arguments)]
    async fn create(
        &self,
        name: &str,
        image: &str,
        spec: &StartSpec,
        base_labels: HashMap<String, String>,
        platform: Option<String>,
        restore: Option<&str>,
        egress_mode: CreateEgress,
    ) -> Result<CreatedContainer> {
        let runtime = self.group_runtime(spec).await?;
        let engine_cpus = self.engine_cpus().await;
        if let Some(arch) = spec.arch
            && arch != crate::Arch::host()
            && runtime == "runsc"
        {
            return Err(VmmError::invalid(format!(
                "{image} has no {} build and gVisor (runsc) cannot run a {} image under \
                 emulation; start it with the runc runtime (Python: runtime=\"runc\")",
                crate::Arch::host().oci(),
                arch.oci()
            )));
        }
        // gVisor Spaces run under the cua-runsc wrapper where the engine
        // has it, so they can be checkpointed with memory and restored.
        // A Space that keeps its files starts on plain runsc, whose root is on
        // the engine's disk (the wrapper's overlay is gone when the sandbox
        // exits); restoring a memory checkpoint needs the wrapper.
        // Asking to keep the files where the engine cannot is refused, not
        // quietly lost: a default start on such an engine runs as before.
        if spec.keep_files == Some(true)
            && runtime == "runsc"
            && restore.is_none()
            && !self.runsc_keeps_files().await
        {
            return Err(VmmError::invalid(
                "files: keep needs an engine whose runsc is registered with \
                 --overlay2=none --host-uds=create (`cua runtime doctor` shows how); \
                 this one loses a container Space's files when it stops",
            ));
        }
        let engine_runtime = if runtime == "runsc"
            && wants_wrapper(restore.is_some(), self.keeps_files(spec).await)
            && self.support().await.ok()
        {
            snapshot::WRAPPER_RUNTIME.to_string()
        } else {
            runtime
        };
        if restore.is_some() && engine_runtime != snapshot::WRAPPER_RUNTIME {
            return Err(VmmError::other(
                "this engine cannot restore memory checkpoints",
            ));
        }
        // An image without cua-spacesd gets one: its command runs under the
        // injected supervisor (as root; the supervisor drops to the image's
        // user for the command).
        let wrapped;
        let spec = match &spec.inject_spacesd {
            Some(_) => {
                let info = self.docker.inspect_image(image).await.map_err(engine_err)?;
                let run = run_config_of(info.config.as_ref());
                let mut s = spec.clone();
                s.command = Some(crate::inject::wrapper_command(
                    &run,
                    spec.command.as_deref(),
                ));
                wrapped = s;
                &wrapped
            }
            None => spec,
        };
        let mut body = create_body(name, image, spec, base_labels, engine_runtime);
        if spec.gpu.as_deref() == Some(crate::gpu::NVIDIA) && self.wsl_gpu().await {
            apply_wsl_gpu(&mut body);
        }
        // Keep all egress state in memory until `create_container_with_body`
        // wins creation, so a racing loser hitting HTTP 409 never reads or
        // clobbers a winner's egress policy, network settings, or resolv.conf.
        let (mut planned_kept, replaced) = match egress_mode {
            CreateEgress::Replace(carried) => (None, Some(carried)),
            CreateEgress::Fresh => (Some(egress::planned_kept(spec)), None),
            CreateEgress::Planned(kept) => (Some(kept), None),
        };
        let is_fresh = replaced.is_none();
        let (tree, net_settings, drops_raw, resolv_key_candidate) = match &planned_kept {
            None => (
                egress::tree_of(name)?,
                egress::settings(name)?,
                egress::policy_blocks(&spec.egress) || egress::blocks(name)?,
                replaced
                    .as_ref()
                    .and_then(|r| r.resolv_key.clone())
                    .unwrap_or_else(|| name.to_string()),
            ),
            Some(planned) => (
                egress::tree_of_from(name, planned.as_ref())?,
                egress::settings_from(planned.as_ref()),
                egress::secure()
                    || egress::policy_blocks(&spec.egress)
                    || planned
                        .as_ref()
                        .is_some_and(|k| egress::policy_blocks(&k.policy)),
                egress::resolv_key_for_fresh(
                    name,
                    spec.labels.get(LABEL_CREATE).map(String::as_str),
                ),
            ),
        };
        if let Some(carried) = &replaced {
            carried.apply(&mut body);
        }
        // Its own MAC, so egress rules can be keyed by it before it starts
        // ([`egress`]); no raw sockets under a policy that blocks anything.
        let mac = crate::egress::new_engine_mac()?;
        let networking = boxed(|| self.mac_config(name, &tree, &mac)).await?;
        let labels = body.labels.get_or_insert_with(Default::default);
        if networking.is_some() {
            labels.insert(egress::LABEL_MAC.into(), mac.clone());
            if let Some(Some(k)) = planned_kept.as_mut() {
                k.mac = Some(mac.clone());
            }
        } else {
            // Not the replaced container's.
            labels.remove(egress::LABEL_MAC);
        }
        body.networking_config = networking;
        if drops_raw && let Some(hc) = body.host_config.as_mut() {
            hc.cap_drop = Some(vec!["NET_RAW".into()]);
        }
        // Its own resolv.conf: a user-defined network's embedded resolver
        // (127.0.0.11) is out of reach under gVisor ([`egress`]).
        let mut written_resolv: Option<egress::ResolvGuard> = None;
        if let Some((bind, servers)) =
            boxed(|| self.prepare_resolv_for(&resolv_key_candidate, net_settings.as_ref())).await?
        {
            written_resolv = Some(egress::ResolvGuard::new(
                self.helper(),
                resolv_key_candidate,
                is_fresh,
            ));
            if let Some(hc) = body.host_config.as_mut() {
                hc.binds.get_or_insert_with(Vec::new).push(bind);
                hc.dns = Some(servers.iter().map(|s| s.to_string()).collect());
            }
        }
        if self.forwards_ports_by_number()
            && let Some(hc) = body.host_config.as_mut()
            && let Some(bindings) = hc.port_bindings.as_mut()
            && let Err(e) = pick_host_ports(bindings)
        {
            if let Some(g) = written_resolv.as_mut() {
                g.cleanup_now().await;
            }
            return Err(e);
        }
        if let Some(hc) = body.host_config.as_mut() {
            if let Some(dir) = restore {
                hc.annotations = Some(HashMap::from([(
                    snapshot::ANNOTATION_RESTORE.to_string(),
                    dir.to_string(),
                )]));
            }
            hc.nano_cpus = hc.nano_cpus.map(|n| {
                let capped = cap_nano_cpus(n, engine_cpus);
                if capped != n {
                    tracing::info!(
                        container = name,
                        requested_cpus = spec.cpus,
                        engine_cpus,
                        "the engine has fewer CPUs than requested; the container may use all of them"
                    );
                }
                capped
            });
        }
        let container_name = replaced
            .as_ref()
            .map_or(name, |r| r.container_name.as_str());
        let resp_id = match self
            .create_container_with_body(container_name, platform, body)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                if let Some(g) = written_resolv.as_mut() {
                    g.cleanup_now().await;
                }
                return Err(e);
            }
        };
        let target = resp_id.as_str();
        let mut wrote_egress = false;
        if let Some(planned) = planned_kept {
            match planned {
                Some(ref k) => {
                    if let Err(e) = egress::keep(name, k) {
                        if let Some(g) = written_resolv.as_mut() {
                            g.cleanup_now().await;
                        }
                        self.remove_force(target).await;
                        return Err(e);
                    }
                    wrote_egress = true;
                }
                None => egress::forget(name),
            }
        }
        if let Some(binary) = &spec.inject_spacesd
            && let Err(e) = self.upload_spacesd(target, binary).await
        {
            if wrote_egress {
                egress::forget(name);
            }
            if let Some(g) = written_resolv.as_mut() {
                g.cleanup_now().await;
            }
            self.remove_force(target).await;
            return Err(e);
        }
        let resolv_key = written_resolv
            .as_mut()
            .and_then(egress::ResolvGuard::disarm);
        Ok(CreatedContainer {
            id: resp_id,
            mac,
            resolv_key,
        })
    }

    /// Sends `POST /containers/create` for `name` under [`crate::cleanup::complete_or_undo`],
    /// mapping HTTP 409 to [`VmmError::AlreadyExists`] and removing by container
    /// id (never by name) if the caller drops the future mid-request. The id
    /// returned is never empty.
    async fn create_container_with_body(
        &self,
        name: &str,
        platform: Option<String>,
        body: ContainerCreateBody,
    ) -> Result<String> {
        let opts = CreateContainerOptions {
            name: Some(name.to_string()),
            platform: platform.unwrap_or_default(),
        };
        let docker = self.docker.clone();
        let undo_docker = self.docker.clone();
        let resp = crate::cleanup::complete_or_undo(
            async move { docker.create_container(Some(opts), body).await },
            move |resp| async move {
                if resp.id.is_empty() {
                    return;
                }
                let _ = undo_docker
                    .remove_container(
                        &resp.id,
                        Some(RemoveContainerOptions {
                            force: true,
                            v: true,
                            ..Default::default()
                        }),
                    )
                    .await;
            },
        )
        .await
        .map_err(|e| {
            if is_conflict(&e) {
                VmmError::AlreadyExists(name.to_string())
            } else {
                engine_err(e)
            }
        })?;
        created_id(name, resp)
    }

    /// Puts the static cua-spacesd into container `name` (created, not yet
    /// started) at [`crate::inject::GUEST_PATH`].
    async fn upload_spacesd(&self, name: &str, binary: &std::path::Path) -> Result<()> {
        let binary = binary.to_path_buf();
        let tar = tokio::task::spawn_blocking(move || crate::inject::layer_tar(&binary))
            .await
            .map_err(|e| VmmError::other(e.to_string()))??;
        let opts = bollard::query_parameters::UploadToContainerOptions {
            path: "/".into(),
            ..Default::default()
        };
        self.docker
            .upload_to_container(
                name,
                Some(opts),
                bollard::body_full(bytes::Bytes::from(tar)),
            )
            .await
            .map_err(engine_err)
    }

    /// Removes the image container `image_id` ran on when it is an untagged
    /// checkpoint or fork-source image this backend wrote (a deleted
    /// checkpoint a fork kept alive). Best effort: an image another
    /// container still uses is refused by the engine and stays.
    async fn drop_orphaned_image(&self, image_id: &str) {
        let Ok(img) = self.docker.inspect_image(image_id).await else {
            return;
        };
        let tagless = img.repo_tags.as_ref().is_none_or(|t| t.is_empty());
        let labels = img.config.and_then(|c| c.labels).unwrap_or_default();
        let ours = labels.get(LABEL_MANAGED).is_some_and(|v| v == "true")
            && matches!(
                labels.get(LABEL_KIND).map(String::as_str),
                Some("checkpoint" | "intermediate")
            )
            && labels.get(LABEL_HOME).is_none_or(|h| *h == home_tag());
        if tagless && ours {
            let _ = self
                .docker
                .remove_image(
                    image_id,
                    None::<bollard::query_parameters::RemoveImageOptions>,
                    None,
                )
                .await;
        }
    }

    /// Removes container `id`, ignoring errors.
    /// Removes container `id` and its anonymous volumes. Whether it is gone.
    async fn remove_force(&self, id: &str) -> bool {
        let opts = RemoveContainerOptions {
            force: true,
            v: true,
            ..Default::default()
        };
        match self.docker.remove_container(id, Some(opts)).await {
            Ok(()) => true,
            Err(e) if is_not_found(&e) => true,
            Err(e) => {
                tracing::warn!(container = id, error = %e, "could not remove a container");
                false
            }
        }
    }

    /// Removes the container a start of `name` made and gave up on, then its
    /// network rules: never while it may still run, so one the engine did not
    /// remove keeps them.
    async fn discard_created(&self, name: &str, created: &CreatedContainer) {
        if self.remove_force(&created.id).await {
            self.unpolice(name, Some(&created.mac), created.resolv_key.as_deref())
                .await;
        }
    }

    /// Commit a container to `repo:tag`.
    async fn commit(&self, container: &str, repo: &str, tag: &str, pause: bool) -> Result<String> {
        let id = self
            .bulk_docker()
            .commit_container(
                commit_options(container, repo, tag, pause),
                bollard::models::ContainerConfig::default(),
            )
            .await
            .map_err(|e| bulk_err("commit checkpoint", e))?;
        Ok(id.id)
    }

    fn platform_for(spec: &StartSpec) -> Option<String> {
        spec.arch.map(|a| format!("linux/{}", a.oci()))
    }

    /// Stream the running container's rootfs out via exec `tar` and import it
    /// as `cua-vmm/checkpoint:<tag>`, re-applying the container config.
    async fn export_import(
        &self,
        name: &str,
        i: &bollard::models::ContainerInspectResponse,
        tag: &str,
    ) -> Result<()> {
        self.export_import_as(name, CKPT_REPO, tag, config_changes(i.config.as_ref()))
            .await
    }

    /// Imports the running container `name`'s rootfs as `repo:tag`, with
    /// `changes` (Dockerfile instructions: `ENV k="v"`, `ENTRYPOINT [..]`,
    /// `CMD [..]`, `WORKDIR`, `USER`, `EXPOSE`) as its image config. The
    /// rootfs is streamed out through exec (`tar`), so it includes writes
    /// gVisor keeps in its own overlay. Image builds use this with the base
    /// image's config plus the build's environment and ports.
    pub async fn import_rootfs(
        &self,
        name: &str,
        repo: &str,
        tag: &str,
        changes: Vec<String>,
    ) -> Result<()> {
        self.export_import_as(name, repo, tag, changes).await
    }

    async fn export_import_as(
        &self,
        name: &str,
        repo: &str,
        tag: &str,
        changes: Vec<String>,
    ) -> Result<()> {
        let mut changes = changes;
        changes.push(managed_label_change(repo, tag));
        let exec = self.exec_handle(name);
        let script = "cd / && exec tar -cf - $(ls -A / | grep -vxE 'proc|sys|dev')";
        let (stream, exec_id) = exec.stream_stdout(script).await?;
        // Without a name: the engine takes whatever arrives for the whole
        // archive, so it is named only once `tar` says it was.
        let opts = CreateImageOptions {
            from_src: Some("-".into()),
            changes,
            ..Default::default()
        };
        let body = bollard::body_try_stream(stream);
        let bulk = self.bulk_docker();
        let mut progress = bulk.create_image(Some(opts), Some(body), None);
        let mut image = None;
        while let Some(item) = progress.next().await {
            let item = item.map_err(|e| bulk_err(&format!("import checkpoint {tag}"), e))?;
            image = item.status.as_deref().and_then(imported_image).or(image);
        }
        let image = image.ok_or_else(|| {
            VmmError::Engine(format!(
                "import checkpoint {tag}: the engine did not say which image it made"
            ))
        })?;
        let named = async {
            let code = self
                .docker
                .inspect_exec(&exec_id)
                .await
                .map_err(engine_err)?
                .exit_code
                .unwrap_or(-1);
            // GNU tar exits 1 for "file changed as we read it"; the archive is still valid.
            if code != 0 && code != 1 {
                return Err(VmmError::other(format!(
                    "rootfs export of '{name}' failed: tar exited {code}"
                )));
            }
            let as_checkpoint = bollard::query_parameters::TagImageOptions {
                repo: Some(repo.into()),
                tag: Some(tag.into()),
            };
            self.docker
                .tag_image(&image, Some(as_checkpoint))
                .await
                .map_err(engine_err)
        }
        .await;
        if named.is_err() {
            let _ = self
                .docker
                .remove_image(
                    &image,
                    None::<bollard::query_parameters::RemoveImageOptions>,
                    None,
                )
                .await;
        }
        named
    }

    /// The engine client for requests that move a whole rootfs (checkpoint
    /// commit/import). bollard's 120 s request timeout covers the entire
    /// import, which the engine answers only once it has read the archive,
    /// so a multi-GB rootfs hit it. Budget: [`bulk_timeout`].
    fn bulk_docker(&self) -> Docker {
        self.docker.clone().with_timeout(bulk_timeout())
    }

    /// An exec handle for a running container.
    pub fn exec_handle(&self, name: &str) -> DockerExec {
        DockerExec {
            docker: self.docker.clone(),
            container: name.to_string(),
        }
    }
}

/// The request that commits `container` to `repo:tag`.
fn commit_options(container: &str, repo: &str, tag: &str, pause: bool) -> CommitContainerOptions {
    CommitContainerOptions {
        container: Some(container.to_string()),
        repo: Some(repo.to_string()),
        tag: Some(tag.to_string()),
        pause,
        changes: Some(managed_label_change(repo, tag)),
        ..Default::default()
    }
}

/// Whether a container has never been started (a fork waiting for its
/// first start).
fn never_started(i: &bollard::models::ContainerInspectResponse) -> bool {
    i.state
        .as_ref()
        .and_then(|s| s.started_at.as_deref())
        .is_none_or(|t| t.starts_with("0001-"))
}

/// The memory checkpoint a container restores when it starts.
fn restore_dir(i: &bollard::models::ContainerInspectResponse) -> Option<String> {
    i.host_config
        .as_ref()?
        .annotations
        .as_ref()?
        .get(snapshot::ANNOTATION_RESTORE)
        .cloned()
}

/// Split `repo[:tag]` (digest refs keep the digest in `from_image`).
fn split_tag(reference: &str) -> (String, String) {
    if reference.contains('@') {
        return (reference.to_string(), String::new());
    }
    match reference.rsplit_once(':') {
        Some((repo, tag)) if !tag.contains('/') => (repo.to_string(), tag.to_string()),
        _ => (reference.to_string(), "latest".to_string()),
    }
}

/// The last `tail` lines of container `id`'s console (its stdout and
/// stderr) on the engine at `endpoint`. `Ok(None)` when that engine has no
/// such container, so the caller can ask the next engine.
pub async fn console_log(endpoint: &str, id: &str, tail: u32) -> Result<Option<String>> {
    let docker = connect_uri(endpoint).await?;
    let opts = bollard::query_parameters::LogsOptionsBuilder::default()
        .stdout(true)
        .stderr(true)
        .tail(&tail.to_string())
        .build();
    let mut stream = docker.logs(id, Some(opts));
    let mut out: Vec<u8> = Vec::new();
    while let Some(item) = stream.next().await {
        match item {
            Ok(chunk) => out.extend_from_slice(&chunk.into_bytes()),
            Err(e) if is_not_found(&e) => return Ok(None),
            Err(e) => return Err(VmmError::Engine(format!("logs of {id}: {e}"))),
        }
    }
    Ok(Some(String::from_utf8_lossy(&out).into_owned()))
}

fn connect_uri_once(uri: &str) -> std::result::Result<Docker, bollard::errors::Error> {
    let v = bollard::API_DEFAULT_VERSION;
    if uri.starts_with("unix://") || uri.starts_with("npipe://") || uri.starts_with('/') {
        Docker::connect_with_socket(uri, ENGINE_TIMEOUT.as_secs(), v)
    } else {
        Docker::connect_with_http(uri, ENGINE_TIMEOUT.as_secs(), v)
    }
}

/// How long a request to an engine may take ([`bulk_timeout`] for a rootfs).
const ENGINE_TIMEOUT: Duration = Duration::from_secs(120);

/// An engine client that gets a connection of its own from `open` for every
/// request. `open` decides whether its server may be spoken to: when it fails,
/// nothing was sent. (bollard's own pipe client asks nobody who serves the pipe.)
#[cfg(any(windows, test))]
fn connect_each<F, Fut, S>(open: F) -> std::result::Result<Docker, bollard::errors::Error>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = std::io::Result<S>> + Send + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
{
    let transport = move |mut req: bollard::BollardRequest| {
        let stream = open();
        async move {
            let stream = hyper_util::rt::TokioIo::new(stream.await?);
            let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
                .title_case_headers(true)
                .handshake(stream)
                .await?;
            // Carries the bodies, and an exec's stream once it is upgraded.
            tokio::spawn(conn.with_upgrades());
            let path = req.uri().path_and_query().cloned();
            *req.uri_mut() = path.map(Into::into).unwrap_or_default();
            req.headers_mut().insert(
                hyper::header::HOST,
                hyper::header::HeaderValue::from_static("localhost"),
            );
            Ok(sender.send_request(req).await?)
        }
    };
    Docker::connect_with_custom_transport(
        transport,
        Some("http://localhost"),
        ENGINE_TIMEOUT.as_secs(),
        bollard::API_DEFAULT_VERSION,
    )
}

/// The engine at `pipe`, one of Cua's own: every connection is checked to be
/// served by this account before anything is sent on it.
#[cfg(windows)]
async fn connect_engine_pipe(pipe: String) -> Result<Docker> {
    use crate::winpipe::open_verified;
    // Say what is wrong now rather than on the first request.
    open_verified(&pipe, Duration::from_secs(2))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => VmmError::PermissionDenied(e.to_string()),
            std::io::ErrorKind::NotFound => VmmError::Engine(format!("Socket not found: {pipe}")),
            _ => VmmError::Engine(format!("{pipe}: {e}")),
        })?;
    connect_each(move || {
        let pipe = pipe.clone();
        async move { open_verified(&pipe, ENGINE_TIMEOUT).await }
    })
    .map_err(engine_err)
}

async fn connect_uri(uri: &str) -> Result<Docker> {
    if !(uri.starts_with("unix://")
        || uri.starts_with("npipe://")
        || uri.starts_with('/')
        || uri.starts_with("tcp://")
        || uri.starts_with("http://"))
    {
        return Err(VmmError::invalid(format!(
            "unsupported engine endpoint '{uri}'"
        )));
    }
    #[cfg(windows)]
    if let Some(pipe) = crate::winpipe::engine_pipe(uri) {
        return connect_engine_pipe(pipe).await;
    }
    // Docker Desktop's pipe has one listening instance at a time: a client
    // that opens it in the same instant as another gets ERROR_PIPE_BUSY, which
    // bollard reports as "Socket not found" (CUA-1523). The pipe is there:
    // ask again a moment later.
    let mut tries = 0;
    loop {
        match connect_uri_once(uri) {
            Err(bollard::errors::Error::SocketNotFoundError(_))
                if cfg!(windows) && uri.starts_with("npipe://") && tries < 40 =>
            {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            r => return r.map_err(engine_err),
        }
    }
}

enum CreateEgress {
    /// Replacing a stopped container ([`rebind`]): the sandbox's egress record is
    /// read, and stays that of the container it replaces.
    Replace(rebind::Carried),
    /// Fresh container create: compute egress in memory and persist only after
    /// `create_container_with_body` succeeds.
    Fresh,
    /// A fork: [`CreateEgress::Fresh`] with its source's record.
    Planned(Option<egress::Kept>),
}

struct CreatedContainer {
    id: String,
    /// The MAC address it was given.
    mac: String,
    resolv_key: Option<String>,
}

#[async_trait]
impl Runtime for ContainerRuntime {
    fn kind(&self) -> BackendKind {
        BackendKind::Container
    }

    /// Pull the image and tag it `cua-vmm/base:<base_name>`.
    async fn ensure_base(&self, image: &ImageSource, base_name: &str) -> Result<CheckpointInfo> {
        validate_name(base_name)?;
        let ImageSource::Oci { reference } = image else {
            return Err(VmmError::invalid("container bases must be OCI references"));
        };
        let tagged = format!("{BASE_REPO}:{base_name}");
        if self.docker.inspect_image(&tagged).await.is_err() {
            self.ensure_image(reference, None).await?;
            let opts = TagImageOptions {
                repo: Some(BASE_REPO.into()),
                tag: Some(base_name.into()),
            };
            self.docker
                .tag_image(reference, Some(opts))
                .await
                .map_err(engine_err)?;
        }
        Ok(CheckpointInfo::now(
            base_name,
            BackendKind::Container,
            Some(reference.clone()),
        ))
    }

    async fn start(&self, spec: &StartSpec) -> Result<Instance> {
        validate_name(&spec.name)?;
        crate::types::reject_restricted_network(BackendKind::Container, spec)?;
        crate::egress::check(BackendKind::Container, &spec.egress)?;
        crate::types::check_mounts(BackendKind::Container, &spec.mounts)?;
        crate::filetable::admit("a container")?;
        crate::types::reject_gpu(BackendKind::Container, spec, &[crate::gpu::NVIDIA])?;
        if spec.gpu.is_some() {
            let runtime = self.group_runtime(spec).await?;
            let label = if runtime == "runsc" {
                "gvisor"
            } else {
                "container"
            };
            self.gpu_support_for(label)
                .await
                .pick(crate::gpu::NVIDIA)
                .map_err(VmmError::invalid)?;
        }
        // Refuse a sidecar group gVisor cannot run before anything is
        // pulled or created.
        self.group_runtime(spec).await?;
        // The name may be taken by a container this home did not create: it
        // is never started, rebuilt or policed as if it were a sandbox.
        let existing = match self.inspect_named(&spec.name).await? {
            Some(i) => Some(Self::owned(&spec.name, i).ok_or_else(|| match spec.image {
                ImageSource::Existing => VmmError::NotFound(spec.name.clone()),
                _ => VmmError::AlreadyExists(spec.name.clone()),
            })?),
            None => None,
        };
        let existing_before = existing.is_some();
        if let Some(OwnedContainer { info: ref i, .. }) = existing
            && let Some(want) = spec.labels.get(LABEL_CREATE).filter(|v| !v.is_empty())
        {
            let got = i
                .config
                .as_ref()
                .and_then(|c| c.labels.as_ref())
                .and_then(|l| l.get(LABEL_CREATE));
            if got != Some(want) {
                return Err(VmmError::AlreadyExists(spec.name.clone()));
            }
        }
        // The policy and network settings for an existing container: kept ones
        // win (`set_egress` changed them since). A container kept from before
        // network settings takes the spec's. For a fresh create (`existing` is
        // `None`), on-disk egress is updated only inside `self.create` after
        // Docker accepts the container (HTTP 201), so a racing loser hitting
        // HTTP 409 never deletes or overwrites a winner's entry.
        if existing_before {
            match egress::kept(&spec.name)? {
                Some(k) => {
                    if k.network.is_none() && spec.network.is_some() {
                        egress::keep(
                            &spec.name,
                            &egress::Kept {
                                network: spec.network.clone(),
                                tree: k.tree.clone().or_else(|| spec.tree.clone()),
                                ..k
                            },
                        )?;
                    }
                }
                None if spec.egress.is_empty() && spec.network.is_none() => {}
                None => egress::keep(
                    &spec.name,
                    &egress::Kept {
                        policy: spec.egress.clone(),
                        mac: None,
                        table: None,
                        network: spec.network.clone(),
                        tree: spec.tree.clone(),
                        drop_labels: vec![],
                    },
                )?,
            }
        }
        // A memory restore about to happen: (the token its cua-spacesd
        // accepts, the Space's own token, the checkpoint directory).
        let mut restored: Option<(Option<String>, Option<String>, String)> = None;
        // A golden checkpoint to record once this cold start is ready.
        let mut record_golden: Option<(snapshot::GoldenPlan, String)> = None;
        // `id`: the container this start verified or created. Everything below
        // is sent to it, never to the name.
        let (id, info) = match existing {
            Some(OwnedContainer {
                mut id,
                info: mut i,
            }) => {
                // A fork that never ran takes this start's environment (its
                // own token) and ports; a memory fork restores now.
                let forked = i
                    .config
                    .as_ref()
                    .and_then(|c| c.labels.as_ref())
                    .is_some_and(|l| l.contains_key("cua.vmm.source"));
                if forked && never_started(&i) {
                    let env = i
                        .config
                        .as_ref()
                        .and_then(|c| c.env.clone())
                        .unwrap_or_default();
                    let merged = snapshot::merge_env(&env, &spec.env);
                    if let Some(dir) = restore_dir(&i) {
                        restored =
                            Some((snapshot::token_of(&env), snapshot::token_of(&merged), dir));
                    }
                    let have = Self::published(&i);
                    if merged != env || spec.ports.iter().any(|p| !have.contains(p)) {
                        id = boxed(|| self.recreate(&spec.name, &id, &i, merged, &spec.ports))
                            .await?;
                        i = self
                            .inspect(&id)
                            .await?
                            .ok_or_else(|| VmmError::NotFound(spec.name.clone()))?;
                    }
                }
                let st = Self::status_from(&i);
                if st == Status::Paused {
                    self.docker
                        .unpause_container(&id)
                        .await
                        .map_err(engine_err)?;
                } else if st != Status::Running {
                    let have = Self::published(&i);
                    // Port bindings (and the MAC and capabilities an egress
                    // policy needs) are fixed at create time: another
                    // container takes over its files ([`rebind`]).
                    let mut replace = spec.ports.iter().any(|p| !have.contains(p))
                        || self.needs_recreate(&spec.name, &i)?;
                    if !replace && let Err(e) = self.start_policed(&spec.name, &id).await {
                        // So are host ports chosen by number: one was taken
                        // while it was stopped. (A memory restore is not in
                        // the files; it keeps its container and the error.)
                        if restored.is_some() || !is_port_conflict(&e.to_string()) {
                            return Err(e);
                        }
                        tracing::info!(name = spec.name, error = %e, "host port taken while stopped; moving to new ones");
                        replace = true;
                    }
                    if replace {
                        id = boxed(|| self.replace_stopped(spec, &id)).await?;
                    }
                }
                let info = self
                    .inspect(&id)
                    .await?
                    .ok_or_else(|| VmmError::NotFound(spec.name.clone()))?;
                (id, info)
            }
            None => {
                let ImageSource::Oci { reference } = &spec.image else {
                    return match spec.image {
                        ImageSource::Existing => Err(VmmError::NotFound(spec.name.clone())),
                        _ => Err(VmmError::invalid(
                            "the container backend runs OCI images, not disk files",
                        )),
                    };
                };
                let platform = Self::platform_for(spec);
                let creds = spec.bound_registry_auth();
                self.ensure_image_sized(
                    reference,
                    platform.as_deref(),
                    creds.as_ref(),
                    &spec.pull_layers,
                )
                .await?;
                // Pull sidecar images before anything is created, so a bad
                // sidecar ref leaves nothing behind.
                for sc in &spec.sidecars {
                    self.ensure_image_with(&sc.image, platform.as_deref(), creds.as_ref())
                        .await?;
                }
                crate::progress::report(crate::progress::Progress::phase(
                    crate::progress::Phase::Creating,
                ));
                // A warm-pool member's token (its pool secret) goes into a
                // file instead of the environment: the environment is fixed
                // for the container's life, and the Space that claims it
                // must keep its own token across restarts.
                let original = spec;
                let (spec, secret) = pool_member_spec(spec)?;
                let spec = spec.as_ref();
                // Warm: restore this configuration's golden checkpoint.
                let plan = boxed(|| self.golden_plan(original, reference)).await;
                if let Some(rec) = plan.as_ref().and_then(|p| p.record.as_ref()) {
                    match boxed(|| {
                        self.start_warm(spec, reference, platform.clone(), rec, secret.as_deref())
                    })
                    .await
                    {
                        Ok(inst) => return Ok(inst),
                        Err(e @ VmmError::AlreadyExists(_)) => return Err(e),
                        Err(e) => {
                            // A checkpoint this engine cannot restore any more
                            // (a new runsc, a changed kernel): drop it, boot cold.
                            // `start_warm` already removed the container id it created.
                            tracing::warn!(name = spec.name, error = %e, "golden checkpoint did not restore; booting cold");
                            self.drop_golden(rec).await;
                        }
                    }
                }
                record_golden = plan
                    .filter(|p| p.record.is_none())
                    .map(|p| (p, reference.clone()));
                // A host port picked for a published port can be taken
                // inside the engine's machine by the time the container
                // starts (the built-in runtime picks numbers on the Mac):
                // start again with new ones.
                let mut attempt = 0;
                let id = loop {
                    attempt += 1;
                    let created = boxed(|| {
                        self.create(
                            &spec.name,
                            reference,
                            spec,
                            HashMap::new(),
                            platform.clone(),
                            None,
                            CreateEgress::Fresh,
                        )
                    })
                    .await?;
                    let target = created.id.as_str();
                    if let Some(secret) = &secret
                        && let Err(e) = self.write_token_file(target, secret).await
                    {
                        self.discard_created(&spec.name, &created).await;
                        return Err(e);
                    }
                    crate::progress::report(crate::progress::Progress::phase(
                        crate::progress::Phase::Booting,
                    ));
                    match boxed(|| self.start_policed(&spec.name, target)).await {
                        Ok(()) => break created.id,
                        Err(e) => {
                            self.discard_created(&spec.name, &created).await;
                            let msg = e.to_string();
                            if attempt < PORT_CONFLICT_ATTEMPTS && is_port_conflict(&msg) {
                                tracing::info!(name = spec.name, attempt, error = %msg, "host port taken; starting with new ones");
                                continue;
                            }
                            return Err(e);
                        }
                    }
                };
                let info = self
                    .inspect(&id)
                    .await?
                    .ok_or_else(|| VmmError::NotFound(spec.name.clone()))?;
                (id, info)
            }
        };
        let inst = self.instance_from(&spec.name, &info);
        if inst.status != Status::Running {
            return Err(VmmError::other(format!(
                "container '{}' exited right after start (status {:?})",
                spec.name, inst.status
            )));
        }
        if let Some((auth, token, dir)) = restored {
            let spacesd = inst
                .endpoints
                .host_port(snapshot::SPACESD_PORT)
                .map(|p| format!("http://{}:{p}", inst.endpoints.host));
            if let Err(e) = boxed(|| {
                snapshot::give_identity(&self.docker, &spec.name, &id, spacesd, auth, token)
            })
            .await
            {
                // A clone must never run on with its source's identity.
                let _ = self
                    .docker
                    .kill_container(&id, None::<bollard::query_parameters::KillContainerOptions>)
                    .await;
                return Err(e);
            }
            if dir.contains("/fork-") {
                // Its private checkpoint is loaded (open files stay readable).
                let helper = self.helper();
                tokio::spawn(async move {
                    let _ = helper.remove(&[&dir]).await;
                });
            }
        }
        // Sidecars join the sandbox's network namespace and start before
        // readiness is checked (a probe may target a sidecar's port).
        if let Err(e) = boxed(|| self.ensure_sidecars(spec)).await {
            if !existing_before {
                if let Some(id) = spec.labels.get(LABEL_CREATE).filter(|v| !v.is_empty()) {
                    let _ = boxed(|| self.delete_if_owned(&spec.name, id)).await;
                } else {
                    let _ = boxed(|| self.delete(&spec.name)).await;
                }
            }
            return Err(e);
        }
        if !spec.probes.is_empty() {
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::WaitingForServices,
            ));
        }
        boxed(|| {
            self.wait_probes(
                &spec.name,
                &id,
                &inst.endpoints,
                &spec.probes,
                spec.ready_timeout,
            )
        })
        .await?;
        if let Some((plan, reference)) = record_golden {
            boxed(|| self.spawn_golden(spec, &reference, plan)).await;
        }
        Ok(inst)
    }

    async fn stop(&self, name: &str) -> Result<()> {
        let OwnedContainer { id, .. } = self.verify_owned_container(name).await?;
        for sc in self.sidecar_ids(name, None).await? {
            let opts = StopContainerOptions {
                t: Some(self.cfg.stop_timeout),
                signal: None,
            };
            let _ = self.docker.stop_container(&sc, Some(opts)).await;
        }
        let opts = StopContainerOptions {
            t: Some(self.cfg.stop_timeout),
            signal: None,
        };
        match self.docker.stop_container(&id, Some(opts)).await {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Err(VmmError::NotFound(name.into())),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(e) => Err(engine_err(e)),
        }
    }

    async fn suspend(&self, name: &str) -> Result<()> {
        let OwnedContainer { id, .. } = self.verify_owned_container(name).await?;
        self.docker.pause_container(&id).await.map_err(engine_err)?;
        for sc in self.sidecar_ids(name, None).await? {
            let _ = self.docker.pause_container(&sc).await;
        }
        Ok(())
    }

    /// Unpauses a paused container, or starts a stopped one again (a
    /// `docker stop`, an engine restart), then its sidecars, which join its
    /// network namespace and so start after it.
    async fn resume(&self, name: &str) -> Result<Instance> {
        let OwnedContainer { id, info: before } = self.verify_owned_container(name).await?;
        if Self::status_from(&before) == Status::Stopped {
            if self.needs_recreate(name, &before)? {
                // Recreating it would drop its writable layer: never done for you.
                return Err(VmmError::invalid(format!(
                    "{name} was made before its network settings, so it can start only on the \
                     network it had. Joining the secure network means recreating it, and its \
                     files would be lost: turn Secure Spaces off (`cua experiments disable \
                     secure-spaces`) to keep using it as it is, or copy what you need out \
                     (`cua sandbox cp`) and delete it"
                )));
            }
            self.start_policed(name, &id).await?;
            for sc in self.sidecar_ids(name, None).await? {
                let _ = self.docker.start_container(&sc, None).await;
            }
        } else {
            self.docker
                .unpause_container(&id)
                .await
                .map_err(engine_err)?;
            for sc in self.sidecar_ids(name, None).await? {
                let _ = self.docker.unpause_container(&sc).await;
            }
        }
        let i = self
            .inspect(&id)
            .await?
            .ok_or_else(|| VmmError::NotFound(name.into()))?;
        Ok(self.instance_from(name, &i))
    }

    /// `source` is a container, a checkpoint or a base. The new container is
    /// created (stopped) with the source's config and runtime.
    async fn fork(&self, source: &str, new_name: &str) -> Result<()> {
        self.fork_with(source, new_name, false).await
    }

    async fn fork_apart(&self, source: &str, new_name: &str) -> Result<()> {
        self.fork_with(source, new_name, true).await
    }

    /// Snapshot the container filesystem to `cua-vmm/checkpoint:<checkpoint>`.
    ///
    /// runc: `docker commit`. gVisor: runsc keeps rootfs writes in its own
    /// sandbox overlay (`--overlay2=root:self`), which `docker commit` cannot
    /// see, so the rootfs is streamed out through exec (`tar`) and imported as
    /// a single-layer image carrying the original config.
    async fn checkpoint(&self, name: &str, checkpoint: &str) -> Result<CheckpointInfo> {
        validate_name(checkpoint)?;
        let OwnedContainer { id, info: i } = self.verify_owned_container(name).await?;
        // Forks of the checkpoint inherit the policy.
        egress::keep_for_checkpoint(name, checkpoint)?;
        if Self::under_wrapper(&i)
            && Self::status_from(&i) == Status::Running
            && self.support().await.ok()
        {
            // Memory and the root overlay, in well under a second.
            let mut rec = self
                .mem_checkpoint(name, &i, &format!("ckpt-{checkpoint}"))
                .await?;
            rec.name = checkpoint.to_string();
            snapshot::write_record("checkpoints", &rec)?;
        } else if self.needs_rootfs_stream(&i).await {
            self.export_import(&id, &i, checkpoint).await?;
        } else {
            self.commit(&id, CKPT_REPO, checkpoint, true).await?;
        }
        Ok(CheckpointInfo::now(
            checkpoint,
            BackendKind::Container,
            Some(name.into()),
        ))
    }

    fn keeps_prepared(&self) -> bool {
        true
    }

    async fn save_prepared(&self, name: &str, tag: &str) -> Result<Option<ImageSource>> {
        validate_name(tag)?;
        let OwnedContainer { id, info: i } = self.verify_owned_container(name).await?;
        // The root filesystem as it is now. Under the wrapper gVisor keeps its
        // writes in its own overlay, which a commit cannot see: the rootfs is
        // streamed out ([`Self::needs_rootfs_stream`]).
        if self.needs_rootfs_stream(&i).await {
            self.export_import_as(&id, PREPARED_REPO, tag, config_changes(i.config.as_ref()))
                .await?;
        } else {
            self.commit(&id, PREPARED_REPO, tag, true).await?;
        }
        Ok(Some(ImageSource::oci(format!("{PREPARED_REPO}:{tag}"))))
    }

    async fn find_prepared(&self, tag: &str) -> Result<Option<ImageSource>> {
        let image = format!("{PREPARED_REPO}:{tag}");
        Ok(self
            .docker
            .inspect_image(&image)
            .await
            .ok()
            .map(|_| ImageSource::oci(image)))
    }

    async fn drop_prepared(&self, tag: &str) -> Result<()> {
        let image = format!("{PREPARED_REPO}:{tag}");
        match self
            .docker
            .remove_image(
                &image,
                Some(bollard::query_parameters::RemoveImageOptions {
                    force: true,
                    ..Default::default()
                }),
                None,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(engine_err(e)),
        }
    }

    async fn delete_checkpoint(&self, checkpoint: &str) -> Result<()> {
        // It names record files, one of which says what the engine's root
        // helper removes.
        validate_name(checkpoint).map_err(|_| VmmError::NotFound(checkpoint.into()))?;
        let rec = snapshot::read_record("checkpoints", checkpoint);
        if let Some(rec) = rec.as_ref().filter(|r| r.engine == self.endpoint.uri)
            && let Some(fork) = self.pending_fork(checkpoint, &rec.dir).await?
        {
            return Err(VmmError::invalid(format!(
                "checkpoint '{checkpoint}' is still needed by fork '{fork}', which has not \
                 started yet; start or delete it first"
            )));
        }
        egress::forget_checkpoint(checkpoint);
        if let Some(rec) = rec {
            if rec.engine == self.endpoint.uri {
                self.helper().ensure().await?;
                self.helper().remove(&[&rec.dir]).await?;
            }
            snapshot::remove_record("checkpoints", checkpoint);
            return Ok(());
        }
        let image = format!("{CKPT_REPO}:{checkpoint}");
        match self
            .docker
            .remove_image(
                &image,
                None::<bollard::query_parameters::RemoveImageOptions>,
                None,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if is_not_found(&e) => Err(VmmError::NotFound(image)),
            // Forks made from the checkpoint still run on its image ("must
            // be forced"): forced removal only untags it. The layers stay
            // for those containers and go with the last of them
            // ([`Self::drop_orphaned_image`]).
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 409, ..
            }) => {
                self.docker
                    .remove_image(
                        &image,
                        Some(bollard::query_parameters::RemoveImageOptions {
                            force: true,
                            noprune: true,
                            ..Default::default()
                        }),
                        None,
                    )
                    .await
                    .map_err(engine_err)?;
                Ok(())
            }
            Err(e) => Err(engine_err(e)),
        }
    }

    async fn list(&self) -> Result<Vec<InstanceSummary>> {
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![format!("{LABEL_BACKEND}=container")],
        );
        let opts = ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let rows = self
            .docker
            .list_containers(Some(opts))
            .await
            .map_err(engine_err)?;
        use bollard::models::ContainerSummaryStateEnum as S;
        Ok(rows
            .into_iter()
            .map(|c| InstanceSummary {
                // The engine's name first: a warm-pool claim renames the
                // container, and its labels are fixed at create.
                name: c
                    .names
                    .as_ref()
                    .and_then(|n| n.first().map(|s| s.trim_start_matches('/').to_string()))
                    .or_else(|| c.labels.as_ref().and_then(|l| l.get(LABEL_NAME).cloned()))
                    .unwrap_or_default(),
                backend: BackendKind::Container,
                status: match c.state {
                    Some(S::RUNNING) => Status::Running,
                    Some(S::PAUSED) => Status::Paused,
                    Some(S::EXITED) | Some(S::CREATED) | Some(S::DEAD) => Status::Stopped,
                    other => Status::Unknown(format!("{other:?}").to_lowercase()),
                },
            })
            .collect())
    }

    /// Only this home's containers: callers ask every backend for a name's
    /// status to find the one to act on.
    async fn status(&self, name: &str) -> Result<Status> {
        let i = self.verify_owned_container(name).await?.info;
        Ok(Self::status_from(&i))
    }

    /// On the engine host at once (keyed by the container's MAC, bound to
    /// its bridge port while it runs); a stopped container that was not
    /// created for a policy gets it at its next start, recreated first.
    async fn set_egress(
        &self,
        name: &str,
        policy: &crate::egress::EgressPolicy,
    ) -> Result<crate::egress::Enforcement> {
        crate::egress::check(BackendKind::Container, policy)?;
        let OwnedContainer { id, info: i } = self.verify_owned_container(name).await?;
        let running = matches!(Self::status_from(&i), Status::Running | Status::Paused);
        let previous = egress::kept(name)?;
        egress::keep(
            name,
            &egress::Kept {
                policy: policy.clone(),
                mac: previous.as_ref().and_then(|k| k.mac.clone()),
                table: previous.as_ref().and_then(|k| k.table.clone()),
                // The lists are its network settings' own lists too.
                network: Some(crate::network::NetworkSettings::with_lists(
                    previous.as_ref().and_then(|k| k.network.clone()),
                    policy,
                )),
                tree: previous.as_ref().and_then(|k| k.tree.clone()),
                drop_labels: previous
                    .as_ref()
                    .map(|k| k.drop_labels.clone())
                    .unwrap_or_default(),
            },
        )?;
        if !running && self.needs_recreate(name, &i)? {
            // Applied, recreated, at its next start.
            return Ok(crate::egress::Enforcement::Host);
        }
        if let Err(e) = self.police(name, &id, policy).await {
            // Keep what was there.
            match previous {
                Some(k) => egress::keep(name, &k)?,
                None => egress::forget(name),
            }
            return Err(e);
        }
        Ok(crate::egress::Enforcement::Host)
    }

    async fn egress(&self, name: &str) -> Result<crate::egress::EgressPolicy> {
        Ok(egress::kept(name)?.map(|k| k.policy).unwrap_or_default())
    }

    async fn network_events(&self, name: &str) -> Result<Vec<crate::egress::NetworkEvent>> {
        self.blocked(name).await
    }

    /// Kept with the container; on the engine host at once while it runs
    /// (a container not yet on its tree's network gets them at its next
    /// start, recreated first).
    async fn set_network(
        &self,
        name: &str,
        settings: &crate::network::NetworkSettings,
    ) -> Result<crate::network::Applied> {
        settings.validate()?;
        let OwnedContainer { id, info: i } = self.verify_owned_container(name).await?;
        // These settings are whole, so they also take the place of a record
        // that cannot be read (its tree is then the container's own).
        let previous = egress::kept(name);
        let k = egress::Kept {
            policy: settings.custom.split_domains().0,
            network: Some(settings.clone()),
            ..previous
                .as_ref()
                .ok()
                .cloned()
                .flatten()
                .unwrap_or_default()
        };
        egress::keep(name, &k)?;
        let running = matches!(Self::status_from(&i), Status::Running | Status::Paused);
        if !running || self.needs_recreate(name, &i)? {
            return Ok(crate::network::Applied::NextStart);
        }
        if let Err(e) = self.police(name, &id, &k.policy).await {
            match previous {
                Ok(Some(p)) => egress::keep(name, &p)?,
                Ok(None) => egress::forget(name),
                // Nothing to go back to: the settings asked for stay kept.
                Err(_) => {}
            }
            return Err(e);
        }
        Ok(crate::network::Applied::Now)
    }

    async fn delete(&self, name: &str) -> Result<()> {
        // One that cannot be read does not keep its container from going.
        let record = egress::kept(name).ok().flatten();
        // An engine that cannot say whose container this is gets no delete.
        let Some(i) = self.inspect_named(name).await? else {
            // Already gone: what this home still has of it goes too.
            for sc in self.sidecar_ids(name, None).await.unwrap_or_default() {
                self.remove_force(&sc).await;
            }
            egress::forget_unchanged(name, record.as_ref());
            return Err(VmmError::NotFound(name.into()));
        };
        let owned = Self::owned(name, i).ok_or_else(|| VmmError::NotFound(name.into()))?;
        let id = owned.id.clone();
        let res = self.delete_target(name, owned, None).await;
        if matches!(res, Ok(()) | Err(VmmError::NotFound(_))) {
            self.claimed_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
        res
    }

    async fn delete_if_owned(&self, name: &str, create_id: &str) -> Result<DeleteOwned> {
        if create_id.is_empty() {
            return Ok(DeleteOwned::NotOwned);
        }
        let Some(i) = self.inspect_named(name).await? else {
            return Ok(DeleteOwned::NotFound);
        };
        let Some(owned) = Self::owned(name, i) else {
            return Ok(DeleteOwned::NotOwned);
        };
        let cid = owned.id.clone();
        let label_matches = owned
            .info
            .config
            .as_ref()
            .and_then(|c| c.labels.as_ref())
            .and_then(|l| l.get(LABEL_CREATE))
            .is_some_and(|v| v == create_id);
        let claimed_matches = self
            .claimed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cid)
            .is_some_and(|v| v == create_id);
        if !label_matches && !claimed_matches {
            return Ok(DeleteOwned::NotOwned);
        }
        let outcome = match self.delete_target(name, owned, Some(create_id)).await {
            Ok(()) => DeleteOwned::Deleted,
            Err(VmmError::NotFound(_)) => DeleteOwned::NotFound,
            Err(e) => return Err(e),
        };
        self.claimed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&cid);
        Ok(outcome)
    }

    async fn endpoints(&self, name: &str) -> Result<Endpoints> {
        let i = self.verify_owned_container(name).await?.info;
        Ok(Self::endpoints_from(&i))
    }

    async fn guest_exec(&self, name: &str) -> Result<Option<Arc<dyn GuestExec>>> {
        let OwnedContainer { id, .. } = self.verify_owned_container(name).await?;
        Ok(Some(Arc::new(self.exec_handle(&id))))
    }

    /// Reads the container's `/proc/net/tcp{,6}` through the engine (exec
    /// `cat`, no shell): the published port's userland proxy accepts before
    /// the guest listens, so only the container's own netns can tell.
    async fn guest_tcp_listening(&self, name: &str, guest_port: u16) -> Result<Option<bool>> {
        let OwnedContainer { id, .. } = self.verify_owned_container(name).await?;
        match self.guest_tcp_listening_id(&id, guest_port).await {
            Err(VmmError::NotFound(_)) => Err(VmmError::NotFound(name.into())),
            other => other,
        }
    }

    /// Binds a running warm-pool member to a Space: writes the Space's
    /// token where the container reads it at every start (so a restart of
    /// cua-spacesd or of the container keeps it), then renames the
    /// container `new_name`. The caller rotates the running cua-spacesd's
    /// token with `Init` (authenticated with the member's pool secret).
    ///
    /// A container's hostname is fixed when it is created: every container
    /// gets the engine's neutral default (its short id), never a Space
    /// name, so a claimed Space looks like a cold one and `hostname` in
    /// `identity` is not applied.
    async fn claim(
        &self,
        member: &str,
        new_name: &str,
        identity: &ClaimIdentity,
    ) -> Result<Instance> {
        validate_name(new_name)?;
        // By id: the rename runs at the same time.
        let OwnedContainer { id, info: i } = self.verify_owned_container(member).await?;
        let pooled = i
            .config
            .as_ref()
            .and_then(|c| c.labels.as_ref())
            .is_some_and(|l| l.contains_key(LABEL_POOL));
        if !crate::is_pool_member(member) || !pooled {
            return Err(VmmError::invalid(format!(
                "{member} is not a warm-pool member"
            )));
        }
        if Self::status_from(&i) != Status::Running {
            return Err(VmmError::other(format!(
                "warm-pool member {member} is not running"
            )));
        }
        // Its record moves along below: a member without a usable one
        // becomes no Space.
        egress::kept(member)?;
        // Two copies: inside the running guest (what a cua-spacesd restart
        // reads), and in the container's rootfs on the engine's side (what
        // the next container start reads: gVisor keeps the guest's own
        // writes in a sandbox overlay that does not outlive the sandbox).
        let persist = async {
            match identity.token.as_deref().filter(|t| !t.is_empty()) {
                Some(token) => {
                    let (inside, rootfs) = tokio::join!(
                        self.persist_token(&id, token),
                        self.write_token_file(&id, token)
                    );
                    inside.and(rootfs)
                }
                None => Ok(()),
            }
        };
        let rename = async {
            let opts = bollard::query_parameters::RenameContainerOptions {
                name: new_name.to_string(),
            };
            match self.docker.rename_container(&id, opts).await {
                Ok(()) => Ok(()),
                Err(e) if is_not_found(&e) => Err(VmmError::NotFound(member.into())),
                Err(e) if is_conflict(&e) => Err(VmmError::AlreadyExists(new_name.into())),
                Err(e) => Err(engine_err(e)),
            }
        };
        // Record before rename so even a drop right after the engine renames
        // lets `delete_if_owned` identify this container id as ours.
        if let Some(cid) = identity.create_id.as_deref().filter(|v| !v.is_empty()) {
            self.claimed_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id.clone(), cid.to_string());
        }
        let (persisted, renamed) = tokio::join!(persist, rename);
        if let Err(e) = renamed {
            self.claimed_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(e);
        }
        // The member sits on the network of ITS tree (its own name) and its rules are keyed by the MAC it was made
        // with. Renamed, the Space still has both, so its record moves along: with another tree the Space looked as
        // if it were on the wrong network at its next start, and a warm-claimed Space could never be started again;
        // without its table the rules stayed behind when it was deleted.
        egress::rename_claimed(member, new_name)?;
        if let Err(e) = persisted {
            // Renamed to the Space but without its token on disk: it must
            // not become the Space. The caller starts it cold.
            let _ = self
                .docker
                .remove_container(
                    &id,
                    Some(RemoveContainerOptions {
                        force: true,
                        v: true,
                        ..Default::default()
                    }),
                )
                .await;
            self.claimed_creates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(e);
        }
        Ok(self.instance_from(new_name, &i))
    }
}

/// `spec` as a container create needs it: a warm-pool member's Spaces token
/// (its pool secret) moves out of the environment, returned to be written
/// to [`TOKEN_FILE`] before the container starts.
fn pool_member_spec(spec: &StartSpec) -> Result<(std::borrow::Cow<'_, StartSpec>, Option<String>)> {
    if !spec.pool_member {
        return Ok((std::borrow::Cow::Borrowed(spec), None));
    }
    let mut s = spec.clone();
    let mut secret = None;
    for k in TOKEN_ENV {
        if let Some(v) = s.env.remove(k).filter(|v| !v.is_empty()) {
            secret.get_or_insert(v);
        }
    }
    let Some(secret) = secret else {
        return Err(VmmError::invalid(
            "a warm-pool member needs its pool secret (CUA_ENV_TOKEN)",
        ));
    };
    s.labels
        .entry(LABEL_POOL.into())
        .or_insert_with(|| "true".into());
    Ok((std::borrow::Cow::Owned(s), Some(secret)))
}

/// Where a container's Spaces token lives when it is not in the
/// environment (relative to `/`). The Spaces images' `ensure-env-token.sh`
/// copies it to `/run/cua/env-token` at every container start, where
/// cua-spacesd reads it.
const TOKEN_FILE: &str = "etc/cua/env-token";

/// A tar holding `TOKEN_FILE` (root, 0600) with `token`.
fn token_tar(token: &str) -> Result<Vec<u8>> {
    let mut b = tar::Builder::new(Vec::new());
    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o755);
    dir.set_uid(0);
    dir.set_gid(0);
    dir.set_size(0);
    dir.set_mtime(host::now_secs());
    b.append_data(&mut dir, "etc/cua/", std::io::empty())?;
    let body = format!("{token}\n");
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(0o600);
    h.set_uid(0);
    h.set_gid(0);
    h.set_size(body.len() as u64);
    h.set_mtime(host::now_secs());
    b.append_data(&mut h, TOKEN_FILE, body.as_bytes())?;
    Ok(b.into_inner()?)
}

/// The path whose filesystem receives a pulled image: the engine's data
/// root when dockerd runs directly on this Linux host and the root is
/// measurable here, otherwise `home` (an engine in a VM reports a root that
/// is not a host path, and its disk image lives under the host's home).
fn pull_space_path(
    kind: &EngineKind,
    os: &str,
    root: Option<&str>,
    probe: &dyn crate::disk::SpaceProbe,
    home: std::path::PathBuf,
) -> std::path::PathBuf {
    if *kind == EngineKind::NativeLinux
        && os == "linux"
        && let Some(root) = root.filter(|r| std::path::Path::new(r).is_absolute())
        && probe.space(std::path::Path::new(root)).is_ok()
    {
        return std::path::PathBuf::from(root);
    }
    home
}

impl ContainerRuntime {
    /// Whether the engine runs in a VM whose published ports a forwarder
    /// opens on this machine under the same number (Colima and the built-in
    /// runtime, through Lima). The engine picks those numbers from its own
    /// view, so another engine on this machine (OrbStack, a second VM) may
    /// already hold one here, and a client would reach the wrong guest:
    /// such engines get ports this machine has free.
    fn forwards_ports_by_number(&self) -> bool {
        matches!(self.endpoint.kind, EngineKind::Colima { .. })
            || (cfg!(target_os = "macos") && crate::managed::is_endpoint(&self.endpoint.uri))
            // The Hyper-V runtime's own forwarder ([`crate::managed::hyperv`]).
            || (cfg!(windows)
                && crate::managed::windows_runtime()
                    == Some(crate::managed::hyperv::Backend::Hyperv)
                && crate::managed::is_endpoint(&self.endpoint.uri))
    }

    /// Writes a container's Spaces token to [`TOKEN_FILE`] in its rootfs on
    /// the engine's side: what every later start of the container reads.
    /// A running gVisor guest does not see it (it keeps its own writes in a
    /// sandbox overlay over the rootfs as it was at start).
    async fn write_token_file(&self, name: &str, token: &str) -> Result<()> {
        let opts = bollard::query_parameters::UploadToContainerOptions {
            path: "/".into(),
            ..Default::default()
        };
        self.docker
            .upload_to_container(
                name,
                Some(opts),
                bollard::body_full(bytes::Bytes::from(token_tar(token)?)),
            )
            .await
            .map_err(engine_err)
    }

    /// Replaces a running container's Spaces token in [`TOKEN_FILE`] and
    /// in `/run/cua/env-token` (what a cua-spacesd restart reads), keeping
    /// each file's owner and mode. The token travels on stdin, never argv.
    async fn persist_token(&self, name: &str, token: &str) -> Result<()> {
        const SCRIPT: &str = "set -e; t=$(cat); umask 077; mkdir -p /etc/cua; \
             printf '%s\\n' \"$t\" > /etc/cua/env-token; \
             if [ -f /run/cua/env-token ]; then printf '%s\\n' \"$t\" > /run/cua/env-token; fi";
        let req = ExecRequest {
            user: Some("0".into()),
            ..ExecRequest::sh(SCRIPT)
                .stdin(token.as_bytes().to_vec())
                .timeout(Duration::from_secs(20))
        };
        let out = self.exec_handle(name).exec(req).await?;
        if out.exit_code != 0 {
            return Err(VmmError::other(format!(
                "could not store the Space's token in {name} (exit {}): {}",
                out.exit_code,
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(())
    }

    /// This home's warm-pool members ([`LABEL_POOL`] containers still
    /// named [`crate::POOL_MEMBER_PREFIX`]...), each with whether it runs
    /// and whether the host keeps its shape warm on purpose
    /// ([`POOL_KEEP`]).
    pub async fn pool_members(&self) -> Result<Vec<PoolMemberInfo>> {
        let mut filters = HashMap::new();
        filters.insert(
            "label".to_string(),
            vec![
                LABEL_POOL.to_string(),
                format!("{LABEL_HOME}={}", home_tag()),
            ],
        );
        let opts = ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        };
        let rows = self
            .docker
            .list_containers(Some(opts))
            .await
            .map_err(engine_err)?;
        use bollard::models::ContainerSummaryStateEnum as S;
        Ok(rows
            .into_iter()
            .filter_map(|c| {
                let name = c
                    .names
                    .as_ref()?
                    .first()?
                    .trim_start_matches('/')
                    .to_string();
                crate::is_pool_member(&name).then(|| PoolMemberInfo {
                    keep: c
                        .labels
                        .as_ref()
                        .and_then(|l| l.get(LABEL_POOL))
                        .is_some_and(|v| v == POOL_KEEP),
                    running: matches!(c.state, Some(S::RUNNING) | Some(S::PAUSED)),
                    name,
                })
            })
            .collect())
    }

    /// The engine's memory in MiB (the VM's, for an engine in a VM).
    pub async fn memory_total_mb(&self) -> Option<u64> {
        let info = self.docker.info().await.ok()?;
        info.mem_total
            .and_then(|b| u64::try_from(b).ok())
            .map(|b| b / (1024 * 1024))
            .filter(|mb| *mb > 0)
    }

    /// What container `name` uses now in MiB (its memory less the page
    /// cache it could drop, as `docker stats` counts it).
    pub async fn memory_used_mb(&self, name: &str) -> Option<u64> {
        let opts = bollard::query_parameters::StatsOptions {
            stream: false,
            one_shot: true,
        };
        let s = self.docker.stats(name, Some(opts)).next().await?.ok()?;
        let m = s.memory_stats?;
        let usage = m.usage?;
        let cache = m
            .stats
            .as_ref()
            .and_then(|st| {
                st.get("inactive_file")
                    .or_else(|| st.get("total_inactive_file"))
            })
            .copied()
            .unwrap_or(0);
        Some(usage.saturating_sub(cache) / (1024 * 1024))
    }

    /// Every running container of the engine (this home's or not), for
    /// what the engine's memory holds.
    pub async fn running_containers(&self) -> Result<Vec<String>> {
        let rows = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: false,
                ..Default::default()
            }))
            .await
            .map_err(engine_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|c| Some(c.names?.first()?.trim_start_matches('/').to_string()))
            .collect())
    }
    /// The OCI runtime for `spec`'s containers: the explicit
    /// [`StartSpec::container_runtime`], else the engine's choice (gVisor
    /// when available). Sidecars under gVisor are refused (see
    /// [`choose_group_runtime`]); nothing silently falls back to runc.
    async fn group_runtime(&self, spec: &StartSpec) -> Result<String> {
        let explicit = spec.container_runtime.as_deref();
        let resolved = if explicit == Some("runc") {
            "runc".to_string()
        } else {
            self.resolve_oci_runtime().await?
        };
        choose_group_runtime(explicit, &resolved, !spec.sidecars.is_empty())
    }

    /// Creates and starts `spec.sidecars` that are not running yet, each in
    /// the sandbox container's network namespace.
    async fn ensure_sidecars(&self, spec: &StartSpec) -> Result<()> {
        if spec.sidecars.is_empty() {
            return Ok(());
        }
        let runtime = self.group_runtime(spec).await?;
        let platform = Self::platform_for(spec);
        for sc in &spec.sidecars {
            let cname = sidecar_container_name(&spec.name, &sc.name);
            validate_name(&cname)?;
            if let Some(i) = self.inspect_named(&cname).await? {
                let ours = i
                    .config
                    .as_ref()
                    .and_then(|c| c.labels.as_ref())
                    .is_some_and(|l| sidecar_labels_owned(&spec.name, l, &home_tag()));
                let Some(id) = i.id.as_deref().filter(|id| ours && !id.is_empty()) else {
                    return Err(VmmError::AlreadyExists(cname));
                };
                if Self::status_from(&i) == Status::Running {
                    continue;
                }
                // A stopped sidecar may point at a namespace that is gone:
                // recreate it.
                self.remove_force(id).await;
            }
            let creds = spec.bound_registry_auth();
            self.ensure_image_with(&sc.image, platform.as_deref(), creds.as_ref())
                .await?;
            let mut body = sidecar_body(&spec.name, sc, runtime.clone());
            // It shares the sandbox's network, so it is held to the same: no
            // raw sockets under a policy ([`egress`]).
            if egress::blocks(&spec.name)?
                && let Some(hc) = body.host_config.as_mut()
            {
                hc.cap_drop = Some(vec!["NET_RAW".into()]);
            }
            if let Some(cid) = spec.labels.get(LABEL_CREATE).filter(|v| !v.is_empty()) {
                body.labels
                    .get_or_insert_with(Default::default)
                    .insert(LABEL_CREATE.to_string(), cid.clone());
            }
            let made = self
                .docker
                .create_container(
                    Some(CreateContainerOptions {
                        name: Some(cname.clone()),
                        platform: platform.clone().unwrap_or_default(),
                    }),
                    body,
                )
                .await
                .map_err(|e| VmmError::Engine(format!("sidecar {}: {e}", sc.name)))?;
            self.docker
                .start_container(&created_id(&cname, made)?, None)
                .await
                .map_err(|e| VmmError::Engine(format!("sidecar {}: {e}", sc.name)))?;
        }
        Ok(())
    }

    /// Deletes sandbox `name`'s verified container, its sidecars and what
    /// this backend keeps for it.
    async fn delete_target(
        &self,
        name: &str,
        OwnedContainer { id, info }: OwnedContainer,
        owned_create_id: Option<&str>,
    ) -> Result<()> {
        let opts = RemoveContainerOptions {
            force: true,
            v: true,
            ..Default::default()
        };
        // A restored container: the engine forgets it, and a fork that never
        // started still owns its private checkpoint. Its resolv.conf is
        // removed only when it mounts one.
        let restored = restore_dir(&info);
        let resolv =
            egress::resolv_bind_key(info.host_config.as_ref().and_then(|h| h.binds.as_ref()));
        let mac = egress::labelled_mac(&info);
        let record = egress::kept(name).ok().flatten();
        // Sidecars first: they hold the sandbox's network namespace. When
        // deleting only what one create owns, restrict to matching sidecars.
        for sc in self
            .sidecar_ids(name, owned_create_id)
            .await
            .unwrap_or_default()
        {
            self.remove_force(&sc).await;
        }
        match self.docker.remove_container(&id, Some(opts)).await {
            Ok(()) => {}
            Err(e) if is_not_found(&e) => {
                if owned_create_id.is_none() {
                    egress::forget_unchanged(name, record.as_ref());
                }
                return Err(VmmError::NotFound(name.into()));
            }
            Err(e) => return Err(engine_err(e)),
        }
        self.unpolice(name, mac.as_deref(), resolv.as_deref()).await;
        self.remove_carried_volumes(&info).await;
        if let Some(dir) = restored {
            let helper = self.helper();
            let _ = helper.forget(&[&id]).await;
            if dir.contains("/fork-") {
                let _ = helper.remove(&[&dir]).await;
            }
        }
        if let Some(image) = info.image {
            self.drop_orphaned_image(&image).await;
        }
        // Intermediate images this backend created for the instance (port
        // rebinds before they had a repository of their own, fork sources). Best effort: still-referenced images stay.
        for tag in [format!("{name}-rebind"), format!("fork-{name}")] {
            let _ = self
                .docker
                .remove_image(
                    &format!("{CKPT_REPO}:{tag}"),
                    None::<bollard::query_parameters::RemoveImageOptions>,
                    None,
                )
                .await;
        }
        Ok(())
    }

    /// A fork of memory checkpoint `checkpoint` that has not started yet: it
    /// has nothing but the checkpoint's directory `dir` to start from.
    async fn pending_fork(&self, checkpoint: &str, dir: &str) -> Result<Option<String>> {
        let filters = HashMap::from([(
            "label".to_string(),
            vec![format!("cua.vmm.source={checkpoint}")],
        )]);
        let rows = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .map_err(engine_err)?;
        for id in rows.into_iter().filter_map(|c| c.id) {
            // One that is gone by now needs nothing.
            let Some(i) = self.inspect(&id).await? else {
                continue;
            };
            if never_started(&i) && restore_dir(&i).as_deref() == Some(dir) {
                let name = i.name.unwrap_or(id);
                return Ok(Some(name.trim_start_matches('/').to_string()));
            }
        }
        Ok(None)
    }

    /// The ids of the sidecars this cua home created for sandbox `name`
    /// (only those of create `create_id`, when given).
    async fn sidecar_ids(&self, name: &str, create_id: Option<&str>) -> Result<Vec<String>> {
        let mut labels = vec![format!("{LABEL_SIDECAR_OF}={name}")];
        if let Some(cid) = create_id {
            labels.push(format!("{LABEL_CREATE}={cid}"));
        }
        let mut filters = HashMap::new();
        filters.insert("label".to_string(), labels);
        let rows = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .map_err(engine_err)?;
        let home = home_tag();
        Ok(rows
            .into_iter()
            .filter(|c| {
                c.labels
                    .as_ref()
                    .is_some_and(|l| sidecar_labels_owned(name, l, &home))
            })
            .filter_map(|c| c.id.filter(|id| !id.is_empty()))
            .collect())
    }

    /// A fresh start served by golden checkpoint `rec`: the container is
    /// created with `spec` (its own token), restores the checkpoint,
    /// rotates the golden token to its own and is ready.
    async fn start_warm(
        &self,
        spec: &StartSpec,
        reference: &str,
        platform: Option<String>,
        rec: &snapshot::SnapRecord,
        secret: Option<&str>,
    ) -> Result<Instance> {
        let started = std::time::Instant::now();
        let created = self
            .create(
                &spec.name,
                reference,
                spec,
                HashMap::new(),
                platform,
                Some(&rec.dir),
                CreateEgress::Fresh,
            )
            .await?;
        let target = created.id.as_str();
        let booted: Result<Instance> = async {
            // A warm-pool member's pool secret, where a restart reads it.
            if let Some(secret) = secret {
                self.write_token_file(target, secret).await?;
            }
            crate::progress::report(crate::progress::Progress::phase(
                crate::progress::Phase::Booting,
            ));
            self.start_policed(&spec.name, target).await?;
            let info = self
                .inspect(target)
                .await?
                .ok_or_else(|| VmmError::NotFound(spec.name.clone()))?;
            let inst = self.instance_from(&spec.name, &info);
            if inst.status != Status::Running {
                return Err(VmmError::other(format!(
                    "container '{}' exited right after its restore",
                    spec.name
                )));
            }
            let restored_ms = started.elapsed().as_millis() as u64;
            let spacesd = inst
                .endpoints
                .host_port(snapshot::SPACESD_PORT)
                .map(|p| format!("http://{}:{p}", inst.endpoints.host));
            let token = secret.map(str::to_string).or_else(|| {
                snapshot::TOKEN_KEYS
                    .iter()
                    .find_map(|k| spec.env.get(*k).filter(|v| !v.is_empty()).cloned())
            });
            snapshot::give_identity(
                &self.docker,
                &spec.name,
                target,
                spacesd,
                rec.token(),
                token,
            )
            .await?;
            self.wait_probes(
                &spec.name,
                target,
                &inst.endpoints,
                &spec.probes,
                spec.ready_timeout,
            )
            .await?;
            tracing::info!(
                name = spec.name,
                restored_ms,
                ms = started.elapsed().as_millis() as u64,
                "gVisor Space started warm"
            );
            Ok(inst)
        }
        .await;
        if booted.is_err() {
            self.discard_created(&spec.name, &created).await;
        }
        booted
    }

    /// Readiness probes where a TCP probe asks the container's netns
    /// ([`Runtime::guest_tcp_listening`]) and only falls back to the
    /// host-side check when the image cannot answer. The engine is asked about
    /// container `id`; errors call it `name`.
    async fn wait_probes(
        &self,
        name: &str,
        id: &str,
        ep: &Endpoints,
        probes: &[Probe],
        timeout: Duration,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        for probe in probes {
            let mut backoff = crate::probe::Backoff::default();
            loop {
                let ok = match probe {
                    Probe::Tcp { port } => match self.guest_tcp_listening_id(id, *port).await {
                        Ok(Some(listening)) => listening,
                        Ok(None) => crate::probe::check(ep, probe).await?,
                        Err(VmmError::NotFound(_)) => return Err(VmmError::NotFound(name.into())),
                        Err(e) => return Err(e),
                    },
                    other => crate::probe::check(ep, other).await?,
                };
                if ok {
                    break;
                }
                // Fail fast when the container's command exited: its
                // probe can never pass.
                if let Some(i) = self.inspect(id).await?
                    && Self::status_from(&i) == Status::Stopped
                {
                    let code = i.state.as_ref().and_then(|s| s.exit_code);
                    return Err(VmmError::other(format!(
                        "container '{name}' exited (code {}) before {probe:?} passed; \
                         see `docker logs {name}` or `cua sb logs {name}`",
                        code.map_or_else(|| "unknown".into(), |c| c.to_string())
                    )));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(VmmError::Timeout {
                        name: name.to_string(),
                        secs: timeout.as_secs(),
                        detail: format!("probe {probe:?} never passed"),
                    });
                }
                tokio::time::sleep(backoff.step()).await;
            }
        }
        Ok(())
    }

    /// Reads container `id`'s `/proc/net/tcp{,6}` through the engine (exec
    /// `cat`, no shell): the published port's userland proxy accepts before
    /// the guest listens, so only the container's own netns can tell.
    async fn guest_tcp_listening_id(&self, id: &str, guest_port: u16) -> Result<Option<bool>> {
        let text = match self
            .exec_capture(id, &["cat", "/proc/net/tcp", "/proc/net/tcp6"])
            .await
        {
            Ok(t) => t,
            Err(VmmError::NotFound(n)) => return Err(VmmError::NotFound(n)),
            // No `cat` in the image, or exec refused: the caller falls back.
            Err(e) => {
                tracing::debug!(container = id, error = %e, "procfs probe unavailable");
                return Ok(None);
            }
        };
        Ok(crate::probe::proc_net_listens(&text, guest_port))
    }

    /// Runs `argv` in the container (no shell) and returns its stdout, capped
    /// at 4 MiB and 5 s. The exit code is ignored: `cat` exits non-zero when
    /// one of several files is missing but still prints the rest.
    async fn exec_capture(&self, name: &str, argv: &[&str]) -> Result<String> {
        self.exec_capture_as(name, argv, None).await
    }

    /// [`Self::exec_capture`] as `user` (`"0"`: root; none: the image's user).
    pub(crate) async fn exec_capture_as(
        &self,
        name: &str,
        argv: &[&str],
        user: Option<&str>,
    ) -> Result<String> {
        const CAP: usize = 4 << 20;
        let fut = async {
            let opts = CreateExecOptions::<String> {
                cmd: Some(argv.iter().map(|a| a.to_string()).collect()),
                attach_stdout: Some(true),
                attach_stderr: Some(false),
                user: user.map(str::to_string),
                ..Default::default()
            };
            let created = match self.docker.create_exec(name, opts).await {
                Ok(c) => c,
                Err(e) if is_not_found(&e) => return Err(VmmError::NotFound(name.into())),
                Err(e) => return Err(engine_err(e)),
            };
            let started = self
                .docker
                .start_exec(&created.id, None::<StartExecOptions>)
                .await
                .map_err(engine_err)?;
            let mut out = Vec::new();
            if let StartExecResults::Attached { mut output, .. } = started {
                while let Some(msg) = output.next().await {
                    if let bollard::container::LogOutput::StdOut { message } =
                        msg.map_err(engine_err)?
                    {
                        out.extend_from_slice(&message);
                        if out.len() >= CAP {
                            break;
                        }
                    }
                }
            }
            Ok(String::from_utf8_lossy(&out).into_owned())
        };
        tokio::time::timeout(Duration::from_secs(5), fut)
            .await
            .map_err(|_| VmmError::other(format!("exec {argv:?} in '{name}' timed out")))?
    }
}

/// The image an import made, from its final status: the image's id.
fn imported_image(status: &str) -> Option<String> {
    let id = status.trim();
    let hex = id.strip_prefix("sha256:").unwrap_or(id);
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| id.to_string())
}

/// `v` as a word of a Dockerfile instruction, as it is: the engine expands
/// `$name` and takes quotes and backslashes out of what it reads.
fn dockerfile_word(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        if matches!(c, '\\' | '$' | '"' | '\'') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// [`dockerfile_word`] in double quotes, which keep its spaces.
fn dockerfile_quoted(v: &str) -> String {
    let mut out = String::from('"');
    for c in v.chars() {
        if matches!(c, '\\' | '$' | '"') {
            out.push('\\');
        }
        match c {
            // An instruction is one line.
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Dockerfile-style `changes` that restore a container's config on import.
fn config_changes(cfg: Option<&bollard::models::ContainerConfig>) -> Vec<String> {
    let Some(c) = cfg else { return vec![] };
    let json = |v: &Vec<String>| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
    let mut out = Vec::new();
    for e in c.env.iter().flatten() {
        if let Some((k, v)) = e.split_once('=') {
            out.push(format!("ENV {k}={}", dockerfile_quoted(v)));
        }
    }
    if let Some(ep) = c.entrypoint.as_ref().filter(|v| !v.is_empty()) {
        out.push(format!("ENTRYPOINT {}", json(ep)));
    }
    if let Some(cmd) = c.cmd.as_ref().filter(|v| !v.is_empty()) {
        out.push(format!("CMD {}", json(cmd)));
    }
    if let Some(wd) = c.working_dir.as_ref().filter(|s| !s.is_empty()) {
        out.push(format!("WORKDIR {}", dockerfile_word(wd)));
    }
    if let Some(u) = c.user.as_ref().filter(|s| !s.is_empty()) {
        out.push(format!("USER {}", dockerfile_word(u)));
    }
    for p in c.exposed_ports.iter().flatten() {
        out.push(format!("EXPOSE {p}"));
    }
    if let Some(sig) = c.stop_signal.as_ref().filter(|s| !s.is_empty()) {
        out.push(format!("STOPSIGNAL {sig}"));
    }
    out
}

/// [`GuestExec`] over the Docker exec API — no agent or sshd in the image.
#[derive(Clone)]
pub struct DockerExec {
    docker: Docker,
    container: String,
}

impl DockerExec {
    /// Run `script` and stream its stdout (for large outputs such as a rootfs
    /// tar). Returns the stream and the exec id (inspect it for the exit code
    /// after the stream ends).
    pub async fn stream_stdout(
        &self,
        script: &str,
    ) -> Result<(
        std::pin::Pin<
            Box<
                dyn futures::Stream<Item = std::result::Result<bytes::Bytes, std::io::Error>>
                    + Send,
            >,
        >,
        String,
    )> {
        let opts = CreateExecOptions::<String> {
            cmd: Some(vec!["/bin/sh".into(), "-c".into(), script.to_string()]),
            // As root, whatever user the image runs as: a rootfs archive made as
            // an unprivileged user (the headless image runs as `cua`) skips every
            // directory it cannot read (/root, /etc/ssl/private, ...) and tar
            // exits 2, so a checkpoint of such a Space failed (and would have
            // been incomplete).
            user: Some("0".into()),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            ..Default::default()
        };
        let created = self
            .docker
            .create_exec(&self.container, opts)
            .await
            .map_err(engine_err)?;
        let started = self
            .docker
            .start_exec(&created.id, None)
            .await
            .map_err(engine_err)?;
        let StartExecResults::Attached { output, input } = started else {
            return Err(VmmError::other("exec unexpectedly detached"));
        };
        drop(input);
        let stream = output.filter_map(|msg| async move {
            match msg {
                Ok(bollard::container::LogOutput::StdOut { message }) => Some(Ok(message)),
                Ok(bollard::container::LogOutput::StdErr { message }) => {
                    tracing::debug!(stderr = %String::from_utf8_lossy(&message), "exec stderr");
                    None
                }
                Ok(_) => None,
                Err(e) => Some(Err(std::io::Error::other(e.to_string()))),
            }
        });
        Ok((Box::pin(stream), created.id))
    }
}

#[async_trait]
impl GuestExec for DockerExec {
    async fn exec(&self, req: ExecRequest) -> Result<ExecOutput> {
        let fut = async {
            let opts = CreateExecOptions::<String> {
                cmd: Some(vec!["/bin/sh".into(), "-c".into(), req.script.clone()]),
                env: (!req.env.is_empty())
                    .then(|| req.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
                user: req.user.clone(),
                attach_stdin: Some(req.stdin.is_some()),
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                ..Default::default()
            };
            let created = self
                .docker
                .create_exec(&self.container, opts)
                .await
                .map_err(engine_err)?;
            let started = self
                .docker
                .start_exec(
                    &created.id,
                    Some(StartExecOptions {
                        detach: false,
                        tty: false,
                        output_capacity: None,
                    }),
                )
                .await
                .map_err(engine_err)?;
            let mut out = ExecOutput::default();
            if let StartExecResults::Attached {
                mut output,
                mut input,
            } = started
            {
                let feed = async move {
                    if let Some(data) = &req.stdin {
                        input.write_all(data).await?;
                        input.shutdown().await?;
                    }
                    std::io::Result::Ok(())
                };
                let collect = async {
                    while let Some(msg) = output.next().await {
                        use bollard::container::LogOutput;
                        let (to_stderr, message) = match msg.map_err(engine_err)? {
                            LogOutput::StdOut { message } | LogOutput::Console { message } => {
                                (false, message)
                            }
                            LogOutput::StdErr { message } => (true, message),
                            LogOutput::StdIn { .. } => continue,
                        };
                        if message.len()
                            > MAX_COLLECTED_OUTPUT - out.stdout.len() - out.stderr.len()
                        {
                            return Err(output_too_large(MAX_COLLECTED_OUTPUT));
                        }
                        if to_stderr {
                            out.stderr.extend_from_slice(&message);
                        } else {
                            out.stdout.extend_from_slice(&message);
                        }
                    }
                    Ok(())
                };
                // Both at once: a command that writes before it has read all
                // of its input would wait for the host, and the host for it.
                // Output that ended means nobody reads the input any more.
                tokio::pin!(feed, collect);
                tokio::select! {
                    biased;
                    done = &mut collect => done?,
                    fed = &mut feed => {
                        fed?;
                        collect.await?;
                    }
                }
            }
            let inspected = self
                .docker
                .inspect_exec(&created.id)
                .await
                .map_err(engine_err)?;
            out.exit_code = inspected.exit_code.unwrap_or(-1);
            Ok(out)
        };
        match req.timeout {
            Some(t) => tokio::time::timeout(t, fut)
                .await
                .map_err(|_| VmmError::Timeout {
                    name: self.container.clone(),
                    secs: t.as_secs(),
                    detail: "exec timed out".into(),
                })?,
            None => fut.await,
        }
    }
}

/// Gives every binding of `bindings` without a host port one this machine
/// has free on loopback now (see
/// [`ContainerRuntime::forwards_ports_by_number`]).
/// Pings of an engine whose socket accepts but does not answer yet.
const PING_ATTEMPTS: u32 = 5;
/// The pause between those pings (about 8 s in all).
const PING_PAUSE: Duration = Duration::from_secs(2);

/// Runs `ping` up to `attempts` times, pausing `pause` between tries, and
/// returns the first success or the last error.
async fn ping_patiently<T, E, F, Fut>(
    mut ping: F,
    attempts: u32,
    pause: Duration,
) -> std::result::Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, E>>,
{
    let mut tries = 0;
    loop {
        tries += 1;
        match ping().await {
            Ok(v) => return Ok(v),
            Err(e) if tries >= attempts.max(1) => return Err(e),
            Err(_) => tokio::time::sleep(pause).await,
        }
    }
}

/// Starts of one container that may meet a taken host port
/// ([`is_port_conflict`]).
const PORT_CONFLICT_ATTEMPTS: u32 = 3;

/// Whether an engine error says a published host port was taken when the
/// container started.
fn is_port_conflict(msg: &str) -> bool {
    msg.contains("failed to bind host port")
        || msg.contains("port is already allocated")
        || (msg.contains("programming external connectivity")
            && msg.contains("address already in use"))
}

fn pick_host_ports(bindings: &mut HashMap<String, Option<Vec<PortBinding>>>) -> Result<()> {
    // Held until all are chosen, so one create never picks a port twice.
    let mut held = Vec::new();
    for b in bindings.values_mut().flatten().flatten() {
        if b.host_port.as_deref().is_some_and(|p| !p.is_empty()) {
            continue;
        }
        let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        b.host_port = Some(l.local_addr()?.port().to_string());
        held.push(l);
    }
    Ok(())
}

/// One warm-pool member container ([`ContainerRuntime::pool_members`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolMemberInfo {
    /// Container name ([`crate::POOL_MEMBER_PREFIX`]...).
    pub name: String,
    /// Running (or paused).
    pub running: bool,
    /// Its shape is kept warm on purpose ([`POOL_KEEP`]).
    pub keep: bool,
}

/// The Docker create body for a sandbox container. The guest environment
/// (`StartSpec::env`, e.g. the SDK-minted `CUA_ENV_TOKEN`) goes into the
/// container environment, where cua-spacesd / the image's
/// `ensure-env-token.sh` pick it up.
fn create_body(
    name: &str,
    image: &str,
    spec: &StartSpec,
    base_labels: HashMap<String, String>,
    runtime: String,
) -> ContainerCreateBody {
    let mut labels = base_labels;
    labels.insert(LABEL_SANDBOX.into(), "true".into());
    labels.insert(LABEL_NAME.into(), name.into());
    labels.insert(LABEL_BACKEND.into(), "container".into());
    labels.insert(LABEL_MANAGED.into(), "true".into());
    labels.insert(LABEL_KIND.into(), "sandbox".into());
    labels.insert(LABEL_CREATED.into(), host::now_secs().to_string());
    labels.insert(LABEL_HOME.into(), home_tag());
    // The caller's labels win (a build container sets `ai.cua.kind=build`,
    // an ephemeral sandbox `ai.cua.ephemeral=true`).
    labels.extend(spec.labels.iter().map(|(k, v)| (k.clone(), v.clone())));
    // What a golden checkpoint is recorded from is no sandbox: `list` and the
    // disk view skip it.
    if labels.get(LABEL_KIND).map(String::as_str) == Some(snapshot::KIND_GOLDEN) {
        labels.remove(LABEL_BACKEND);
        labels.remove(LABEL_SANDBOX);
    }
    let mut bindings = HashMap::new();
    let mut exposed = Vec::new();
    // Sidecars share this container's network namespace, so their ports are
    // published here (a `container:` network cannot publish its own).
    let mut ports: Vec<u16> = spec.ports.clone();
    for p in spec.sidecars.iter().flat_map(|s| s.ports.iter()) {
        if !ports.contains(p) {
            ports.push(*p);
        }
    }
    for p in &ports {
        let key = format!("{p}/tcp");
        exposed.push(key.clone());
        bindings.insert(
            key,
            Some(vec![PortBinding {
                host_ip: Some("127.0.0.1".into()),
                host_port: Some(String::new()),
            }]),
        );
    }
    ContainerCreateBody {
        image: Some(image.to_string()),
        env: (!spec.env.is_empty())
            .then(|| spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
        // `command` replaces the image's ENTRYPOINT and CMD, like a
        // Kubernetes `command`.
        entrypoint: spec.command.clone().filter(|c| !c.is_empty()),
        cmd: spec
            .command
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|_| Vec::new()),
        labels: Some(labels),
        exposed_ports: (!exposed.is_empty()).then_some(exposed),
        // No image HEALTHCHECK: cua has its own readiness and never reads
        // Docker's health, and the check is a `docker exec` into every
        // Space on its interval (the Linux images: every 10 s), which under
        // gVisor costs a sandbox exec each time (445 idle Spaces: ~44
        // execs/s; turning it off took 256 gVisor Spaces on an M2 Max
        // from 184 to 355 rollout steps/s).
        healthcheck: Some(no_healthcheck()),
        // An injected cua-spacesd runs as root; it starts the image's
        // command as the image's user.
        user: spec.inject_spacesd.as_ref().map(|_| "0".to_string()),
        host_config: Some(HostConfig {
            // Under gVisor, SYS_ADMIN lets cua-spacesd mount Cua Volume
            // (FUSE) in the guest. The capability applies inside gVisor's
            // own kernel, not the host's; runc containers do not get it.
            cap_add: matches!(runtime.as_str(), "runsc" | snapshot::WRAPPER_RUNTIME)
                .then(|| vec!["SYS_ADMIN".to_string()]),
            runtime: Some(runtime),
            port_bindings: Some(bindings),
            nano_cpus: Some(i64::from(spec.cpus) * 1_000_000_000),
            memory: Some(memory_bytes(spec.memory_mb)),
            shm_size: Some(shm_size_bytes(spec.memory_mb)),
            extra_hosts: sidecar_hosts(spec),
            device_requests: gpu_requests(spec),
            binds: mount_binds(spec),
            // When the machine runs out of memory, a Space goes before the
            // engine or the host's own agent (which reports and recovers).
            oom_score_adj: Some(SPACE_OOM_SCORE_ADJ),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The run config (`ENTRYPOINT`, `CMD`, `User`, `WorkingDir`) of an image
/// as the engine reports it.
fn run_config_of(cfg: Option<&bollard::models::ImageConfig>) -> crate::OciRunConfig {
    let Some(c) = cfg else {
        return crate::OciRunConfig::default();
    };
    crate::OciRunConfig {
        entrypoint: c.entrypoint.clone().unwrap_or_default(),
        cmd: c.cmd.clone().unwrap_or_default(),
        env: c.env.clone().unwrap_or_default(),
        working_dir: c.working_dir.clone().filter(|w| !w.is_empty()),
        user: c.user.clone().filter(|u| !u.is_empty()),
    }
}

/// `host:guest[:ro]` binds for [`StartSpec::mounts`] (`None` without any).
fn mount_binds(spec: &StartSpec) -> Option<Vec<String>> {
    (!spec.mounts.is_empty()).then(|| {
        spec.mounts
            .iter()
            .map(|m| {
                format!(
                    "{}:{}{}",
                    m.host.display(),
                    m.guest,
                    if m.read_only { ":ro" } else { "" }
                )
            })
            .collect()
    })
}

/// Docker's way to turn off an image's HEALTHCHECK.
fn no_healthcheck() -> bollard::models::HealthConfig {
    bollard::models::HealthConfig {
        test: Some(vec!["NONE".into()]),
        ..Default::default()
    }
}

/// A container that reaches the PC's GPU through WSL 2: `/dev/dxg`, the
/// driver's libraries (`/usr/lib/wsl`, read-only) and their directory on the
/// library path, in place of the `nvidia` runtime's device request.
fn apply_wsl_gpu(body: &mut ContainerCreateBody) {
    const LIB: &str = "/usr/lib/wsl/lib";
    let env = body.env.get_or_insert_with(Vec::new);
    match env.iter().position(|e| e.starts_with("LD_LIBRARY_PATH=")) {
        Some(i) => env[i] = format!("{}:{LIB}", env[i]),
        None => env.push(format!("LD_LIBRARY_PATH={LIB}")),
    }
    env.push(format!(
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:{LIB}"
    ));
    if let Some(hc) = body.host_config.as_mut() {
        hc.device_requests = None;
        hc.devices
            .get_or_insert_with(Vec::new)
            .push(bollard::models::DeviceMapping {
                path_on_host: Some("/dev/dxg".into()),
                path_in_container: Some("/dev/dxg".into()),
                cgroup_permissions: Some("rwm".into()),
            });
        let binds = hc.binds.get_or_insert_with(Vec::new);
        binds.push("/usr/lib/wsl:/usr/lib/wsl:ro".into());
        // A job's member runs with its own PATH: `nvidia-smi` is on it.
        binds.push("/usr/lib/wsl/lib/nvidia-smi:/usr/local/bin/nvidia-smi:ro".into());
    }
}

/// The engine's device requests for [`StartSpec::gpu`]: every NVIDIA GPU
/// (`--gpus all`) for [`crate::gpu::NVIDIA`], or the GPUs named by
/// `nvidia:<id>[,<id>...]` (`--gpus device=<id>`).
fn gpu_requests(spec: &StartSpec) -> Option<Vec<bollard::models::DeviceRequest>> {
    let devices = crate::gpu::nvidia_devices(spec.gpu.as_deref()?)?;
    Some(vec![if devices.is_empty() {
        bollard::models::DeviceRequest {
            driver: Some("nvidia".into()),
            count: Some(-1),
            capabilities: Some(vec![vec!["gpu".into()]]),
            ..Default::default()
        }
    } else {
        // The named GPUs only (`--gpus device=<id>[,<id>]`).
        bollard::models::DeviceRequest {
            driver: Some("nvidia".into()),
            device_ids: Some(devices),
            capabilities: Some(vec![vec!["gpu".into()]]),
            ..Default::default()
        }
    }])
}

/// `/dev/shm` of a sandbox container: half its memory limit, at most
/// 2 GiB and at least Docker's 64 MiB. Docker's 64 MiB default crashes
/// browsers (Chromium and Firefox keep renderer buffers there); the size is
/// a ceiling, not an allocation, and tmpfs pages count against the
/// container's memory limit, so it never raises the real cap.
/// A container CPU limit is a ceiling, and Docker refuses one above the CPUs
/// the engine has ("range of CPUs is from 0.01 to N"). Cap it there: the
/// container gets every CPU the engine has, which is all it could use anyway.
/// `engine_cpus <= 0` (unknown) leaves the request as is.
fn cap_nano_cpus(requested: i64, engine_cpus: i64) -> i64 {
    if engine_cpus > 0 {
        requested.min(engine_cpus * 1_000_000_000)
    } else {
        requested
    }
}

/// `mb` MiB in bytes, as Docker takes a limit. One too large to say is the
/// largest there is: wrapped around it could be 0, which means no limit.
fn memory_bytes(mb: u64) -> i64 {
    i64::try_from(mb)
        .unwrap_or(i64::MAX)
        .saturating_mul(1 << 20)
}

pub fn shm_size_bytes(memory_mb: u64) -> i64 {
    const MIB: i64 = 1024 * 1024;
    let half = memory_bytes(memory_mb) / 2;
    half.clamp(64 * MIB, 2048 * MIB)
}

/// The hostname sidecars reach the sandbox at.
pub const MAIN_HOSTNAME: &str = "main";

/// `/etc/hosts` entries naming every container of a sidecar group, so the
/// sandbox reaches a sidecar at its name and a sidecar reaches the sandbox
/// at [`MAIN_HOSTNAME`]. They all share the sandbox's network
/// namespace, so every name is loopback. Sidecars joined with
/// `container:<sandbox>` networking use the sandbox's `/etc/hosts` (Docker
/// refuses `--add-host` on them), so the entries go on the sandbox only.
/// `None` without sidecars, so plain sandboxes are unchanged.
fn sidecar_hosts(spec: &StartSpec) -> Option<Vec<String>> {
    let mut hosts: Vec<String> = Vec::new();
    if !spec.sidecars.is_empty() {
        hosts.extend(
            std::iter::once(MAIN_HOSTNAME)
                .chain(spec.sidecars.iter().map(|s| s.name.as_str()))
                .map(|h| format!("{h}:127.0.0.1")),
        );
    }
    // `host`: the computer that runs it, as on every runtime (only the
    // ports its rules open answer there). Only under the secure default,
    // where the host's rules decide.
    if egress::secure() {
        hosts.push(format!("{}:host-gateway", crate::tree::HOST_NAME));
    }
    (!hosts.is_empty()).then_some(hosts)
}

/// Why a sandbox with sidecars cannot run on gVisor under Docker.
pub const SIDECARS_NEED_RUNC: &str = "sidecars share a network namespace, which gVisor can't do \
     under Docker. Pass runtime='runc' to run this group on runc";

/// Normalizes a user-facing container runtime name: `runc`, or `runsc`
/// (also `gvisor`). `None` for anything else.
pub fn normalize_container_runtime(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "runc" => Some("runc"),
        "runsc" | "gvisor" => Some("runsc"),
        _ => None,
    }
}

/// The group's OCI runtime. `explicit` is the user's choice (`runc` /
/// `runsc`), `resolved` what the engine would pick (`runsc` when gVisor is
/// available). runc only when chosen explicitly or when gVisor is not
/// available at all; sidecars that would land on gVisor fail fast.
pub fn choose_group_runtime(
    explicit: Option<&str>,
    resolved: &str,
    sidecars: bool,
) -> Result<String> {
    let runtime = match explicit.map(|e| normalize_container_runtime(e).ok_or(e)) {
        Some(Ok("runc")) => "runc".to_string(),
        Some(Ok(_)) if resolved != "runsc" => {
            return Err(VmmError::missing(
                "gVisor (runsc)",
                "runtime='gvisor' was requested but the engine has no runsc",
            ));
        }
        Some(Ok(_)) => "runsc".to_string(),
        Some(Err(other)) => {
            return Err(VmmError::invalid(format!(
                "unknown container runtime {other:?} (use runc or gvisor)"
            )));
        }
        None => resolved.to_string(),
    };
    if sidecars && runtime == "runsc" {
        return Err(VmmError::Unsupported {
            backend: BackendKind::Container.as_str(),
            op: SIDECARS_NEED_RUNC,
        });
    }
    Ok(runtime)
}

/// Docker container name of sidecar `sidecar` of sandbox `sandbox`.
pub fn sidecar_container_name(sandbox: &str, sidecar: &str) -> String {
    format!("{sandbox}-sc-{sidecar}")
}

/// The Docker create body for a sidecar: the sandbox's network namespace,
/// its own image, command and environment, and the default resources.
fn sidecar_body(sandbox: &str, sc: &SidecarSpec, runtime: String) -> ContainerCreateBody {
    let mut labels = HashMap::new();
    labels.insert(LABEL_SANDBOX.to_string(), "true".to_string());
    labels.insert(LABEL_SIDECAR_OF.to_string(), sandbox.to_string());
    labels.insert("cua.sandbox.sidecar".to_string(), sc.name.clone());
    labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
    labels.insert(LABEL_KIND.to_string(), "sidecar".to_string());
    labels.insert(LABEL_CREATED.to_string(), host::now_secs().to_string());
    labels.insert(LABEL_HOME.to_string(), home_tag());
    ContainerCreateBody {
        image: Some(sc.image.clone()),
        env: (!sc.env.is_empty()).then(|| sc.env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
        entrypoint: sc.command.clone().filter(|c| !c.is_empty()),
        cmd: sc
            .command
            .as_ref()
            .filter(|c| !c.is_empty())
            .map(|_| Vec::new()),
        labels: Some(labels),
        host_config: Some(HostConfig {
            runtime: Some(runtime),
            network_mode: Some(format!("container:{sandbox}")),
            nano_cpus: Some(SIDECAR_NANO_CPUS),
            memory: Some(SIDECAR_MEMORY_BYTES),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Tries at one container image pull: a network drop mid-pull is common on
/// home and mobile networks, and a second try continues from the layers the
/// engine already has.
const PULL_ATTEMPTS: u32 = 3;

/// The pause before try `attempt` + 1 (2 s, then 4 s).
fn pull_retry_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs(2u64 << attempt.saturating_sub(1).min(3))
}

/// Whether a pull's error is the network dropping (worth another try), not
/// the image, the credentials or the disk (which a retry cannot fix).
fn pull_error_is_transient(message: &str) -> bool {
    let l = message.to_ascii_lowercase();
    const PERMANENT: &[&str] = &[
        "not found",
        "manifest unknown",
        "unauthorized",
        "denied",
        "authentication required",
        "no space left",
        "invalid reference",
        "no matching manifest",
        "toomanyrequests",
        "rate limit",
    ];
    if PERMANENT.iter().any(|p| l.contains(p)) || cua_create_failure::untrusted_certificate(&l) {
        return false;
    }
    const TRANSIENT: &[&str] = &[
        "timeout",
        "timed out",
        "connection reset",
        "connection refused",
        "connection closed",
        "broken pipe",
        "unexpected eof",
        "unexpected end of",
        "tls handshake",
        "temporary failure",
        "no such host",
        "service unavailable",
        "bad gateway",
        "gateway timeout",
        "502",
        "503",
        "504",
        "i/o error",
        "network is unreachable",
        "eof",
    ];
    TRANSIENT.iter().any(|t| l.contains(t))
}

/// Share of a container image pull spent downloading layers (the rest is
/// extracting them), from a measured cold pull of `linux:24.04-slim` on an
/// Apple silicon Mac (Docker 29, containerd image store): about 6 s down,
/// 7 s extracting.
const DOWNLOAD_SHARE: f64 = 0.5;

/// How the engine's pull progress names a layer: the first 12 hex digits
/// of its digest.
fn layer_id(digest: &str) -> String {
    let hex = digest.rsplit(':').next().unwrap_or(digest);
    hex.chars().take(12).collect()
}

/// One pull fraction from the download's and the extraction's (each by
/// bytes; unknown until a layer reports its size).
fn pull_fraction(download: Option<f64>, extract: Option<f64>) -> Option<f64> {
    download.map(|d| DOWNLOAD_SHARE * d + (1.0 - DOWNLOAD_SHARE) * extract.unwrap_or(0.0))
}

#[cfg(all(test, unix))]
mod hardening_tests;

#[cfg(test)]
mod tests {
    /// An engine on one end of an in-memory stream: answers one request with
    /// `reply` and returns what it was sent.
    async fn one_request(mut io: tokio::io::DuplexStream, reply: &'static [u8]) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut got = Vec::new();
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            assert_ne!(io.read_buf(&mut got).await.unwrap(), 0, "closed early");
        }
        io.write_all(reply).await.unwrap();
        String::from_utf8(got).unwrap()
    }

    #[tokio::test]
    async fn every_request_opens_a_connection_that_is_checked_first() {
        let (seen, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let docker = connect_each(move || {
            let seen = seen.clone();
            async move {
                let (ours, theirs) = tokio::io::duplex(1024);
                tokio::spawn(async move {
                    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nOK";
                    let _ = seen.send(one_request(theirs, reply).await);
                });
                Ok(ours)
            }
        })
        .unwrap();
        for _ in 0..2 {
            assert_eq!(docker.ping().await.unwrap(), "OK");
            let sent = requests.recv().await.unwrap();
            assert!(sent.starts_with("GET /_ping HTTP/1.1\r\n"), "{sent}");
            assert!(sent.contains("Host: localhost\r\n"), "{sent}");
        }
    }

    /// The engine changed hands after the client was made: the next request is
    /// refused, and the reason reaches the user.
    #[tokio::test]
    async fn a_server_that_fails_the_check_gets_no_request() {
        let docker = connect_each(|| async {
            Err::<tokio::io::DuplexStream, _>(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "security: belongs to another account",
            ))
        })
        .unwrap();
        let e = engine_err(docker.ping().await.unwrap_err()).to_string();
        assert!(e.contains("security: belongs to another account"), "{e}");
    }

    /// An exec's stream: the connection is upgraded and carries raw bytes.
    #[tokio::test]
    async fn an_exec_stream_works_over_a_checked_connection() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let docker = connect_each(|| async {
            let (ours, mut theirs) = tokio::io::duplex(1024);
            tokio::spawn(async move {
                let mut got = Vec::new();
                // The head and its small JSON body.
                while !got.ends_with(b"}") {
                    assert_ne!(theirs.read_buf(&mut got).await.unwrap(), 0);
                }
                theirs
                    .write_all(
                        b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n",
                    )
                    .await
                    .unwrap();
                let mut input = [0; 4];
                theirs.read_exact(&mut input).await.unwrap();
                // One stdout frame that echoes it.
                theirs.write_all(&[1, 0, 0, 0, 0, 0, 0, 4]).await.unwrap();
                theirs.write_all(&input).await.unwrap();
            });
            Ok(ours)
        })
        .unwrap();
        let StartExecResults::Attached {
            mut output,
            mut input,
        } = docker
            .start_exec("abc", None::<StartExecOptions>)
            .await
            .unwrap()
        else {
            panic!("not attached");
        };
        input.write_all(b"ping").await.unwrap();
        input.flush().await.unwrap();
        let chunk = output.next().await.unwrap().unwrap();
        assert_eq!(&chunk.into_bytes()[..], b"ping");
    }

    /// A Space that keeps its files starts on plain runsc; restoring a memory
    /// checkpoint, or discarding files, runs under the cua-runsc wrapper.
    #[test]
    fn a_space_that_keeps_its_files_skips_the_wrapper_unless_it_restores() {
        assert!(
            !wants_wrapper(false, true),
            "a fresh start that keeps files"
        );
        assert!(
            wants_wrapper(true, true),
            "a restore always needs the wrapper"
        );
        assert!(
            wants_wrapper(false, false),
            "files discarded: today's behavior"
        );
        assert!(wants_wrapper(true, false));
    }

    /// A checkpoint of a Space that keeps its files is a `docker commit`: the
    /// stream through `exec tar` took 46 s to 6 minutes for a desktop image.
    #[test]
    fn only_a_gvisor_root_a_commit_cannot_see_is_streamed() {
        assert!(
            !stream_rootfs(true, true, true),
            "plain runsc, files kept: commit"
        );
        assert!(
            stream_rootfs(true, true, false),
            "wrapper or root:self: stream"
        );
        assert!(!stream_rootfs(true, false, false), "not running: commit");
        assert!(!stream_rootfs(false, true, false), "runc: commit");
    }

    #[test]
    fn files_are_kept_unless_discard_is_asked_for() {
        assert!(
            keep_files_from(None) && keep_files_from(Some("keep")) && keep_files_from(Some(""))
        );
        assert!(!keep_files_from(Some("discard")) && !keep_files_from(Some(" discard ")));
    }

    /// An engine that does not know the container says so (`Ok(None)`, so the
    /// caller asks the next engine); one that has it returns its console.
    #[cfg(unix)]
    #[tokio::test]
    async fn console_log_tells_a_missing_container_from_a_present_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let n = c.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let reply = if req.contains("/containers/present/logs") {
                        // One stdout frame (multiplexed stream): "hello\n".
                        let mut body = vec![1u8, 0, 0, 0, 0, 0, 0, 6];
                        body.extend_from_slice(b"hello\n");
                        let mut r = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/vnd.docker.raw-stream\r\ncontent-length: {}\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend(body);
                        r
                    } else {
                        let body = br#"{"message":"No such container: absent"}"#;
                        let mut r = format!(
                            "HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        r.extend_from_slice(body);
                        r
                    };
                    let _ = c.write_all(&reply).await;
                });
            }
        });
        let uri = format!("unix://{}", sock.display());
        assert_eq!(console_log(&uri, "absent", 10).await.unwrap(), None);
        assert_eq!(
            console_log(&uri, "present", 10).await.unwrap().as_deref(),
            Some("hello\n")
        );
    }

    /// A multi-byte character whose bytes land in separate Docker log frames
    /// must come through whole, not as replacement characters.
    #[cfg(unix)]
    #[tokio::test]
    async fn console_log_keeps_a_multibyte_character_split_across_frames() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = c.read(&mut buf).await;
                    // Two stdout frames that split "café\n" between the bytes
                    // of 'é' (U+00E9 = 0xC3 0xA9).
                    // Frame 1: stdout, 4 bytes: b"caf\xc3"
                    let mut body = vec![1u8, 0, 0, 0, 0, 0, 0, 4];
                    body.extend_from_slice(b"caf\xc3");
                    // Frame 2: stdout, 2 bytes: b"\xa9\n"
                    body.extend_from_slice(&[1u8, 0, 0, 0, 0, 0, 0, 2]);
                    body.extend_from_slice(b"\xa9\n");
                    let r = format!(
                        "HTTP/1.1 200 OK\r\n\
                         content-type: application/vnd.docker.raw-stream\r\n\
                         content-length: {}\r\n\r\n",
                        body.len()
                    );
                    let mut r = r.into_bytes();
                    r.extend(body);
                    let _ = c.write_all(&r).await;
                });
            }
        });
        let uri = format!("unix://{}", sock.display());
        let got = console_log(&uri, "split", 10).await.unwrap().unwrap();
        assert_eq!(got, "caf\u{e9}\n", "split character must not be replaced");
    }

    use super::*;

    #[test]
    fn pool_hosts_can_require_gvisor_by_environment() {
        assert!(require_gvisor_from(Some("1")));
        assert!(require_gvisor_from(Some(" true ")));
        assert!(!require_gvisor_from(Some("0")));
        assert!(!require_gvisor_from(Some("")));
        assert!(!require_gvisor_from(None));
    }

    struct NoSpace;
    impl crate::disk::SpaceProbe for NoSpace {
        fn space(&self, _: &std::path::Path) -> std::io::Result<crate::disk::Space> {
            Err(std::io::Error::other("unreadable"))
        }
    }
    struct Roomy;
    impl crate::disk::SpaceProbe for Roomy {
        fn space(&self, _: &std::path::Path) -> std::io::Result<crate::disk::Space> {
            Ok(crate::disk::Space {
                available: 1 << 40,
                total: 1 << 41,
            })
        }
    }

    #[test]
    fn pull_space_follows_the_engine_data_root_only_on_a_native_host() {
        let home = std::path::PathBuf::from("/home/u/.cua");
        let root = Some("/var/lib/docker");
        let pick = |k: &EngineKind, os, r, p: &dyn crate::disk::SpaceProbe| {
            pull_space_path(k, os, r, p, home.clone())
        };
        assert_eq!(
            pick(&EngineKind::NativeLinux, "linux", root, &Roomy),
            std::path::PathBuf::from("/var/lib/docker")
        );
        // Unknown root, unreadable root, or an engine in a VM: the host check.
        assert_eq!(pick(&EngineKind::NativeLinux, "linux", None, &Roomy), home);
        assert_eq!(
            pick(&EngineKind::NativeLinux, "linux", root, &NoSpace),
            home
        );
        assert_eq!(pick(&EngineKind::NativeLinux, "macos", root, &Roomy), home);
        let colima = EngineKind::Colima {
            profile: "default".into(),
        };
        assert_eq!(pick(&colima, "linux", root, &Roomy), home);
        assert_eq!(
            pick(&EngineKind::DockerDesktop, "macos", root, &Roomy),
            home
        );
    }

    #[test]
    fn pull_space_path_rejects_a_relative_root() {
        let home = std::path::PathBuf::from("/h");
        assert_eq!(
            pull_space_path(
                &EngineKind::NativeLinux,
                "linux",
                Some("docker"),
                &Roomy,
                home.clone()
            ),
            home
        );
    }

    #[tokio::test]
    async fn concurrent_pulls_of_one_image_take_turns() {
        let a = pull_gate("registry.example/img:1");
        let b = pull_gate("registry.example/img:1");
        let other = pull_gate("registry.example/img:2");
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        assert!(!std::sync::Arc::ptr_eq(&a, &other));
        let held = a.lock().await;
        assert!(b.try_lock().is_err(), "a second pull of the image waits");
        assert!(other.try_lock().is_ok(), "another image does not");
        drop(held);
        assert!(b.try_lock().is_ok());
    }

    fn inspected(
        status: bollard::models::ContainerStateStatusEnum,
        finished: &str,
        code: i64,
        oom: bool,
    ) -> bollard::models::ContainerInspectResponse {
        bollard::models::ContainerInspectResponse {
            state: Some(bollard::models::ContainerState {
                status: Some(status),
                finished_at: Some(finished.into()),
                exit_code: Some(code),
                oom_killed: Some(oom),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_stopped_container_says_how_it_ended() {
        use bollard::models::ContainerStateStatusEnum as S;
        let at = "2026-10-15T20:40:01.60761462Z";
        // What the engine recorded for a Space the guest kernel killed.
        assert_eq!(
            ContainerRuntime::exit_from(&inspected(S::EXITED, at, 137, true)),
            Some(ExitRecord {
                exit_code: 137,
                oom_killed: true
            })
        );
        assert_eq!(
            ContainerRuntime::exit_from(&inspected(S::DEAD, at, 1, false)),
            Some(ExitRecord {
                exit_code: 1,
                oom_killed: false
            })
        );
        // Running, or created and never started: nothing ended.
        assert_eq!(
            ContainerRuntime::exit_from(&inspected(S::RUNNING, at, 0, false)),
            None
        );
        assert_eq!(
            ContainerRuntime::exit_from(&inspected(S::EXITED, "0001-01-01T00:00:00Z", 0, false)),
            None
        );
    }

    #[test]
    fn a_dropped_network_is_retried_but_a_bad_image_or_disk_is_not() {
        for m in [
            "error pulling image: net/http: TLS handshake timeout",
            "read tcp 10.0.0.2:5000: connection reset by peer",
            "Get \"https://registry-1.docker.io/v2/\": dial tcp: lookup registry-1.docker.io: no such host",
            "unexpected EOF",
            "Error response from daemon: received unexpected HTTP status: 503 Service Unavailable",
        ] {
            assert!(pull_error_is_transient(m), "{m}");
        }
        for m in [
            "manifest for cua/x:1 not found: manifest unknown",
            "pull access denied for x, repository does not exist or may require authorization",
            "unauthorized: authentication required",
            "write /var/lib/docker/tmp: no space left on device",
            "toomanyrequests: You have reached your pull rate limit (timeout)",
            // The digest has a 503 in it.
            "sha256:1eb503: tls: failed to verify certificate: x509: certificate signed by unknown authority",
            "boom",
        ] {
            assert!(!pull_error_is_transient(m), "{m}");
        }
    }

    #[test]
    fn the_pull_pauses_grow_and_stay_short() {
        assert_eq!(pull_retry_delay(1), std::time::Duration::from_secs(2));
        assert_eq!(pull_retry_delay(2), std::time::Duration::from_secs(4));
        assert!(pull_retry_delay(9) <= std::time::Duration::from_secs(16));
    }

    #[test]
    fn bulk_timeout_defaults_and_overrides() {
        assert_eq!(bulk_timeout_from(None), Duration::from_secs(1800));
        assert_eq!(bulk_timeout_from(Some("7200")), Duration::from_secs(7200));
        assert_eq!(bulk_timeout_from(Some("0")), Duration::from_secs(1800));
        assert_eq!(bulk_timeout_from(Some("abc")), Duration::from_secs(1800));
        assert!(bulk_timeout() > Duration::from_secs(120));
    }

    #[test]
    fn manifest_layers_give_a_pull_its_total_and_count_what_exists() {
        let a = format!("sha256:{}", "a1".repeat(32));
        let b = format!("sha256:{}", "b2".repeat(32));
        assert_eq!(layer_id(&a), "a1a1a1a1a1a1");
        let mut down = crate::progress::Bytes::default();
        for (d, size) in [(&a, 300u64), (&b, 100u64)] {
            down.update(&layer_id(d), 0, size);
        }
        assert_eq!(down.totals(), (0, 400), "the total from the start");
        // The engine already has `a` ("Already exists"): it counts as done.
        down.complete(&layer_id(&a));
        down.update(&layer_id(&b), 50, 100);
        assert_eq!(down.totals(), (350, 400));
    }

    #[test]
    fn a_pull_moves_through_download_then_extraction() {
        let mut down = crate::progress::Bytes::default();
        let mut ext = crate::progress::Bytes::default();
        assert_eq!(
            pull_fraction(down.fraction(), ext.fraction()),
            None,
            "no size yet"
        );
        down.update("a", 50, 100);
        assert_eq!(pull_fraction(down.fraction(), ext.fraction()), Some(0.25));
        down.complete("a");
        ext.update("a", 50, 100);
        assert_eq!(pull_fraction(down.fraction(), ext.fraction()), Some(0.75));
        assert_eq!(ext.fraction_of("a"), Some(0.5));
        assert_eq!(ext.fraction_of("b"), None);
        ext.complete("a");
        assert_eq!(pull_fraction(down.fraction(), ext.fraction()), Some(1.0));
    }

    #[test]
    fn mounts_become_binds_read_only_when_asked() {
        let mut spec = StartSpec::new(
            "sb",
            ImageSource::Oci {
                reference: "img:1".into(),
            },
        );
        let plain = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(plain.host_config.unwrap().binds, None);
        spec.mounts = vec![
            crate::Mount {
                host: "/srv/cua/jobs/cj-1".into(),
                guest: "/cua/job".into(),
                read_only: false,
            },
            crate::Mount {
                host: "/srv/cua/tools".into(),
                guest: "/cua/tools".into(),
                read_only: true,
            },
        ];
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(
            body.host_config.unwrap().binds.unwrap(),
            [
                "/srv/cua/jobs/cj-1:/cua/job",
                "/srv/cua/tools:/cua/tools:ro"
            ]
        );
        // Checked before anything is created: absolute existing host
        // directories, absolute guest paths, each guest path once.
        let e = crate::types::check_mounts(BackendKind::Container, &spec.mounts)
            .unwrap_err()
            .to_string();
        assert!(e.contains("existing directory"), "{e}");
        let dir = tempfile::tempdir().unwrap();
        let ok = vec![crate::Mount {
            host: dir.path().to_path_buf(),
            guest: "/cua/job".into(),
            read_only: false,
        }];
        crate::types::check_mounts(BackendKind::Container, &ok).unwrap();
        let mut twice = ok.clone();
        twice.push(ok[0].clone());
        assert!(
            crate::types::check_mounts(BackendKind::Container, &twice)
                .unwrap_err()
                .to_string()
                .contains("two mounts at /cua/job")
        );
        let mut relative = ok.clone();
        relative[0].guest = "cua/job".into();
        assert!(crate::types::check_mounts(BackendKind::Container, &relative).is_err());
    }

    #[test]
    fn sidecars_share_the_sandbox_netns_and_publish_on_it() {
        let sc = SidecarSpec {
            name: "db".into(),
            image: "redis:7-alpine".into(),
            command: Some(vec!["redis-server".into(), "--port".into(), "6380".into()]),
            env: [("A".to_string(), "1".to_string())].into(),
            ports: vec![6380],
        };
        let spec = StartSpec::new("sb", ImageSource::Existing)
            .port(8000)
            .sidecar(sc.clone());
        let main = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        let bindings = main.host_config.clone().unwrap().port_bindings.unwrap();
        assert!(bindings.contains_key("8000/tcp") && bindings.contains_key("6380/tcp"));
        let body = sidecar_body("sb", &sc, "runc".into());
        let hc = body.host_config.unwrap();
        assert_eq!(hc.network_mode.as_deref(), Some("container:sb"));
        assert!(
            hc.extra_hosts.is_none(),
            "a container: network takes no hosts"
        );
        // Names resolve on every container of the group.
        let mut want = vec!["main:127.0.0.1".to_string(), "db:127.0.0.1".to_string()];
        if egress::secure() {
            want.push("host:host-gateway".to_string());
        }
        assert_eq!(main.host_config.as_ref().unwrap().extra_hosts, Some(want));
        assert!(
            hc.port_bindings.is_none(),
            "a container: network publishes nothing"
        );
        assert_eq!(hc.memory, Some(SIDECAR_MEMORY_BYTES));
        let labels = body.labels.unwrap();
        assert_eq!(labels.get(LABEL_SIDECAR_OF).map(String::as_str), Some("sb"));
        assert!(
            !labels.contains_key(LABEL_BACKEND),
            "sidecars are not listed as sandboxes"
        );
        assert_eq!(body.entrypoint.unwrap()[0], "redis-server");
        assert_eq!(body.env.unwrap(), vec!["A=1".to_string()]);
        assert_eq!(sidecar_container_name("sb", "db"), "sb-sc-db");
    }

    #[test]
    fn sidecars_never_fall_back_to_runc_silently() {
        // The engine has gVisor: sidecars fail unless runc is explicit.
        let err = choose_group_runtime(None, "runsc", true).unwrap_err();
        assert!(matches!(err, VmmError::Unsupported { .. }), "{err}");
        assert!(err.to_string().contains("runtime='runc'"), "{err}");
        assert_eq!(
            choose_group_runtime(Some("runc"), "runsc", true).unwrap(),
            "runc"
        );
        assert!(choose_group_runtime(Some("gvisor"), "runsc", true).is_err());
        // No sidecars: gVisor stays the default; explicit runc is honored.
        assert_eq!(choose_group_runtime(None, "runsc", false).unwrap(), "runsc");
        assert_eq!(
            choose_group_runtime(Some("runc"), "runsc", false).unwrap(),
            "runc"
        );
        assert_eq!(
            choose_group_runtime(Some("gvisor"), "runsc", false).unwrap(),
            "runsc"
        );
        // An engine without gVisor already runs runc (the documented
        // fallback); explicit gVisor there is an error.
        assert_eq!(choose_group_runtime(None, "runc", true).unwrap(), "runc");
        assert!(choose_group_runtime(Some("gvisor"), "runc", false).is_err());
        assert!(choose_group_runtime(Some("kata"), "runsc", false).is_err());
    }

    #[test]
    fn credentials_scope_to_their_registry() {
        use crate::registry_auth::registry_of;
        let c = RegistryCredentials::new("u", "p").for_registry("localhost:5000");
        assert!(c.applies_to(&registry_of("localhost:5000/app:1")));
        assert!(!c.applies_to(&registry_of("python:3.12-slim")));
        let hub = RegistryCredentials::new("u", "p").for_registry("index.docker.io");
        assert!(hub.applies_to(&registry_of("library/python")));
        let dbg = format!("{:?}", RegistryCredentials::new("u", "s3cret"));
        assert!(
            dbg.contains("<redacted>") && !dbg.contains("s3cret"),
            "{dbg}"
        );
    }

    #[test]
    fn a_cpu_limit_is_capped_at_the_engine_cpus() {
        assert_eq!(cap_nano_cpus(4_000_000_000, 2), 2_000_000_000);
        assert_eq!(cap_nano_cpus(1_000_000_000, 2), 1_000_000_000);
        assert_eq!(cap_nano_cpus(4_000_000_000, 0), 4_000_000_000);
    }

    #[test]
    fn a_memory_limit_never_wraps_into_no_limit() {
        // 2^44 MiB is 2^64 bytes: 0 to Docker, which means unlimited.
        let mut spec = StartSpec::new("s", ImageSource::oci("img"));
        for mb in [1 << 44, u64::MAX] {
            spec.memory_mb = mb;
            let body = create_body("s", "img", &spec, HashMap::new(), "runc".into());
            assert_eq!(body.host_config.unwrap().memory, Some(i64::MAX));
        }
    }

    #[test]
    fn shm_is_half_the_memory_within_64_mib_and_2_gib() {
        const MIB: i64 = 1024 * 1024;
        assert_eq!(shm_size_bytes(4096), 2048 * MIB);
        assert_eq!(shm_size_bytes(16384), 2048 * MIB);
        assert_eq!(shm_size_bytes(2048), 1024 * MIB);
        assert_eq!(shm_size_bytes(64), 64 * MIB);
    }

    #[test]
    fn only_gvisor_sandboxes_can_mount_the_volume() {
        let spec = StartSpec::new("sb", ImageSource::Existing).port(3211);
        let gvisor = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(
            gvisor.host_config.unwrap().cap_add,
            Some(vec!["SYS_ADMIN".to_string()])
        );
        let runc = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        assert_eq!(runc.host_config.unwrap().cap_add, None);
    }

    #[test]
    fn a_gpu_container_asks_the_engine_for_every_nvidia_gpu() {
        let mut spec = StartSpec::new("sb", ImageSource::Existing);
        let plain = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        assert_eq!(plain.host_config.unwrap().device_requests, None);
        spec.gpu = Some(crate::gpu::NVIDIA.into());
        let gpu = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        let req = gpu.host_config.unwrap().device_requests.unwrap();
        assert_eq!(req.len(), 1);
        assert_eq!(req[0].driver.as_deref(), Some("nvidia"));
        assert_eq!(req[0].count, Some(-1), "all of them");
        assert_eq!(req[0].capabilities, Some(vec![vec!["gpu".to_string()]]));
    }

    #[test]
    fn named_nvidia_gpus_become_device_ids() {
        let mut spec = StartSpec::new("sb", ImageSource::Existing);
        spec.gpu = Some("nvidia:GPU-aaaa,GPU-bbbb".into());
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        let req = body.host_config.unwrap().device_requests.unwrap();
        assert_eq!(req.len(), 1);
        assert_eq!(req[0].driver.as_deref(), Some("nvidia"));
        assert_eq!(req[0].count, None, "the named GPUs, not all of them");
        assert_eq!(
            req[0].device_ids,
            Some(vec!["GPU-aaaa".to_string(), "GPU-bbbb".to_string()])
        );
        assert_eq!(req[0].capabilities, Some(vec![vec!["gpu".to_string()]]));
        spec.gpu = Some("virgl".into());
        let none = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        assert_eq!(none.host_config.unwrap().device_requests, None);
    }

    #[tokio::test]
    async fn a_slow_engine_gets_more_pings_before_the_create_fails() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = AtomicU32::new(0);
        // Answers on the third ping, like an engine still starting.
        let r: std::result::Result<&str, &str> = ping_patiently(
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move { if n < 3 { Err("starting") } else { Ok("OK") } }
            },
            5,
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(r, Ok("OK"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // One that never answers stops at the limit and keeps the last error.
        let calls = AtomicU32::new(0);
        let r: std::result::Result<(), u32> = ping_patiently(
            || {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Err(n) }
            },
            4,
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(r, Err(4));

        // One attempt (a socket that is not even accepting) does not wait.
        let calls = AtomicU32::new(0);
        let _: std::result::Result<(), ()> = ping_patiently(
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(()) }
            },
            1,
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_taken_host_port_is_told_apart() {
        assert!(is_port_conflict(
            "Docker responded with status code 500: failed to set up container networking: driver failed programming external connectivity on endpoint s (x): failed to bind host port 127.0.0.1:60052/tcp: address already in use"
        ));
        assert!(is_port_conflict(
            "Bind for 127.0.0.1:5000 failed: port is already allocated"
        ));
        assert!(!is_port_conflict("no such image: x"));
        assert!(!is_port_conflict("OCI runtime create failed"));
    }

    #[test]
    fn a_wsl_gpu_container_gets_dxg_and_the_driver_libraries() {
        let mut spec = StartSpec::new("sb", ImageSource::Existing);
        spec.gpu = Some(crate::gpu::NVIDIA.into());
        let mut body = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        assert!(body.host_config.as_ref().unwrap().device_requests.is_some());
        apply_wsl_gpu(&mut body);
        let hc = body.host_config.unwrap();
        assert!(hc.device_requests.is_none(), "no nvidia runtime to ask");
        assert_eq!(
            hc.devices.unwrap()[0].path_on_host.as_deref(),
            Some("/dev/dxg")
        );
        let binds = hc.binds.unwrap();
        assert!(binds.contains(&"/usr/lib/wsl:/usr/lib/wsl:ro".to_string()));
        assert!(
            binds
                .iter()
                .any(|b| b.ends_with(":/usr/local/bin/nvidia-smi:ro")),
            "a member's own PATH still finds nvidia-smi"
        );
        assert!(
            body.env
                .unwrap()
                .contains(&"LD_LIBRARY_PATH=/usr/lib/wsl/lib".to_string())
        );
    }

    #[test]
    fn create_body_carries_the_env_token() {
        let spec = StartSpec::new("sb", ImageSource::Existing)
            .env("CUA_ENV_TOKEN", "tok123")
            .port(3211);
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(
            body.healthcheck.as_ref().and_then(|h| h.test.clone()),
            Some(vec!["NONE".to_string()]),
            "the image's HEALTHCHECK is off (an exec into every Space every 10 s)"
        );
        let env = body.env.unwrap();
        assert!(env.contains(&"CUA_ENV_TOKEN=tok123".to_string()), "{env:?}");
        let hc = body.host_config.unwrap();
        assert_eq!(hc.runtime.as_deref(), Some("runsc"));
        // Default 2 GiB of memory: /dev/shm is 1 GiB, not Docker's 64 MiB.
        assert_eq!(hc.shm_size, Some(1024 * 1024 * 1024));
        assert!(hc.port_bindings.unwrap().contains_key("3211/tcp"));
        let plain = StartSpec::new("sb", ImageSource::Existing);
        let bare = create_body("sb", "img:1", &plain, HashMap::new(), "runc".into());
        assert!(bare.env.is_none());
        assert_eq!(
            bare.host_config.as_ref().unwrap().extra_hosts,
            egress::secure().then(|| vec!["host:host-gateway".to_string()]),
            "no sidecars: only `host` (under the secure default)"
        );
        assert!(
            bare.entrypoint.is_none() && bare.cmd.is_none(),
            "the image decides"
        );
    }

    #[test]
    fn everything_the_sdk_creates_is_labelled() {
        let mut spec = StartSpec::new("sb", ImageSource::Existing);
        spec.labels
            .insert(LABEL_EPHEMERAL.to_string(), "true".to_string());
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runc".into());
        let l = body.labels.unwrap();
        assert_eq!(l.get(LABEL_MANAGED).map(String::as_str), Some("true"));
        assert_eq!(l.get(LABEL_KIND).map(String::as_str), Some("sandbox"));
        assert_eq!(l.get(LABEL_EPHEMERAL).map(String::as_str), Some("true"));
        assert!(
            l.get(LABEL_CREATED)
                .is_some_and(|c| c.parse::<u64>().is_ok())
        );
        // A build container names its own kind.
        let mut b = StartSpec::new("cua-build-ctr-1", ImageSource::Existing);
        b.labels.insert(LABEL_KIND.to_string(), "build".to_string());
        let body = create_body(
            "cua-build-ctr-1",
            "img:1",
            &b,
            HashMap::new(),
            "runc".into(),
        );
        assert_eq!(
            body.labels.unwrap().get(LABEL_KIND).map(String::as_str),
            Some("build")
        );
        let sc = SidecarSpec {
            name: "db".into(),
            image: "postgres:16".into(),
            command: None,
            env: Default::default(),
            ports: vec![],
        };
        let l = sidecar_body("sb", &sc, "runc".into()).labels.unwrap();
        assert_eq!(l.get(LABEL_MANAGED).map(String::as_str), Some("true"));
        assert_eq!(l.get(LABEL_KIND).map(String::as_str), Some("sidecar"));
        // Images the backend writes carry the label through a LABEL change.
        assert_eq!(image_kind(CKPT_REPO, "sb-rebind"), "intermediate");
        assert_eq!(image_kind(CKPT_REPO, "fork-x"), "intermediate");
        assert_eq!(image_kind(rebind::REBIND_REPO, "sb.1f"), "intermediate");
        assert_eq!(image_kind(CKPT_REPO, "mine"), "checkpoint");
        assert_eq!(image_kind("cua-vmm/build", "cua-b-1"), "build-image");
        assert_eq!(
            managed_label_change(CKPT_REPO, "mine"),
            format!(
                "LABEL ai.cua.managed=true ai.cua.kind=checkpoint ai.cua.home={}",
                home_tag()
            )
        );
        assert_eq!(home_tag().len(), 12);
        assert_ne!(
            home_tag_for(std::path::Path::new("/a/.cua")),
            home_tag_for(std::path::Path::new("/b/.cua"))
        );
    }

    #[test]
    fn an_injected_spacesd_starts_as_root() {
        let mut spec = StartSpec::new("sb", ImageSource::Existing);
        assert_eq!(
            create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into()).user,
            None,
            "the image's own user"
        );
        spec.inject_spacesd = Some("/host/cua-spacesd-linux-aarch64".into());
        spec.command = Some(crate::inject::wrapper_command(
            &crate::OciRunConfig {
                user: Some("node".into()),
                ..Default::default()
            },
            None,
        ));
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(body.user.as_deref(), Some("0"));
        assert_eq!(
            body.entrypoint
                .as_deref()
                .and_then(|e| e.first())
                .map(String::as_str),
            Some(crate::inject::GUEST_PATH)
        );
    }

    #[test]
    fn an_images_config_becomes_a_run_config() {
        let cfg = bollard::models::ImageConfig {
            entrypoint: Some(vec!["/entry".into()]),
            cmd: Some(vec!["serve".into()]),
            user: Some("app".into()),
            working_dir: Some("".into()),
            env: Some(vec!["A=1".into()]),
            ..Default::default()
        };
        let run = run_config_of(Some(&cfg));
        assert_eq!(run.entrypoint, ["/entry"]);
        assert_eq!(run.cmd, ["serve"]);
        assert_eq!(run.user.as_deref(), Some("app"));
        assert_eq!(run.working_dir, None, "an empty WorkingDir is none");
        assert_eq!(run_config_of(None), crate::OciRunConfig::default());
    }

    #[test]
    fn create_body_command_replaces_entrypoint_and_cmd() {
        let spec = StartSpec::new("sb", ImageSource::Existing)
            .command(["python", "-m", "srv"])
            .env("K", "v");
        let body = create_body("sb", "img:1", &spec, HashMap::new(), "runsc".into());
        assert_eq!(
            body.entrypoint.as_deref(),
            Some(&["python".to_string(), "-m".into(), "srv".into()][..])
        );
        assert_eq!(body.cmd.as_deref(), Some(&[][..]));
        assert_eq!(body.env.unwrap(), vec!["K=v".to_string()]);
    }

    #[test]
    fn splits_tags_and_digests() {
        assert_eq!(split_tag("alpine"), ("alpine".into(), "latest".into()));
        assert_eq!(split_tag("alpine:3.20"), ("alpine".into(), "3.20".into()));
        assert_eq!(
            split_tag("localhost:5000/x"),
            ("localhost:5000/x".into(), "latest".into())
        );
        assert_eq!(
            split_tag("localhost:5000/x:1"),
            ("localhost:5000/x".into(), "1".into())
        );
        assert_eq!(
            split_tag("r.io/a@sha256:ab"),
            ("r.io/a@sha256:ab".into(), String::new())
        );
    }

    #[test]
    fn endpoints_prefer_ipv4_bindings() {
        let mut ports = HashMap::new();
        ports.insert(
            "8080/tcp".to_string(),
            Some(vec![
                PortBinding {
                    host_ip: Some("::".into()),
                    host_port: Some("1".into()),
                },
                PortBinding {
                    host_ip: Some("127.0.0.1".into()),
                    host_port: Some("32768".into()),
                },
            ]),
        );
        ports.insert(
            "53/udp".to_string(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some("9".into()),
            }]),
        );
        let i = bollard::models::ContainerInspectResponse {
            id: Some("abc".into()),
            network_settings: Some(bollard::models::NetworkSettings {
                ports: Some(ports),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ep = ContainerRuntime::endpoints_from(&i);
        assert_eq!(ep.ports, BTreeMap::from([(8080, 32768)]));
        assert_eq!(ep.container_id.as_deref(), Some("abc"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn podman_api_version_retries_after_transient_error_and_decide_runtime_uses_podman_plan()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let make_rt = |uri: String, kind: EngineKind, require_gvisor: bool| {
            let docker = Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION)
                .expect("connect mock socket");
            ContainerRuntime {
                docker,
                endpoint: EngineEndpoint {
                    kind,
                    uri,
                    source: "test".into(),
                },
                cfg: ContainerConfig {
                    prefer_gvisor: true,
                    allow_install_runsc: false,
                    require_gvisor,
                    ..ContainerConfig::default()
                },
                oci_runtime: Mutex::new(None),
                engine_cpus: Mutex::new(None),
                snap: tokio::sync::OnceCell::new(),
                runsc_files: tokio::sync::OnceCell::new(),
                podman_version: tokio::sync::OnceCell::new(),
                engine_caps: tokio::sync::Mutex::new(None),
                claimed_creates: std::sync::Mutex::new(HashMap::new()),
            }
        };

        let spawn_mock = |sock: std::path::PathBuf,
                          version_calls: Arc<AtomicUsize>,
                          version_body: &'static str,
                          fail_status: &'static str| {
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            tokio::spawn(async move {
                loop {
                    let Ok((mut c, _)) = listener.accept().await else {
                        return;
                    };
                    let calls = Arc::clone(&version_calls);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut chunk = [0u8; 512];
                        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            let Ok(n) = c.read(&mut chunk).await else {
                                return;
                            };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&chunk[..n]);
                        }
                        let req = String::from_utf8_lossy(&buf);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("");
                        let (status, body) = if path.ends_with("/version") {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            if n == 0 {
                                (fail_status, r#"{"message":"transient error"}"#)
                            } else {
                                ("200 OK", version_body)
                            }
                        } else if path.ends_with("/info") {
                            ("200 OK", r#"{"Runtimes":{"crun":{}}}"#)
                        } else {
                            ("404 Not Found", r#"{"message":"not found"}"#)
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = c.write_all(resp.as_bytes()).await;
                    });
                }
            })
        };

        let dir = tempfile::tempdir().unwrap();

        // Non-Podman socket kind (e.g. Podman serving /var/run/docker.sock):
        // transient 503 returns None without caching; next call succeeds and is cached.
        let docker_sock = dir.path().join("docker.sock");
        let docker_calls = Arc::new(AtomicUsize::new(0));
        let docker_srv = spawn_mock(
            docker_sock.clone(),
            Arc::clone(&docker_calls),
            r#"{"Components":[{"Name":"Podman Engine","Version":"6.2.1"}]}"#,
            "503 Service Unavailable",
        );
        let rt = make_rt(
            format!("unix://{}", docker_sock.display()),
            EngineKind::NativeLinux,
            true,
        );
        assert_eq!(rt.podman_api_version().await, None);
        assert_eq!(rt.podman_api_version().await, Some("6.2.1"));
        assert_eq!(rt.podman_api_version().await, Some("6.2.1"));
        assert_eq!(docker_calls.load(Ordering::SeqCst), 2);
        // decide_runtime uses EngineKind::Podman instead of the Docker NativeLinux plan.
        let err = rt.resolve_oci_runtime().await.unwrap_err().to_string();
        assert!(
            err.contains("Podman") && err.contains("containers.conf"),
            "{err}"
        );
        assert!(!err.contains("allow_install_runsc"), "{err}");
        docker_srv.abort();

        // Podman socket kind: transient 500 returns "4.0.0" fallback without caching;
        // next call returns the real version and caches it.
        let podman_sock = dir.path().join("podman.sock");
        let podman_calls = Arc::new(AtomicUsize::new(0));
        let podman_srv = spawn_mock(
            podman_sock.clone(),
            Arc::clone(&podman_calls),
            r#"{"Components":[{"Name":"Podman Engine","Version":"5.4.0"}]}"#,
            "500 Internal Server Error",
        );
        let rt = make_rt(
            format!("unix://{}", podman_sock.display()),
            EngineKind::Podman,
            false,
        );
        assert_eq!(rt.podman_api_version().await, Some("4.0.0"));
        assert_eq!(rt.podman_api_version().await, Some("5.4.0"));
        assert_eq!(rt.podman_api_version().await, Some("5.4.0"));
        assert_eq!(podman_calls.load(Ordering::SeqCst), 2);
        podman_srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn container_delete_if_owned_and_conflict_respect_create_id() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[derive(Default)]
        struct State {
            /// `(container_id, create_id_label)` for container named `"box"`.
            box_entry: Option<(String, Option<String>)>,
            deletes: Vec<String>,
            creates: Vec<String>,
            next_conflict: bool,
        }

        let state = Arc::new(std::sync::Mutex::new(State {
            box_entry: Some(("cid-aaa".into(), Some("create-a".into()))),
            ..Default::default()
        }));
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let st_srv = Arc::clone(&state);
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else {
                    return;
                };
                let st = Arc::clone(&st_srv);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = c.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let first = req.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let (status, body) = {
                        let mut g = st.lock().unwrap();
                        if method == "GET" && path.contains("/containers/json") {
                            ("200 OK", "[]".to_string())
                        } else if method == "GET" && path.ends_with("/containers/box/json") {
                            match &g.box_entry {
                                Some((cid, label)) => {
                                    let mut labels = serde_json::json!({
                                        LABEL_SANDBOX: "true",
                                        LABEL_NAME: "box",
                                    });
                                    if let Some(l) = label {
                                        labels[LABEL_CREATE] = l.as_str().into();
                                    }
                                    (
                                        "200 OK",
                                        serde_json::json!({
                                            "Id": cid,
                                            "Name": "/box",
                                            "Config": { "Labels": labels },
                                            "State": { "Status": "running" }
                                        })
                                        .to_string(),
                                    )
                                }
                                None => (
                                    "404 Not Found",
                                    r#"{"message":"No such container: box"}"#.to_string(),
                                ),
                            }
                        } else if method == "DELETE" && path.contains("/containers/") {
                            let target = path
                                .split("/containers/")
                                .nth(1)
                                .unwrap_or("")
                                .split('?')
                                .next()
                                .unwrap_or("")
                                .to_string();
                            g.deletes.push(target.clone());
                            let matched = g
                                .box_entry
                                .as_ref()
                                .is_some_and(|(cid, _)| cid == &target || target == "box");
                            if matched {
                                g.box_entry = None;
                                ("204 No Content", String::new())
                            } else {
                                ("404 Not Found", r#"{"message":"no such"}"#.to_string())
                            }
                        } else if method == "POST" && path.contains("/containers/create") {
                            g.creates.push(path.to_string());
                            if g.next_conflict {
                                (
                                    "409 Conflict",
                                    r#"{"message":"Conflict. The container name \"/box\" is already in use"}"#.to_string(),
                                )
                            } else {
                                g.box_entry = Some(("cid-new".into(), Some("create-b".into())));
                                (
                                    "201 Created",
                                    r#"{"Id":"cid-new","Warnings":[]}"#.to_string(),
                                )
                            }
                        } else if method == "GET" && path.ends_with("/info") {
                            (
                                "200 OK",
                                r#"{"NCPU":4,"Runtimes":{"runc":{"path":"runc"}}}"#.to_string(),
                            )
                        } else {
                            ("404 Not Found", r#"{"message":"unhandled"}"#.to_string())
                        }
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = c.write_all(reply.as_bytes()).await;
                });
            }
        });

        let uri = format!("unix://{}", sock.display());
        let docker = Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let rt = ContainerRuntime {
            docker,
            endpoint: EngineEndpoint {
                kind: EngineKind::NativeLinux,
                uri,
                source: "test".into(),
            },
            cfg: ContainerConfig {
                prefer_gvisor: false,
                ..ContainerConfig::default()
            },
            oci_runtime: Mutex::new(Some("runc".into())),
            engine_cpus: Mutex::new(Some(4)),
            snap: tokio::sync::OnceCell::new(),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version: tokio::sync::OnceCell::new(),
            engine_caps: tokio::sync::Mutex::new(None),
            claimed_creates: std::sync::Mutex::new(HashMap::new()),
        };

        // Wrong create_id: NotOwned, no DELETE sent.
        assert_eq!(
            rt.delete_if_owned("box", "create-b").await.unwrap(),
            DeleteOwned::NotOwned
        );
        assert!(state.lock().unwrap().deletes.is_empty());
        assert!(state.lock().unwrap().box_entry.is_some());

        // Start with a different create_id returns AlreadyExists without creating or deleting.
        let mut spec =
            StartSpec::new("box", ImageSource::oci("alpine:3.20")).label(LABEL_CREATE, "create-b");
        spec.container_runtime = Some("runc".into());
        let err = rt.start(&spec).await.unwrap_err();
        assert!(
            matches!(err, VmmError::AlreadyExists(ref n) if n == "box"),
            "{err:?}"
        );
        assert!(state.lock().unwrap().creates.is_empty());
        assert!(state.lock().unwrap().deletes.is_empty());

        // Matching create_id deletes by container ID (not by name).
        assert_eq!(
            rt.delete_if_owned("box", "create-a").await.unwrap(),
            DeleteOwned::Deleted
        );
        assert_eq!(state.lock().unwrap().deletes, vec!["cid-aaa"]);
        assert!(state.lock().unwrap().box_entry.is_none());

        // Missing container returns NotFound.
        assert_eq!(
            rt.delete_if_owned("box", "create-a").await.unwrap(),
            DeleteOwned::NotFound
        );

        // Unlabelled container is NotOwned.
        state.lock().unwrap().box_entry = Some(("cid-ext".into(), None));
        assert_eq!(
            rt.delete_if_owned("box", "create-a").await.unwrap(),
            DeleteOwned::NotOwned
        );
        assert_eq!(state.lock().unwrap().deletes, vec!["cid-aaa"]);

        // `create_body` preserves `ai.cua.create`.
        let body = create_body("box", "alpine:3.20", &spec, HashMap::new(), "runc".into());
        assert_eq!(
            body.labels.as_ref().and_then(|l| l.get(LABEL_CREATE)),
            Some(&"create-b".to_string())
        );

        // Docker 409 on create maps to VmmError::AlreadyExists without deleting.
        state.lock().unwrap().next_conflict = true;
        let err = rt
            .create_container_with_body("box", None, body)
            .await
            .unwrap_err();
        assert!(
            matches!(err, VmmError::AlreadyExists(ref n) if n == "box"),
            "{err:?}"
        );
        assert_eq!(state.lock().unwrap().deletes, vec!["cid-aaa"]);

        // Claimed warm-pool container (no `ai.cua.create` label) is owned by
        // the claiming `create_id` and deleted by container ID, never another.
        state.lock().unwrap().box_entry = Some(("cid-pool".into(), None));
        rt.claimed_creates
            .lock()
            .unwrap()
            .insert("cid-pool".into(), "create-claim".into());
        assert_eq!(
            rt.delete_if_owned("box", "create-other").await.unwrap(),
            DeleteOwned::NotOwned
        );
        assert_eq!(
            rt.delete_if_owned("box", "create-claim").await.unwrap(),
            DeleteOwned::Deleted
        );
        assert_eq!(state.lock().unwrap().deletes, vec!["cid-aaa", "cid-pool"]);

        srv.abort();
    }

    fn sandbox_labels(name: &str, home: &str) -> HashMap<String, String> {
        [
            (LABEL_SANDBOX, "true"),
            (LABEL_NAME, name),
            (LABEL_MANAGED, "true"),
            (LABEL_KIND, "sandbox"),
            (LABEL_HOME, home),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into()
    }

    #[test]
    fn only_labels_this_home_wrote_for_the_name_make_a_container_ours() {
        let with = |k: &str, v: &str| {
            let mut l = sandbox_labels("box", "home-a");
            l.insert(k.into(), v.into());
            l
        };
        let without = |k: &str| {
            let mut l = sandbox_labels("box", "home-a");
            l.remove(k);
            l
        };
        let ours = |l: &HashMap<String, String>| labels_owned("box", l, "home-a");
        assert!(ours(&sandbox_labels("box", "home-a")));
        // Containers from before the kind and home labels.
        assert!(ours(&without(LABEL_KIND)));
        assert!(ours(&without(LABEL_HOME)));
        // An image build's container is made, and deleted, the same way.
        assert!(ours(&with(LABEL_KIND, "build")));

        assert!(!ours(&HashMap::new()));
        assert!(!ours(&HashMap::from([(
            LABEL_MANAGED.into(),
            "true".into()
        )])));
        assert!(!ours(&without(LABEL_SANDBOX)));
        assert!(!ours(&with(LABEL_SANDBOX, "false")));
        assert!(!ours(&without(LABEL_NAME)));
        assert!(!ours(&with(LABEL_NAME, "other")));
        assert!(!ours(&with(LABEL_HOME, "home-b")));
        assert!(!ours(&with(LABEL_SIDECAR_OF, "box")));
        // `docker run --name box <a checkpoint of box>` inherits its labels.
        for kind in [
            "checkpoint",
            "intermediate",
            "prepared",
            "sidecar",
            "helper",
        ] {
            assert!(!ours(&with(LABEL_KIND, kind)), "{kind}");
        }

        // A claimed pool member keeps the name it was created with.
        let mut claimed = sandbox_labels("cua-pool-1", "home-a");
        assert!(!ours(&claimed), "renamed, but no pool member");
        claimed.insert(LABEL_POOL.into(), "true".into());
        assert!(ours(&claimed));
        assert!(!labels_owned("box", &claimed, "home-b"));
        assert!(!ours(&{
            let mut l = with(LABEL_POOL, "true");
            l.insert(LABEL_NAME.into(), "other".into());
            l
        }));

        // What the create paths write passes.
        let spec = StartSpec::new("box", ImageSource::Existing);
        let body = create_body("box", "img", &spec, HashMap::new(), "runc".into());
        assert!(labels_owned("box", &body.labels.unwrap(), &home_tag()));
    }

    /// An engine with one container whose every command is `run`, given the
    /// attached stream.
    #[cfg(unix)]
    fn engine_that_runs<F>(
        dir: &std::path::Path,
        run: impl Fn(tokio::net::UnixStream) -> F + Send + 'static,
    ) -> DockerExec
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let sock = dir.join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(c.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap().to_ascii_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                    .unwrap_or(0usize);
                c.read_exact(&mut vec![0u8; len]).await.unwrap();
                let target = head.split(' ').nth(1).unwrap();
                if target.ends_with("/start") {
                    c.write_all(
                        b"HTTP/1.1 101 UPGRADED\r\nContent-Type: \
                          application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\n\
                          Upgrade: tcp\r\n\r\n",
                    )
                    .await
                    .unwrap();
                    tokio::spawn(run(c));
                    continue;
                }
                let body = if target.ends_with("/json") {
                    r#"{"ID":"e1","Running":false,"ExitCode":0}"#
                } else {
                    r#"{"Id":"e1"}"#
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                c.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let uri = format!("unix://{}", sock.display());
        DockerExec {
            docker: Docker::connect_with_socket(&uri, 60, bollard::API_DEFAULT_VERSION).unwrap(),
            container: "box".into(),
        }
    }

    /// `len` bytes of stdout as the engine frames them.
    #[cfg(unix)]
    fn stdout_frame(len: usize) -> Vec<u8> {
        let mut f = vec![1, 0, 0, 0];
        f.extend((len as u32).to_be_bytes());
        f.resize(8 + len, b'x');
        f
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn collected_exec_output_is_capped() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        const CHUNK: usize = 1 << 20;
        let exec = engine_that_runs(dir.path(), |mut c| async move {
            for _ in 0..MAX_COLLECTED_OUTPUT / CHUNK + 2 {
                if c.write_all(&stdout_frame(CHUNK)).await.is_err() {
                    return;
                }
            }
        });
        match exec.exec(ExecRequest::sh("yes")).await {
            Ok(out) => panic!("kept {} bytes", out.stdout.len()),
            Err(e) => assert!(e.to_string().contains("output too large"), "{e}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_that_writes_before_it_reads_its_input_does_not_hang() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        const LEN: usize = 8 << 20;
        let exec = engine_that_runs(dir.path(), |mut c| async move {
            c.write_all(&stdout_frame(LEN)).await.unwrap();
            let mut input = vec![0u8; LEN];
            c.read_exact(&mut input).await.unwrap();
        });
        let mut req = ExecRequest::sh("cat big; cat >/dev/null");
        req.stdin = Some(vec![b'i'; LEN]);
        let out = tokio::time::timeout(Duration::from_secs(30), exec.exec(req))
            .await
            .expect("the command and the host wait for each other")
            .unwrap();
        assert_eq!((out.exit_code, out.stdout.len()), (0, LEN));
    }

    /// Containers of [`fake_engine`]: id, name, labels, state.
    #[cfg(unix)]
    type FakeContainers = Vec<(String, String, HashMap<String, String>, &'static str)>;

    /// A Docker API that resolves `/containers/<ref>` as Docker does (a name,
    /// an id or an id prefix) and records every request that is not a read.
    #[cfg(unix)]
    fn fake_engine(
        dir: &std::path::Path,
        containers: FakeContainers,
    ) -> (ContainerRuntime, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let sock = dir.join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        let containers = Arc::new(std::sync::Mutex::new(containers));
        tokio::spawn(async move {
            while let Ok((mut c, _)) = listener.accept().await {
                let (log, containers) = (log.clone(), containers.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match c.read(&mut chunk).await {
                            Ok(n) if n > 0 => buf.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).to_string();
                    let (head, sent) = req.split_once("\r\n\r\n").unwrap_or((&req, ""));
                    let mut left = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                        .unwrap_or(0usize)
                        .saturating_sub(sent.len());
                    while left > 0 {
                        match c.read(&mut chunk).await {
                            Ok(n) if n > 0 => left = left.saturating_sub(n),
                            _ => return,
                        }
                    }
                    let mut parts = req.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let target = parts.next().unwrap_or("").to_string();
                    let path = target.split('?').next().unwrap_or("").to_string();
                    let rest = path.split("/containers/").nth(1).unwrap_or("");
                    let (wanted, verb) = rest.split_once('/').unwrap_or((rest, ""));
                    if method != "GET" {
                        log.lock().unwrap().push(format!("{method} {rest}"));
                    }
                    let (status, body) = {
                        let mut all = containers.lock().unwrap();
                        let at = all
                            .iter()
                            .position(|(id, name, ..)| name == wanted || id == wanted)
                            .or_else(|| {
                                all.iter().position(|(id, ..)| {
                                    !wanted.is_empty() && id.starts_with(wanted)
                                })
                            });
                        match (method.as_str(), verb, at) {
                            ("GET", ..)
                                if path.contains("/images/") && !path.contains("cua-vmm") =>
                            {
                                (200, r#"{"Id":"sha256:img"}"#.to_string())
                            }
                            ("POST", ..) if rest == "create" => {
                                let name = target
                                    .split(['?', '&'])
                                    .find_map(|q| q.strip_prefix("name="))
                                    .unwrap_or_default();
                                // As an engine that answers without an id.
                                let id = if name == "no-id" {
                                    String::new()
                                } else {
                                    "f0".repeat(32)
                                };
                                all.push((id.clone(), name.into(), HashMap::new(), "created"));
                                let made = serde_json::json!({ "Id": id, "Warnings": [] });
                                (201, made.to_string())
                            }
                            ("POST", "start", Some(at)) => {
                                all[at].3 = "running";
                                (204, String::new())
                            }
                            ("GET", "", _) if rest == "json" => {
                                // The engine filters by label.
                                let rows: Vec<_> = all
                                    .iter()
                                    .filter(|(_, _, l, _)| l.contains_key(LABEL_SIDECAR_OF))
                                    .map(|(id, name, labels, state)| {
                                        serde_json::json!({
                                            "Id": id, "Names": [format!("/{name}")],
                                            "Labels": labels, "State": state,
                                        })
                                    })
                                    .collect();
                                (200, serde_json::Value::from(rows).to_string())
                            }
                            ("GET", "json", Some(at)) => {
                                let (id, name, labels, state) = &all[at];
                                let v = serde_json::json!({
                                    "Id": id, "Name": format!("/{name}"),
                                    "Config": { "Labels": labels },
                                    "State": {
                                        "Status": state, "ExitCode": 3,
                                        "FinishedAt": "2026-01-01T00:00:00Z",
                                    },
                                });
                                (200, v.to_string())
                            }
                            ("DELETE", "", Some(at)) => {
                                all.remove(at);
                                (204, String::new())
                            }
                            ("POST", "stop" | "pause", Some(at)) => {
                                all[at].3 = if verb == "stop" { "exited" } else { "paused" };
                                (204, String::new())
                            }
                            ("POST", "unpause", Some(at)) => {
                                all[at].3 = "running";
                                (204, String::new())
                            }
                            ("POST", "exec", Some(_)) => {
                                (500, r#"{"message":"no exec"}"#.to_string())
                            }
                            _ => (404, r#"{"message":"not found"}"#.to_string()),
                        }
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = c.write_all(reply.as_bytes()).await;
                });
            }
        });
        let uri = format!("unix://{}", sock.display());
        let rt = ContainerRuntime {
            docker: Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap(),
            endpoint: EngineEndpoint {
                kind: EngineKind::NativeLinux,
                uri,
                source: "test".into(),
            },
            cfg: ContainerConfig {
                prefer_gvisor: false,
                ..ContainerConfig::default()
            },
            oci_runtime: Mutex::new(Some("runc".into())),
            engine_cpus: Mutex::new(Some(4)),
            snap: tokio::sync::OnceCell::new(),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version: tokio::sync::OnceCell::new(),
            engine_caps: tokio::sync::Mutex::new(None),
            claimed_creates: std::sync::Mutex::new(HashMap::new()),
        };
        (rt, seen)
    }

    /// The user's `postgres`, another home's Space, a sidecar, a container
    /// run from a checkpoint image and an id prefix are no sandboxes of this
    /// home: no operation sends the engine a single change for them.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_container_cua_did_not_create_is_never_touched() {
        crate::host::temp_home();
        let id = "deadbeef".repeat(8);
        let mut sidecar = sandbox_labels("sc", &home_tag());
        sidecar.insert(LABEL_SIDECAR_OF.into(), "box".into());
        let mut from_image = sandbox_labels("ckpt", &home_tag());
        from_image.insert(LABEL_KIND.into(), "checkpoint".into());
        for (name, labels) in [
            ("postgres", HashMap::new()),
            ("theirs", sandbox_labels("theirs", "0123456789ab")),
            ("sc", sidecar),
            ("ckpt", from_image),
            ("renamed", sandbox_labels("before", &home_tag())),
        ] {
            for state in ["running", "paused", "exited"] {
                let dir = tempfile::tempdir().unwrap();
                let (rt, seen) = fake_engine(
                    dir.path(),
                    vec![(id.clone(), name.into(), labels.clone(), state)],
                );
                let none = ClaimIdentity::default();
                for (what, r) in [
                    ("delete", rt.delete(name).await),
                    ("stop", rt.stop(name).await),
                    ("suspend", rt.suspend(name).await),
                    ("resume", rt.resume(name).await.map(drop)),
                    ("status", rt.status(name).await.map(drop)),
                    ("checkpoint", rt.checkpoint(name, "ck").await.map(drop)),
                    ("claim", rt.claim(name, "new", &none).await.map(drop)),
                    ("fork", rt.fork(name, "forked").await),
                    ("endpoints", rt.endpoints(name).await.map(drop)),
                    ("guest_exec", rt.guest_exec(name).await.map(drop)),
                    (
                        "guest_tcp_listening",
                        rt.guest_tcp_listening(name, 80).await.map(drop),
                    ),
                ] {
                    assert!(
                        matches!(&r, Err(VmmError::NotFound(n)) if n == name),
                        "{what} {name} {state}: {r:?}"
                    );
                }
                assert_eq!(
                    rt.delete_if_owned(name, "create-a").await.unwrap(),
                    DeleteOwned::NotOwned
                );
                assert!(rt.exit_of(name).await.unwrap().is_none());
                // Never adopted by a start either.
                let mut spec = StartSpec::new(name, ImageSource::oci("alpine:3.20"));
                spec.container_runtime = Some("runc".into());
                let r = rt.start(&spec).await;
                assert!(matches!(r, Err(VmmError::AlreadyExists(_))), "{r:?}");
                spec.image = ImageSource::Existing;
                let r = rt.start(&spec).await;
                assert!(matches!(r, Err(VmmError::NotFound(_))), "{r:?}");
                assert_eq!(seen.lock().unwrap().as_slice(), [""; 0], "{name} {state}");
            }
        }
    }

    /// Docker resolves an id prefix wherever it takes a name, also that of a
    /// Space this home does own.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_id_prefix_names_no_sandbox() {
        crate::host::temp_home();
        let id = "deadbeef".repeat(8);
        let dir = tempfile::tempdir().unwrap();
        let mut labels = sandbox_labels("box", &home_tag());
        labels.insert(LABEL_CREATE.into(), "create-a".into());
        let (rt, seen) = fake_engine(
            dir.path(),
            vec![(id.clone(), "box".into(), labels, "running")],
        );
        for name in ["deadbeef", "d", id.as_str()] {
            for (what, r) in [
                ("delete", rt.delete(name).await),
                ("stop", rt.stop(name).await),
                ("suspend", rt.suspend(name).await),
                ("resume", rt.resume(name).await.map(drop)),
                ("status", rt.status(name).await.map(drop)),
                ("guest_exec", rt.guest_exec(name).await.map(drop)),
                (
                    "guest_tcp_listening",
                    rt.guest_tcp_listening(name, 80).await.map(drop),
                ),
            ] {
                assert!(matches!(r, Err(VmmError::NotFound(_))), "{what}: {r:?}");
            }
            assert_eq!(
                rt.delete_if_owned(name, "create-a").await.unwrap(),
                DeleteOwned::NotFound
            );
        }
        assert_eq!(seen.lock().unwrap().as_slice(), [""; 0]);
    }

    /// An owned sandbox is acted on by its full id, its own sidecars with it,
    /// and another home's leftover sidecar of the same sandbox name is not.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_owned_container_is_changed_by_its_full_id() {
        crate::host::temp_home();
        let (id, sc, other) = ("a1".repeat(32), "b2".repeat(32), "c3".repeat(32));
        let sidecar = |home: &str| {
            HashMap::from([
                (LABEL_SANDBOX.to_string(), "true".to_string()),
                (LABEL_SIDECAR_OF.to_string(), "own-by-id".to_string()),
                (LABEL_KIND.to_string(), "sidecar".to_string()),
                (LABEL_HOME.to_string(), home.to_string()),
            ])
        };
        let dir = tempfile::tempdir().unwrap();
        let (rt, seen) = fake_engine(
            dir.path(),
            vec![
                (
                    id.clone(),
                    "own-by-id".into(),
                    sandbox_labels("own-by-id", &home_tag()),
                    "running",
                ),
                (
                    sc.clone(),
                    "own-by-id-sc-db".into(),
                    sidecar(&home_tag()),
                    "running",
                ),
                (
                    other.clone(),
                    "elsewhere".into(),
                    sidecar("0123456789ab"),
                    "running",
                ),
            ],
        );
        let exec = rt.guest_exec("own-by-id").await.unwrap().expect("exec");
        let _ = exec.exec(ExecRequest::sh("true")).await;
        assert_eq!(rt.guest_tcp_listening("own-by-id", 80).await.unwrap(), None);
        assert_eq!(rt.guest_tcp_listening_id(&id, 80).await.unwrap(), None);
        rt.suspend("own-by-id").await.unwrap();
        rt.resume("own-by-id").await.unwrap();
        rt.stop("own-by-id").await.unwrap();
        rt.delete("own-by-id").await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen[..11],
            [
                format!("POST {id}/exec"),
                format!("POST {id}/exec"),
                format!("POST {id}/exec"),
                format!("POST {id}/pause"),
                format!("POST {sc}/pause"),
                format!("POST {id}/unpause"),
                format!("POST {sc}/unpause"),
                format!("POST {sc}/stop"),
                format!("POST {id}/stop"),
                format!("DELETE {sc}"),
                format!("DELETE {id}"),
            ],
            "{seen:?}"
        );
        assert!(!seen.iter().any(|r| r.contains(&other)), "{seen:?}");
        assert!(!seen.iter().any(|r| r.contains("own-by-id")), "{seen:?}");
    }

    /// A container of a sidecar's name that is not this sandbox's sidecar is
    /// neither replaced nor started, stopped or not.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_foreign_container_of_a_sidecars_name_is_never_touched() {
        crate::host::temp_home();
        let labelled = |sandbox: &str, home: &str| {
            HashMap::from([
                (LABEL_SANDBOX.to_string(), "true".to_string()),
                (LABEL_SIDECAR_OF.to_string(), sandbox.to_string()),
                (LABEL_KIND.to_string(), "sidecar".to_string()),
                (LABEL_HOME.to_string(), home.to_string()),
            ])
        };
        let mut spec = StartSpec::new("side", ImageSource::oci("alpine:3.20"));
        spec.container_runtime = Some("runc".into());
        spec.sidecars = vec![SidecarSpec {
            name: "db".into(),
            image: "postgres:17".into(),
            command: None,
            env: Default::default(),
            ports: vec![],
        }];
        let id = "deadbeef".repeat(8);
        for labels in [
            HashMap::new(),
            labelled("other", &home_tag()),
            labelled("side", "0123456789ab"),
        ] {
            for state in ["exited", "created", "running"] {
                let dir = tempfile::tempdir().unwrap();
                let (rt, seen) = fake_engine(
                    dir.path(),
                    vec![(id.clone(), "side-sc-db".into(), labels.clone(), state)],
                );
                let r = rt.ensure_sidecars(&spec).await;
                assert!(
                    matches!(&r, Err(VmmError::AlreadyExists(n)) if n == "side-sc-db"),
                    "{state}: {r:?}"
                );
                assert_eq!(seen.lock().unwrap().as_slice(), [""; 0], "{state}");
            }
        }

        // Its own stopped sidecar is replaced, and started by the new id.
        let dir = tempfile::tempdir().unwrap();
        let (rt, seen) = fake_engine(
            dir.path(),
            vec![(
                id.clone(),
                "side-sc-db".into(),
                labelled("side", &home_tag()),
                "exited",
            )],
        );
        rt.ensure_sidecars(&spec).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [
                format!("DELETE {id}"),
                "POST create".into(),
                format!("POST {}/start", "f0".repeat(32)),
            ]
        );
    }

    /// Without the id of what it created nothing can be addressed safely: the
    /// create fails, and no container is removed by the name.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_create_answered_without_an_id_fails_and_removes_nothing() {
        crate::host::temp_home();
        let dir = tempfile::tempdir().unwrap();
        let (rt, seen) = fake_engine(dir.path(), vec![]);
        let spec = StartSpec::new("no-id", ImageSource::Existing);
        let body = create_body("no-id", "img", &spec, HashMap::new(), "runc".into());
        let r = rt.create_container_with_body("no-id", None, body).await;
        assert!(matches!(r, Err(VmmError::Engine(_))), "{r:?}");
        assert_eq!(seen.lock().unwrap().as_slice(), ["POST create"]);
    }

    /// An engine that cannot say whose container it is gets no delete.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_inspect_deletes_nothing() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        crate::host::temp_home();
        let dir = tempfile::tempdir().unwrap();
        let (mut rt, _) = fake_engine(dir.path(), vec![]);
        let sock = dir.path().join("broken.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = c.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                log.lock()
                    .unwrap()
                    .push(req.split(' ').next().unwrap_or("").to_string());
                let _ = c
                    .write_all(
                        b"HTTP/1.1 500 X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
            }
        });
        let uri = format!("unix://{}", sock.display());
        rt.docker = Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let r = rt.delete("box").await;
        assert!(matches!(r, Err(VmmError::Engine(_))), "{r:?}");
        assert!(seen.lock().unwrap().iter().all(|m| m == "GET"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn racing_fresh_create_409_preserves_existing_egress_and_scopes_resolv() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        crate::host::temp_home();
        let name = format!(
            "race-egress-{}",
            crate::host::unique_suffix().replace('.', "-")
        );
        let mut winner_policy = crate::egress::EgressPolicy::default();
        winner_policy.allow.push("1.1.1.1/32".into());
        let winner = egress::Kept {
            policy: winner_policy,
            mac: None,
            table: Some("cua_winner".into()),
            network: None,
            tree: Some("tree-winner".into()),
            drop_labels: vec![],
        };
        egress::keep(&name, &winner).unwrap();

        #[derive(Default)]
        struct State {
            creates: Vec<String>,
            deletes: Vec<String>,
            helper_cmds: Vec<Vec<String>>,
        }
        let state = Arc::new(std::sync::Mutex::new(State::default()));
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let st_srv = Arc::clone(&state);
        let target_name = name.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut c, _)) = listener.accept().await else {
                    return;
                };
                let st = Arc::clone(&st_srv);
                let target_name = target_name.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        let Ok(n) = c.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    };
                    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len: usize = header_str
                        .lines()
                        .skip(1)
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let Ok(n) = c.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let req_body = &buf[header_end..buf.len().min(header_end + content_len)];
                    let first = header_str.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    if method == "POST" && path.contains("/exec/") && path.ends_with("/start") {
                        let reply = "HTTP/1.1 101 UPGRADED\r\n\
                                     content-type: application/vnd.docker.multiplexed-stream\r\n\
                                     connection: Upgrade\r\n\
                                     upgrade: tcp\r\n\r\n";
                        let _ = c.write_all(reply.as_bytes()).await;
                        return;
                    }
                    let helper_inspect = format!("/containers/{}/json", snapshot::HELPER_NAME);
                    let helper_start = format!("/containers/{}/start", snapshot::HELPER_NAME);
                    let helper_exec = format!("/containers/{}/exec", snapshot::HELPER_NAME);
                    let helper_create = format!("name={}", snapshot::HELPER_NAME);
                    let target_inspect = format!("/containers/{target_name}/json");
                    let target_create = format!("name={target_name}");
                    let (status, body) = {
                        let mut g = st.lock().unwrap();
                        if method == "GET" && path.ends_with(&target_inspect) {
                            // Simulate the race: inspect sees no container yet.
                            (
                                "404 Not Found",
                                format!(r#"{{"message":"No such container: {target_name}"}}"#),
                            )
                        } else if method == "GET" && path.ends_with(&helper_inspect) {
                            (
                                "404 Not Found",
                                r#"{"message":"No such container"}"#.to_string(),
                            )
                        } else if method == "POST" && path.ends_with(&helper_start) {
                            ("204 No Content", String::new())
                        } else if method == "POST" && path.ends_with(&helper_exec) {
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(req_body)
                                && let Some(arr) = v.get("Cmd").and_then(|c| c.as_array())
                            {
                                g.helper_cmds.push(
                                    arr.iter()
                                        .filter_map(|s| s.as_str().map(str::to_string))
                                        .collect(),
                                );
                            }
                            ("201 Created", r#"{"Id":"exec-1"}"#.to_string())
                        } else if method == "GET"
                            && path.contains("/exec/")
                            && path.ends_with("/json")
                        {
                            ("200 OK", r#"{"ExitCode":0}"#.to_string())
                        } else if method == "GET"
                            && path.contains("/images/")
                            && path.ends_with("/json")
                        {
                            ("200 OK", r#"{"Id":"sha256:deadbeef"}"#.to_string())
                        } else if method == "GET" && path.contains("/networks/") {
                            (
                                "200 OK",
                                r#"{"Id":"net-1","Name":"cua-t-test","Driver":"bridge"}"#
                                    .to_string(),
                            )
                        } else if method == "POST" && path.contains("/containers/create") {
                            g.creates.push(path.to_string());
                            if path.contains(&helper_create) {
                                ("201 Created", r#"{"Id":"h-1","Warnings":[]}"#.to_string())
                            } else if path.contains(&target_create) {
                                (
                                    "409 Conflict",
                                    r#"{"message":"Conflict. The container name is already in use"}"#
                                        .to_string(),
                                )
                            } else {
                                ("201 Created", r#"{"Id":"other","Warnings":[]}"#.to_string())
                            }
                        } else if method == "DELETE" && path.contains("/containers/") {
                            g.deletes.push(path.to_string());
                            ("204 No Content", String::new())
                        } else if method == "GET" && path.ends_with("/info") {
                            (
                                "200 OK",
                                r#"{"NCPU":4,"Runtimes":{"runc":{"path":"runc"}}}"#.to_string(),
                            )
                        } else {
                            ("404 Not Found", r#"{"message":"unhandled"}"#.to_string())
                        }
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = c.write_all(reply.as_bytes()).await;
                });
            }
        });

        let uri = format!("unix://{}", sock.display());
        let docker = Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let rt = ContainerRuntime {
            docker,
            endpoint: EngineEndpoint {
                kind: EngineKind::NativeLinux,
                uri,
                source: "test".into(),
            },
            cfg: ContainerConfig {
                prefer_gvisor: false,
                ..ContainerConfig::default()
            },
            oci_runtime: Mutex::new(Some("runc".into())),
            engine_cpus: Mutex::new(Some(4)),
            snap: tokio::sync::OnceCell::new(),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version: tokio::sync::OnceCell::new(),
            engine_caps: tokio::sync::Mutex::new(None),
            claimed_creates: std::sync::Mutex::new(HashMap::new()),
        };

        // 1. Fresh create with empty egress hitting 409 must NOT delete winner's egress file.
        let mut loser_empty = StartSpec::new(&name, ImageSource::oci("alpine:3.20"))
            .label(LABEL_CREATE, "create-loser-1");
        loser_empty.container_runtime = Some("runc".into());
        let err = rt.start(&loser_empty).await.unwrap_err();
        assert!(
            matches!(err, VmmError::AlreadyExists(ref n) if n == &name),
            "{err:?}"
        );
        assert_eq!(egress::kept(&name).unwrap().as_ref(), Some(&winner));

        // 2. Fresh create with a different egress/tree hitting 409 must NOT overwrite winner's.
        let mut loser_other = StartSpec::new(&name, ImageSource::oci("alpine:3.20"))
            .label(LABEL_CREATE, "create-loser-2");
        loser_other.container_runtime = Some("runc".into());
        loser_other.egress.deny.push("8.8.8.8/32".into());
        loser_other.tree = Some("tree-loser".into());
        let err = rt.start(&loser_other).await.unwrap_err();
        assert!(
            matches!(err, VmmError::AlreadyExists(ref n) if n == &name),
            "{err:?}"
        );
        assert_eq!(egress::kept(&name).unwrap().as_ref(), Some(&winner));
        assert!(state.lock().unwrap().deletes.is_empty());

        if egress::secure() {
            let cmds = state.lock().unwrap().helper_cmds.clone();
            let resolv_targets: Vec<String> = cmds
                .iter()
                .filter_map(|argv| {
                    let script = argv.iter().find(|a| a.contains("/var/lib/cua/resolv"))?;
                    let is_write = script.contains("chmod 644");
                    let is_rm = script.contains("rm -f");
                    if !is_write && !is_rm {
                        return None;
                    }
                    argv.last()
                        .map(|k| format!("{}:{k}", if is_write { "w" } else { "r" }))
                })
                .collect();
            assert!(
                !resolv_targets
                    .iter()
                    .any(|t| t.ends_with(&format!(":{name}"))),
                "racing create touched shared resolv key: {resolv_targets:?}"
            );
            assert!(
                resolv_targets.contains(&format!("w:{name}.create-loser-1"))
                    && resolv_targets.contains(&format!("r:{name}.create-loser-1"))
                    && resolv_targets.contains(&format!("w:{name}.create-loser-2"))
                    && resolv_targets.contains(&format!("r:{name}.create-loser-2")),
                "expected create_id-scoped resolv write+cleanup: {resolv_targets:?}"
            );
        }

        egress::forget(&name);
        srv.abort();
    }
}
