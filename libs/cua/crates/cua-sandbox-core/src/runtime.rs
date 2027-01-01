//! The local-runtime interface `cua-sandbox-core` needs.
//!
//! It mirrors `cua-vmm`'s `Runtime` trait (start / stop / suspend / resume /
//! fork / checkpoint / list / status / delete / endpoints) with the subset of
//! types the sandbox layer uses, so the orchestrator can plug `cua-vmm` in
//! with a thin adapter without this crate depending on it.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

/// The `files` word of a create request: `keep` or `discard` (empty: the
/// default, `None`). Anything else is an error naming the valid words.
pub fn parse_files(word: &str) -> std::result::Result<Option<bool>, String> {
    match word.trim() {
        "" => Ok(None),
        "keep" => Ok(Some(true)),
        "discard" => Ok(Some(false)),
        other => Err(format!("files must be `keep` or `discard`, not `{other}`")),
    }
}

/// The `files` word of a [`LocalStartSpec::keep_files`] (empty for the default).
pub fn files_word(keep: Option<bool>) -> &'static str {
    match keep {
        None => "",
        Some(true) => "keep",
        Some(false) => "discard",
    }
}

/// Result of a runtime call; errors are plain strings (the adapter maps
/// `cua_vmm::VmmError` into this).
pub type RuntimeResult<T> = std::result::Result<T, RuntimeError>;

/// A local-runtime failure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    /// No such instance.
    #[error("instance {0} not found")]
    NotFound(String),
    /// An instance with this name already exists (e.g. created concurrently).
    #[error("sandbox '{0}' already exists")]
    AlreadyExists(String),
    /// The backend cannot do this.
    #[error("{backend} does not support {op}")]
    Unsupported {
        /// Backend name.
        backend: String,
        /// Operation.
        op: String,
    },
    /// The image cannot run on any local backend (for example a macOS image
    /// in no Lume format). The message says what to use instead.
    #[error("{0}")]
    UnsupportedImage(String),
    /// A pull, build or VM create would leave less than the configured
    /// minimum free disk space. The message says how much and how to free
    /// space (`cua cache prune`).
    #[error("{0}")]
    InsufficientDisk(String),
    /// This host has no room for another VM now (its VMs are at their
    /// memory or CPU limit, or the machine is low on memory); the message
    /// says which and what to do.
    #[error("{0}")]
    HostCapacity(String),
    /// The kind or runtime asked for does not fit the image or this host;
    /// the error lists what would.
    #[error("{0}")]
    InvalidPlacement(crate::placement::PlacementError),
    /// The backend refused the request itself (an image reference it
    /// cannot pull, say): the same request fails the same way.
    #[error("{0}")]
    InvalidArgument(String),
    /// Anything else.
    #[error("{0}")]
    Other(String),
}

/// Instance status (mirror of `cua_vmm::Status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstanceStatus {
    /// Running.
    Running,
    /// Paused in memory.
    Paused,
    /// Stopped (disk kept).
    Stopped,
    /// Being created or pulled.
    Provisioning,
    /// Backend-specific.
    Unknown(String),
}

/// What to start (subset of `cua_vmm::StartSpec`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalStartSpec {
    /// Instance name.
    pub name: String,
    /// Image reference (OCI ref, Lume image, local path).
    pub image: String,
    /// Guest OS (`linux`, `macos`, `windows`).
    pub os: String,
    /// vCPUs.
    pub cpus: u32,
    /// Memory (MiB).
    pub memory_mb: u64,
    /// Grow the VM's disk to at least this many GiB (VM backends; container
    /// backends refuse it). `None`: the image's size.
    #[serde(default)]
    pub disk_size_gb: Option<u32>,
    /// Guest TCP ports to publish on the host.
    pub ports: Vec<u16>,
    /// Environment for the guest (containers) or cloud-init.
    pub env: BTreeMap<String, String>,
    /// The sandbox's command (argv), replacing the image's entrypoint
    /// (containers) or run by cloud-init after boot (Linux VMs). `None`: the
    /// image decides.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// How long the backend may take to report running.
    pub ready_timeout: Duration,
    /// Boot firmware for VM backends (`bios` / `efi`); `None` lets the
    /// backend decide. Set from an image's `firmware`.
    #[serde(default)]
    pub firmware: Option<String>,
    /// Extra containers sharing the instance's network namespace
    /// (container backends; VM backends refuse them).
    #[serde(default)]
    pub sidecars: Vec<crate::Sidecar>,
    /// Credentials for pulling a private image. Never serialized.
    #[serde(skip)]
    pub registry_credentials: Option<crate::RegistryCredentials>,
    /// Container backends: `runc` or `gvisor`; `None` = gVisor when
    /// available. Sidecars where gVisor would run need an explicit `runc`.
    #[serde(default)]
    pub container_runtime: Option<String>,
    /// The kind asked for (`container`, `vm`); `None` or `auto` decides
    /// from the image (see [`crate::placement`]).
    #[serde(default)]
    pub kind: Option<String>,
    /// The runtime asked for (`gvisor`, `runc`, `qemu`, `lume`); `None` or
    /// `auto` picks the safest one for the kind.
    #[serde(default)]
    pub runtime: Option<String>,
    /// Cut guest egress (QEMU `restrict=on`, published ports still work).
    /// `false` (the default): outbound network. Backends that cannot honour
    /// it refuse it.
    #[serde(default)]
    pub restrict_network: bool,
    /// No desktop: only cua-spacesd runs in the guest (see
    /// `CreateSandboxRequest.headless`). The backend sets the guest
    /// environment that says so and, for a container or microVM without
    /// its own command, runs cua-spacesd as the command.
    #[serde(default)]
    pub headless: bool,
    /// Whether the image gets a static cua-spacesd injected when it has
    /// none (containers and microVMs of any OCI image). `None`: yes where
    /// the kind can; `Some(false)` runs the image as it is.
    #[serde(default)]
    pub spacesd: Option<bool>,
    /// Egress policy ([`cua_vmm::egress`]), enforced by the host before
    /// the guest's first instruction; empty: none. Runtimes with no
    /// host-side point for it refuse it.
    #[serde(
        default,
        skip_serializing_if = "cua_vmm::egress::EgressPolicy::is_empty"
    )]
    pub egress: cua_vmm::egress::EgressPolicy,
    /// The sandbox's network settings ([`cua_vmm::network`]), compiled by
    /// the runtime. `None`: a caller from before network settings (the
    /// runtime keeps to `restrict_network` and `egress`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<cua_vmm::network::NetworkSettings>,
    /// The tree it belongs to ([`cua_vmm::StartSpec::tree`]); `None`: its
    /// own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// A GPU option of the runtime (see [`crate::gpu`]); `None`: no GPU.
    #[serde(default)]
    pub gpu: Option<String>,
    /// Readiness probes the backend should wait for before `start`
    /// returns. Backends that can see the guest side of a forwarded port
    /// (QEMU user networking) check them more precisely than the caller can.
    #[serde(default)]
    pub probes: Vec<LocalProbe>,
    /// An ephemeral sandbox (deleted with its handle; reaped when its
    /// process dies). Container backends label it `ai.cua.ephemeral=true`.
    #[serde(default)]
    pub ephemeral: bool,
    /// Whether this start may claim a warm-pool member of its shape
    /// (runtimes that keep warm pools, such as `cua daemon`'s). `None`: the
    /// runtime decides (it does for plain Spaces); `Some(false)`: always
    /// start cold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warm: Option<bool>,
    /// Host directories mounted into the guest (containers bind them, a
    /// macOS VM on Lume shares them); backends that cannot refuse them. A
    /// start with mounts never claims a warm-pool member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<cua_vmm::Mount>,
    /// A fork source (a "bake" sandbox): a local QEMU VM's guest RAM is a
    /// shared file, so its checkpoints take milliseconds and forks of them
    /// share its pages. Never claims a warm-pool member. Other backends
    /// ignore it (and an external runtime's start request carries it only
    /// when set).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forkable: bool,
    /// Whether a local gVisor container keeps its files across a stop and a
    /// start (`Some(true)`), or may lose them (`Some(false)`: it then starts
    /// warm and can take memory checkpoints). `None`: the runtime's default,
    /// which keeps them. Other backends keep their disk and ignore it (and an
    /// external runtime's start request carries it only when set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_files: Option<bool>,
    /// Per-attempt ownership id (`ai.cua.create`) recorded on the instance at
    /// creation time so rollback on failure or cancel deletes only the instance
    /// this attempt created. `None` when reusing or starting an existing instance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_id: Option<String>,
}

/// Hand-written so that the environment, which may carry keys and tokens,
/// never reaches a log or an error text: only its names are shown.
impl std::fmt::Debug for LocalStartSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is named, so a new one is decided here.
        let Self {
            name,
            image,
            os,
            cpus,
            memory_mb,
            disk_size_gb,
            ports,
            env,
            command,
            ready_timeout,
            firmware,
            sidecars,
            registry_credentials,
            container_runtime,
            kind,
            runtime,
            restrict_network,
            headless,
            spacesd,
            egress,
            network,
            tree,
            gpu,
            probes,
            ephemeral,
            warm,
            mounts,
            forkable,
            keep_files,
            create_id,
        } = self;
        f.debug_struct("LocalStartSpec")
            .field("name", name)
            .field("image", image)
            .field("os", os)
            .field("cpus", cpus)
            .field("memory_mb", memory_mb)
            .field("disk_size_gb", disk_size_gb)
            .field("ports", ports)
            .field("env", &env.keys().collect::<Vec<_>>())
            .field("command", command)
            .field("ready_timeout", ready_timeout)
            .field("firmware", firmware)
            .field("sidecars", sidecars)
            .field("registry_credentials", registry_credentials)
            .field("container_runtime", container_runtime)
            .field("kind", kind)
            .field("runtime", runtime)
            .field("restrict_network", restrict_network)
            .field("headless", headless)
            .field("spacesd", spacesd)
            .field("egress", egress)
            .field("network", network)
            .field("tree", tree)
            .field("gpu", gpu)
            .field("probes", probes)
            .field("ephemeral", ephemeral)
            .field("warm", warm)
            .field("mounts", mounts)
            .field("forkable", forkable)
            .field("keep_files", keep_files)
            .field("create_id", create_id)
            .finish()
    }
}

/// A readiness probe handed to the local backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalProbe {
    /// Guest port.
    pub port: u16,
    /// `GET` this path for a 2xx/3xx; `None` = TCP only.
    #[serde(default)]
    pub http_path: Option<String>,
}

/// How to reach a running instance (subset of `cua_vmm::Endpoints`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalEndpoints {
    /// Host to dial for published ports.
    pub host: String,
    /// Guest port → host port.
    pub ports: BTreeMap<u16, u16>,
    /// VNC `host:port`, when the VMM exposes one (agentless access).
    pub vnc: Option<String>,
    /// QMP `host:port` or socket path.
    pub qmp: Option<String>,
    /// SSH `host:port`, when the image has it.
    pub ssh: Option<String>,
    /// Host file the guest serial console is logged to (QEMU).
    #[serde(default)]
    pub serial_log: Option<String>,
    /// Container id (container backends), for the engine's logs.
    #[serde(default)]
    pub container_id: Option<String>,
    /// Host file of the bulk-lane disk shared with the guest (QEMU Linux
    /// VMs): a client on this machine moves file content through it.
    #[serde(default)]
    pub bulk: Option<String>,
}

/// A started instance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalInstance {
    /// Name.
    pub name: String,
    /// Backend identifier, persisted as `runtime_type` (`qemu`, `lume`,
    /// `docker`, `gvisor`, ...).
    pub backend: String,
    /// Status.
    pub status: InstanceStatus,
    /// Endpoints.
    pub endpoints: LocalEndpoints,
}

/// The image a sandbox runs, as the one resolver ([`cua_image::resolve`])
/// pinned it at create time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageInfo {
    /// The reference as requested, normalised
    /// (`docker.io/library/python:3.12-slim`).
    pub reference: String,
    /// `registry/repo@sha256:...` of the variant that runs.
    pub pinned_ref: String,
    /// The digest in `pinned_ref`.
    pub digest: String,
    /// `rootfs`, `containerdisk` or `lume`.
    pub variant: String,
    /// Architecture that runs (`amd64`/`arm64`), when known.
    #[serde(default)]
    pub arch: Option<String>,
    /// Guest OS: `linux`, `windows` or `macos`.
    #[serde(default)]
    pub os: String,
    /// Whether it runs emulated (no build for the host's architecture).
    #[serde(default)]
    pub emulated: bool,
    /// Whether the image declares cua-spacesd (`ai.cua.spacesd` label or
    /// annotation, or a published 3211); `None` when it does not say.
    /// Readiness waits for spacesd only when this is `Some(true)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spacesd: Option<bool>,
    /// Whether the runtime put a static cua-spacesd into this image, which
    /// carries none (container and microVM Spaces of any OCI image): it
    /// serves whatever command the Space runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub injected: bool,
}

impl From<&cua_image::ResolvedImage> for ImageInfo {
    fn from(r: &cua_image::ResolvedImage) -> Self {
        Self {
            reference: r.reference.clone(),
            pinned_ref: r.pinned_ref.clone(),
            digest: r.digest.clone(),
            variant: r.variant.as_str().into(),
            arch: r.arch.clone(),
            os: r.os.clone(),
            emulated: r.emulated,
            spacesd: r.spacesd,
            injected: false,
        }
    }
}

/// Output of a guest command run without an in-guest agent
/// ([`LocalRuntime::guest_exec`]), forwarded as it arrives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestOutput {
    /// Bytes the command wrote to stdout.
    Stdout(Vec<u8>),
    /// Bytes the command wrote to stderr.
    Stderr(Vec<u8>),
}

/// A guest framebuffer captured without an in-guest agent
/// ([`LocalRuntime::guest_screenshot`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestScreenshot {
    /// PNG bytes.
    pub png: Vec<u8>,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// How it was captured (`vnc`).
    pub via: String,
}

/// The guest display, reachable without an in-guest agent
/// ([`LocalRuntime::guest_display`]).
#[derive(Clone, PartialEq, Eq)]
pub struct GuestDisplay {
    /// `vnc://[:PASSWORD@]HOST:PORT`. May carry the VNC password: never log
    /// it; [`GuestDisplay::redacted_url`] is safe to show.
    pub url: String,
    /// How the display is reached (`vnc`).
    pub via: String,
    /// A host command that opens a viewer on it (`lume attach <vm>`), when
    /// the runtime has one.
    pub open_command: Option<Vec<String>>,
}

impl GuestDisplay {
    /// [`GuestDisplay::url`] with any password replaced by `****`.
    pub fn redacted_url(&self) -> String {
        match (self.url.split_once("://"), self.url.rfind('@')) {
            (Some((scheme, _)), Some(at)) => format!("{scheme}://****{}", &self.url[at..]),
            _ => self.url.clone(),
        }
    }
}

impl std::fmt::Debug for GuestDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestDisplay")
            .field("url", &self.redacted_url())
            .field("via", &self.via)
            .field("open_command", &self.open_command)
            .finish()
    }
}

/// One row of [`LocalRuntime::list`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSummary {
    /// Name.
    pub name: String,
    /// Backend.
    pub backend: String,
    /// Status.
    pub status: InstanceStatus,
}

/// A local VM / container runtime.
/// Capacity a host is short of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shortfall {
    /// CPU (thousandths).
    pub millicpus: u32,
    /// Memory (MiB).
    pub memory_mb: u64,
}

/// Capacity one idle warm-pool member holds on this machine
/// ([`LocalRuntime::warm_held`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmHeld {
    /// A container (its vCPUs share CPUs), not a VM.
    pub container: bool,
    /// Its vCPUs.
    pub cpus: u32,
    /// Its memory (MiB).
    pub memory_mb: u64,
}

/// What [`LocalRuntime::reclaim`] freed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Idle warm-pool members removed.
    pub warm_members: u32,
    /// VMs nobody used removed (lifetime passed, orphaned).
    pub ended: Vec<String>,
}

impl Reclaimed {
    /// Whether anything was freed.
    pub fn any(&self) -> bool {
        self.warm_members > 0 || !self.ended.is_empty()
    }
}

#[async_trait]
pub trait LocalRuntime: Send + Sync {
    /// Backend identifier (persisted as `runtime_type`).
    fn backend(&self) -> String;

    /// Create (if needed) and boot an instance. Returns once the backend
    /// reports it running; guest readiness is the sandbox layer's job.
    async fn start(&self, spec: &LocalStartSpec) -> RuntimeResult<LocalInstance>;

    /// [`LocalRuntime::start`], plus the image as the runtime resolved and
    /// pinned it (`None`: not resolved from a registry). The default
    /// resolves nothing.
    async fn start_resolved(
        &self,
        spec: &LocalStartSpec,
    ) -> RuntimeResult<(LocalInstance, Option<ImageInfo>)> {
        Ok((self.start(spec).await?, None))
    }

    /// The GPU options of each runtime this can start (Lume, QEMU,
    /// containers), for [`LocalStartSpec::gpu`]. Default: none.
    async fn gpu_support(&self) -> Vec<crate::gpu::GpuSupport> {
        Vec::new()
    }

    /// The idle warm-pool members this runtime keeps ready, one row each:
    /// they are not Spaces until claimed, yet they hold CPU and memory a
    /// create may need ([`LocalRuntime::reclaim`] gives them back). Default:
    /// none.
    async fn warm_held(&self) -> Vec<WarmHeld> {
        Vec::new()
    }

    /// Frees capacity held by what nobody uses: idle warm-pool members
    /// first, then VMs whose lifetime passed or whose owner is gone. A
    /// create that would be refused for lack of CPU or memory calls this
    /// first and looks again. Never touches a Space somebody uses. Default:
    /// nothing is reclaimable.
    async fn reclaim(&self, need: Shortfall) -> Reclaimed {
        let _ = need;
        Reclaimed::default()
    }

    /// Stops, keeping disk and state.
    async fn stop(&self, name: &str) -> RuntimeResult<()>;

    /// Pauses in memory.
    async fn suspend(&self, name: &str) -> RuntimeResult<()> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("suspend {name}"),
        })
    }

    /// Resumes a paused (or starts a stopped) instance.
    async fn resume(&self, name: &str) -> RuntimeResult<LocalInstance>;

    /// Gives an instance another shape (vCPUs, memory, a larger disk): it
    /// is stopped if it runs and boots again from its own disk, so its
    /// processes and memory do not survive. Default: unsupported.
    async fn resize(&self, name: &str, shape: &cua_vmm::Resize) -> RuntimeResult<LocalInstance> {
        let _ = shape;
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("resize {name}"),
        })
    }

    /// How an instance of `runtime_type` (the state file's engine word:
    /// `lume`, `runc`, `gvisor`, `qemu`, ...) turns off and on again
    /// (`None`: it cannot). Default: none.
    fn power_control(&self, runtime_type: &str) -> Option<crate::PowerControl> {
        let _ = runtime_type;
        None
    }

    /// Why the instance `name` (that `runtime_type` runs) stopped, once it
    /// has: its engine's exit record. `None` while it runs, when the engine
    /// keeps no such record, or when the engine is not up now (this never
    /// boots one). Default: none.
    async fn stop_reason(
        &self,
        name: &str,
        runtime_type: &str,
    ) -> RuntimeResult<Option<crate::StopReason>> {
        let _ = (name, runtime_type);
        Ok(None)
    }

    /// Repairs the running instance `name` when it lost what it needs to be
    /// reached (a macOS VM whose network gateway ended), returning it as it
    /// is now when it had to be restarted. Default: nothing to repair.
    async fn mend(&self, name: &str, runtime_type: &str) -> RuntimeResult<Option<LocalInstance>> {
        let _ = (name, runtime_type);
        Ok(None)
    }

    /// Copy-on-write clone of a stopped instance or checkpoint.
    async fn fork(&self, source: &str, new_name: &str) -> RuntimeResult<()> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("fork {source} -> {new_name}"),
        })
    }

    /// Captures a checkpoint.
    async fn checkpoint(&self, name: &str, checkpoint: &str) -> RuntimeResult<()> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("checkpoint {name} -> {checkpoint}"),
        })
    }

    /// [`LocalRuntime::checkpoint`], saying whether the checkpoint's forks
    /// map its RAM copy-on-write and share the pages they do not write (a
    /// QEMU memory checkpoint). Default: the plain checkpoint, not shared.
    async fn checkpoint_shared(&self, name: &str, checkpoint: &str) -> RuntimeResult<bool> {
        self.checkpoint(name, checkpoint).await.map(|()| false)
    }

    /// Pins (`pinned`) or unpins checkpoint `checkpoint`, made on the engine
    /// `runtime_type` names, where the engine keeps pins of its own (QEMU
    /// refuses to delete a pinned checkpoint). Default: nothing to do (the
    /// checkpoint record's pin still guards prune and delete).
    async fn pin_checkpoint(
        &self,
        runtime_type: &str,
        checkpoint: &str,
        pinned: bool,
    ) -> RuntimeResult<()> {
        let _ = (runtime_type, checkpoint, pinned);
        Ok(())
    }

    /// [`LocalRuntime::fork`] on the engine `runtime_type` names (the
    /// state file's word), for a source the engine cannot be asked about by
    /// name (a checkpoint). Default: [`LocalRuntime::fork`].
    async fn fork_on(&self, runtime_type: &str, source: &str, new_name: &str) -> RuntimeResult<()> {
        let _ = runtime_type;
        self.fork(source, new_name).await
    }

    /// [`LocalRuntime::fork`] (or [`LocalRuntime::fork_on`] for a checkpoint
    /// of the engine `runtime_type` names, when given) into a tree of its own,
    /// whatever tree `source` is in: the fork is another account's. Default:
    /// the plain fork, for a runtime whose forks never join their source's
    /// tree.
    async fn fork_apart(
        &self,
        runtime_type: Option<&str>,
        source: &str,
        new_name: &str,
    ) -> RuntimeResult<()> {
        match runtime_type {
            Some(t) => self.fork_on(t, source, new_name).await,
            None => self.fork(source, new_name).await,
        }
    }

    /// Deletes a checkpoint made on the engine `runtime_type` names.
    async fn delete_checkpoint(&self, runtime_type: &str, checkpoint: &str) -> RuntimeResult<()> {
        let _ = runtime_type;
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("delete checkpoint {checkpoint}"),
        })
    }

    /// Checkpoint `checkpoint` of the engine `runtime_type` names, as files
    /// (to copy it to another host). Default: unsupported.
    async fn export_checkpoint_on(
        &self,
        runtime_type: &str,
        checkpoint: &str,
    ) -> RuntimeResult<cua_vmm::CheckpointExport> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("copy {runtime_type} checkpoint {checkpoint} to another host"),
        })
    }

    /// Where the engine `runtime_type` names wants the files of a copied
    /// checkpoint of manifest `digest` (`None`: it takes no copies).
    async fn import_dir_on(&self, runtime_type: &str, digest: &str) -> Option<std::path::PathBuf> {
        let _ = (runtime_type, digest);
        None
    }

    /// Makes a copied checkpoint one of the engine's
    /// ([`cua_vmm::Runtime::import_checkpoint`]). Default: unsupported.
    async fn import_checkpoint_on(
        &self,
        runtime_type: &str,
        checkpoint: &str,
        state: serde_json::Value,
        qcow2_rebase: Vec<(std::path::PathBuf, std::path::PathBuf)>,
    ) -> RuntimeResult<()> {
        let _ = (state, qcow2_rebase);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("import {runtime_type} checkpoint {checkpoint}"),
        })
    }

    /// The checkpoint ABIs this machine restores (`qemu/hvf/aarch64`, ...).
    async fn snapshot_abis(&self) -> Vec<String> {
        Vec::new()
    }

    /// Starts an instance [`LocalRuntime::fork`] made, with `spec`'s
    /// environment (its token), network settings (its source's), ports and
    /// probes. Default: resume it.
    async fn start_fork(
        &self,
        runtime_type: &str,
        spec: &LocalStartSpec,
    ) -> RuntimeResult<LocalInstance> {
        let _ = runtime_type;
        self.resume(&spec.name).await
    }

    /// Whether a fork made on `runtime_type` gets an identity of its own
    /// (a new Spaces token) when it starts. Otherwise it keeps its
    /// source's (a container's environment is fixed when it is created).
    fn fork_has_own_identity(&self, runtime_type: &str) -> bool {
        let _ = runtime_type;
        false
    }

    /// All managed instances.
    async fn list(&self) -> RuntimeResult<Vec<LocalSummary>>;

    /// Status of one instance.
    async fn status(&self, name: &str) -> RuntimeResult<InstanceStatus>;

    /// Status of one instance that a state file says `runtime_type`
    /// (`qemu`, `lume`, `gvisor`, ...) runs. A backend that routes by
    /// runtime asks only that engine, so [`RuntimeError::NotFound`] means
    /// the instance is gone rather than that some engine was unreachable.
    async fn status_on(&self, name: &str, runtime_type: &str) -> RuntimeResult<InstanceStatus> {
        let _ = runtime_type;
        self.status(name).await
    }

    /// Stops and removes an instance.
    async fn delete(&self, name: &str) -> RuntimeResult<()>;

    /// Stops and removes `name` only when it was created or claimed by the
    /// create attempt carrying `create_id`.
    ///
    /// Returns [`cua_vmm::DeleteOwned::NotOwned`] without modifying `name`
    /// when it belongs to another create (or carries no create id). Runtimes
    /// that do not track per-create ownership return [`RuntimeError::Unsupported`].
    async fn delete_if_owned(
        &self,
        name: &str,
        create_id: &str,
    ) -> RuntimeResult<cua_vmm::DeleteOwned> {
        let _ = (name, create_id);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: "delete_if_owned".into(),
        })
    }

    /// Endpoints of a running instance.
    async fn endpoints(&self, name: &str) -> RuntimeResult<LocalEndpoints>;

    /// Whether something listens on TCP `guest_port` inside the guest, seen
    /// from the guest side of the host forwarder (container netns, QEMU
    /// slirp). `None`: the backend cannot tell, and the sandbox layer falls
    /// back to a host-side check. Docker's userland proxy and slirp accept on
    /// the host before the guest listens, so a bare connect proves nothing.
    async fn guest_tcp_listening(
        &self,
        name: &str,
        guest_port: u16,
    ) -> RuntimeResult<Option<bool>> {
        let _ = (name, guest_port);
        Ok(None)
    }

    /// Runs `script` with `/bin/sh -c` in the guest without an in-guest
    /// agent (for example over `lume ssh` for a macOS Lume VM), forwarding
    /// its output to `sink` as it arrives, and returns its exit code. The
    /// fallback for sandboxes without cua-spacesd; backends without such a
    /// path return [`RuntimeError::Unsupported`].
    async fn guest_exec(
        &self,
        name: &str,
        script: &str,
        timeout: Option<Duration>,
        sink: tokio::sync::mpsc::Sender<GuestOutput>,
    ) -> RuntimeResult<i64> {
        let _ = (script, timeout, sink);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("agentless exec in {name}"),
        })
    }

    /// Captures the guest framebuffer without an in-guest agent (the VMM's
    /// VNC endpoint). [`RuntimeError::Unsupported`] when there is none.
    async fn guest_screenshot(&self, name: &str) -> RuntimeResult<GuestScreenshot> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("agentless screenshots of {name}"),
        })
    }

    /// The guest display (the VMM's VNC endpoint) and how to open it.
    /// [`RuntimeError::Unsupported`] when there is none.
    async fn guest_display(&self, name: &str) -> RuntimeResult<GuestDisplay> {
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: format!("an agentless display for {name}"),
        })
    }

    /// Replaces instance `name`'s egress policy ([`cua_vmm::egress`];
    /// empty removes it), enforced by the host outside the guest, and says
    /// where. Runtimes with no host-side point refuse it.
    async fn set_egress(
        &self,
        name: &str,
        policy: &cua_vmm::egress::EgressPolicy,
    ) -> RuntimeResult<cua_vmm::egress::Enforcement> {
        let _ = (name, policy);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: "an egress policy (this runtime has no host-side point to enforce one)".into(),
        })
    }

    /// The egress policy kept with instance `name` (empty: none).
    async fn egress(&self, name: &str) -> RuntimeResult<cua_vmm::egress::EgressPolicy> {
        let _ = name;
        Ok(Default::default())
    }

    /// What instance `name` tried to reach and its rules refused, most
    /// recent first (empty where the runtime does not count them).
    async fn network_events(
        &self,
        name: &str,
    ) -> RuntimeResult<Vec<cua_vmm::egress::NetworkEvent>> {
        let _ = name;
        Ok(vec![])
    }

    /// Replaces instance `name`'s network settings ([`cua_vmm::network`]),
    /// kept with it; says whether they hold now or from its next start.
    async fn set_network(
        &self,
        name: &str,
        settings: &cua_vmm::network::NetworkSettings,
    ) -> RuntimeResult<cua_vmm::network::Applied> {
        let _ = (name, settings);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: "changing network settings (this runtime keeps none)".into(),
        })
    }

    /// The network settings an engine that does not give them to its forks
    /// keeps beside instance `name`: what a sandbox recorded before its
    /// state file held them is forked with. `None`: the engine copies them
    /// itself. Settings that are missing or cannot be read are an error.
    async fn kept_network(
        &self,
        runtime_type: &str,
        name: &str,
    ) -> RuntimeResult<Option<cua_vmm::network::NetworkSettings>> {
        let _ = (runtime_type, name);
        Ok(None)
    }

    /// Whether the engine gives a fork its source's network settings itself.
    /// One that does not is never asked to fork without them.
    fn copies_network_to_forks(&self, runtime_type: &str) -> bool {
        let _ = runtime_type;
        true
    }

    /// Builds `spec` (image layers on the container image `spec.from`)
    /// into this machine's container engine and returns the reference to
    /// run (`container:<ref>`). Cached by the same content hash as remote
    /// builds (`cua-b-<hash>`), so an identical spec is not built again.
    /// VM images cannot take container layers
    /// ([`RuntimeError::UnsupportedImage`]).
    async fn build_image(
        &self,
        spec: &cua_image::build::BuildSpec,
        creds: Option<&cua_image::RegistryCredentials>,
    ) -> RuntimeResult<String> {
        let _ = (spec, creds);
        Err(RuntimeError::Unsupported {
            backend: self.backend(),
            op: "image builds".into(),
        })
    }
}

#[cfg(test)]
mod guest_display_tests {
    use super::GuestDisplay;

    #[test]
    fn debug_and_redacted_url_never_show_the_password() {
        let d = GuestDisplay {
            url: "vnc://:s3cret@127.0.0.1:5901".into(),
            via: "vnc".into(),
            open_command: Some(vec!["lume".into(), "attach".into(), "vm".into()]),
        };
        assert_eq!(d.redacted_url(), "vnc://****@127.0.0.1:5901");
        for shown in [format!("{d:?}"), format!("{d:#?}")] {
            assert!(!shown.contains("s3cret"), "leaked in {shown}");
        }
        let plain = GuestDisplay {
            url: "vnc://127.0.0.1:5901".into(),
            ..d
        };
        assert_eq!(plain.redacted_url(), "vnc://127.0.0.1:5901");
    }

    /// `files` is `keep` or `discard`; empty is the default; anything else is
    /// refused with the valid words.
    #[test]
    fn the_files_word_parses_and_round_trips() {
        use super::{files_word, parse_files};
        assert_eq!(parse_files(""), Ok(None));
        assert_eq!(parse_files(" keep "), Ok(Some(true)));
        assert_eq!(parse_files("discard"), Ok(Some(false)));
        for keep in [None, Some(true), Some(false)] {
            assert_eq!(parse_files(files_word(keep)), Ok(keep));
        }
        let e = parse_files("Keep").unwrap_err();
        assert!(
            e.contains("`keep` or `discard`") && e.contains("`Keep`"),
            "{e}"
        );
        assert!(parse_files("forever").is_err());
    }

    #[test]
    fn a_start_is_shown_without_environment_values() {
        let spec: super::LocalStartSpec = serde_json::from_value(serde_json::json!({
            "name": "a", "image": "img", "os": "linux", "cpus": 1, "memory_mb": 1,
            "ports": [], "env": {"CUA_ENV_TOKEN": "s3cret"},
            "ready_timeout": {"secs": 1, "nanos": 0},
        }))
        .unwrap();
        let mut create = crate::CreateOptions::new(crate::ProviderKind::Local, "img");
        create.env = spec.env.clone();
        for shown in [format!("{spec:?}"), format!("{create:?}")] {
            assert!(shown.contains("CUA_ENV_TOKEN"), "{shown}");
            assert!(!shown.contains("s3cret"), "{shown}");
        }
    }
}
