//! `cua sandbox` (alias `sb`): create/launch, list, inspect, lifecycle,
//! exec, shell, screenshot and display URLs for local and direct
//! sandboxes. Keeps the flags and aliases of the former Python CLI
//! (`launch`, `ls`/`list`, `info`/`get`, `delete`/`rm`, `--local`, `--json`).

use crate::{
    shell::{self, exit_code},
    util::{self, hint_line, internal, line},
};
use clap::{Args, Subcommand};
use cua_sandbox_core::placement::{Kind, On, Runtime};
use cua_sdk::{Cua, CuaError, ReadinessProbe, SandboxCreateOptions, SandboxInfo};
use std::{future::Future, io::Write, path::PathBuf, pin::Pin, sync::Arc};

mod bake;
mod port_forward;

pub(crate) use port_forward::{DaemonSource, run as port_forward};

/// `--on`: where it runs (`local`, `direct:<addr>`, or a
/// registered provider).
pub fn parse_on(s: &str) -> Result<On, String> {
    On::parse(s).map_err(|e| e.message)
}

/// `--kind`: `auto`, `container`, `vm` or `microvm`.
pub fn parse_kind(s: &str) -> Result<Kind, String> {
    Kind::parse(s).map_err(|e| e.message)
}

/// `--runtime`: `auto` or an engine (`gvisor`, `runc`, `qemu`, `lume`, `firecracker`,
/// `kubevirt`).
pub fn parse_runtime(s: &str) -> Result<Runtime, String> {
    Runtime::parse(s).map_err(|e| e.message)
}

/// The user settings (`~/.cua/config.toml` and the `CUA_DEFAULT_*`
/// environment).
pub fn settings() -> Result<cua_sandbox_core::settings::Settings, CuaError> {
    cua_sandbox_core::settings::Settings::load().map_err(|e| CuaError::InvalidArgument(e.0))
}

/// `--local`: narrow a bare NAME to local sandboxes. NAME can also be a ref
/// (`local:<name>`, `direct:<host:port>`); a bare name must be unique across
/// locations.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct Narrow {
    /// Look NAME up among local sandboxes only (same as `local:NAME`).
    #[arg(long)]
    local: bool,
    /// Removed: Cua Cloud has ended.
    #[arg(long, hide = true)]
    cloud: bool,
}

impl Narrow {
    /// Whether a flag narrows the name (`--local`, or the ended `--cloud`).
    pub fn is_narrowed(&self) -> bool {
        self.local || self.cloud
    }

    /// NAME, qualified when the flag narrows it.
    pub fn apply(self, name: &str) -> Result<String, CuaError> {
        if self.cloud {
            return Err(util::cloud_ended());
        }
        if !self.local {
            return Ok(name.to_string());
        }
        cua_sdk::qualify_sandbox_ref(name.to_string(), Some(true))
    }
}

/// The options of the ended Cua Cloud (`--apply`, `--warm`, ...),
/// still accepted (hidden) so a script that passes one fails with the ended
/// message instead of a parse error.
#[derive(Args, Clone, Debug, Default)]
pub struct EndedCloudArgs {
    #[arg(long, hide = true)]
    apply: bool,
    #[arg(long, hide = true)]
    warm: bool,
    #[arg(long, hide = true)]
    no_warm: bool,
    #[arg(long, hide = true)]
    max_pool_size: Option<u32>,
    #[arg(long, hide = true)]
    claim_ttl: Option<String>,
}

impl EndedCloudArgs {
    /// The ended message when any of the options was given.
    fn check(&self) -> Result<(), CuaError> {
        let given = self.apply
            || self.warm
            || self.no_warm
            || self.max_pool_size.is_some()
            || self.claim_ttl.is_some();
        if given {
            Err(util::cloud_ended())
        } else {
            Ok(())
        }
    }
}

#[derive(Args, Default)]
pub struct CreateArgs {
    /// Image: a registry reference (`ghcr.io/org/image:tag`), an alias
    /// (`linux`, `ubuntu`, `windows`, `macos[:tahoe|sequoia]`, `omarchy`).
    image: Option<String>,
    /// Where it runs: local, direct:<addr> (an existing computer
    /// running cua-spacesd), or a registered provider. Default: `cua config
    /// get default.on` (`CUA_DEFAULT_ON`), else local.
    #[arg(long, value_parser = parse_on, value_name = "WHERE")]
    on: Option<On>,
    /// What kind of computer: auto (from the image: a container when it has
    /// a container rootfs; macOS, Windows and disk-only images are VMs),
    /// container, vm, or microvm (the container image booted with its own
    /// kernel: Firecracker on Linux with KVM, Apple's Containerization on a
    /// Mac with macOS 26).
    #[arg(long, value_parser = parse_kind)]
    kind: Option<Kind>,
    /// Which engine: auto (the safest available) or one the location offers
    /// for the kind. Local: gvisor or runc (containers), qemu or lume (VMs),
    /// firecracker, vz or containerization (microVMs).
    /// A local sandbox with
    /// --sidecar needs `--runtime runc` where gVisor would run (separate
    /// gVisor containers cannot share a network namespace).
    #[arg(long, value_parser = parse_runtime)]
    runtime: Option<Runtime>,
    /// Image tier for an alias: `slim`, `full` (default), Linux `docker`
    /// (a VM with dockerd up at boot) or macOS `xcode`.
    #[arg(long, value_name = "TIER")]
    tier: Option<String>,
    /// Sandbox name (generated when omitted).
    #[arg(long)]
    name: Option<String>,
    /// Windows images built here (`windows:11`, `windows:2025`, ...): install
    /// from this ISO instead of downloading Microsoft's evaluation media. The
    /// first Space of that version builds the image (20 to 40 minutes with
    /// hardware acceleration) and later ones reuse it.
    #[arg(long, value_name = "PATH")]
    iso: Option<PathBuf>,
    /// With --iso: the SHA-256 the ISO must have.
    #[arg(long, value_name = "HEX", requires = "iso")]
    iso_sha256: Option<String>,
    /// Start Chromium in it for the cua-driver browser tools (IMAGE
    /// defaults to `linux`).
    #[arg(long)]
    browser: bool,
    /// With --browser: open this URL.
    #[arg(long, value_name = "URL", requires = "browser")]
    open: Option<String>,
    /// Install these into the sandbox once it is up: harness ids
    /// (`claude-code`) or installables (`blender`, `vscode`, `node`), pinned
    /// and checksum-verified (`cua agent ensure` later does the same).
    #[arg(long = "install", value_name = "ID")]
    install: Vec<String>,
    /// vCPUs.
    #[arg(long, visible_alias = "cpus")]
    cpu: Option<u32>,
    /// Memory, e.g. 8GB or 4096MB (a bare number is GB).
    #[arg(long)]
    memory: Option<String>,
    /// Guest network: `default` (outbound network, like a Docker container)
    /// or `none` (no egress; published ports still work). `none` runs on a
    /// local QEMU VM, and on a container under the default Secure network
    /// mode; containers reject it in legacy mode, and Lume rejects it.
    #[arg(long, value_parser = ["default", "none"])]
    network: Option<String>,
    /// Disk size (accepted; the image decides today).
    #[arg(long)]
    disk: Option<String>,
    /// Expose a guest port: NAME=PORT (a named service) or PORT (repeatable).
    #[arg(long = "port", visible_alias = "service", value_parser = parse_port_spec)]
    ports: Vec<(Option<String>, u16)>,
    /// Wait until ready: tcp:SERVICE, http:SERVICE/path, a guest port
    /// (tcp:PORT, http:PORT/path), or `desktop` (the desktop session takes
    /// input: display, window manager and cua-driver) (repeatable).
    #[arg(long = "wait", visible_alias = "wait-for", value_parser = parse_wait)]
    wait: Vec<(WaitTarget, Option<String>)>,
    /// Readiness budget in seconds, counted once the image is downloaded,
    /// the wait for the image's cua-spacesd included (default 600, plus up
    /// to 120 for cua-spacesd).
    #[arg(long)]
    ready_timeout: Option<u32>,
    /// Inject a freshly built binary once the sandbox is up:
    /// NAME=PATH (`cua-driver`, `cua-spacesd`) or NAME=PATH:GUEST_PATH
    /// (repeatable). It replaces the guest file atomically, is recorded with
    /// its sha256 (checked by `cua doctor`) and what runs it is restarted.
    /// Needs cua-spacesd in the image.
    #[arg(long = "overlay", value_name = "NAME=PATH[:GUEST_PATH]", value_parser = parse_overlay)]
    overlays: Vec<cua_sdk::Overlay>,
    /// Environment KEY=VALUE for the sandbox (repeatable).
    #[arg(long = "env", value_parser = parse_kv)]
    env: Vec<(String, String)>,
    /// The sandbox's command, after `--` (replaces the image's entrypoint):
    /// `cua sb create python:3.12-slim --service mcp=8765 -- python -m srv`.
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
    /// A sidecar container, reachable from the sandbox at its name (it
    /// reaches the sandbox at `main`):
    /// IMAGE[,port=PORT][,env=K=V][,name=NAME] (repeatable; `port=` and
    /// `env=` repeat too). Local containers; it needs `--runtime runc` where gVisor would run. With sidecars the
    /// service names main, sidecars and sc are reserved.
    #[arg(long = "sidecar", value_parser = parse_sidecar)]
    sidecars: Vec<cua_sdk::Container>,
    /// Credentials for a private image: env:USER_VAR:PASSWORD_VAR (read from
    /// this environment) or aws-ecr[:REGION] (the AWS CLI's login token).
    #[arg(long, value_parser = parse_registry_secret)]
    registry_secret: Option<cua_sdk::RegistrySecret>,
    /// Create from this pool (`cua sb pool create`): the sandbox gets the
    /// pool's image and size and takes one of its ready ones in about 0.1 s.
    #[arg(long)]
    pool: Option<String>,
    /// How long the platform keeps the sandbox once nothing keeps it alive
    /// (`1h`, `900`): a provider sandbox's lifetime (`--on e2b`). Default:
    /// the platform's.
    #[arg(long, value_parser = parse_secs)]
    ttl: Option<u32>,
    /// spacesd token (direct: sandboxes).
    #[arg(long, env = "CUA_ENV_TOKEN", hide_env_values = true)]
    token: Option<String>,
    /// Deprecated: use IMAGE.
    #[arg(long = "image", hide = true)]
    image_flag: Option<String>,
    /// Deprecated: use --wait tcp:PORT.
    #[arg(long = "wait-tcp", hide = true)]
    wait_tcp: Vec<u16>,
    /// Deprecated: use --wait http:PORT/path.
    #[arg(long = "wait-http", value_parser = parse_http_probe, hide = true)]
    wait_http: Vec<(u16, String)>,
    /// Open the desktop in the HTML5 viewer once the sandbox is ready
    /// (`cua sb view`).
    #[arg(long)]
    view: bool,
    /// Keep the sandbox (VM or container) when it fails to become ready, to
    /// debug it; the ref and how to delete it are printed. Default: a failed
    /// create deletes it.
    #[arg(long)]
    keep_on_failure: bool,
    /// No desktop: only cua-spacesd runs (exec, files, processes, MCP), with
    /// no display, window manager or audio. Starts several times faster and
    /// fits many more per machine; for shell, CI and RL workloads.
    #[arg(long, conflicts_with_all = ["browser", "view"])]
    headless: bool,
    /// Run the image as it is. By default a container or microVM of an image
    /// without cua-spacesd (`alpine`, `node`) gets a static one put in, so
    /// exec, files and ports work; with this flag it keeps none.
    #[arg(long)]
    no_spacesd: bool,
    /// A GPU: the runtime's own (`--gpu`), or an option `cua spaces gpus`
    /// lists (`paravirtual`: GPU acceleration for a macOS VM on Lume,
    /// experimental; `virgl`: QEMU on Linux; `nvidia`: a runc container on
    /// Linux; a provider's GPU type).
    #[arg(long, num_args = 0..=1, default_missing_value = "auto", value_name = "OPTION")]
    gpu: Option<String>,
    /// A size profile, defaults for what you leave unset: `rollout` (1
    /// vCPU, 1 GiB, no desktop; a local VM gets no display hardware, so
    /// many more fit on one machine) for RL rollouts and agent episodes
    /// that mostly wait, or `default` (2 vCPUs, 4 GiB).
    #[arg(long, value_name = "PROFILE")]
    profile: Option<String>,
    /// A fork source (a "bake" sandbox): a local QEMU VM's guest RAM is a
    /// shared file, so `cua sb checkpoint` takes milliseconds and forks of
    /// its checkpoints share its pages. Other kinds ignore it.
    #[arg(long)]
    forkable: bool,
    #[command(flatten)]
    ended: EndedCloudArgs,
}

impl std::fmt::Debug for CreateArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreateArgs")
            .field("image", &self.image)
            .field("on", &self.on)
            .field("kind", &self.kind)
            .field("runtime", &self.runtime)
            .field("tier", &self.tier)
            .field("name", &self.name)
            .field("browser", &self.browser)
            .field("open", &self.open)
            .field("install", &self.install)
            .field("cpu", &self.cpu)
            .field("memory", &self.memory)
            .field("network", &self.network)
            .field("disk", &self.disk)
            .field("ports", &self.ports)
            .field("wait", &self.wait)
            .field("ready_timeout", &self.ready_timeout)
            .field("overlays", &self.overlays)
            .field("env", &self.env)
            .field("command", &self.command)
            .field("sidecars", &self.sidecars)
            .field(
                "registry_secret",
                &self.registry_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("pool", &self.pool)
            .field("ttl", &self.ttl)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("image_flag", &self.image_flag)
            .field("wait_tcp", &self.wait_tcp)
            .field("wait_http", &self.wait_http)
            .field("view", &self.view)
            .field("keep_on_failure", &self.keep_on_failure)
            .field("headless", &self.headless)
            .field("no_spacesd", &self.no_spacesd)
            .field("gpu", &self.gpu)
            .field("profile", &self.profile)
            .field("forkable", &self.forkable)
            .field("ended", &self.ended)
            .finish()
    }
}

#[derive(Args, Debug)]
pub struct LaunchArgs {
    /// Image: `linux`/`ubuntu`, `macos[:tahoe|sequoia]`, or a registry
    /// reference such as `ghcr.io/org/image:tag`.
    image: Option<String>,
    /// Create from this pool (see `sb create --pool`; requires --name).
    #[arg(long)]
    pool: Option<String>,
    /// How long the platform keeps the sandbox once nothing keeps it alive
    /// (see `sb create --ttl`).
    #[arg(long, value_parser = parse_secs)]
    ttl: Option<u32>,
    /// Deprecated: use `--on local`.
    #[arg(long, hide = true)]
    local: bool,
    /// Where it runs (see `sb create --on`).
    #[arg(long, value_parser = parse_on, value_name = "WHERE", conflicts_with = "local")]
    on: Option<On>,
    /// Sandbox name.
    #[arg(long)]
    name: Option<String>,
    /// Deprecated: use `--kind vm`.
    #[arg(long, hide = true, conflicts_with = "kind")]
    vm: bool,
    /// What kind of computer: auto, container, vm or microvm.
    #[arg(long, value_parser = parse_kind)]
    kind: Option<Kind>,
    /// Which engine (see `sb create --runtime`).
    #[arg(long, value_parser = parse_runtime)]
    runtime: Option<Runtime>,
    /// vCPUs.
    #[arg(long, visible_alias = "cpus")]
    cpu: Option<u32>,
    /// Memory, e.g. 8GB or 4096MB (a bare number is GB).
    #[arg(long)]
    memory: Option<String>,
    /// Disk size (accepted for compatibility; sized by the image).
    #[arg(long, hide = true)]
    disk: Option<String>,
    /// Region (accepted for compatibility; ignored).
    #[arg(long, hide = true)]
    region: Option<String>,
    /// Expose a guest port: NAME=PORT or PORT (repeatable).
    #[arg(long = "port", visible_alias = "service", value_parser = parse_port_spec)]
    ports: Vec<(Option<String>, u16)>,
    /// Keep the sandbox when it fails to become ready (see `sb create
    /// --keep-on-failure`).
    #[arg(long)]
    keep_on_failure: bool,
    #[command(flatten)]
    ended: EndedCloudArgs,
}

impl LaunchArgs {
    /// The equivalent `sb create` arguments (launch uses the user default, like create).
    fn into_create(self) -> Result<CreateArgs, CuaError> {
        self.ended.check()?;
        // A local pool decides the image (`sb launch --pool NAME`).
        if self.image.is_none() && self.pool.is_none() {
            return Err(CuaError::InvalidArgument("specify IMAGE".into()));
        }
        let on = if self.local {
            crate::errln!("warning: `--local` is deprecated; use `--on local`");
            Some(On::Local)
        } else {
            self.on
        };
        if self.region.is_some() {
            crate::errln!("note: --region is ignored");
        }
        let kind = if self.vm {
            crate::errln!("warning: `--vm` is deprecated; use `--kind vm`");
            Some(Kind::Vm)
        } else {
            self.kind
        };
        Ok(CreateArgs {
            image: self.image,
            on,
            kind,
            runtime: self.runtime,
            name: self.name,
            cpu: self.cpu,
            memory: self.memory,
            disk: self.disk,
            ports: self.ports,
            pool: self.pool,
            ttl: self.ttl,
            keep_on_failure: self.keep_on_failure,
            ..Default::default()
        })
    }
}

#[derive(Subcommand, Debug)]
pub enum SandboxCmd {
    /// Create a sandbox: `cua sb create IMAGE [--on local|direct:<addr>]
    /// [--kind auto|container|vm|microvm] [--runtime auto|gvisor|runc|qemu|lume|firecracker|vz|containerization]`.
    #[command(after_help = "Examples:
  # A Linux desktop on this computer (a gVisor container)
  cua sb create linux --name dev
  # A web server container, ready when its HTTP service answers
  cua sb create python:3.12-slim --service web=8000 --wait http:web/ -- python -m http.server 8000
  # The same Linux image as a VM
  cua sb create linux --kind vm --name dev")]
    Create(Box<CreateArgs>),
    /// Deprecated alias of `create`.
    #[command(after_help = "Examples:
  cua sb launch linux --name dev")]
    Launch(LaunchArgs),
    /// Reattach to a sandbox (NAME or a ref such as `local:NAME`) and print
    /// it.
    #[command(after_help = "Examples:
  cua sb connect dev
  cua sb connect local:dev")]
    Connect {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
    },
    /// List sandboxes: local and direct, each with its `location`; `--local`
    /// filters.
    #[command(
        visible_alias = "list",
        after_help = "Examples:
  cua sb ls
  cua sb ls --local --json"
    )]
    Ls {
        /// Only local sandboxes.
        #[arg(long)]
        local: bool,
        /// Removed: Cua Cloud has ended.
        #[arg(long, hide = true)]
        cloud: bool,
        /// Deprecated: everything is the default.
        #[arg(long, hide = true)]
        all: bool,
        /// Skip the SIZE column (disk used by each local sandbox), which
        /// reads the VM, container and Lume stores.
        #[arg(long)]
        no_size: bool,
    },
    /// Show one sandbox.
    #[command(
        visible_alias = "get",
        after_help = "Examples:
  cua sb info dev
  cua sb info local:dev --json
  # The gRPC URL and token of its cua-spacesd, for your own client
  cua sb info dev --connection --json"
    )]
    Info {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
        /// Also print how to call the sandbox's cua-spacesd from your own
        /// code: its gRPC URL and bearer token (`authorization: Bearer
        /// <token>`). The token is a secret: anyone with it controls the
        /// sandbox.
        #[arg(long)]
        connection: bool,
    },
    /// Suspend (pause/snapshot).
    #[command(after_help = "Examples:
  cua sb suspend dev")]
    Suspend {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
    },
    /// Resume.
    #[command(after_help = "Examples:
  cua sb resume dev")]
    Resume {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
    },
    /// Restart.
    #[command(after_help = "Examples:
  cua sb restart dev")]
    Restart {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
    },
    /// Save a local sandbox's state as a named checkpoint: its memory and
    /// disk on every kind (a gVisor container, a QEMU or Lume VM, a microVM;
    /// it keeps running), the filesystem where an engine cannot save memory.
    /// `cua sb fork` starts new sandboxes from it; forks of a QEMU
    /// checkpoint share its RAM copy-on-write (and a `--forkable` VM's
    /// checkpoints take milliseconds).
    #[command(after_help = "Examples:
  cua sb checkpoint dev before-upgrade
  cua sb fork before-upgrade dev-2
  # A world to fork many times: kept until unpinned
  cua sb create linux --kind vm --forkable --name bake
  cua sb checkpoint bake world --pin
  cua sb fork world agent-1
  # A Space another machine of yours provides is checkpointed there
  cua spaces create linux --kind vm --on host:kvm-a --name src
  cua sb checkpoint src world
  cua spaces create checkpoint:world --name agent-2")]
    Checkpoint {
        /// Sandbox name or ref (`local:NAME`), or a Space another machine of
        /// yours provides (its name or id): that machine takes the
        /// checkpoint and keeps it.
        name: String,
        /// The checkpoint's name.
        checkpoint: String,
        /// Pin it: `cua sb checkpoints rm` and `prune` leave it until
        /// `cua sb checkpoints unpin`.
        #[arg(long)]
        pin: bool,
        #[command(flatten)]
        at: Narrow,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Start a new sandbox from a local sandbox (running or stopped) or a
    /// checkpoint. A fork restores the saved memory where there is one (in
    /// about a second or less) and is a new machine: its own token, keys,
    /// machine id and random state.
    #[command(after_help = "Examples:
  cua sb fork dev dev-copy
  cua sb fork before-upgrade dev-2")]
    Fork {
        /// A sandbox name or ref, or a checkpoint name (a sandbox wins).
        source: String,
        /// The new sandbox's name.
        name: String,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Fork a checkpoint many times at once, on this machine or across your
    /// machines, printing each fork as soon as it is ready (or failed). A
    /// group's forks (`--group-size`) go to one machine, so they share the
    /// checkpoint's memory there; groups spread over the least-loaded
    /// machines, the checkpoint is copied (and verified) to a machine that
    /// lacks it, and forks of a machine that fails are placed again.
    #[command(
        name = "fork-many",
        after_help = "Examples:
  cua sb fork-many world --count 8
  # 64 rollouts, 8 per machine group, across your machines
  cua sb fork-many world --count 64 --group-size 8 --on auto
  # Several checkpoints at once
  cua sb fork-many --group world-a=8 --group world-b=8 --on auto
  # Fetch from S3 when the machine that holds the checkpoint is away
  cua sb fork-many world --count 16 --on auto --fallback-s3 my-bucket/cua-snapshots"
    )]
    ForkMany {
        /// The checkpoint (or local sandbox) to fork.
        source: Option<String>,
        /// How many forks of SOURCE.
        #[arg(long, default_value_t = 1)]
        count: u32,
        /// Forks per group (0: all in one group).
        #[arg(long, default_value_t = 0)]
        group_size: u32,
        /// A group `CHECKPOINT=COUNT` (repeatable), instead of SOURCE.
        #[arg(long = "group", value_name = "CHECKPOINT=COUNT")]
        groups: Vec<String>,
        /// Where: `local` (default), `auto` (your machines that provide
        /// Spaces, this one included), or `host:<machine>`.
        #[arg(long)]
        on: Option<String>,
        /// Forks started at once per machine (0: 4).
        #[arg(long, default_value_t = 0)]
        parallel: u32,
        /// Names are `<prefix>-<n>`.
        #[arg(long, default_value = "")]
        prefix: String,
        /// A folder every machine mounts (your Cua Volume) to fetch
        /// checkpoints from when their machine is away.
        #[arg(long)]
        fallback_dir: Option<String>,
        /// An S3 `bucket[/prefix]` to fetch checkpoints from when their
        /// machine is away (each machine's AWS credentials).
        #[arg(long)]
        fallback_s3: Option<String>,
        /// The fallback bucket's region.
        #[arg(long)]
        fallback_region: Option<String>,
        /// Report forks of a failed machine instead of placing them again.
        #[arg(long)]
        no_retry: bool,
        /// vCPUs each fork is counted as when placing (default: 1;
        /// forks of one world are mostly idle).
        #[arg(long, default_value_t = 0)]
        cpus: u32,
        /// Memory (MiB) each fork is counted as when placing (default: the
        /// checkpoint's).
        #[arg(long, default_value_t = 0)]
        memory_mb: u64,
        /// One JSON object per event.
        #[arg(long)]
        json: bool,
    },
    /// Upload a checkpoint to a fallback (a folder every machine mounts,
    /// or S3), so your other machines copy it from there when this one is
    /// away. Files already there are not uploaded again.
    #[command(after_help = "Examples:
  cua sb publish world --dir \"~/Cua Volume/snapshots\"
  cua sb publish world --s3 my-bucket/cua-snapshots --region us-west-2")]
    Publish {
        /// The checkpoint.
        name: String,
        /// A folder every machine mounts.
        #[arg(long)]
        dir: Option<String>,
        /// An S3 `bucket[/prefix]`.
        #[arg(long)]
        s3: Option<String>,
        /// The bucket's region.
        #[arg(long)]
        region: Option<String>,
    },
    /// Bake a Docker Compose project into a checkpoint: a local VM of the
    /// docker tier (dockerd up at boot), the project uploaded, `docker
    /// compose up --wait`, health checks, then a live memory checkpoint.
    /// Forks of it (`cua sb fork`) start with the containers already
    /// running. The bake Space is deleted afterwards (`--keep` keeps it).
    #[command(after_help = "Examples:
  # Bake ./world (compose.yaml: agent, MCP and grader services)
  cua sb bake ./world --checkpoint world-v1
  # Check a fork comes up live, with an extra health probe
  cua sb bake ./world --checkpoint world-v1 --health 'curl -fsS http://127.0.0.1:8000/' --verify-fork
  # Then start rollouts from it
  cua sb fork world-v1 rollout-1")]
    Bake(Box<bake::BakeArgs>),
    /// Pools: sandboxes of one kind kept ready on this machine, so that
    /// `cua sb create --pool NAME` takes one in about 0.1 s. Without pools,
    /// the daemon keeps sandboxes ready only where repeated creates pay for
    /// it (`cua daemon status` says why).
    #[command(
        subcommand,
        after_help = "Examples:
  # Always 2 Linux desktops ready, up to 8 while creates come fast
  cua sb pool create linux --name agents --min 2 --max 8
  cua sb create --pool agents --name a1
  cua sb pool ls
  cua sb pool rm agents"
    )]
    Pool(PoolCmd),
    /// List checkpoints; delete, pin or unpin one; or prune every unpinned
    /// one (`checkpoints rm|pin|unpin NAME`, `checkpoints prune`).
    #[command(after_help = "Examples:
  cua sb checkpoints
  cua sb checkpoints rm before-upgrade
  cua sb checkpoints pin world
  cua sb checkpoints prune")]
    Checkpoints {
        #[command(subcommand)]
        action: Option<CheckpointsAction>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Removed: Cua Cloud has ended.
    #[command(name = "keep-alive", hide = true, disable_help_flag = true)]
    KeepAlive(util::EndedArgs),
    /// Delete a sandbox.
    #[command(
        visible_alias = "delete",
        after_help = "Examples:
  cua sb rm dev
  # Without the prompt (required in scripts and agents)
  cua sb rm local:dev --force"
    )]
    Rm {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// Skip the confirmation prompt. Required when there is no terminal
        /// to ask on (scripts, agents): without it nothing is deleted.
        #[arg(long, short)]
        force: bool,
        #[command(flatten)]
        at: Narrow,
    },
    /// Run a command (joined into one shell line, as `sh -c`). Exits with
    /// the command's own status, or 124 when it ran out of time. A local
    /// Lume sandbox without cua-spacesd runs it via SSH (`lume ssh`).
    #[command(after_help = "Examples:
  cua sb exec dev uname -a
  cua sb exec dev 'ls /tmp | wc -l'
  # A long job: no time limit
  cua sb exec dev --timeout 0 ./crawl.sh
  # A long-lived stdio stream, like `docker exec -i`: argv, not a shell line
  cua sb exec -i dev -- bash -c 'wc -c'")]
    Exec {
        #[command(flatten)]
        flags: shell::ExecFlags,
        #[command(flatten)]
        at: Narrow,
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// Command and arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        command: Vec<String>,
    },
    /// Run a command in new Spaces, `--count` times (each in its own Space,
    /// deleted afterwards): on this machine, or with `--on auto` on the
    /// least-loaded of your machines. A run of your machines keeps going
    /// when this one sleeps.
    #[command(after_help = "Examples:
  cua sb run -- uname -a
  # 200 headless browser sessions on all your machines
  cua sb run --on auto --count 200 -- sh -c 'chromium --headless --no-sandbox --dump-dom https://example.com | wc -c'
  # On one machine, and come back later
  cua sb run --on mac-mini --count 50 --detach -- ./job.sh")]
    Run(Box<crate::runs::RunArgs>),
    /// Runs so far, one run's jobs, or one job with its output.
    #[command(after_help = "Examples:
  cua sb runs
  cua sb runs p-1a2b3c4d --state failed
  cua sb runs p-1a2b3c4d --job 42
  cua sb runs p-1a2b3c4d --cancel")]
    Runs(crate::runs::RunsArgs),
    /// Interactive shell (PTY), or run a command in a PTY.
    #[command(after_help = "Examples:
  cua sb shell dev
  cua sb shell dev top")]
    Shell {
        #[command(flatten)]
        at: Narrow,
        /// Terminal width (default: this terminal's).
        #[arg(long)]
        cols: Option<u32>,
        /// Terminal height (default: this terminal's).
        #[arg(long)]
        rows: Option<u32>,
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// Command to run instead of the login shell.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Copy files: `cp NAME:/guest/path LOCAL` or `cp LOCAL NAME:/guest/path`
    /// (NAME may be a ref: `cp local:box:/tmp/x .`).
    #[command(after_help = "Examples:
  # Upload
  cua sb cp ./notes.txt dev:/tmp/notes.txt
  # Download
  cua sb cp dev:/tmp/notes.txt .")]
    Cp {
        /// Source: a local path or `NAME:/guest/path`.
        src: String,
        /// Destination: a local path or `NAME:/guest/path`.
        dst: String,
        #[command(flatten)]
        at: Narrow,
    },
    /// Inject freshly built binaries into a running sandbox (see
    /// `create --overlay`): NAME=PATH or NAME=PATH:GUEST_PATH.
    #[command(after_help = "Examples:
  # The cua-driver under test, then check that it is what runs
  cua sb overlay dev cua-driver=./target/release/cua-driver
  cua doctor dev --expect cua-driver=sha256:<sha256>
  # The daemon too (restarts it and waits for the new build)
  cua sb overlay dev cua-spacesd=./target/release/cua-spacesd")]
    Overlay {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// NAME=PATH[:GUEST_PATH] (repeatable).
        #[arg(required = true, value_parser = parse_overlay)]
        overlays: Vec<cua_sdk::Overlay>,
        #[command(flatten)]
        at: Narrow,
        /// Budget for a cua-spacesd restart, in seconds.
        #[arg(long, default_value_t = 180)]
        timeout: u32,
    },
    /// Show logs: the backend console (QEMU serial, container) when there
    /// is one, else the guest system log through the spacesd.
    #[command(after_help = "Examples:
  cua sb logs dev
  cua sb logs dev -n 50 --source guest")]
    Logs {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
        /// Lines from the end.
        #[arg(long, short = 'n', default_value_t = 200)]
        tail: u32,
        /// auto, console or guest.
        #[arg(long, default_value = "auto")]
        source: String,
    },
    /// Forward a guest port: `port-forward NAME PORT[:LOCAL]` (a local
    /// sandbox's port not published at create tunnels through cua-spacesd
    /// when the image has it).
    #[command(
        name = "port-forward",
        visible_alias = "forward",
        after_help = "Examples:
  # Guest port 8080 on localhost:8080 until Ctrl-C
  cua sb port-forward dev 8080
  # Guest port 5432 on localhost:15432
  cua sb port-forward local:dev 5432:15432"
    )]
    PortForward {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
        /// PORT or PORT:LOCAL_PORT.
        spec: String,
        /// Print the target and exit instead of forwarding until Ctrl-C.
        #[arg(long)]
        no_wait: bool,
    },
    /// Print a URL for a named service: usable from this computer (default),
    /// or `--public` for a shareable URL that expires (`--ttl`, default 1h;
    /// a token URL served by the cua daemon).
    #[command(after_help = "Examples:
  cua sb url dev web
  # A shareable URL for 10 minutes
  cua sb url local:dev web --public --ttl 10m")]
    Url {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// Service name (from `--service` at create time).
        service: String,
        #[command(flatten)]
        at: Narrow,
        /// A shareable URL that expires.
        #[arg(long)]
        public: bool,
        /// Lifetime of a --public URL (`10m`, `1h`, `3600`; 60 s to 24 h).
        #[arg(long, value_parser = parse_secs)]
        ttl: Option<u32>,
    },
    /// Save a screenshot (PNG). A local Lume sandbox without cua-spacesd is
    /// captured via VNC.
    #[command(after_help = "Examples:
  cua sb screenshot dev -o desktop.png")]
    Screenshot {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        #[command(flatten)]
        at: Narrow,
        /// Output file (PNG).
        #[arg(short, long, default_value = "screenshot.png")]
        output: PathBuf,
    },
    /// Talk to an MCP server a sandbox serves: `mcp NAME SERVICE tools`,
    /// `mcp NAME SERVICE call TOOL '{"a":1}'`. Generic streamable HTTP over
    /// the service; no cua-spacesd needed.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp tools
  cua sb mcp dev mcp call echo '{\"text\":\"hi\"}'")]
    Mcp {
        /// Sandbox name or ref (`local:NAME`).
        name: String,
        /// Service name (for example `mcp`, or `port-8765`).
        service: String,
        #[command(flatten)]
        at: Narrow,
        /// Endpoint path on the service.
        #[arg(long, default_value = "/mcp")]
        path: String,
        #[command(subcommand)]
        action: McpAction,
    },
    /// Open the sandbox desktop in the browser (the cua-spacesd HTML5 viewer).
    /// A local Lume sandbox without cua-spacesd opens its VNC display with
    /// `lume attach`.
    #[command(after_help = "Examples:
  cua sb view dev
  # Watch only, print the link instead of opening it
  cua sb view dev --view-only --no-open
  # An image that ships its own web display instead of cua-spacesd
  cua sb view old-box --service web")]
    View(ViewArgs),
    /// Deprecated spelling of `view` (it opens the HTML5 viewer).
    #[command(hide = true)]
    Vnc(ViewArgs),
    /// Headless stream viewer for image gates and measurements: opens a
    /// media session, sends `--action` input on it and prints timings as
    /// JSON.
    #[command(hide = true)]
    StreamProbe {
        #[command(flatten)]
        args: crate::stream_probe::StreamProbeArgs,
        #[command(flatten)]
        at: Narrow,
    },
}

/// `cua sb view`.
#[derive(Args, Debug, Clone)]
pub struct ViewArgs {
    /// Sandbox name or ref (`local:NAME`).
    pub name: String,
    /// Open this web service of the sandbox instead of the viewer (for
    /// images without cua-spacesd that serve their own display page).
    #[arg(long)]
    pub service: Option<String>,
    /// Watch only: no input, clipboard, files or microphone.
    #[arg(long)]
    pub view_only: bool,
    /// Guest folder for uploads and folder sharing (default `~`; `none`
    /// turns files off).
    #[arg(long)]
    pub files: Option<String>,
    /// Link lifetime (for example `1h`, `30m`). Default 1h.
    #[arg(long)]
    pub ttl: Option<String>,
    /// Print the link without opening a browser.
    #[arg(long)]
    pub no_open: bool,
    #[command(flatten)]
    pub at: Narrow,
}

/// `cua sb pool <command>`.
#[derive(Subcommand, Debug)]
pub enum PoolCmd {
    /// Create a pool, or update the pool of that name.
    #[command(after_help = "Examples:
  cua sb pool create linux --name agents --min 2 --max 8
  cua sb pool create linux --name big --cpu 4 --memory 8GB --idle 30m")]
    Create {
        /// The image its sandboxes run.
        image: String,
        /// The pool's name (lower-case letters, digits, '-'; default: a new
        /// one). The name of an existing pool updates it.
        #[arg(long)]
        name: Option<String>,
        /// Sandboxes kept ready at all times (one starts again as soon as
        /// one is created from the pool).
        #[arg(long, default_value_t = 1)]
        min: u32,
        /// Most kept ready, not counting those created from the pool
        /// (default: --min); above --min only while creates come faster
        /// than sandboxes start.
        #[arg(long)]
        max: Option<u32>,
        /// After this long without a create from the pool it keeps none
        /// ready, until the next create (`30m`, `2h`; default: never).
        #[arg(long, value_parser = parse_secs)]
        idle: Option<u32>,
        /// Where its sandboxes run (only `local` has pools today).
        #[arg(long, value_parser = parse_on, value_name = "WHERE")]
        on: Option<On>,
        /// What kind of machine (auto, container, vm, microvm).
        #[arg(long, value_parser = parse_kind)]
        kind: Option<Kind>,
        /// Which engine (auto, gvisor, runc, ...).
        #[arg(long, value_parser = parse_runtime)]
        runtime: Option<Runtime>,
        /// vCPUs of each sandbox.
        #[arg(long, visible_alias = "cpus")]
        cpu: Option<u32>,
        /// Memory of each sandbox (`4GB`, `4096MB`).
        #[arg(long)]
        memory: Option<String>,
        /// Guest environment (repeat).
        #[arg(long = "env", value_parser = parse_kv)]
        env: Vec<(String, String)>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// List the pools, with what each holds now.
    #[command(
        visible_alias = "list",
        after_help = "Examples:
  cua sb pool ls
  cua sb pool ls --json"
    )]
    Ls {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Delete a pool (its ready sandboxes go; those created from it stay).
    #[command(
        visible_alias = "delete",
        after_help = "Examples:
  cua sb pool rm agents"
    )]
    Rm {
        /// The pool's name.
        name: String,
    },
}

/// What a checkpoint line adds: `, pinned`, `, shared memory`.
fn checkpoint_notes(c: &cua_sdk::CheckpointSummary) -> String {
    let mut notes = String::new();
    if c.pinned {
        notes.push_str(", pinned");
    }
    if c.shared_memory {
        notes.push_str(", shared memory");
    }
    if !c.host.is_empty() {
        notes.push_str(&format!(", on {}", c.host));
    }
    notes
}

/// `cua sb checkpoints <action>`.
#[derive(Subcommand, Debug)]
pub enum CheckpointsAction {
    /// Delete a checkpoint, here and on every machine of yours that holds a
    /// copy (forks made from it keep running).
    #[command(after_help = "Examples:
  cua sb checkpoints rm before-upgrade")]
    Rm {
        /// The checkpoint's name.
        name: String,
    },
    /// Pin a checkpoint: a fork source to keep (`rm` and `prune` leave it
    /// until it is unpinned).
    #[command(after_help = "Examples:
  cua sb checkpoints pin world")]
    Pin {
        /// The checkpoint's name.
        name: String,
    },
    /// Unpin a checkpoint (`rm` and `prune` delete it again).
    #[command(after_help = "Examples:
  cua sb checkpoints unpin world")]
    Unpin {
        /// The checkpoint's name.
        name: String,
    },
    /// Delete every checkpoint that is not pinned (forks made from them
    /// keep running).
    #[command(after_help = "Examples:
  cua sb checkpoints prune")]
    Prune,
}

/// `cua sb mcp NAME SERVICE <action>`.
#[derive(Subcommand, Debug)]
pub enum McpAction {
    /// The endpoint URL and headers, for any MCP client. Credential headers
    /// print masked (`Bearer ****`) unless `--show-secrets`.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp config")]
    Config {
        /// Print credential header values in full.
        #[arg(long)]
        show_secrets: bool,
    },
    /// Server name, version and negotiated protocol revision.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp info")]
    Info,
    /// List tools.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp tools")]
    Tools,
    /// Call a tool with a JSON object of arguments.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp call echo '{\"text\":\"hi\"}'
  cua sb mcp dev mcp call screenshot --out ./shots")]
    Call {
        /// Tool name.
        tool: String,
        /// Arguments (JSON object). Default `{}`.
        arguments: Option<String>,
        /// Save image, audio and blob content here instead of summarizing.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// List resources.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp resources")]
    Resources,
    /// List resource templates.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp templates")]
    Templates,
    /// Read a resource.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp read file:///tmp/report.txt")]
    Read {
        /// Resource URI.
        uri: String,
        /// Save blob contents here instead of summarizing.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// List prompts.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp prompts")]
    Prompts,
    /// Render a prompt with a JSON object of string arguments.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp prompt summarize '{\"topic\":\"logs\"}'")]
    Prompt {
        /// Prompt name.
        name: String,
        /// Arguments (JSON object of strings). Default `{}`.
        arguments: Option<String>,
    },
    /// Any other method (for example `skills/list`), printing the result.
    #[command(after_help = "Examples:
  cua sb mcp dev mcp request skills/list")]
    Request {
        /// JSON-RPC method.
        method: String,
        /// Params (JSON object).
        params: Option<String>,
    },
}

/// Maps an untrusted MIME type to a fixed, safe lowercase ASCII extension.
/// Parameters (such as `;charset=...`) are ignored and matching is ASCII
/// case-insensitive. Any unknown, malformed, or suspicious input falls back
/// to `"bin"`.
fn safe_mime_extension(mime: &str) -> &'static str {
    if mime.bytes().any(|b| b.is_ascii_control() && b != b'\t') {
        return "bin";
    }
    let essence = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "image/svg+xml" => "svg",
        "audio/mpeg" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/ogg" => "ogg",
        "audio/webm" => "webm",
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "application/pdf" => "pdf",
        "application/json" => "json",
        "application/xml" | "text/xml" => "xml",
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/html" => "html",
        "text/csv" => "csv",
        _ => "bin",
    }
}

/// Validates that `name` is a single plain filename with no path separators,
/// parent-directory references, colons (Windows drive/ADS), or NUL bytes.
fn validate_output_filename(name: &str) -> Result<(), CuaError> {
    let mut components = std::path::Path::new(name).components();
    let single_normal = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '\0'])
        || name.contains("..")
        || !single_normal
    {
        return Err(CuaError::Internal(format!(
            "refusing unsafe output filename: {name:?}"
        )));
    }
    Ok(())
}

/// Builds a validated single-component output filename from an untrusted MIME type.
fn safe_output_filename(hint: &str, index: usize, mime: &str) -> Result<String, CuaError> {
    let ext = safe_mime_extension(mime);
    let name = format!("{hint}-{index}.{ext}");
    validate_output_filename(&name)?;
    Ok(name)
}

/// Creates a brand-new file at `path` and writes `bytes`, refusing to overwrite
/// existing files or follow symlinks at `path`.
fn write_new_file(path: &std::path::Path, bytes: &[u8]) -> Result<(), CuaError> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let kind = if meta.file_type().is_symlink() {
            "symlink"
        } else {
            "file"
        };
        return Err(CuaError::Internal(format!(
            "refusing to overwrite existing {kind}: {}",
            path.display()
        )));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match opts.open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CuaError::Internal(format!(
                "refusing to overwrite existing file: {}",
                path.display()
            )));
        }
        Err(e) => return Err(CuaError::Internal(format!("{}: {e}", path.display()))),
    };
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(CuaError::Internal(format!("{}: {e}", path.display())));
    }
    Ok(())
}

/// Renders MCP content blocks for a terminal: text as is; image, audio and
/// blob contents summarized, or saved as new files under `out` with allowlisted
/// extensions; everything else as JSON.
fn render_blocks(blocks: &[serde_json::Value], out: Option<&PathBuf>) -> Result<String, CuaError> {
    use base64::Engine;
    let mut lines = Vec::new();
    let mut saved = 0usize;
    let mut save = |data: &str, mime: &str, hint: &str| -> Result<String, CuaError> {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| CuaError::Internal(format!("base64 content: {e}")))?;
        let Some(dir) = out else {
            return Ok(format!("[{hint} {mime}, {} bytes]", bytes.len()));
        };
        std::fs::create_dir_all(dir).map_err(internal)?;
        saved += 1;
        let filename = safe_output_filename(hint, saved, mime)?;
        let path = dir.join(&filename);
        write_new_file(&path, &bytes)?;
        Ok(format!(
            "[{hint} {mime}, {} bytes: {}]",
            bytes.len(),
            path.display()
        ))
    };
    for b in blocks {
        let s = |k: &str| b.get(k).and_then(|v| v.as_str()).unwrap_or_default();
        let r = |k: &str| {
            b.pointer(&format!("/resource/{k}"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
        };
        lines.push(match s("type") {
            "text" => s("text").to_string(),
            "image" | "audio" => save(s("data"), s("mimeType"), s("type"))?,
            "resource_link" => format!("[link {} ({})]", s("uri"), s("mimeType")),
            "resource" if b.pointer("/resource/text").is_some() => r("text").to_string(),
            "resource" => save(r("blob"), r("mimeType"), "blob")?,
            // resources/read contents: {uri, mimeType, text | blob}.
            "" if b.get("text").is_some() => s("text").to_string(),
            "" if b.get("blob").is_some() => save(s("blob"), s("mimeType"), "blob")?,
            _ => b.to_string(),
        });
    }
    Ok(lines.join("\n"))
}

async fn mcp(
    cua: &Arc<Cua>,
    name: &str,
    service: &str,
    path: &str,
    action: McpAction,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    // Direct sandboxes carry their registered spacesd token, which
    // cua-spacesd's `/mcp` requires.
    let sb = sandbox_with_token(cua, name).await?;
    let parse = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap_or_default();
    if let McpAction::Config { show_secrets } = action {
        let c = sb
            .mcp_config(service.to_string(), Some(path.to_string()))
            .await?;
        let headers: serde_json::Map<String, serde_json::Value> = c
            .headers
            .iter()
            .map(|h| {
                let v = util::header_for_display(&h.name, &h.value, show_secrets);
                (h.name.clone(), serde_json::Value::String(v))
            })
            .collect();
        let v = serde_json::json!({"type": "http", "url": c.url, "headers": headers});
        line(out, serde_json::to_string_pretty(&v).unwrap_or_default());
        return Ok(0);
    }
    let client = sb.mcp(service.to_string(), Some(path.to_string())).await?;
    let list = |v: &serde_json::Value, key: &str, extra: &str| {
        v.as_array()
            .map(|a| {
                a.iter()
                    .map(|t| {
                        let first = t[extra]
                            .as_str()
                            .unwrap_or_default()
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_string();
                        format!("{:<32} {first}", t[key].as_str().unwrap_or_default())
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default()
    };
    let result: Result<i32, CuaError> = async {
        match action {
            McpAction::Config { .. } => unreachable!(),
            McpAction::Info => {
                let v = client
                    .server_info_json()
                    .map(|s| parse(&s))
                    .unwrap_or_default();
                print(out, v.clone(), json, || {
                    format!(
                        "{} {} (MCP {})",
                        v.pointer("/serverInfo/name")
                            .and_then(|x| x.as_str())
                            .unwrap_or("?"),
                        v.pointer("/serverInfo/version")
                            .and_then(|x| x.as_str())
                            .unwrap_or(""),
                        v["protocolVersion"].as_str().unwrap_or("?")
                    )
                });
                Ok(0)
            }
            McpAction::Tools => {
                let v = parse(&client.list_tools().await?);
                print(out, v.clone(), json, || list(&v, "name", "description"));
                Ok(0)
            }
            McpAction::Call {
                tool,
                arguments,
                out: dir,
            } => {
                let v = parse(&client.call_tool(tool, arguments).await?);
                let is_error = v["isError"].as_bool().unwrap_or(false);
                if json {
                    line(out, v.to_string());
                } else {
                    let blocks = v["content"].as_array().cloned().unwrap_or_default();
                    let mut text = render_blocks(&blocks, dir.as_ref())?;
                    if text.is_empty()
                        && let Some(s) = v.get("structuredContent")
                    {
                        text = s.to_string();
                    }
                    line(out, text);
                }
                Ok(i32::from(is_error))
            }
            McpAction::Resources => {
                let v = parse(&client.list_resources().await?);
                print(out, v.clone(), json, || list(&v, "uri", "name"));
                Ok(0)
            }
            McpAction::Templates => {
                let v = parse(&client.list_resource_templates().await?);
                print(out, v.clone(), json, || list(&v, "uriTemplate", "name"));
                Ok(0)
            }
            McpAction::Read { uri, out: dir } => {
                let v = parse(&client.read_resource(uri).await?);
                if json {
                    line(out, v.to_string());
                } else {
                    let blocks = v["contents"].as_array().cloned().unwrap_or_default();
                    line(out, render_blocks(&blocks, dir.as_ref())?);
                }
                Ok(0)
            }
            McpAction::Prompts => {
                let v = parse(&client.list_prompts().await?);
                print(out, v.clone(), json, || list(&v, "name", "description"));
                Ok(0)
            }
            McpAction::Prompt { name, arguments } => {
                let v = parse(&client.get_prompt(name, arguments).await?);
                print(out, v.clone(), json, || {
                    serde_json::to_string_pretty(&v).unwrap_or_default()
                });
                Ok(0)
            }
            McpAction::Request { method, params } => {
                let v = parse(&client.request(method, params).await?);
                print(out, v.clone(), json, || {
                    serde_json::to_string_pretty(&v).unwrap_or_default()
                });
                Ok(0)
            }
        }
    }
    .await;
    let _ = client.close().await;
    result
}

fn parse_port_spec(s: &str) -> Result<(Option<String>, u16), String> {
    match s.split_once('=') {
        Some((k, v)) => Ok((Some(k.to_string()), v.parse().map_err(|_| "bad port")?)),
        None => Ok((None, s.parse().map_err(|_| "expected NAME=PORT or PORT")?)),
    }
}

/// `--wait desktop` budget without `--ready-timeout` (seconds).
const DESKTOP_READY_TIMEOUT_SECS: u32 = 180;

/// A readiness probe target: a guest port or a declared service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitTarget {
    /// Guest port.
    Port(u16),
    /// Declared service name.
    Service(String),
    /// The desktop session takes input (cua-spacesd's `desktop` health).
    Desktop,
}

impl WaitTarget {
    fn parse(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Err("expected a port or a service name".into());
        }
        match s.parse::<u16>() {
            Ok(0) => Err("bad port".into()),
            Ok(p) => Ok(WaitTarget::Port(p)),
            Err(_)
                if s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') =>
            {
                Ok(WaitTarget::Service(s.to_string()))
            }
            Err(_) => Err(format!("bad port or service name {s:?}")),
        }
    }

    fn probe(&self, http_path: Option<String>) -> Option<ReadinessProbe> {
        Some(match self {
            WaitTarget::Desktop => return None,
            WaitTarget::Port(port) => ReadinessProbe {
                port: *port,
                http_path,
                http_status: None,
                service: None,
            },
            WaitTarget::Service(name) => ReadinessProbe {
                port: 0,
                http_path,
                http_status: None,
                service: Some(name.clone()),
            },
        })
    }
}

fn parse_wait(s: &str) -> Result<(WaitTarget, Option<String>), String> {
    if s == "desktop" {
        return Ok((WaitTarget::Desktop, None));
    }
    if let Some(p) = s.strip_prefix("tcp:") {
        return Ok((WaitTarget::parse(p)?, None));
    }
    if let Some(r) = s.strip_prefix("http:") {
        let (p, path) = match r.find('/') {
            Some(i) => (&r[..i], &r[i..]),
            None => (r, "/"),
        };
        return Ok((WaitTarget::parse(p)?, Some(path.to_string())));
    }
    Err("expected tcp:SERVICE, http:SERVICE/path, tcp:PORT, http:PORT/path or desktop".into())
}

/// `IMAGE[,port=PORT][,env=K=V][,name=NAME]`.
fn parse_sidecar(s: &str) -> Result<cua_sdk::Container, String> {
    let mut parts = s.split(',');
    let image = parts.next().unwrap_or_default().trim();
    if image.is_empty() || image.contains('=') {
        return Err("expected IMAGE[,port=PORT][,env=K=V][,name=NAME]".into());
    }
    let mut c = cua_sdk::Container {
        image: image.to_string(),
        command: None,
        env: Default::default(),
        ports: vec![],
        name: None,
    };
    for part in parts {
        let (k, v) = part
            .split_once('=')
            .ok_or_else(|| format!("sidecar option {part:?}: expected key=value"))?;
        match k.trim() {
            "port" => c.ports.push(
                v.trim()
                    .parse()
                    .map_err(|_| format!("bad sidecar port {v:?}"))?,
            ),
            "env" => {
                let (ek, ev) = v
                    .split_once('=')
                    .ok_or_else(|| format!("sidecar env {v:?}: expected env=K=V"))?;
                c.env.insert(ek.to_string(), ev.to_string());
            }
            "name" => c.name = Some(v.trim().to_string()),
            other => {
                return Err(format!(
                    "unknown sidecar option {other:?} (port, env, name)"
                ));
            }
        }
    }
    Ok(c)
}

/// `env:USER_VAR:PASSWORD_VAR` or `aws-ecr[:REGION]`. Passwords never go
/// on the command line.
fn parse_registry_secret(s: &str) -> Result<cua_sdk::RegistrySecret, String> {
    if let Some(rest) = s.strip_prefix("env:") {
        let (u, p) = rest
            .split_once(':')
            .ok_or("expected env:USER_VAR:PASSWORD_VAR")?;
        return Ok(cua_sdk::RegistrySecret::FromEnv {
            username_var: u.to_string(),
            password_var: p.to_string(),
            registry: None,
        });
    }
    if s == "aws-ecr" || s.starts_with("aws-ecr:") {
        return Ok(cua_sdk::RegistrySecret::AwsEcr {
            region: s.strip_prefix("aws-ecr:").map(str::to_string),
        });
    }
    Err("expected env:USER_VAR:PASSWORD_VAR or aws-ecr[:REGION]".into())
}

fn parse_overlay(s: &str) -> Result<cua_sdk::Overlay, String> {
    cua_sdk::Overlay::parse(s).map_err(|e| e.to_string())
}

/// Prints what overlays did (stderr) and returns them as JSON.
fn report_overlays(results: &[cua_sdk::OverlayResult]) -> serde_json::Value {
    for r in results {
        crate::errln!(
            "overlay {} -> {} sha256:{}{}",
            r.name,
            r.target,
            r.sha256,
            if r.restarted.is_empty() {
                String::new()
            } else {
                format!(" (restarted {})", r.restarted)
            }
        );
    }
    serde_json::Value::Array(
        results
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "target": r.target,
                    "sha256": r.sha256,
                    "previous_sha256": r.previous_sha256,
                    "size": r.size,
                    "restarted": r.restarted,
                    "expect": format!("{}=sha256:{}", r.name, r.sha256),
                })
            })
            .collect(),
    )
}

fn parse_kv(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or("expected KEY=VALUE")?;
    Ok((k.to_string(), v.to_string()))
}

/// Seconds from `900`, `15m`, `2h`.
fn parse_secs(s: &str) -> Result<u32, String> {
    let d = match s.trim().parse::<u64>() {
        Ok(n) => std::time::Duration::from_secs(n),
        Err(_) => humantime::parse_duration(s.trim()).map_err(|e| e.to_string())?,
    };
    u32::try_from(d.as_secs()).map_err(|_| "too long".into())
}

fn parse_http_probe(s: &str) -> Result<(u16, String), String> {
    let (p, path) = s.split_once(':').ok_or("expected PORT:/path")?;
    Ok((p.parse().map_err(|_| "bad port")?, path.to_string()))
}

/// Memory string to MiB: `8GB` → 8192, `4096MB` → 4096, `8` → 8192.
///
/// A bare number is GB, so `4096` (meant as MiB) would ask for 4 TiB, which
/// QEMU refuses to start. Bare numbers above [`MAX_BARE_MEMORY_GB`] are
/// rejected as ambiguous, and so is anything above [`MAX_MEMORY_MIB`].
pub fn parse_memory(s: &str) -> Result<u64, CuaError> {
    let t = s.trim().to_ascii_uppercase();
    let bad = || CuaError::InvalidArgument(format!("bad memory {s:?} (use 8GB or 4096MB)"));
    let (num, mul, bare) = if let Some(n) = t.strip_suffix("GB").or_else(|| t.strip_suffix('G')) {
        (n, 1024.0, false)
    } else if let Some(n) = t.strip_suffix("MB").or_else(|| t.strip_suffix('M')) {
        (n, 1.0, false)
    } else {
        (t.as_str(), 1024.0, true)
    };
    let v: f64 = num.trim().parse().map_err(|_| bad())?;
    if !v.is_finite() || v <= 0.0 {
        return Err(bad());
    }
    if bare && v > MAX_BARE_MEMORY_GB {
        return Err(CuaError::InvalidArgument(format!(
            "memory {s:?} is ambiguous: a bare number is GB ({v} GB); write {v}MB or {}GB",
            (v / 1024.0).max(1.0).round()
        )));
    }
    let mib = v * mul;
    if mib > MAX_MEMORY_MIB as f64 {
        return Err(CuaError::InvalidArgument(format!(
            "memory {s:?} is {} GiB, above the {} GiB limit (use 8GB or 4096MB)",
            (mib / 1024.0).round(),
            MAX_MEMORY_MIB / 1024
        )));
    }
    Ok(mib as u64)
}

/// Largest bare (unit-less, GB) memory number accepted.
pub const MAX_BARE_MEMORY_GB: f64 = 512.0;

/// Largest memory a sandbox can ask for: 1 TiB.
pub const MAX_MEMORY_MIB: u64 = 1024 * 1024;

/// For a Windows image built on this computer (`windows:11`): checks and
/// remembers `--iso` (the daemon that builds reads it back), or says what the
/// first create will download. `--iso` on any other image is an error.
fn windows_build_note(
    resolved: &str,
    iso: Option<&std::path::Path>,
    sha256: Option<&str>,
) -> Result<(), CuaError> {
    use cua_image::windows::{WindowsArch, build, iso as isomod};
    let version = build::local_build_target(resolved);
    let (Some(version), arch) = (version, WindowsArch::host()) else {
        return match iso {
            Some(_) => Err(CuaError::InvalidArgument(
                "--iso applies to the Windows images built on this computer (windows:11, windows:2025, ...)".into(),
            )),
            None => Ok(()),
        };
    };
    let invalid = |e: cua_image::ImageError| CuaError::InvalidArgument(e.to_string());
    version.check_arch(arch).map_err(invalid)?;
    let layout = build::Layout::default_root();
    match iso {
        Some(path) => {
            isomod::register(&layout.iso_dir(), version, arch, path).map_err(invalid)?;
            if let Some(want) = sha256 {
                let got = isomod::sha256_file(path)
                    .map_err(|e| CuaError::InvalidArgument(format!("{}: {e}", path.display())))?;
                if !got.eq_ignore_ascii_case(want.trim()) {
                    return Err(CuaError::InvalidArgument(format!(
                        "{} has SHA-256 {got}, not {want}",
                        path.display()
                    )));
                }
            }
        }
        None if build::cached_base(&layout, version, arch).is_none() => {
            use cua_image::windows::table::Media;
            let (source, licence) = if isomod::registered(&layout.iso_dir(), version, arch)
                .is_some()
            {
                ("from the ISO you gave earlier", String::new())
            } else {
                match version.media(arch) {
                    Media::Evaluation => (
                        "from Microsoft's evaluation ISO (a download of about 7 GB, kept for next time)",
                        format!(" It is a {}-day evaluation.", version.eval_days),
                    ),
                    Media::Consumer(_) => (
                        "from the Windows ISO Microsoft offers for download (about 8 GB, checked against Microsoft's published checksum, kept for next time)",
                        " Windows installs unactivated: it runs, with a watermark and limited personalisation, until you add a licence.".into(),
                    ),
                    Media::None => {
                        return Err(CuaError::InvalidArgument(format!(
                            "Microsoft publishes no {} ISO for {}: pass your own with --iso <path>",
                            arch.as_str(),
                            version.name
                        )));
                    }
                }
            };
            crate::errln!(
                "note: {} is built on this computer the first time, {source}: about 20 to 40 minutes with hardware acceleration, then every create is fast.{licence}",
                version.name
            );
        }
        None => {}
    }
    Ok(())
}

/// Resolves an image alias to (image reference, guest OS). The aliases
/// `linux`, `windows` and `macos` (optionally `:<version>`, e.g.
/// `macos:tahoe`) and the bare word `ubuntu` name the canonical images `ghcr.io/trycua/{linux:24.04,
/// windows:2022,macos:26}` (override with `CUA_IMAGE_LINUX` /
/// `CUA_IMAGE_WINDOWS` / `CUA_IMAGE_MACOS`), `tier` picks `-slim` or
/// `-xcode`, and `omarchy[:<channel>]` names `ghcr.io/trycua/omarchy:edge`;
/// the one resolver then picks the variant the backend runs. Anything else
/// is an image reference. Catalog images CI has not published yet fail
/// with `ImageNotPublished`.
pub fn resolve_image(
    image: &str,
    tier: Option<&str>,
) -> Result<(String, Option<String>), CuaError> {
    resolve_image_with(image, tier, |name| std::env::var(name).ok())
}

/// [`resolve_image`] with an explicit environment lookup (for tests).
pub fn resolve_image_with(
    image: &str,
    tier: Option<&str>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<(String, Option<String>), CuaError> {
    Ok(
        match cua_image::canonical::resolve_word_with(image, tier, &env).map_err(word_error)? {
            Some((r, os)) => (r, Some(os.as_str().to_string())),
            None => (image.to_string(), None),
        },
    )
}

/// The guest OS the image catalog records for `image`, ignoring a local
/// backend prefix such as `vm:` or `lume:` (and skipping `disk:`, which names
/// a host file rather than a registry reference).
fn catalog_os_of(image: &str) -> Option<String> {
    let trimmed = image.trim();
    let bare = match trimmed.split_once(':') {
        Some(("disk", r)) if !r.starts_with("//") => return None,
        Some((p, r))
            if matches!(p, "container" | "docker" | "vm" | "lume") && !r.starts_with("//") =>
        {
            r
        }
        _ => trimmed,
    };
    cua_image::catalog::catalog_os(bare)
}

/// [`resolve_image`] with a fallback to the image catalog for the guest OS
/// when `image` is a full catalog reference (such as
/// `ghcr.io/trycua/windows:11`) rather than a short alias (`windows:11`).
pub(crate) fn resolve_image_os(
    image: &str,
    tier: Option<&str>,
) -> Result<(String, Option<String>), CuaError> {
    let (resolved, os) = resolve_image(image, tier)?;
    let os = os.or_else(|| catalog_os_of(&resolved));
    Ok((resolved, os))
}

fn word_error(e: cua_image::ImageError) -> CuaError {
    match e {
        cua_image::ImageError::NotPublished { .. } => CuaError::ImageNotPublished(e.to_string()),
        other => CuaError::InvalidArgument(other.to_string()),
    }
}

/// Sandbox info as JSON.
pub fn info_json(i: &SandboxInfo) -> serde_json::Value {
    serde_json::json!({
        "id": i.id,
        "name": i.name,
        "status": row_status(i),
        "state": status_of(i),
        // Why it stopped without being asked to ("out of memory"), or null.
        "stop_reason": i.stop_reason,
        "location": i.location,
        "kind": i.kind,
        "runtime": i.runtime,
        "expires_at": i.expires_at_unix.map(|t| {
            humantime::format_rfc3339_seconds(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(t.max(0) as u64),
            )
            .to_string()
        }),
        "runtime_type": i.runtime_type,
        "ephemeral": i.ephemeral,
        "image": i.image,
        "services": i.services,
        // Service base URLs from this machine.
        "endpoints": i.endpoints,
        "provider_details": i.provider_details,
    })
}

/// A listing's STATUS cell: the row's status, and why it stopped when it
/// stopped on its own (`stopped (out of memory)`).
fn status_cell(row: &serde_json::Value) -> String {
    let status = row["status"].as_str().unwrap_or_default();
    match row["stop_reason"].as_str().filter(|r| !r.is_empty()) {
        Some(why) if status == "stopped" => format!("{status} ({why})"),
        _ => status.to_string(),
    }
}

/// The status a listing shows: the portable phase, or `missing` for a
/// record whose VM or container is gone.
fn row_status(i: &SandboxInfo) -> &'static str {
    if i.status_detail.as_deref() == Some(cua_sandbox_core::MISSING) {
        cua_sandbox_core::MISSING
    } else {
        phase_of(i)
    }
}

/// `-` for an empty cell.
fn or_dash(s: &str) -> String {
    if s.is_empty() { "-".into() } else { s.into() }
}

/// The portable status word (provisioning, starting, ready, stopped).
fn phase_of(i: &SandboxInfo) -> &'static str {
    match i.phase {
        cua_sdk::SandboxPhase::Provisioning => "provisioning",
        cua_sdk::SandboxPhase::Starting => "starting",
        cua_sdk::SandboxPhase::Ready => "ready",
        cua_sdk::SandboxPhase::Stopped => "stopped",
    }
}

/// `EXPIRES` cell: time left, or `-`.
fn expires_of(unix: Option<i64>) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    match unix {
        Some(t) => format!(
            "in {}",
            humantime::format_duration(std::time::Duration::from_secs((t - now).max(0) as u64))
        ),
        None => "-".into(),
    }
}

/// The portable status of a listing row's provider word.
fn portable_status(word: &str) -> &'static str {
    match word {
        "running" | "bound" | "ready" => "ready",
        "provisioning" | "pending" | "creating" => "provisioning",
        "starting" | "unknown" => "starting",
        "expired" => "expired",
        // A record whose VM or container is gone (`cua sb rm` clears it).
        "missing" => "missing",
        _ => "stopped",
    }
}

fn status_of(i: &SandboxInfo) -> String {
    i.status_detail
        .clone()
        .unwrap_or_else(|| format!("{:?}", i.status).to_lowercase())
}

/// The fallback `--dir` / `--s3 bucket[/prefix]` name, if any.
fn fallback_options(
    dir: Option<String>,
    s3: Option<String>,
    region: Option<String>,
) -> Option<cua_sdk::SnapshotFallbackOptions> {
    if dir.is_none() && s3.is_none() {
        return None;
    }
    let (bucket, prefix) = match s3.as_deref() {
        Some(b) => match b.split_once('/') {
            Some((b, p)) => (b.to_string(), p.to_string()),
            None => (b.to_string(), String::new()),
        },
        None => (String::new(), String::new()),
    };
    Some(cua_sdk::SnapshotFallbackOptions {
        s3_bucket: bucket,
        s3_prefix: prefix,
        s3_region: region.unwrap_or_default(),
        s3_endpoint: String::new(),
        dir: dir.unwrap_or_default(),
    })
}

fn print(out: &mut dyn Write, v: serde_json::Value, json: bool, text: impl FnOnce() -> String) {
    if json {
        line(out, v.to_string());
    } else {
        line(out, text());
    }
}

/// Where, what kind and which engine `sb create` / `sb launch` use: the
/// flags, else the user defaults (`cua config`, `CUA_DEFAULT_*`), each with
/// its source.
pub fn resolve_placement(a: &CreateArgs) -> Result<cua_sandbox_core::settings::Resolved, CuaError> {
    // The options of the ended Cua Cloud (`--apply`, ...) fail first.
    a.ended.check()?;
    let r = settings()?
        .resolve(a.on.clone(), a.kind, a.runtime.clone())
        .map_err(|e| CuaError::InvalidArgument(e.0))?;
    if r.on == On::Cloud {
        return Err(util::cloud_ended());
    }
    cua_sandbox_core::placement::validate(&r.on, r.kind, &r.runtime)
        .map_err(|e| CuaError::InvalidPlacement(e.message))?;
    Ok(r)
}

/// Prefixes an error with the backend it came from, keeping its kind.
pub fn on_backend(e: CuaError, backend: &str) -> CuaError {
    use CuaError as E;
    let f = |m: String| format!("[{backend}] {m}");
    match e {
        E::InvalidArgument(m) => E::InvalidArgument(f(m)),
        E::InvalidPlacement(m) => E::InvalidPlacement(f(m)),
        E::NotFound(m) => E::NotFound(f(m)),
        E::ProviderNotConfigured(m) => E::ProviderNotConfigured(f(m)),
        E::Unsupported(m) => E::Unsupported(f(m)),
        E::SpacesdNotAvailable(m) => E::SpacesdNotAvailable(f(m)),
        E::Timeout(m) => E::Timeout(f(m)),
        E::Runtime(m) => E::Runtime(f(m)),
        E::Env(m) => E::Env(f(m)),
        E::Http(m) => E::Http(f(m)),
        E::Unauthenticated(m) => E::Unauthenticated(f(m)),
        E::PermissionDenied(m) => E::PermissionDenied(f(m)),
        E::Transport(m) => E::Transport(f(m)),
        E::DaemonNotRunning(m) => E::DaemonNotRunning(f(m)),
        E::Closed(m) => E::Closed(f(m)),
        E::CapabilityMissing(m) => E::CapabilityMissing(f(m)),
        E::HostCapabilityMissing(m) => E::HostCapabilityMissing(f(m)),
        E::TeleportRefused(m) => E::TeleportRefused(f(m)),
        E::Internal(m) => E::Internal(f(m)),
        E::AmbiguousSandbox(m) => E::AmbiguousSandbox(f(m)),
        E::InsufficientDisk(m) => E::InsufficientDisk(f(m)),
        E::HostCapacity(m) => E::HostCapacity(f(m)),
        E::ImageNotPublished(m) => E::ImageNotPublished(f(m)),
        E::Cloud(m) => E::Cloud(f(m)),
        E::Cancelled(m) => E::Cancelled(f(m)),
    }
}

/// What a failed create kept: the sandbox ref and how to delete it.
fn kept_message(i: &SandboxInfo) -> String {
    format!(
        "kept sandbox {} after the failure (--keep-on-failure); delete it with `cua sb rm {} --force`",
        i.id, i.id
    )
}

/// A create that succeeded but failed a later readiness step (overlays,
/// `--wait desktop`, `--browser`): deletes the sandbox unless `keep`, and returns `e`.
async fn failed_after_create(sb: &Arc<cua_sdk::Sandbox>, keep: bool, e: CuaError) -> CuaError {
    if keep {
        crate::errln!("{}", util::hint(&kept_message(&sb.info())));
    } else if let Err(d) = sb.delete().await {
        crate::errln!(
            "{}",
            util::hint(&format!(
                "warning: could not delete sandbox {} after the failure: {d} (delete it with `cua sb rm {} --force`)",
                sb.id(),
                sb.id()
            ))
        );
    }
    e
}

/// A generated sandbox name (`sb-<8 hex>`).
fn generated_name() -> String {
    format!("sb-{:08x}", rand::random::<u32>())
}

/// `sb create` (and `sb launch`, `compat` keeps its output).
/// Inside a Space, `sandbox create` reaches only the Space's own children: a refusal there says
/// what to run instead (a Space makes its child computers with `spaces create`, and they are
/// then used and deleted like any other).
fn in_a_space(e: CuaError) -> CuaError {
    if matches!(e, CuaError::Unsupported(_)) && cua_daemon::client::spawn_channel().is_some() {
        return CuaError::Unsupported(
            "inside a Space, make a computer with `cua spaces create IMAGE --name NAME` (it \
             becomes this Space's child), run things in it with `cua sb exec NAME -- COMMAND`, \
             and delete it with `cua spaces delete --force NAME`"
                .into(),
        );
    }
    e
}

/// Whether this command creates a Windows or macOS computer here: one that
/// only a long-running runtime (the cua daemon) can keep.
pub fn creates_vm_here(cmd: &SandboxCmd) -> bool {
    let SandboxCmd::Create(a) = cmd else {
        return false;
    };
    let Some(image) = a.image.as_deref().or(a.image_flag.as_deref()) else {
        return false;
    };
    if !matches!(a.on, None | Some(On::Local)) {
        return false;
    }
    let Ok((_, os)) = resolve_image_os(image, a.tier.as_deref()) else {
        return false;
    };
    matches!(os.as_deref(), Some("windows" | "macos"))
}

/// The refusal for a Windows or macOS computer in a runtime that ends with
/// this command (`--embedded`): it would be stopped the moment the command
/// returns.
pub const EMBEDDED_VM_REFUSED: &str = "A Windows or macOS computer stops when this command ends if no cua daemon holds it. Leave out --embedded: the cua daemon starts by itself and keeps it running.";

async fn create(
    cua: &Arc<Cua>,
    a: CreateArgs,
    compat: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let placement = resolve_placement(&a)?;
    let on = placement.on.clone();
    let label = on.to_string();
    let mut o = SandboxCreateOptions::auto("");
    o.on = Some(label.clone());
    o.kind = Some(placement.kind.to_string());
    o.runtime = Some(placement.runtime.to_string());
    o.name = a.name.clone();
    if let On::Direct(_) = &on {
        if a.image.is_some() || a.image_flag.is_some() {
            return Err(CuaError::InvalidArgument(format!(
                "--on {label} connects to an existing computer: IMAGE does not apply"
            )));
        }
        // Tokens that can't be read can't be added to: said before anything
        // is registered.
        read_tokens()?;
        o.token = a.token.clone();
    } else {
        let image = a
            .image
            .clone()
            .or(a.image_flag.clone())
            .or_else(|| a.browser.then(|| "linux".to_string()));
        if image.is_none() && a.pool.is_none() {
            return Err(CuaError::InvalidArgument(format!(
                "IMAGE is required for --on {label}"
            )));
        }
        // --pool names a local pool (`cua sb pool create`), whose image and
        // size the Space gets.
        if a.pool.is_some() && on != On::Local {
            return Err(CuaError::InvalidArgument(
                "--pool names a pool on this computer (`cua sb pool`): use it with --on local"
                    .into(),
            ));
        }
        if a.pool.is_some() && image.is_some() {
            return Err(CuaError::InvalidArgument(
                "pass IMAGE or --pool, not both (a local pool decides the image)".into(),
            ));
        }
        if let Some(image) = image {
            let (resolved, os) = resolve_image_os(&image, a.tier.as_deref())?;
            if cua.embedded_runtime().is_some()
                && on == On::Local
                && matches!(os.as_deref(), Some("windows" | "macos"))
            {
                return Err(CuaError::InvalidArgument(EMBEDDED_VM_REFUSED.into()));
            }
            windows_build_note(&resolved, a.iso.as_deref(), a.iso_sha256.as_deref())?;
            o.image = resolved;
            o.os = os;
        }
        if o.name.is_none() {
            o.name = Some(generated_name());
        }
    }
    o.pool = a.pool.clone();
    o.cpus = a.cpu;
    o.memory_mb = a.memory.as_deref().map(parse_memory).transpose()?;
    o.network = a.network.clone();
    if a.disk.is_some() {
        crate::errln!("note: --disk is ignored (the image decides the disk size)");
    }
    for (name, port) in &a.ports {
        match name {
            Some(n) => {
                o.services.insert(n.clone(), *port);
            }
            None => o.ports.push(*port),
        }
    }
    let mut waits: Vec<(WaitTarget, Option<String>)> = a.wait.clone();
    waits.extend(a.wait_tcp.iter().map(|p| (WaitTarget::Port(*p), None)));
    waits.extend(
        a.wait_http
            .iter()
            .map(|(p, path)| (WaitTarget::Port(*p), Some(path.clone()))),
    );
    let wait_desktop = waits.iter().any(|(t, _)| *t == WaitTarget::Desktop) || a.browser;
    if a.browser
        && !waits
            .iter()
            .any(|(t, _)| *t == WaitTarget::Port(cua_proto::SPACESD_DEFAULT_PORT))
    {
        // The browser preset drives the image's cua-spacesd.
        waits.push((WaitTarget::Port(cua_proto::SPACESD_DEFAULT_PORT), None));
    }
    o.wait_for = waits
        .into_iter()
        .filter_map(|(target, http_path)| target.probe(http_path))
        .collect();
    o.command = (!a.command.is_empty()).then(|| a.command.clone());
    o.ready_timeout_ms = a.ready_timeout.map(|s| s.saturating_mul(1000));
    o.env = a.env.iter().cloned().collect();
    o.sidecars = a.sidecars.clone();
    o.registry_secret = a.registry_secret.clone();
    o.ttl_seconds = a.ttl;
    o.keep_on_failure = a.keep_on_failure;
    o.headless = a.headless;
    o.spacesd = a.no_spacesd.then_some(false);
    o.gpu = a.gpu.clone();
    o.profile = a.profile.clone();
    o.forkable = a.forkable.then_some(true);
    let token = o.token.clone();
    let requested_name = o.name.clone();
    // Each step of the create on a terminal (never in --json output).
    let steps = {
        use std::io::IsTerminal as _;
        (!json && std::io::stderr().is_terminal()).then(|| {
            let mut words = crate::util::CreateWords::for_image(
                &o.image,
                o.kind.as_deref().unwrap_or_default(),
                false,
            );
            words.macos |= o.os.as_deref() == Some("macos");
            words.vm |= words.macos;
            Arc::new(crate::util::StepLines::new(words))
        })
    };
    let created = {
        let sandboxes = cua.sandboxes();
        let mut create: std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>> =
            match &steps {
                Some(steps) => {
                    let steps = steps.clone();
                    Box::pin(sandboxes.create_reporting(o, Arc::new(move |p| drop(steps.show(p)))))
                }
                None => Box::pin(sandboxes.create(o)),
            };
        tokio::select! {
            r = &mut create => r,
            _ = tokio::signal::ctrl_c() => {
                // Ctrl-C: stop the create and delete what it made.
                crate::errln!("\nCancelling...");
                let what = match &requested_name {
                    Some(n) => cua.sandboxes().cancel_create(n.clone()).await?,
                    None => None,
                };
                // It ends with `Cancelled` once cleaned up.
                let _ = tokio::time::timeout(std::time::Duration::from_secs(120), create).await;
                return Err(CuaError::Cancelled(
                    what.unwrap_or_else(|| "the create stopped".into()),
                ));
            }
        }
    };
    crate::util::exit_on_ctrl_c();
    if let Some(steps) = &steps {
        steps.finish();
    }
    if created.is_err()
        && a.keep_on_failure
        && let Some(n) = &requested_name
        && let Ok(info) = cua.sandboxes().get(n.clone()).await
    {
        crate::errln!("{}", util::hint(&kept_message(&info)));
    }
    let sb = created.map_err(|e| in_a_space(on_backend(e, &label)))?;
    let i = sb.info();
    if i.location == "direct" {
        save_direct_token(&i, token.as_deref())?;
    }
    let overlays = if a.overlays.is_empty() {
        None
    } else {
        let results = sb
            .clone()
            .overlay(
                a.overlays.clone(),
                a.ready_timeout.map(|s| s.saturating_mul(1000)),
            )
            .await
            .map_err(|e| {
                CuaError::Runtime(format!(
                    "sandbox {} was created, but injecting the overlays failed: {e}",
                    i.id
                ))
            });
        let results = match results {
            Ok(r) => r,
            Err(e) => return Err(failed_after_create(&sb, a.keep_on_failure, e).await),
        };
        Some(report_overlays(&results))
    };
    if wait_desktop {
        let budget = std::time::Duration::from_secs(u64::from(
            a.ready_timeout.unwrap_or(DESKTOP_READY_TIMEOUT_SECS),
        ));
        // A container reports ready before its cua-spacesd listens: keep
        // probing within the same budget instead of failing on the first try.
        let started = std::time::Instant::now();
        let desktop = async {
            let env = loop {
                match sb.spacesd(None).await {
                    Ok(env) => break env,
                    Err(CuaError::SpacesdNotAvailable(_)) if started.elapsed() < budget => {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                    Err(e) => return Err(e),
                }
            };
            crate::computer::Computer::new(env)
                .ensure_desktop(budget)
                .await
        }
        .await;
        // `--wait desktop` is readiness too: a failure releases the sandbox.
        if let Err(e) = desktop {
            return Err(failed_after_create(&sb, a.keep_on_failure, e).await);
        }
    }
    let browser = if a.browser {
        let opened = async {
            crate::browse::register_space(cua, &i.id).await?;
            crate::browse::start(
                cua,
                &i.id,
                a.open.as_deref(),
                crate::browse::DEFAULT_SESSION,
            )
            .await
        }
        .await
        .map_err(|e| {
            CuaError::Runtime(format!(
                "sandbox {} was created, but its browser did not start: {e}",
                i.id
            ))
        });
        match opened {
            Ok(o) => Some(o),
            Err(e) => return Err(failed_after_create(&sb, a.keep_on_failure, e).await),
        }
    } else {
        None
    };
    if !a.install.is_empty() {
        crate::errln!("installing {} ...", a.install.join(", "));
        for p in sb.agents().await?.ensure(a.install.clone()).await? {
            crate::errln!("  {p}");
        }
    }
    if compat {
        print(
            out,
            serde_json::json!({"name": i.name, "status": "ready"}),
            json,
            || format!("Sandbox '{}' is ready", i.name),
        );
    } else {
        let mut v = info_json(&i);
        if let Some(overlays) = overlays {
            v["overlays"] = overlays;
        }
        if let Some(b) = &browser {
            v["browser"] = b["browser"].clone();
            v["space"] = b["space"].clone();
            v["session"] = b["session"].clone();
            v["url"] = b["url"].clone();
        }
        if json {
            line(out, v.to_string());
        } else {
            util::table(
                out,
                &["ID", "STATUS", "LOCATION", "KIND", "RUNTIME", "EXPIRES"],
                &[vec![
                    i.id.clone(),
                    phase_of(&i).into(),
                    i.location.clone(),
                    or_dash(&i.kind),
                    or_dash(&i.runtime),
                    expires_of(i.expires_at_unix),
                ]],
            );
            if let Some(b) = &browser {
                let br = &b["browser"];
                hint_line(
                    out,
                    format!(
                        "\nBrowser ready ({}): session {}, target_id {}, tab_id {}\n\
                         Drive it from an agent with the cua MCP server: call_tool {{\"space\": \"{}\", \"tool\": \"browser_cdp\", ...}} with the IDs above, method and params\n\
                         (see the cua-sandboxes skill), watch it with `cua sb view {}`.",
                        b["url"].as_str().unwrap_or("about:blank"),
                        b["session"].as_str().unwrap_or_default(),
                        br["target_id"].as_str().unwrap_or_default(),
                        br["tab_id"].as_str().unwrap_or_default(),
                        i.id,
                        i.id,
                    ),
                );
            }
        }
    }
    if a.view {
        let link = viewer_link(cua, &i.id, None, false, None).await?;
        crate::errln!("Viewer: {}", link.url);
        util::open_browser(&link.url);
    }
    Ok(0)
}

/// The future of one subcommand.
type CommandFuture<'a> = Pin<Box<dyn Future<Output = Result<i32, CuaError>> + 'a>>;

/// Builds a subcommand's future on the heap, in a frame that is gone before
/// the future is first polled. An unoptimized `async fn` gives every `.await`
/// its own stack slots, so awaiting each subcommand from one function takes
/// the sum of all of them (almost 2 MiB) whichever one runs.
#[inline(never)]
fn boxed<'a, F>(command: impl FnOnce() -> F) -> CommandFuture<'a>
where
    F: Future<Output = Result<i32, CuaError>> + 'a,
{
    Box::pin(command())
}

/// Runs a sandbox subcommand.
pub fn run<'a>(
    cua: &'a Arc<Cua>,
    cmd: SandboxCmd,
    json_global: bool,
    out: &'a mut dyn Write,
) -> CommandFuture<'a> {
    let sbx = cua.sandboxes();
    match cmd {
        SandboxCmd::Create(a) => boxed(move || create(cua, *a, false, json_global, out)),
        SandboxCmd::Launch(a) => {
            boxed(
                move || async move { create(cua, a.into_create()?, true, json_global, out).await },
            )
        }
        SandboxCmd::Connect { name, at } => boxed(move || async move {
            let i = sbx.connect(at.apply(&name)?).await?.info();
            print(out, info_json(&i), json_global, || {
                format!("{} ({}, {})", i.name, i.location, status_of(&i))
            });
            Ok(0)
        }),
        SandboxCmd::Ls {
            local,
            cloud,
            all,
            no_size,
        } => boxed(move || async move {
            if cloud {
                return Err(util::cloud_ended());
            }
            let _ = all; // deprecated no-op: everything is the default
            ls(cua, local, !no_size, json_global, out).await
        }),
        // Extended a Cua Cloud sandbox's lease: Cua Cloud has ended.
        SandboxCmd::KeepAlive(_) => boxed(|| async { Err(util::cloud_ended()) }),
        SandboxCmd::Cp { src, dst, at } => {
            boxed(move || async move { cp(cua, &src, &dst, at, json_global, out).await })
        }
        SandboxCmd::Url {
            name,
            service,
            at,
            public,
            ttl,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            let sb = sbx.connect(name.clone()).await?;
            if public {
                let u = sb.public_url(service.clone(), ttl, None).await?;
                let expires = humantime::format_rfc3339_seconds(
                    std::time::UNIX_EPOCH
                        + std::time::Duration::from_secs(u.expires_at_unix.max(0) as u64),
                )
                .to_string();
                print(
                    out,
                    serde_json::json!({"name": name, "service": service, "url": u.url,
                        "id": u.id, "expires_at": expires}),
                    json_global,
                    || format!("{} (expires {expires})", u.url),
                );
            } else {
                let url = sb.service(service.clone())?.url().await?;
                print(
                    out,
                    serde_json::json!({"name": name, "service": service, "url": url}),
                    json_global,
                    || url.clone(),
                );
            }
            Ok(0)
        }),
        SandboxCmd::Logs {
            name,
            at,
            tail,
            source,
        } => boxed(move || async move { logs(cua, &at.apply(&name)?, tail, &source, out).await }),
        SandboxCmd::PortForward {
            name,
            at,
            spec,
            no_wait,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            port_forward(cua, None, &name, &spec, no_wait, json_global, out).await
        }),
        SandboxCmd::Info {
            name,
            at,
            connection,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            let json = json_global;
            match sbx.get(name.clone()).await {
                Ok(i) => {
                    // The sandbox's own spacesd: URL and bearer token.
                    let spacesd = if connection {
                        // Through `cua daemon` the client gets the daemon's
                        // proxy route (a path under the daemon's URL) and the
                        // daemon's token, which only cua clients can use. A
                        // gRPC client of your own needs spacesd itself: open
                        // the sandbox from this process instead.
                        let env = if cua.mode() == cua_sdk::CuaMode::Daemon
                            && relay_space_id(&name).is_none()
                        {
                            let direct = Cua::embedded(cua_sdk::CuaConfig::default())?;
                            env_of(&direct, &name).await?
                        } else {
                            env_of(cua, &name).await?
                        };
                        Some((env.endpoint(), env.inner().token().map(str::to_owned)))
                    } else {
                        None
                    };
                    if json {
                        let mut v = info_json(&i);
                        if let Some((url, token)) = &spacesd {
                            v["spacesd"] = serde_json::json!({ "url": url, "token": token });
                        }
                        line(out, v.to_string());
                    } else {
                        line(out, format!("Name:     {}", i.name));
                        line(out, format!("Id:       {}", i.id));
                        line(out, format!("Status:   {}", status_cell(&info_json(&i))));
                        line(out, format!("Location: {}", i.location));
                        line(out, format!("Expires:  {}", expires_of(i.expires_at_unix)));
                        if let Some(img) = &i.image {
                            line(out, format!("Image:    {img}"));
                        }
                        let mut s: Vec<_> = i.services.iter().collect();
                        s.sort();
                        for (k, p) in s {
                            line(out, format!("Service:  {k} ({p})"));
                        }
                        if let Some((url, token)) = &spacesd {
                            line(out, format!("Spacesd:  {url}"));
                            line(
                                out,
                                format!("Token:    {}", token.as_deref().unwrap_or("(none)")),
                            );
                        }
                    }
                }
                Err(e) => return Err(e),
            }
            Ok(0)
        }),
        SandboxCmd::Suspend { name, at } => boxed(move || async move {
            let name = at.apply(&name)?;
            lifecycle(cua, &name, "suspend").await?;
            line(out, format!("Sandbox '{name}' is suspending."));
            Ok(0)
        }),
        SandboxCmd::Resume { name, at } => boxed(move || async move {
            let name = at.apply(&name)?;
            lifecycle(cua, &name, "resume").await?;
            line(out, format!("Sandbox '{name}' is resuming."));
            Ok(0)
        }),
        SandboxCmd::Restart { name, at } => boxed(move || async move {
            let name = at.apply(&name)?;
            lifecycle(cua, &name, "restart").await?;
            line(out, format!("Sandbox '{name}' is restarting."));
            Ok(0)
        }),
        SandboxCmd::Checkpoint {
            name,
            checkpoint,
            pin,
            at,
            json,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            let started = std::time::Instant::now();
            let c = sbx.checkpoint(name.clone(), checkpoint, pin).await?;
            let secs = started.elapsed().as_secs_f64();
            print(
                out,
                serde_json::json!({
                    "name": c.name,
                    "source": c.source,
                    "runtime": c.runtime_type,
                    "created_at": c.created_at,
                    "pinned": c.pinned,
                    "shared_memory": c.shared_memory,
                    "host": c.host,
                    "seconds": secs,
                }),
                json || json_global,
                || {
                    format!(
                        "Checkpoint '{}' of '{name}' saved ({secs:.2}s){}.",
                        c.name,
                        checkpoint_notes(&c)
                    )
                },
            );
            Ok(0)
        }),
        SandboxCmd::Bake(a) => boxed(move || bake::bake(cua, *a, json_global, out)),
        SandboxCmd::Fork { source, name, json } => boxed(move || async move {
            let started = std::time::Instant::now();
            let sb = sbx.fork(source.clone(), name).await?;
            let secs = started.elapsed().as_secs_f64();
            let info = sb.info();
            print(
                out,
                serde_json::json!({
                    "name": info.name,
                    "id": info.id,
                    "source": source,
                    "runtime": info.runtime_type,
                    "seconds": secs,
                }),
                json || json_global,
                || {
                    format!(
                        "Sandbox '{}' forked from '{source}' ({secs:.2}s).",
                        info.name
                    )
                },
            );
            Ok(0)
        }),
        SandboxCmd::ForkMany {
            source,
            count,
            group_size,
            groups,
            on,
            parallel,
            prefix,
            fallback_dir,
            fallback_s3,
            fallback_region,
            no_retry,
            cpus,
            memory_mb,
            json,
        } => boxed(move || async move {
            let fallback = fallback_options(fallback_dir, fallback_s3, fallback_region);
            let opts = cua_sdk::ForkManyOptions {
                on,
                group_size,
                max_parallel_per_host: parallel,
                name_prefix: prefix,
                no_retry,
                fallback,
                cpus,
                memory_mb,
                ..Default::default()
            };
            let batch = if groups.is_empty() {
                let source = source.ok_or_else(|| {
                    CuaError::InvalidArgument("name a checkpoint, or pass --group".into())
                })?;
                sbx.fork_many(source, count, Some(opts)).await?
            } else {
                let mut gs = Vec::new();
                for g in groups {
                    let (src, n) = g.rsplit_once('=').ok_or_else(|| {
                        CuaError::InvalidArgument(format!("--group {g}: use CHECKPOINT=COUNT"))
                    })?;
                    let n: u32 = n.parse().map_err(|_| {
                        CuaError::InvalidArgument(format!("--group {g}: COUNT is not a number"))
                    })?;
                    gs.push(cua_sdk::ForkGroup {
                        source: src.to_string(),
                        count: n,
                        name_prefix: String::new(),
                    });
                }
                sbx.fork_groups(gs, Some(opts)).await?
            };
            let json = json || json_global;
            let mut failed = 0;
            while let Some(ev) = batch.next().await? {
                use cua_sdk::ForkBatchEvent as E;
                let (v, text) = match ev {
                    E::Placement { placement: p } => (
                        serde_json::json!({"event": "placement", "group": p.group, "source": p.source,
                            "host": p.host, "count": p.count, "attempt": p.attempt,
                            "needs_sync": p.needs_sync, "reason": p.reason}),
                        format!(
                            "group {} ({}): {} fork(s) -> {} ({}){}",
                            p.group,
                            p.source,
                            p.count,
                            p.host,
                            p.reason,
                            if p.attempt > 1 {
                                format!(", placement {}", p.attempt)
                            } else {
                                String::new()
                            }
                        ),
                    ),
                    E::Sync { progress: p } => {
                        if !p.done && !json {
                            continue;
                        }
                        (
                            serde_json::json!({"event": "sync", "name": p.name, "digest": p.digest,
                                "from": p.from, "bytes_done": p.bytes_done, "bytes_total": p.bytes_total,
                                "bytes_reused": p.bytes_reused, "done": p.done, "verified": p.verified}),
                            format!(
                                "copied {} ({}): {} MiB from {}, {} MiB already there, sha256 verified: {}",
                                p.name,
                                &p.digest[..p.digest.len().min(12)],
                                p.bytes_done >> 20,
                                if p.from.is_empty() {
                                    "-"
                                } else {
                                    p.from.as_str()
                                },
                                p.bytes_reused >> 20,
                                p.verified
                            ),
                        )
                    }
                    E::Item { item: i } => {
                        if !i.error.is_empty() {
                            failed += 1;
                        }
                        (
                            serde_json::json!({"event": "item", "index": i.index, "group": i.group,
                                "source": i.source, "name": i.name, "host": i.host, "space": i.space,
                                "error": i.error, "error_code": i.error_code, "attempt": i.attempt,
                                "elapsed_ms": i.elapsed_ms, "fork_ms": i.fork_ms}),
                            if i.error.is_empty() {
                                format!(
                                    "[{:>7} ms] {} ready on {} ({}, fork {} ms{})",
                                    i.elapsed_ms,
                                    i.name,
                                    i.host,
                                    i.space,
                                    i.fork_ms,
                                    if i.attempt > 1 {
                                        format!(", placement {}", i.attempt)
                                    } else {
                                        String::new()
                                    }
                                )
                            } else {
                                format!(
                                    "[{:>7} ms] {} FAILED on {} ({}): {}",
                                    i.elapsed_ms,
                                    i.name,
                                    if i.host.is_empty() {
                                        "-"
                                    } else {
                                        i.host.as_str()
                                    },
                                    i.error_code,
                                    i.error
                                )
                            },
                        )
                    }
                    E::Done { summary: s } => (
                        serde_json::json!({"event": "done", "ok": s.ok, "failed": s.failed,
                            "elapsed_ms": s.elapsed_ms, "per_host": s.per_host,
                            "peak_parallel": s.peak_parallel}),
                        format!(
                            "{} ready, {} failed in {:.1}s; per machine {:?}; most at once {:?}",
                            s.ok,
                            s.failed,
                            s.elapsed_ms as f64 / 1000.0,
                            s.per_host
                                .iter()
                                .collect::<std::collections::BTreeMap<_, _>>(),
                            s.peak_parallel
                                .iter()
                                .collect::<std::collections::BTreeMap<_, _>>()
                        ),
                    ),
                };
                print(out, v, json, || text);
            }
            if failed > 0 {
                return Err(CuaError::Internal(format!("{failed} fork(s) failed")));
            }
            Ok(0)
        }),
        SandboxCmd::Publish {
            name,
            dir,
            s3,
            region,
        } => boxed(move || async move {
            let fb = fallback_options(dir, s3, region)
                .ok_or_else(|| CuaError::InvalidArgument("pass --dir or --s3".into()))?;
            let bytes = sbx.publish_checkpoint(name.clone(), fb).await?;
            print(
                out,
                serde_json::json!({"name": name, "bytes_uploaded": bytes}),
                json_global,
                || format!("Published '{name}' ({} MiB uploaded).", bytes >> 20),
            );
            Ok(0)
        }),
        SandboxCmd::Pool(cmd) => boxed(move || async move {
            match cmd {
                PoolCmd::Create {
                    image,
                    name,
                    min,
                    max,
                    idle,
                    on,
                    kind,
                    runtime,
                    cpu,
                    memory,
                    env,
                    json,
                } => {
                    let (resolved, os) = resolve_image_os(&image, None)?;
                    let options = cua_sdk::PoolCreateOptions {
                        name,
                        on: on.map(|o| o.to_string()),
                        kind: kind.map(|k| k.to_string()),
                        runtime: runtime.map(|r| r.to_string()),
                        os,
                        cpus: cpu,
                        memory_mb: memory.as_deref().map(parse_memory).transpose()?,
                        env: env.into_iter().collect(),
                        min,
                        max,
                        idle_ms: idle.map(|s| u64::from(s) * 1000),
                        ..Default::default()
                    };
                    let p = sbx.create_pool(resolved, options).await?;
                    if json || json_global {
                        line(
                            out,
                            serde_json::to_string(&pool_json(&p)).unwrap_or_default(),
                        );
                    } else {
                        line(out, format!("Pool '{}': {}", p.name, pool_line(&p)));
                    }
                }
                PoolCmd::Rm { name } => {
                    if sbx.delete_pool(name.clone()).await? {
                        line(out, format!("Pool '{name}' deleted."));
                    } else {
                        return Err(CuaError::NotFound(format!("no pool named '{name}'")));
                    }
                }
                PoolCmd::Ls { json } => {
                    let list = sbx.list_pools().await?;
                    if json || json_global {
                        let v: Vec<_> = list.iter().map(pool_json).collect();
                        line(out, serde_json::to_string(&v).unwrap_or_default());
                    } else if list.is_empty() {
                        line(out, "No pools.");
                    } else {
                        for p in list {
                            line(out, format!("{}  {}", p.name, pool_line(&p)));
                        }
                    }
                }
            }
            Ok(0)
        }),
        SandboxCmd::Checkpoints { action, json } => boxed(move || async move {
            match action {
                Some(CheckpointsAction::Rm { name }) => {
                    sbx.delete_checkpoint(name.clone()).await?;
                    line(out, format!("Checkpoint '{name}' deleted."));
                }
                Some(a @ (CheckpointsAction::Pin { .. } | CheckpointsAction::Unpin { .. })) => {
                    let (name, pinned) = match a {
                        CheckpointsAction::Pin { name } => (name, true),
                        CheckpointsAction::Unpin { name } => (name, false),
                        _ => unreachable!("matched above"),
                    };
                    let c = sbx.pin_checkpoint(name.clone(), pinned).await?;
                    print(
                        out,
                        serde_json::to_value(&c).unwrap_or_default(),
                        json || json_global,
                        || {
                            format!(
                                "Checkpoint '{name}' {}.",
                                if c.pinned { "pinned" } else { "unpinned" }
                            )
                        },
                    );
                }
                Some(CheckpointsAction::Prune) => {
                    let deleted = sbx.prune_checkpoints().await?;
                    print(
                        out,
                        serde_json::json!({ "deleted": deleted }),
                        json || json_global,
                        || match deleted.len() {
                            0 => "No unpinned checkpoints to delete.".to_string(),
                            n => format!(
                                "Deleted {n} checkpoint{}: {}.",
                                if n == 1 { "" } else { "s" },
                                deleted.join(", ")
                            ),
                        },
                    );
                }
                None => {
                    let list = sbx.checkpoints().await?;
                    if json || json_global {
                        line(out, serde_json::to_string(&list).unwrap_or_default());
                    } else if list.is_empty() {
                        line(out, "No checkpoints.");
                    } else {
                        for c in list {
                            line(
                                out,
                                format!(
                                    "{}  from {}  ({}, {}){}",
                                    c.name,
                                    c.source,
                                    c.runtime_type,
                                    c.created_at,
                                    checkpoint_notes(&c)
                                ),
                            );
                        }
                    }
                }
            }
            Ok(0)
        }),
        SandboxCmd::Rm { name, force, at } => boxed(move || async move {
            let name = at.apply(&name)?;
            use std::io::IsTerminal as _;
            match confirm_delete(force, std::io::stdin().is_terminal(), || {
                util::confirm(&format!("Delete sandbox '{name}'?"), false)
            }) {
                DeleteConfirmation::Proceed => {}
                DeleteConfirmation::Declined => {
                    line(out, "Aborted.");
                    return Ok(0);
                }
                DeleteConfirmation::NeedsForce => {
                    return Err(needs_force(&format!("delete sandbox '{name}'")));
                }
            }
            // A record whose VM or container is already gone still deletes;
            // say so rather than claim a teardown.
            let info = sbx.get(name.clone()).await.ok();
            let missing = info
                .as_ref()
                .is_some_and(|i| i.status_detail.as_deref() == Some(cua_sandbox_core::MISSING));
            sbx.delete(name.clone()).await?;
            // A direct sandbox's remembered token (saved under its name and
            // its `direct:<host:port>` ref at create) goes with it.
            if let Some(i) = info.filter(|i| i.location == "direct") {
                save_direct_token(&i, None)?;
            }
            print(
                out,
                serde_json::json!({"deleted": name, "missing": missing}),
                json_global,
                || {
                    if missing {
                        format!(
                            "Sandbox '{name}' was already gone (no VM or container); removed its record."
                        )
                    } else {
                        format!("Sandbox '{name}' is being deleted.")
                    }
                },
            );
            Ok(0)
        }),
        SandboxCmd::Overlay {
            name,
            overlays,
            at,
            timeout,
        } => boxed(move || async move {
            let sb = sandbox_with_token(cua, &at.apply(&name)?).await?;
            let results = sb
                .overlay(overlays, Some(timeout.saturating_mul(1000)))
                .await?;
            let v = report_overlays(&results);
            if json_global {
                line(
                    out,
                    serde_json::json!({ "name": name, "overlays": v }).to_string(),
                );
            } else {
                for r in &results {
                    line(out, format!("{}=sha256:{}", r.name, r.sha256));
                }
            }
            Ok(0)
        }),
        SandboxCmd::Run(a) => boxed(move || crate::runs::run(*a, json_global, out)),
        SandboxCmd::Runs(a) => boxed(move || crate::runs::runs(a, json_global, out)),
        SandboxCmd::Exec {
            flags,
            name,
            command,
            at,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            let env = match env_of(cua, &name).await {
                Err(CuaError::SpacesdNotAvailable(m)) => match agentless(cua, &name).await? {
                    Some(_) if flags.any() => {
                        return Err(CuaError::Unsupported(format!(
                            "-i, --user, --cwd and --timeout need cua-spacesd in {name}"
                        )));
                    }
                    Some(sb) => {
                        return exec_agentless(&sb, &name, &exec_line(&command), json_global, out)
                            .await;
                    }
                    None => return Err(CuaError::SpacesdNotAvailable(m)),
                },
                other => other?,
            };
            if flags.stdin {
                return shell::stream(
                    &env,
                    &command,
                    flags.opts(None),
                    tokio::io::stdin(),
                    shell::os_signals(),
                    out,
                    &mut std::io::stderr(),
                )
                .await;
            }
            let o = env
                .run(shell::with_opts(
                    shell::command_of(&guest_argv(&env, &name, &command).await?),
                    flags.opts(Some(120_000)),
                ))
                .await?;
            let mut code = exit_code(&o);
            if o.exit.timed_out {
                // Said, not silent: the output so far is printed below.
                let secs = flags.timeout.unwrap_or(120);
                crate::errln!(
                    "cua: the command ran out of time after {secs}s (--timeout 0: no limit)"
                );
                code = 124;
            } else if let Some((c, why)) = shell::failure(&o.exit) {
                crate::errln!("cua: {why}");
                code = c;
            }
            if json_global {
                line(
                    out,
                    serde_json::json!({
                        "stdout": String::from_utf8_lossy(&o.stdout),
                        "stderr": String::from_utf8_lossy(&o.stderr),
                        "returncode": code,
                    })
                    .to_string(),
                );
            } else {
                out.write_all(&o.stdout).ok();
                std::io::stderr().write_all(&o.stderr).ok();
            }
            Ok(code)
        }),
        SandboxCmd::Shell {
            name,
            command,
            cols,
            rows,
            at,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            let env = env_of(cua, &name).await?;
            if !command.is_empty() && !util::interactive() {
                let argv = guest_argv(&env, &name, &command).await?;
                return shell::exec(&env, &argv, out).await;
            }
            let cmd = if command.is_empty() {
                None
            } else {
                Some(guest_argv(&env, &name, &command).await?)
            };
            shell::interactive(&env, cmd, cols, rows).await
        }),
        SandboxCmd::Screenshot { name, at, output } => boxed(move || async move {
            let name = at.apply(&name)?;
            let (s, via) = match env_of(cua, &name).await {
                Ok(env) => (env.screenshot(None).await?, None),
                Err(CuaError::SpacesdNotAvailable(m)) => match agentless(cua, &name).await? {
                    Some(sb) => (sb.guest_screenshot().await?, Some("vnc")),
                    None => return Err(CuaError::SpacesdNotAvailable(m)),
                },
                Err(e) => return Err(e),
            };
            std::fs::write(&output, &s.image).map_err(internal)?;
            let mut v = serde_json::json!({"path": output, "width": s.width, "height": s.height});
            if let Some(via) = via {
                v["via"] = via.into();
            }
            print(out, v, json_global, || {
                format!(
                    "wrote {} ({}x{}){}",
                    output.display(),
                    s.width,
                    s.height,
                    if via.is_some() { " via VNC" } else { "" }
                )
            });
            Ok(0)
        }),
        SandboxCmd::Mcp {
            name,
            service,
            at,
            path,
            action,
        } => boxed(move || async move {
            let name = at.apply(&name)?;
            mcp(cua, &name, &service, &path, action, json_global, out).await
        }),
        SandboxCmd::View(v) => boxed(move || view(cua, v, json_global, out)),
        SandboxCmd::Vnc(v) => boxed(move || async move {
            crate::errln!(
                "{}",
                util::hint(
                    "warning: `cua sb vnc` is deprecated; use `cua sb view` (the HTML5 viewer)."
                )
            );
            view(cua, v, json_global, out).await
        }),
        SandboxCmd::StreamProbe { args, at } => boxed(move || async move {
            let env = env_of(cua, &at.apply(&args.name)?).await?;
            let report = crate::stream_probe::run(env, &args).await?;
            line(out, report.to_string());
            Ok(0)
        }),
    }
}

// ------------------------------------------------------ direct env tokens

fn tokens_path() -> PathBuf {
    util::cua_home().join("env-tokens.json")
}

/// The remembered tokens; none when there is no file. A file that cannot be
/// read is an error, never "no tokens": saving over it would lose them all.
pub(crate) fn read_tokens() -> Result<serde_json::Map<String, serde_json::Value>, CuaError> {
    let path = tokens_path();
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            // Where, not what: serde's message can quote the value (a token).
            CuaError::Internal(format!(
                "{} can't be read (not valid at line {}, column {}); fix or remove it",
                path.display(),
                e.line(),
                e.column()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(CuaError::Internal(format!(
            "{} can't be read: {e}",
            path.display()
        ))),
    }
}

/// The exclusive right to change the tokens, across processes and threads,
/// until the returned file is dropped. Readers need none: the file is
/// replaced whole.
fn lock_tokens() -> Result<std::fs::File, CuaError> {
    let path = tokens_path().with_extension("lock");
    cua_home::guard_write(&path).map_err(util::internal)?;
    if let Some(dir) = path.parent() {
        cua_home::create_private_dirs(dir).map_err(util::internal)?;
    }
    let file = cua_home::open_private(
        &path,
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true),
    )
    .map_err(util::internal)?;
    file.lock().map_err(util::internal)?;
    Ok(file)
}

/// Changes the remembered tokens, one process at a time.
fn change_tokens(
    change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) -> Result<(), CuaError> {
    let _lock = lock_tokens()?;
    let before = read_tokens()?;
    let mut tokens = before.clone();
    change(&mut tokens);
    if tokens == before {
        return Ok(());
    }
    util::write_private(
        &tokens_path(),
        serde_json::Value::Object(tokens).to_string().as_bytes(),
    )
}

/// Remembers the spacesd token of a direct sandbox (the SDK keeps it in
/// memory only; each CLI invocation is a new process) under its name and its
/// `direct:<host:port>` ref, or forgets both (`None`). Stored 0600 in
/// `~/.cua/env-tokens.json`.
pub(crate) fn save_direct_token(info: &SandboxInfo, token: Option<&str>) -> Result<(), CuaError> {
    change_tokens(|tokens| {
        for key in [&info.name, &info.id] {
            match token {
                Some(t) => tokens.insert(key.clone(), t.into()),
                None => tokens.remove(key),
            };
        }
    })
}

/// [`save_direct_token`] for `info` registered in place of `old`: the token
/// of an address it left is forgotten. Without a new token, one remembered
/// for the address it has now still applies.
pub(crate) fn replace_direct_token(
    old: Option<&SandboxInfo>,
    info: &SandboxInfo,
    token: Option<&str>,
) -> Result<(), CuaError> {
    change_tokens(|tokens| {
        if let Some(old) = old.filter(|o| o.id != info.id) {
            tokens.remove(&old.id);
        }
        match token {
            Some(t) => {
                tokens.insert(info.name.clone(), t.into());
                tokens.insert(info.id.clone(), t.into());
            }
            None => {
                tokens.remove(&info.name);
            }
        }
    })
}

/// Canonical `relay:<machine-id>` when `name` is a relay Space, including
/// the legacy `space://relay/…` spelling. An invalid `relay:` spelling is
/// `None`, so the sandbox path reports that ref error.
pub(crate) fn relay_space_id(name: &str) -> Option<String> {
    let r = cua_sandbox_core::refs::SandboxRef::parse(name).ok()?;
    matches!(r, cua_sandbox_core::refs::SandboxRef::Relay { .. }).then(|| r.to_string())
}

/// The most `cua sb logs` reads of a serial log, from its end.
const SERIAL_TAIL_MAX: u64 = 16 << 20;

/// How long a command waits for a relay Space that was just started.
const RELAY_START_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Retries `attach` while the Space's cua-spacesd is not connected yet, for
/// at most `budget`; then reports that it is still starting (not a
/// provider error). Other errors return at once.
async fn wait_while_starting<T, F, Fut>(
    name: &str,
    budget: std::time::Duration,
    step: std::time::Duration,
    mut attach: F,
) -> Result<T, CuaError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, CuaError>>,
{
    let started = std::time::Instant::now();
    loop {
        match attach().await {
            Err(CuaError::SpacesdNotAvailable(_)) if started.elapsed() < budget => {
                tokio::time::sleep(step).await;
            }
            // The last answer stays in the message: a tunnel that is down
            // (502 Bad Gateway) looks like a Space that is still starting.
            Err(CuaError::SpacesdNotAvailable(why)) => {
                return Err(CuaError::SpacesdNotAvailable(format!(
                    "{name} is still starting; try again in a few seconds ({why})"
                )));
            }
            other => return other,
        }
    }
}

/// How long finding and dialing a Space may take in all. Longer than
/// [`RELAY_START_WAIT`], so a Space that is still starting says so first.
const SPACE_LOOKUP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// `lookup` within `budget`, or a timeout that names the Space: a relay
/// stream that goes silent fails instead of hanging the command.
async fn within_lookup_deadline<T>(
    name: &str,
    budget: std::time::Duration,
    lookup: impl std::future::Future<Output = Result<T, CuaError>>,
) -> Result<T, CuaError> {
    tokio::time::timeout(budget, lookup)
        .await
        .unwrap_or_else(|_| {
            Err(CuaError::Timeout(format!(
                "{name} did not answer within {}s; check that it is online: cua spaces ls",
                budget.as_secs()
            )))
        })
}

/// A spacesd client for a named sandbox or a relay Space. Direct sandboxes
/// use the remembered token (or `CUA_ENV_TOKEN`). A relay Space opens
/// through the Spaces API; the sandboxes API does not attach those machines.
/// `line` with the environment, working directory and user of the image a
/// Space was built from (`cua build`), when `name` is such a Space.
fn image_defaults(name: &str, line: String) -> String {
    let id = if name.contains(':') {
        name.to_string()
    } else {
        format!("local:{name}")
    };
    let config = cua_spaces::registry::Registry::new(util::cua_home())
        .get(&id)
        .ok()
        .flatten()
        .filter(|r| !r.image_config.is_empty())
        .and_then(|r| serde_json::from_str::<cua_spaces::build::ImageConfig>(&r.image_config).ok());
    match config {
        Some(c) => c.wrap_shell(&line),
        None => line,
    }
}

pub async fn env_of(cua: &Cua, name: &str) -> Result<Arc<cua_sdk::SpacesdClient>, CuaError> {
    if let Some(id) = relay_space_id(name) {
        // The SDK attaches the signed-in relay account only when its `host`
        // feature is on. This binary reaches those Spaces the way `cua mcp` does.
        crate::host::attach_relay_account(cua, || {
            crate::host::daemon_relay_account(&crate::util::cua_home())
        });
        let spaces = cua.spaces();
        return within_lookup_deadline(&id, SPACE_LOOKUP_DEADLINE, async {
            // NotFound before dial, and the snapshot has the name space() dials with.
            spaces.resolve(id.clone()).await?;
            // Right after `cua spaces start` the machine is listed but its
            // spacesd is not connected yet: wait for it (bounded), then say so.
            wait_while_starting(
                &id,
                RELAY_START_WAIT,
                std::time::Duration::from_millis(500),
                || async { spaces.space(id.clone()).await?.spacesd() },
            )
            .await
        })
        .await;
    }
    let space = within_lookup_deadline(name, SPACE_LOOKUP_DEADLINE, space_for(cua, name)).await?;
    if let Some(space) = space {
        return space.spacesd();
    }
    let sbx = cua.sandboxes();
    let info = sbx.get(name.to_string()).await?;
    if info.location == "direct"
        && let Some(url) = info.endpoints.get("env")
    {
        return cua.spacesd(url.clone(), direct_token(&info)?).await;
    }
    sbx.connect(info.id.clone()).await?.spacesd(None).await
}

/// `direct:<machine>.via.cua:<port>`: a Space a pool host provides. Only
/// the Spaces API can reach it; a DNS lookup of that host never works.
fn routed_direct(name: &str) -> bool {
    matches!(
        cua_sandbox_core::refs::SandboxRef::parse(name),
        Ok(cua_sandbox_core::refs::SandboxRef::Direct { authority })
            if cua_spaces::id::routed_host(&authority).is_some()
    )
}

/// The Space `name` through the Spaces API, when it is one the local
/// sandboxes do not own: a relay id, a routed `direct:` id, or a Space name
/// (a Space on a pool host) the daemon has no sandbox of. `None` means use
/// the sandboxes API (its error stands when nothing matches).
async fn space_for(cua: &Cua, name: &str) -> Result<Option<Arc<cua_sdk::Space>>, CuaError> {
    let id = if let Some(id) = relay_space_id(name) {
        Some(id)
    } else if routed_direct(name) {
        Some(name.to_string())
    } else {
        match cua.sandboxes().get(name.to_string()).await {
            Err(CuaError::NotFound(_)) => None,
            // Inside a Space, the spawn channel serves Spaces and not the
            // sandbox API: a child is found among the Space's own children.
            Err(CuaError::Unsupported(_)) if cua_daemon::client::spawn_channel().is_some() => None,
            _ => return Ok(None),
        }
    };
    // The SDK attaches the signed-in relay account only when its `host`
    // feature is on. This binary reaches those Spaces the way `cua mcp` does.
    crate::host::attach_relay_account(cua, || {
        crate::host::daemon_relay_account(&crate::util::cua_home())
    });
    let spaces = cua.spaces();
    let id = match id {
        Some(id) => {
            // NotFound before dial, and the snapshot has the name space() dials with.
            spaces.resolve(id.clone()).await?;
            id
        }
        None => {
            // A name: read the directory again, then resolve it. A miss
            // leaves the sandboxes error as it was.
            let _ = spaces.list().await;
            match spaces.resolve(name.to_string()).await {
                Ok(i) => i.id,
                Err(_) => return Ok(None),
            }
        }
    };
    Ok(Some(spaces.space(id).await?))
}

/// The remembered spacesd token of a direct sandbox (saved under its name
/// and its `direct:<host:port>` ref), `CUA_ENV_TOKEN`, or the local host's token.
fn direct_token(info: &SandboxInfo) -> Result<Option<String>, CuaError> {
    let tokens = read_tokens()?;
    Ok([&info.id, &info.name]
        .iter()
        .find_map(|k| tokens.get(k.as_str()).and_then(|v| v.as_str()))
        .map(str::to_string)
        .or_else(|| {
            cua_spaces::registry::Registry::new(util::cua_home())
                .credential(&info.id)
                .ok()
                .flatten()
                .filter(|c| c.service_urls.is_empty())
                .and_then(|c| c.token)
        })
        .or_else(|| {
            std::env::var("CUA_ENV_TOKEN")
                .ok()
                .filter(|t| !t.is_empty())
        })
        .or_else(|| {
            // The host token belongs only to this machine's configured
            // listener, never a custom `CUA_HOST_ENV_URL` or another sandbox.
            if info.name != "host"
                || info.endpoints.get("env") != Some(&crate::do_cmd::default_host_env_url())
                || !crate::do_cmd::consent_path().exists()
            {
                return None;
            }
            std::fs::read_to_string(cua_host::HostPaths::new(&util::cua_home()).env_token())
                .ok()
                .map(|token| token.trim().to_string())
                .filter(|token| !token.is_empty())
        }))
}

/// A handle for `name` that carries its spacesd token: direct sandboxes
/// keep the token outside the SDK state, so they are reattached by URL.
pub(crate) async fn sandbox_with_token(
    cua: &Arc<Cua>,
    name: &str,
) -> Result<Arc<cua_sdk::Sandbox>, CuaError> {
    let sbx = cua.sandboxes();
    let info = sbx.get(name.to_string()).await?;
    if info.location == "direct"
        && let Some(url) = info.endpoints.get("env")
    {
        return sbx
            .connect_url(url.clone(), direct_token(&info)?, Some(info.name.clone()))
            .await;
    }
    sbx.connect(info.id).await
}

/// Shell operators that stay operators when passed as their own words.
const OPERATORS: [&str; 12] = [
    "|",
    "||",
    "&",
    "&&",
    ";",
    ">",
    ">>",
    "<",
    "2>&1",
    "1>&2",
    ">/dev/null",
    "2>/dev/null",
];

/// The shell line for `cua sb exec NAME ARG...`. One argument is a shell
/// line as typed (`'ls /tmp | wc -l'`). Several are an argv the shell on this
/// side already split, so a word with spaces, quotes or shell syntax in it
/// (`bash -c 'echo "a b"'`, `https://host/?a=1&b=2`) is quoted again to arrive
/// whole; [`OPERATORS`] passed as their own words (`'|'`, `'&&'`) stay
/// operators. Globs and `~` are the guest shell's to expand.
fn exec_line(args: &[String]) -> String {
    if let [line] = args {
        return line.clone();
    }
    args.iter()
        .map(|a| {
            let syntax = |c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '\'' | '"' | '\\' | '$' | '`' | ';' | '&' | '|' | '<' | '>' | '(' | ')'
                    )
            };
            if !OPERATORS.contains(&a.as_str())
                && (a.is_empty() || a.starts_with('#') || a.contains(syntax))
            {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The commands `cmd.exe` runs itself. They take the text after their name as
/// it is: a `"` in it is a quote, and `\"` is a backslash and a quote.
const CMD_BUILTINS: [&str; 44] = [
    "assoc", "break", "call", "cd", "chdir", "cls", "color", "copy", "date", "del", "dir", "echo",
    "endlocal", "erase", "exit", "for", "ftype", "goto", "if", "md", "mkdir", "mklink", "move",
    "path", "pause", "popd", "prompt", "pushd", "rd", "rem", "ren", "rename", "rmdir", "set",
    "setlocal", "shift", "start", "time", "title", "type", "ver", "verify", "vol", "cmd",
];

/// [`exec_line`] for a Windows guest, whose `cmd.exe` knows no single quotes.
/// A word with a space (or an empty one) goes in double quotes, so it arrives
/// as one argument. The characters `cmd.exe` acts on are escaped with `^`
/// outside double quotes; between them it takes both as they are. `%NAME%` is
/// the guest shell's to expand, quoted or not.
fn cmd_line(args: &[String]) -> String {
    if let [line] = args {
        return line.clone();
    }
    let mut words = Vec::with_capacity(args.len());
    let mut program: Option<&str> = None;
    for a in args {
        if OPERATORS.contains(&a.as_str()) {
            // The next word names another program.
            if matches!(a.as_str(), "|" | "||" | "&" | "&&") {
                program = None;
            }
            words.push(a.clone());
            continue;
        }
        // `cmd.exe` itself reads the name of the program, and all the words
        // of its own commands; other programs split theirs themselves.
        let for_cmd = program.is_none_or(|p| {
            let p = p.rsplit(['\\', '/']).next().unwrap_or(p).to_lowercase();
            CMD_BUILTINS.contains(&p.strip_suffix(".exe").unwrap_or(&p))
        });
        program.get_or_insert(a);
        words.push(if for_cmd {
            cmd_word(a)
        } else {
            program_word(a)
        });
    }
    words.join(" ")
}

/// Whether `cmd.exe` acts on `c` outside double quotes.
fn cmd_syntax(c: char) -> bool {
    matches!(c, '&' | '|' | '<' | '>' | '(' | ')' | '^')
}

/// A word that `cmd.exe` itself reads. One with its own quotes keeps them.
fn cmd_word(word: &str) -> String {
    if word.is_empty() || (word.contains(char::is_whitespace) && !word.contains('"')) {
        return format!("\"{word}\"");
    }
    let mut out = String::new();
    let mut quoted = false;
    for (i, c) in word.char_indices() {
        if c == '"' {
            // One that nothing closes would quote the rest of the line.
            if quoted || word[i + 1..].contains('"') {
                quoted = !quoted;
            } else {
                out.push('^');
            }
        } else if !quoted && cmd_syntax(c) {
            out.push('^');
        }
        out.push(c);
    }
    out
}

/// A word of any other program, which splits its command line by the C
/// runtime's rules: `\"` is a quote, and backslashes double in front of one.
fn program_word(word: &str) -> String {
    let has_quotes = word.contains('"');
    let wrap = word.is_empty() || has_quotes || word.contains(char::is_whitespace);
    // `cmd.exe` takes the `"` of a `\"` for the end of a quoted part, so where
    // it would see quoted text no longer matches the word. With every quote
    // escaped too it sees none, and only drops the `^`.
    let quote = if has_quotes { "^\"" } else { "\"" };
    let mut out = String::new();
    if wrap {
        out.push_str(quote);
    }
    let mut backslashes = 0;
    for c in word.chars() {
        if c == '"' {
            out.extend(std::iter::repeat_n('\\', backslashes + 1));
            out.push_str(quote);
        } else {
            if cmd_syntax(c) && (has_quotes || !wrap) {
                out.push('^');
            }
            out.push(c);
        }
        backslashes = if c == '\\' { backslashes + 1 } else { 0 };
    }
    if wrap {
        out.extend(std::iter::repeat_n('\\', backslashes));
        out.push_str(quote);
    }
    out
}

/// The argv that runs the words of `command` in `env`'s guest.
async fn guest_argv(
    env: &cua_sdk::SpacesdClient,
    name: &str,
    command: &[String],
) -> Result<Vec<String>, CuaError> {
    if shell::is_windows(env).await {
        shell::cmd_argv(env, &cmd_line(command)).await
    } else {
        Ok(shell::sh_argv(&image_defaults(name, exec_line(command))))
    }
}

/// suspend / resume / restart by sandbox name.
async fn lifecycle(cua: &Arc<Cua>, name: &str, op: &str) -> Result<(), CuaError> {
    let sb = cua.sandboxes().by_name(name.to_string()).await?;
    match op {
        "suspend" => sb.suspend().await,
        "resume" => sb.resume().await,
        _ => sb.restart().await,
    }
}

/// `--state-dir`, when given (set once by main).
pub static STATE_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn state_dir() -> PathBuf {
    STATE_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| util::cua_home().join("sandboxes"))
}

/// The raw state file of a named sandbox, if any.
fn state_of(name: &str) -> Option<serde_json::Value> {
    if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
        return None;
    }
    std::fs::read(state_dir().join(format!("{name}.json")))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Backend label of a listing row (`--on` vocabulary).
/// A listing row in portable words: `status` (provisioning, starting,
/// ready, stopped, expired) with the provider's word in `state`, `location`
/// (local, direct), and provider internals moved into
/// `provider_details`.
fn portable_row(r: &mut serde_json::Value) {
    let word = r["status"].as_str().unwrap_or("unknown").to_string();
    if r.get("state").is_none() {
        r["state"] = serde_json::Value::String(word.clone());
        r["status"] = serde_json::Value::String(portable_status(&word).into());
    }
    if r["location"].as_str().is_none_or(str::is_empty) {
        r["location"] = serde_json::Value::String("local".into());
    }
    let Some(obj) = r.as_object_mut() else {
        return;
    };
    let mut details = obj
        .remove("provider_details")
        .and_then(|d| d.as_object().cloned())
        .unwrap_or_default();
    for k in ["pool", "namespace", "managed"] {
        if let Some(v) = obj.remove(k) {
            details.insert(k.into(), v);
        }
    }
    obj.insert(
        "provider_details".into(),
        serde_json::Value::Object(details),
    );
}

/// Every sandbox this machine knows, of every provider (local and direct).
pub async fn list_known(cua: &Arc<Cua>) -> Result<Vec<SandboxInfo>, CuaError> {
    cua.sandboxes().list_known(None).await
}

async fn ls(
    cua: &Arc<Cua>,
    local: bool,
    sizes: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let known = local.then_some("local");
    let mut rows: Vec<serde_json::Value> = cua
        .sandboxes()
        .list_known(known)
        .await?
        .iter()
        .map(info_json)
        .collect();
    for r in rows.iter_mut() {
        portable_row(r);
    }
    // Disk used by each local sandbox (direct ones use none here).
    if sizes && rows.iter().any(|r| r["location"] == "local") {
        let by_name = cua_disk::Scanner::system(cua_disk::Layout::default())
            .await
            .sandbox_sizes()
            .await;
        for r in rows.iter_mut().filter(|r| r["location"] == "local") {
            if let Some(b) = r["name"].as_str().and_then(|n| by_name.get(n)) {
                r["size_bytes"] = serde_json::json!(b);
            }
        }
    }
    if json {
        line(out, serde_json::Value::Array(rows).to_string());
        return Ok(0);
    }
    if rows.is_empty() {
        line(out, "No sandboxes found.");
    } else {
        let s = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
        let dash = |v: &serde_json::Value| {
            v.as_str()
                .filter(|v| !v.is_empty())
                .unwrap_or("-")
                .to_string()
        };
        let table: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                let mut row = vec![
                    s(&r["id"]),
                    status_cell(r),
                    s(&r["location"]),
                    dash(&r["kind"]),
                    dash(&r["runtime"]),
                    r["expires_in_seconds"]
                        .as_u64()
                        .map(|t| {
                            format!(
                                "in {}",
                                humantime::format_duration(std::time::Duration::from_secs(t))
                            )
                        })
                        .unwrap_or_else(|| "-".into()),
                ];
                if sizes {
                    row.push(
                        r["size_bytes"]
                            .as_u64()
                            .map(cua_disk::format_size)
                            .unwrap_or_else(|| "-".into()),
                    );
                }
                row
            })
            .collect();
        let mut headers = vec!["ID", "STATUS", "LOCATION", "KIND", "RUNTIME", "EXPIRES"];
        if sizes {
            headers.push("SIZE");
        }
        util::table(out, &headers, &table);
    }
    Ok(0)
}

/// `NAME:/path` -> (name, path); local paths (`./x`, `/x`, `C:\x`) -> None.
/// NAME may be a ref (`local:box:/tmp/x`, `direct:10.0.0.5:3211:/tmp/x`):
/// the split is at the first `:` followed by a guest path.
fn remote(spec: &str) -> Option<(&str, &str)> {
    let guest_path = |p: &str| {
        let b = p.as_bytes();
        p.starts_with('/')
            || p.starts_with('~')
            || (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'\\' | b'/'))
    };
    let plausible = |n: &str| {
        n.len() >= 2
            && !n.contains(['/', '\\'])
            && (!n.contains('.') || n.contains(':'))
            && cua_sdk::parse_sandbox_ref(n.to_string()).is_ok()
    };
    for (i, _) in spec.match_indices(':') {
        let (name, path) = (&spec[..i], &spec[i + 1..]);
        if guest_path(path) && plausible(name) {
            return Some((name, path));
        }
    }
    let (name, path) = spec.split_once(':')?;
    (plausible(name) && !name.contains(':') && !path.is_empty()).then_some((name, path))
}

/// `sb cp`.
async fn cp(
    cua: &Arc<Cua>,
    src: &str,
    dst: &str,
    at: Narrow,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let (r, direction) = match (remote(src), remote(dst)) {
        (Some(r), None) => (r, "download"),
        (None, Some(r)) => (r, "upload"),
        (Some(_), Some(_)) => {
            return Err(CuaError::InvalidArgument(
                "copy between two sandboxes is not supported; copy through a local file".into(),
            ));
        }
        (None, None) => {
            return Err(CuaError::InvalidArgument(
                "one side must be NAME:/path in a sandbox".into(),
            ));
        }
    };
    let (name, guest) = r;
    let env = env_of(cua, &at.apply(name)?).await?;
    let t = if direction == "download" {
        let mut local = PathBuf::from(dst);
        if local.is_dir() {
            local = local.join(
                std::path::Path::new(guest)
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("download")),
            );
        }
        env.download_file(guest.to_string(), local.display().to_string(), None)
            .await?
    } else {
        if !std::path::Path::new(src).is_file() {
            return Err(CuaError::NotFound(format!("{src}: no such file")));
        }
        let guest = if guest.ends_with('/') {
            format!(
                "{guest}{}",
                std::path::Path::new(src)
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default()
            )
        } else {
            guest.to_string()
        };
        env.upload_file(src.to_string(), guest, None).await?
    };
    print(
        out,
        serde_json::json!({"direction": direction, "size": t.size, "sha256": t.sha256,
            "src": src, "dst": dst}),
        json,
        || format!("{src} -> {dst} ({} bytes)", t.size),
    );
    Ok(0)
}

/// `sb logs`: the backend console (QEMU serial log, container logs) or the
/// guest system log through the spacesd.
async fn logs(
    cua: &Arc<Cua>,
    name: &str,
    tail: u32,
    source: &str,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    // The state file is keyed by the plain name, not the ref.
    let plain = match cua.sandboxes().get(name.to_string()).await {
        Ok(i) => i.name,
        Err(e @ CuaError::AmbiguousSandbox(_)) => return Err(e),
        Err(_) => name.to_string(),
    };
    let state = state_of(&plain).unwrap_or_default();
    let serial = state["serial_log"].as_str().map(str::to_string);
    let container = state["container_id"].as_str().map(str::to_string);
    let console = serial.is_some() || container.is_some();
    let use_console = match source {
        "console" => true,
        "guest" => false,
        "auto" => console,
        other => {
            return Err(CuaError::InvalidArgument(format!(
                "unknown --source {other:?} (auto, console, guest)"
            )));
        }
    };
    if use_console {
        if let Some(path) = serial {
            // The guest writes it: any bytes, and as many as it likes.
            let mut text = util::tail_file(path.as_ref(), tail as usize, SERIAL_TAIL_MAX)
                .map_err(|e| CuaError::NotFound(format!("serial log {path}: {e}")))?;
            if text.last().is_some_and(|b| *b != b'\n') {
                text.push(b'\n');
            }
            util::write_log(out, &text);
            return Ok(0);
        }
        if let Some(id) = container {
            // The engine the Space runs on: the built-in runtime's when it
            // exists, else the one `docker` would use (Docker Desktop and
            // the built-in runtime both answer on a Windows host).
            let mut engines: Vec<String> = Vec::new();
            if cua_vmm::managed::exists() {
                engines.push(cua_vmm::managed::endpoint());
            }
            if let Some(ep) = cua_vmm::container::engine::discover()
                && !engines.contains(&ep.uri)
            {
                engines.push(ep.uri);
            }
            for uri in &engines {
                if let Ok(Some(text)) = cua_vmm::container::console_log(uri, &id, tail).await {
                    util::write_log(out, text.as_bytes());
                    return Ok(0);
                }
            }
            let o = tokio::process::Command::new("docker")
                .args(["logs", "--tail", &tail.to_string(), &id])
                .output()
                .await
                .map_err(|e| CuaError::HostCapabilityMissing(format!("docker logs: {e}")))?;
            util::write_log(out, &o.stdout);
            util::write_log(out, &o.stderr);
            return Ok(o.status.code().unwrap_or(1));
        }
        return Err(CuaError::Unsupported(format!(
            "sandbox {name} has no console log on its backend; use --source guest"
        )));
    }
    let env = env_of(cua, name).await?;
    let n = tail.max(1);
    let script = format!(
        "journalctl -n {n} --no-pager 2>/dev/null || tail -n {n} /var/log/syslog 2>/dev/null \
         || tail -n {n} /var/log/messages 2>/dev/null || dmesg 2>/dev/null | tail -n {n}"
    );
    let o = env.sh(script, Some(60_000)).await?;
    util::write_log(out, &o.stdout);
    Ok(0)
}

/// Web display services of images without cua-spacesd, in preference order
/// (`cua sb view --service` picks one explicitly).
pub const LEGACY_DISPLAY_SERVICES: [&str; 3] = ["novnc", "display", "web"];

/// `cua sb view`: open the sandbox desktop in the HTML5 viewer.
pub async fn view(
    cua: &Arc<Cua>,
    v: ViewArgs,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let name = v.at.apply(&v.name)?;
    let ttl = v
        .ttl
        .as_deref()
        .map(parse_secs)
        .transpose()
        .map_err(CuaError::InvalidArgument)?;
    let (url, expires, forward) = match v.service {
        Some(service) => {
            let (url, forward) = service_page_url(cua, &name, Some(service)).await?;
            (url, None, forward)
        }
        None => {
            let files = match v.files.as_deref() {
                Some("none") => Some(String::new()),
                other => other.map(str::to_owned),
            };
            match viewer_link(cua, &name, ttl, v.view_only, files).await {
                Ok(link) => (link.url, Some(link.expires_at_unix), None),
                Err(CuaError::SpacesdNotAvailable(m)) => match agentless(cua, &name).await? {
                    Some(sb) => return view_agentless(&sb, &name, &v, json, out).await,
                    None => return Err(CuaError::SpacesdNotAvailable(m)),
                },
                Err(e) => return Err(e),
            }
        }
    };
    print(
        out,
        serde_json::json!({"name": name, "url": url, "expires_at_unix": expires}),
        json,
        || format!("Viewer for {name}: {url}"),
    );
    let _ = out.flush();
    if !v.no_open {
        util::open_browser(&url);
    }
    if let Some(f) = forward {
        crate::errln!("Forwarding to {name}; press Ctrl-C to stop.");
        let _ = tokio::signal::ctrl_c().await;
        let _ = f.close().await;
    }
    Ok(0)
}

/// After cua-spacesd did not answer: the sandbox, when it is a local Lume
/// sandbox, which `exec`, `screenshot` and `view` then reach over SSH and
/// VNC instead (`Sandbox.guest_sh` / `guest_screenshot` /
/// `guest_display`). `None` for every other sandbox, which keeps the
/// cua-spacesd error.
async fn agentless(cua: &Arc<Cua>, name: &str) -> Result<Option<Arc<cua_sdk::Sandbox>>, CuaError> {
    // A relay Space is a Spaces-API machine: the sandboxes API cannot open it
    // (that said "not supported by the Direct provider").
    if relay_space_id(name).is_some() {
        return Ok(None);
    }
    let sb = cua.sandboxes().connect(name.to_string()).await?;
    let info = sb.info();
    Ok((info.location == "local" && info.runtime == "lume").then_some(sb))
}

/// `cua sb exec` without cua-spacesd: over `lume ssh`, output streamed.
async fn exec_agentless(
    sb: &cua_sdk::Sandbox,
    name: &str,
    script: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    use std::io::IsTerminal;
    if !json && std::io::stderr().is_terminal() {
        crate::errln!("{name}: no cua-spacesd; running via SSH (lume ssh)");
    }
    if json {
        let o = sb.guest_sh(script.to_string(), Some(120_000)).await?;
        let code = o.exit.code.unwrap_or(1);
        line(
            out,
            serde_json::json!({
                "stdout": String::from_utf8_lossy(&o.stdout),
                "stderr": String::from_utf8_lossy(&o.stderr),
                "returncode": code,
                "via": "ssh",
            })
            .to_string(),
        );
        return Ok(code);
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    let run = sb.guest_sh_streaming(script.to_string(), Some(120_000), tx);
    let forward = async {
        while let Some(c) = rx.recv().await {
            match c {
                cua_sandbox_core::GuestOutput::Stdout(b) => shell::write_through(out, &b)?,
                cua_sandbox_core::GuestOutput::Stderr(b) => {
                    shell::write_through(&mut std::io::stderr(), &b)?;
                }
            }
        }
        Ok(())
    };
    // Output that cannot be written ends the command: dropping `run` does.
    match tokio::try_join!(async { Ok(run.await) }, forward) {
        Ok((code, ())) => Ok(i32::try_from(code?).unwrap_or(1)),
        Err(e) => shell::output_failed(e),
    }
}

/// `cua sb view` without cua-spacesd: the VM's own display over VNC,
/// opened with `lume attach` (what `lume attach` shows: the native display,
/// VNC as its fallback). The HTML5 viewer needs cua-spacesd.
async fn view_agentless(
    sb: &cua_sdk::Sandbox,
    name: &str,
    v: &ViewArgs,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    if v.view_only {
        return Err(CuaError::Unsupported(format!(
            "--view-only needs cua-spacesd; {name} has none, and its VNC display takes input"
        )));
    }
    if v.files.is_some() || v.ttl.is_some() {
        crate::errln!(
            "warning: --files and --ttl apply to the cua-spacesd viewer; ignored over VNC"
        );
    }
    let display = sb.guest_display().await?;
    // Only the masked URL: the password never reaches the output.
    let (url, via, open_command) = (display.url(), display.via(), display.open_command());
    // `lume attach NAME`, with the program by its file name.
    let shown = open_command
        .iter()
        .enumerate()
        .map(|(i, a)| match i {
            0 => std::path::Path::new(a)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| a.clone()),
            _ => a.clone(),
        })
        .collect::<Vec<_>>()
        .join(" ");
    let can_open = !open_command.is_empty()
        && std::env::var_os("CUA_NO_BROWSER").is_none()
        && util::interactive();
    let open = !v.no_open && can_open;
    print(
        out,
        serde_json::json!({
            "name": name,
            "url": url,
            "via": via,
            "open_command": open_command,
            "opened": open,
        }),
        json,
        || {
            let how = if open {
                format!(" (opening with `{shown}`)")
            } else if open_command.is_empty() {
                String::new()
            } else {
                format!("; open it with `{shown}`")
            };
            format!("Display of {name} via VNC: {}{how}", url)
        },
    );
    let _ = out.flush();
    if open {
        // `lume attach` hands the display to a viewer app and exits.
        let (program, args) = open_command.split_first().expect("non-empty");
        let run = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let o = tokio::time::timeout(std::time::Duration::from_secs(60), run)
            .await
            .map_err(|_| CuaError::Timeout(format!("`{}` did not return", open_command.join(" "))))?
            .map_err(|e| CuaError::Internal(format!("running {program}: {e}")))?;
        if !o.status.success() {
            return Err(CuaError::Runtime(format!(
                "`{}` failed: {}",
                open_command.join(" "),
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
    }
    Ok(0)
}

/// A viewer link (`Sandbox.viewer_url`) for `name`.
pub async fn viewer_link(
    cua: &Arc<Cua>,
    name: &str,
    ttl_secs: Option<u32>,
    view_only: bool,
    files_root: Option<String>,
) -> Result<cua_sdk::ViewerLink, CuaError> {
    let sandbox = sandbox_with_token(cua, name).await?;
    // The Space's clipboard setting (`cua spaces set --clipboard`), under
    // Secure Spaces: `off` asks the viewer ticket for no clipboard, and the
    // page gets the word (`view` only while you're viewing, or `ask`).
    // Without the experiment the page keeps the clipboard in sync both ways,
    // as it always did.
    let clipboard = space_clipboard(cua, name).await;
    let mut link = sandbox
        .viewer_url(Some(cua_sdk::ViewerOptions {
            ttl_seconds: ttl_secs,
            view_only,
            files_root,
            clipboard: clipboard.as_deref() != Some("off"),
            ..Default::default()
        }))
        .await
        .map_err(|e| match e {
            CuaError::SpacesdNotAvailable(m) => CuaError::SpacesdNotAvailable(format!(
                "{m}. The viewer needs cua-spacesd in the sandbox; for an image that serves its own display page pass --service NAME"
            )),
            other => other,
        })?;
    match clipboard.as_deref() {
        Some("ask") => link.url.push_str("&clipboard=ask"),
        Some("viewing") => link.url.push_str("&clipboard=view"),
        _ => {}
    }
    Ok(link)
}

/// The clipboard setting of the Space `name` under Secure Spaces (`viewing`,
/// `ask` or `off`; `viewing` when it cannot be read). `None` without the
/// experiment: the viewer then syncs as it always did.
async fn space_clipboard(cua: &Arc<Cua>, name: &str) -> Option<String> {
    if cua_vmm::network::Mode::from_env() != cua_vmm::network::Mode::Secure {
        return None;
    }
    let local = format!("local:{name}");
    Some(match cua.spaces().list().await {
        Ok(all) => all
            .into_iter()
            .find(|s| s.id == name || s.id == local || s.name == name)
            .map(|s| s.clipboard)
            .filter(|c| matches!(c.as_str(), "ask" | "off"))
            .unwrap_or_else(|| "viewing".into()),
        Err(_) => "viewing".into(),
    })
}

/// A browser URL for a web service of the sandbox (no credentials): the
/// loopback port locally. With no
/// `service`, the first of the legacy display services an image declares
/// (`novnc`, `display`, `web`).
pub async fn service_page_url(
    cua: &Arc<Cua>,
    name: &str,
    service: Option<String>,
) -> Result<(String, Option<Arc<cua_sdk::PortForward>>), CuaError> {
    let i = cua.sandboxes().get(name.to_string()).await?;
    let known: Vec<&String> = i.services.keys().chain(i.endpoints.keys()).collect();
    let svc = match service {
        Some(s) => s,
        None => LEGACY_DISPLAY_SERVICES
            .iter()
            .find(|s| known.iter().any(|k| k.as_str() == **s))
            .map(|s| s.to_string())
            .ok_or_else(|| {
                CuaError::NotFound(format!(
                    "sandbox {name} declares no web display service (novnc, display, web); pass --service"
                ))
            })?,
    };
    if let Some(u) = i.endpoints.get(&svc) {
        return Ok((u.clone(), None));
    }
    let port = *i
        .services
        .get(&svc)
        .ok_or_else(|| CuaError::NotFound(format!("sandbox {name} has no service {svc}")))?;
    let f = cua
        .sandboxes()
        .connect(name.to_string())
        .await?
        .forward(port)
        .await?;
    let url = f
        .url()
        .or_else(|| f.local_addr().map(|a| format!("http://{a}")))
        .ok_or_else(|| CuaError::Internal("port forward has no address".into()))?;
    // The forward lives as long as this process.
    Ok((url, Some(f)))
}

/// Outcome of a destructive command's confirmation (`cua sandbox rm`,
/// `cua host remove`).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DeleteConfirmation {
    Proceed,
    Declined,
    /// No terminal to ask on and no `--force`: deleting is never implied.
    NeedsForce,
}

/// The error when a destructive command has no terminal to confirm on
/// and no `--force` (exit 2, `--json` included): deleting is never implied,
/// and the message names the flag.
pub(crate) fn needs_force(action: &str) -> CuaError {
    CuaError::InvalidArgument(format!(
        "not confirmed: stdin is not a terminal, so cua cannot ask before it would {action}; \
         pass --force (-f) to {action} without a prompt"
    ))
}

pub(crate) fn confirm_delete(
    force: bool,
    interactive: bool,
    ask: impl FnOnce() -> bool,
) -> DeleteConfirmation {
    if force {
        DeleteConfirmation::Proceed
    } else if !interactive {
        DeleteConfirmation::NeedsForce
    } else if ask() {
        DeleteConfirmation::Proceed
    } else {
        DeleteConfirmation::Declined
    }
}

/// One pool as `cua sb pool ls` prints it.
fn pool_line(p: &cua_sdk::SandboxPool) -> String {
    let kind = [p.kind.as_str(), p.runtime.as_str()]
        .iter()
        .filter(|w| !w.is_empty() && **w != "auto")
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    let idle = p
        .idle_ms
        .map(|ms| {
            format!(
                ", idle {}",
                humantime::format_duration(std::time::Duration::from_secs(ms / 1000))
            )
        })
        .unwrap_or_default();
    format!(
        "{}{}  {} CPU, {} MB  {} ready{} (min {}, max {}{idle}){}",
        p.image,
        if kind.is_empty() {
            String::new()
        } else {
            format!(" ({kind})")
        },
        p.cpus,
        p.memory_mb,
        p.ready,
        if p.starting > 0 {
            format!(", {} starting", p.starting)
        } else {
            String::new()
        },
        p.min,
        p.max,
        if p.status.is_empty() {
            String::new()
        } else {
            format!(": {}", p.status)
        }
    )
}

/// One pool for `--json`.
pub(crate) fn pool_json(p: &cua_sdk::SandboxPool) -> serde_json::Value {
    serde_json::json!({
        "name": p.name, "image": p.image, "location": p.location, "kind": p.kind,
        "runtime": p.runtime, "cpus": p.cpus, "memory_mb": p.memory_mb,
        "min": p.min, "max": p.max, "idle_ms": p.idle_ms,
        "ready": p.ready, "starting": p.starting, "status": p.status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_space_that_stopped_on_its_own_says_why_in_the_listing() {
        let row = |status: &str, why: serde_json::Value| serde_json::json!({"status": status, "stop_reason": why});
        assert_eq!(
            status_cell(&row("stopped", "out of memory".into())),
            "stopped (out of memory)"
        );
        assert_eq!(
            status_cell(&row("stopped", serde_json::Value::Null)),
            "stopped"
        );
        assert_eq!(status_cell(&row("ready", serde_json::Value::Null)), "ready");
        // A row from a daemon that sends no reason.
        assert_eq!(
            status_cell(&serde_json::json!({"status": "stopped"})),
            "stopped"
        );
    }

    #[test]
    fn routed_ids_are_recognised() {
        assert!(routed_direct("direct:m-4f2a9c.via.cua:40123"));
        assert!(!routed_direct("direct:10.0.0.5:3211"));
        assert!(!routed_direct("jw-w1"));
    }

    use cua_sandbox_core::{
        InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
        RuntimeError,
    };
    use std::{collections::BTreeMap, sync::Mutex};

    struct FakeRuntime {
        port: u16,
        started: Mutex<Vec<LocalStartSpec>>,
        deleted: Mutex<Vec<String>>,
        running: Mutex<BTreeMap<String, bool>>,
    }

    #[async_trait::async_trait]
    impl LocalRuntime for FakeRuntime {
        fn backend(&self) -> String {
            "fake".into()
        }
        async fn start(&self, spec: &LocalStartSpec) -> Result<LocalInstance, RuntimeError> {
            self.started.lock().unwrap().push(spec.clone());
            self.running.lock().unwrap().insert(spec.name.clone(), true);
            Ok(LocalInstance {
                name: spec.name.clone(),
                backend: "fake".into(),
                status: InstanceStatus::Running,
                endpoints: self.endpoints(&spec.name).await?,
            })
        }
        async fn stop(&self, name: &str) -> Result<(), RuntimeError> {
            self.running.lock().unwrap().insert(name.into(), false);
            Ok(())
        }
        async fn resume(&self, name: &str) -> Result<LocalInstance, RuntimeError> {
            Ok(LocalInstance {
                name: name.into(),
                backend: "fake".into(),
                status: InstanceStatus::Running,
                endpoints: self.endpoints(name).await?,
            })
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
            self.deleted.lock().unwrap().push(name.into());
            self.running.lock().unwrap().remove(name);
            Ok(())
        }
        async fn endpoints(&self, _name: &str) -> Result<LocalEndpoints, RuntimeError> {
            Ok(LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211u16, self.port)].into(),
                ..Default::default()
            })
        }
    }

    #[test]
    fn exec_keeps_words_with_quotes_and_spaces_whole() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // One argument is a shell line, as before.
        assert_eq!(exec_line(&v(&["ls /tmp | wc -l"])), "ls /tmp | wc -l");
        // Plain words and operators pass through.
        assert_eq!(
            exec_line(&v(&["ls", "/tmp", "|", "wc", "-l"])),
            "ls /tmp | wc -l"
        );
        // `bash -c '...'` keeps its script as one word, with its quotes.
        assert_eq!(
            exec_line(&v(&["bash", "-c", r#"echo "a b" && echo it's"#])),
            r#"bash -c 'echo "a b" && echo it'\''s'"#
        );
        // A backslash path survives.
        assert_eq!(exec_line(&v(&["cmd", r"C:\x y"])), r"cmd 'C:\x y'");
        assert_eq!(exec_line(&v(&["echo", ""])), "echo ''");
    }

    /// The words a real shell sees: `exec NAME rm 'a;b'` must not run `b`.
    #[cfg(unix)]
    #[test]
    fn exec_words_with_shell_syntax_arrive_whole() {
        let words = [
            "a;touch pwned",
            "a;b",
            "https://h/?a=1&b=2",
            "x|y",
            "a>b",
            ">b",
            "<b",
            "(",
            "f(1).txt",
            "#5",
            "$(id)",
            "last",
        ];
        let mut args = vec!["printf".to_string(), "%s\\n".into()];
        args.extend(words.map(String::from));
        let dir = tempfile::tempdir().unwrap();
        let o = std::process::Command::new("/bin/sh")
            .args(["-c", &exec_line(&args)])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
        assert_eq!(
            String::from_utf8(o.stdout).unwrap(),
            words.map(|w| format!("{w}\n")).concat()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        // Operators as their own words still are.
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            exec_line(&v(&["ls", "x", "2>/dev/null", "||", "echo", "a;b"])),
            "ls x 2>/dev/null || echo 'a;b'"
        );
    }

    #[test]
    fn exec_words_with_cmd_syntax_are_escaped_for_a_windows_guest() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(cmd_line(&v(&["echo hi & ver"])), "echo hi & ver");
        assert_eq!(
            cmd_line(&v(&["type", r"C:\a&calc", "|", "find", "x"])),
            r"type C:\a^&calc | find x"
        );
        assert_eq!(
            cmd_line(&v(&["echo", "a|b>c", "(1)", "2^3"])),
            "echo a^|b^>c ^(1^) 2^^3"
        );
        // Between double quotes cmd takes them literally, `^` too.
        assert_eq!(cmd_line(&v(&["echo", r#""a&b"&c"#])), r#"echo "a&b"^&c"#);
        // A quote that nothing closes does not swallow the operator after it.
        assert_eq!(
            cmd_line(&v(&["echo", r#"5"&6"#, "|", "more"])),
            r#"echo 5^"^&6 | more"#
        );
    }

    #[test]
    fn exec_words_with_spaces_are_quoted_for_a_windows_guest() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (args, want) in [
            (
                &["type", r"C:\Program Files\x.txt"][..],
                r#"type "C:\Program Files\x.txt""#,
            ),
            (&["mkdir", "a b"], r#"mkdir "a b""#),
            (&["mkdir", "a", "b"], "mkdir a b"),
            (&["mkdir", "a b & c^d (1)"], r#"mkdir "a b & c^d (1)""#),
            (&["dir", r"C:\my dir\"], r#"dir "C:\my dir\""#),
            // Quotes typed by hand are not doubled.
            (
                &["type", r#""C:\Program Files\x.txt""#],
                r#"type "C:\Program Files\x.txt""#,
            ),
            // The program itself, and an empty argument.
            (
                &[r"C:\Program Files\app\x.exe", "", "a b"],
                r#""C:\Program Files\app\x.exe" "" "a b""#,
            ),
            // A trailing backslash would escape the closing quote.
            (&["x.exe", r"C:\my dir\"], r#"x.exe "C:\my dir\\""#),
            (&["x.exe", r"C:\dir\", "b"], r"x.exe C:\dir\ b"),
            (
                &["powershell", "-Command", r#"Write-Output "a b"; exit 7"#],
                r#"powershell -Command ^"Write-Output \^"a b\^"; exit 7^""#,
            ),
            // What follows an operator is another program.
            (
                &[
                    "type", "a b", "|", "find", "/c", r#"""#, "&&", "echo", r#""x y""#,
                ],
                r#"type "a b" | find /c ^"\^"^" && echo "x y""#,
            ),
        ] {
            assert_eq!(cmd_line(&v(args)), want);
        }
        // One argument is a line as typed.
        let line = r#"powershell -NoProfile -Command "throw 12345""#;
        assert_eq!(cmd_line(&v(&[line])), line);
    }

    /// What a program gets of `line`: `cmd.exe` drops each `^` outside double
    /// quotes (and must see no operator there), then the C runtime splits it.
    fn windows_words(line: &str) -> Vec<String> {
        let (mut passed, mut quoted) = (String::new(), false);
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '^' if !quoted => passed.extend(chars.next()),
                '"' => {
                    quoted = !quoted;
                    passed.push(c);
                }
                c => {
                    assert!(quoted || !cmd_syntax(c), "cmd acts on {c:?} in {line}");
                    passed.push(c);
                }
            }
        }
        assert!(!quoted, "an open quote in {line}");
        let (mut words, mut word) = (Vec::new(), None::<String>);
        let (mut quoted, mut backslashes) = (false, 0);
        for c in passed.chars() {
            if c == '\\' {
                backslashes += 1;
                continue;
            }
            let n = std::mem::take(&mut backslashes);
            let literal = if c == '"' { n / 2 } else { n };
            if n > 0 {
                let w = word.get_or_insert_default();
                w.extend(std::iter::repeat_n('\\', literal));
            }
            match c {
                '"' if n % 2 == 1 => word.get_or_insert_default().push('"'),
                '"' => {
                    quoted = !quoted;
                    word.get_or_insert_default();
                }
                ' ' if !quoted => words.extend(word.take()),
                c => word.get_or_insert_default().push(c),
            }
        }
        if backslashes > 0 {
            let w = word.get_or_insert_default();
            w.extend(std::iter::repeat_n('\\', backslashes));
        }
        words.extend(word);
        words
    }

    #[test]
    fn exec_words_arrive_whole_in_a_windows_program() {
        let args = [
            "x.exe",
            "plain",
            "",
            "a b",
            r"C:\Program Files\x.txt",
            r"C:\my dir\",
            r"C:\dir\",
            r"\\server\a share\\",
            r#"say "a b" & exit 7"#,
            r#"""#,
            r#""quoted""#,
            r#"a\"b"#,
            r#"a b\\"#,
            r#"[Console]::Error.WriteLine("x|y"); exit (3 -shl 1)"#,
            "https://h/?a=1&b=2",
            "x|y>z<w^v",
            "a & b",
            "5\" disk",
            "last",
        ]
        .map(String::from);
        let line = cmd_line(&args);
        assert_eq!(windows_words(&line), args, "{line}");
    }

    fn direct_info(name: &str, id: &str) -> SandboxInfo {
        SandboxInfo {
            name: name.into(),
            kind: String::new(),
            runtime: String::new(),
            runtime_type: "direct".into(),
            status: cua_sdk::SandboxStatus::Running,
            status_detail: None,
            ephemeral: false,
            services: HashMap::new(),
            endpoints: HashMap::new(),
            image: None,
            id: id.into(),
            phase: cua_sdk::SandboxPhase::Ready,
            location: "direct".into(),
            expires_at_unix: None,
            provider_details: HashMap::new(),
            image_info: None,
            stop_reason: None,
        }
    }

    #[test]
    fn a_damaged_token_file_is_an_error_and_is_left_alone() {
        let _env = util::test_env::isolated();
        let a = direct_info("a", "direct:127.0.0.1:1");
        assert_eq!(direct_token(&a).unwrap(), None);
        let damaged = br#"{"b":"s3cret","c":"#;
        std::fs::write(tokens_path(), damaged).unwrap();
        for e in [
            save_direct_token(&a, Some("t")).unwrap_err(),
            save_direct_token(&a, None).unwrap_err(),
            direct_token(&a).unwrap_err(),
        ] {
            let e = e.to_string();
            assert!(e.contains("env-tokens.json"), "{e}");
            assert!(!e.contains("s3cret"), "{e}");
        }
        assert_eq!(std::fs::read(tokens_path()).unwrap(), damaged);
        // A token where the map should be is not quoted either.
        std::fs::write(tokens_path(), br#""s3cret""#).unwrap();
        let e = direct_token(&a).unwrap_err().to_string();
        assert!(!e.contains("s3cret"), "{e}");
    }

    #[test]
    fn saving_a_token_waits_for_another_process_and_keeps_its_token() {
        let _env = util::test_env::isolated();
        let a = direct_info("a", "direct:127.0.0.1:1");
        let other = lock_tokens().unwrap();
        std::thread::scope(|s| {
            let ours = s.spawn(|| save_direct_token(&a, Some("t")));
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert!(!ours.is_finished(), "it did not wait for the other process");
            std::fs::write(tokens_path(), br#"{"b":"theirs"}"#).unwrap();
            drop(other);
            ours.join().unwrap().unwrap();
        });
        let all = serde_json::Value::Object(read_tokens().unwrap());
        assert_eq!(
            all,
            serde_json::json!({"a": "t", "direct:127.0.0.1:1": "t", "b": "theirs"})
        );
        #[cfg(unix)]
        for f in [tokens_path(), tokens_path().with_extension("lock")] {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", f.display());
        }
        save_direct_token(&a, None).unwrap();
        assert_eq!(
            serde_json::Value::Object(read_tokens().unwrap()),
            serde_json::json!({"b": "theirs"})
        );
    }

    #[test]
    fn a_windows_guest_runs_the_line_in_cmd_not_sh() {
        assert_eq!(
            shell::windows_argv("echo hi & ver"),
            ["cmd.exe", "/d", "/s", "/c", "echo hi & ver"]
        );
        assert_eq!(shell::sh_argv("ls"), ["/bin/sh", "-c", "ls"]);
    }

    #[test]
    fn iso_belongs_to_the_windows_images_built_here() {
        let iso = std::path::Path::new("w.iso");
        for image in ["ghcr.io/trycua/linux:24.04", "ghcr.io/trycua/windows:2022"] {
            let e = windows_build_note(image, Some(iso), None)
                .unwrap_err()
                .to_string();
            assert!(e.contains("windows:11"), "{image}: {e}");
        }
        // No --iso on an image that is pulled: nothing to say.
        assert!(windows_build_note("ghcr.io/trycua/windows:2022", None, None).is_ok());
        // The alias resolves to the local build the note recognises.
        let (r, os) = resolve_image("windows:11", None).unwrap();
        assert_eq!(r, "ghcr.io/trycua/windows:11");
        assert_eq!(os.as_deref(), Some("windows"));
        assert!(cua_image::windows::build::local_build_target(&r).is_some());
        // Full catalog references (not only short aliases) also resolve their OS.
        for (input, want_ref, want_os) in [
            (
                "ghcr.io/trycua/windows:11",
                "ghcr.io/trycua/windows:11",
                Some("windows"),
            ),
            ("windows:11", "ghcr.io/trycua/windows:11", Some("windows")),
            (
                "vm:ghcr.io/trycua/windows:11",
                "vm:ghcr.io/trycua/windows:11",
                Some("windows"),
            ),
            (
                "ghcr.io/trycua/windows:10",
                "ghcr.io/trycua/windows:10",
                Some("windows"),
            ),
            (
                "ghcr.io/trycua/windows:2022",
                "ghcr.io/trycua/windows:2022",
                Some("windows"),
            ),
            (
                "ghcr.io/trycua/windows:2025",
                "ghcr.io/trycua/windows:2025",
                Some("windows"),
            ),
            (
                "ghcr.io/trycua/macos:26",
                "ghcr.io/trycua/macos:26",
                Some("macos"),
            ),
            (
                "lume:ghcr.io/trycua/macos:26",
                "lume:ghcr.io/trycua/macos:26",
                Some("macos"),
            ),
            ("disk:/tmp/windows.qcow2", "disk:/tmp/windows.qcow2", None),
            ("python:3.12-slim", "python:3.12-slim", None),
        ] {
            let (got_ref, got_os) = resolve_image_os(input, None).unwrap();
            assert_eq!(got_ref, want_ref, "input={input}");
            assert_eq!(got_os.as_deref(), want_os, "input={input}");
        }
    }

    #[tokio::test]
    async fn cli_create_propagates_windows_os_for_full_ref_and_alias() {
        let home = tempfile::tempdir().unwrap();
        let local = Arc::new(FakeRuntime {
            port: 3211,
            started: Mutex::new(vec![]),
            deleted: Mutex::new(vec![]),
            running: Mutex::new(BTreeMap::new()),
        });
        let runtime = cua_daemon::Runtime::new(cua_daemon::RuntimeConfig {
            local: Some(local.clone()),
            state_dir: Some(home.path().join("sandboxes")),
            spaces_home: Some(home.path().join("spaces")),
            ..Default::default()
        })
        .unwrap();
        let server = cua_daemon::server::start(
            runtime,
            cua_daemon::server::ServerConfig {
                socket_path: None,
                loopback: Some("127.0.0.1:0".parse().unwrap()),
                token: "fixture".into(),
                discovery_path: Some(home.path().join("daemon.json")),
                bridge_ticket_ttl: std::time::Duration::from_secs(30),
            },
        )
        .await
        .unwrap();
        let cua = Arc::new(
            Cua::connect(server.loopback_url.clone(), Some(server.token.clone())).unwrap(),
        );
        for (image, name) in [
            ("ghcr.io/trycua/windows:11", "w11-full"),
            ("windows:11", "w11-short"),
        ] {
            let mut out = Vec::new();
            let args = CreateArgs {
                image: Some(image.into()),
                on: Some(On::Local),
                kind: Some(Kind::Auto),
                runtime: Some(Runtime::Auto),
                name: Some(name.into()),
                ..Default::default()
            };
            create(&cua, args, false, true, &mut out).await.unwrap();
        }
        server.shutdown();
        let started = local.started.lock().unwrap();
        assert_eq!(started.len(), 2);
        for (spec, expected_name) in started.iter().zip(["w11-full", "w11-short"]) {
            assert_eq!(spec.name, expected_name);
            assert_eq!(spec.image, "ghcr.io/trycua/windows:11");
            assert_eq!(spec.os, "windows", "spec for {expected_name} lost os");
            assert!(
                !spec.env.contains_key("CUA_ENV_TOKEN"),
                "windows create for {expected_name} should not mint a cloud-init token"
            );
        }
    }

    #[tokio::test]
    async fn post_create_registration_outage_does_not_enter_cleanup() {
        let mut images = cua_image::testing::FakeRegistry::default();
        images.index(
            "ghcr.io/example/discovery:1",
            &["amd64", "arm64"],
            false,
            None,
        );
        cua_image::resolve::set_source(Some(Arc::new(images)));
        for daemon in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let relay = cua_host::testing::FakeRelay::start().await;
            let srv = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
            let local = Arc::new(FakeRuntime {
                port: srv.addr.port(),
                started: Mutex::new(vec![]),
                deleted: Mutex::new(vec![]),
                running: Mutex::new(BTreeMap::new()),
            });
            let runtime = cua_daemon::Runtime::new(cua_daemon::RuntimeConfig {
                local: Some(local.clone()),
                state_dir: Some(home.path().join("sandboxes")),
                spaces_home: Some(home.path().join("spaces")),
                ..Default::default()
            })
            .unwrap();
            runtime
                .spaces()
                .set_relay(Some(cua_spaces::RelayAccount::new(
                    &relay.url,
                    Arc::new(cua_host::StaticToken("bad".into())),
                )));
            let server = if daemon {
                Some(
                    cua_daemon::server::start(
                        runtime.clone(),
                        cua_daemon::server::ServerConfig {
                            socket_path: None,
                            loopback: Some("127.0.0.1:0".parse().unwrap()),
                            token: "fixture".into(),
                            discovery_path: Some(home.path().join("daemon.json")),
                            bridge_ticket_ttl: std::time::Duration::from_secs(30),
                        },
                    )
                    .await
                    .unwrap(),
                )
            } else {
                None
            };
            let cua = match &server {
                Some(server) => {
                    Cua::connect(server.loopback_url.clone(), Some(server.token.clone())).unwrap()
                }
                None => Cua::from_runtime(runtime.clone()),
            };
            let mut options = SandboxCreateOptions::auto("ghcr.io/example/discovery:1");
            options.on = Some("local".into());
            options.kind = Some("container".into());
            options.name = Some("created-once".into());
            let sandbox = cua.sandboxes().create(options).await.unwrap();
            assert!(cua.spaces().list().await.is_err());
            // Exercise the actual registration and failure-cleanup seam used
            // after create by --browser, without launching a real browser.
            let registered = crate::browse::register_space(&cua, &sandbox.id()).await;
            let succeeded = registered.is_ok();
            if let Err(error) = registered {
                failed_after_create(&sandbox, false, error).await;
            }
            assert_eq!(local.started.lock().unwrap().len(), 1);
            assert!(
                local.deleted.lock().unwrap().is_empty(),
                "directory failure deleted the created sandbox"
            );
            assert!(succeeded);
            assert!(home.path().join("sandboxes/created-once.json").exists());
            assert_eq!(
                cua.spaces().resolve(sandbox.id()).await.unwrap().id,
                sandbox.id()
            );
            if let Some(server) = server {
                server.shutdown();
            }
        }
    }

    #[test]
    fn sidecar_and_registry_secret_flags_parse() {
        let c = parse_sidecar("redis:7-alpine,port=6379,env=A=b=c,name=db").unwrap();
        assert_eq!(c.image, "redis:7-alpine");
        assert_eq!(c.ports, vec![6379]);
        assert_eq!(c.env.get("A").map(String::as_str), Some("b=c"));
        assert_eq!(c.name.as_deref(), Some("db"));
        assert!(parse_sidecar("redis,port=x").is_err());
        assert!(parse_sidecar("redis,cpu=1").is_err());
        assert!(parse_sidecar("port=1").is_err());
        assert!(matches!(
            parse_registry_secret("env:U:P").unwrap(),
            cua_sdk::RegistrySecret::FromEnv { ref username_var, .. } if username_var == "U"
        ));
        assert!(matches!(
            parse_registry_secret("aws-ecr:us-west-2").unwrap(),
            cua_sdk::RegistrySecret::AwsEcr { region: Some(ref r) } if r == "us-west-2"
        ));
        assert!(
            parse_registry_secret("user:pass").is_err(),
            "no passwords on the command line"
        );
    }

    #[test]
    fn on_kind_and_runtime_are_separate_flags() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: CreateArgs,
        }
        let p = |args: &[&str]| T::try_parse_from(["t", "linux"].iter().chain(args));
        let t = p(&["--on", "local", "--kind", "vm", "--runtime", "qemu"]).unwrap();
        assert_eq!(t.a.on, Some(On::Local));
        assert_eq!(t.a.kind, Some(Kind::Vm));
        assert_eq!(t.a.runtime, Some(Runtime::Qemu));
        let t = p(&["--on", "direct:[::1]:3211"]).unwrap();
        assert_eq!(t.a.on, Some(On::Direct("[::1]:3211".into())));
        // A kind is not a location; the error points at the flag.
        let e = p(&["--on", "vm"]).err().unwrap().to_string();
        assert!(e.contains("--kind vm"), "{e}");
        assert!(
            p(&["--kind", "qemu"])
                .err()
                .unwrap()
                .to_string()
                .contains("runtime")
        );
        assert!(
            p(&["--runtime", "vm"])
                .err()
                .unwrap()
                .to_string()
                .contains("--kind vm")
        );
    }

    #[test]
    fn placement_resolves_flags_then_defaults() {
        let _env = crate::util::test_env::isolated();
        // A pool name is a local pool unless --on says otherwise.
        let a = CreateArgs {
            pool: Some("p".into()),
            ..Default::default()
        };
        assert_eq!(resolve_placement(&a).unwrap().on, On::Local);
        let a = CreateArgs {
            on: Some(On::Local),
            ..Default::default()
        };
        assert_eq!(resolve_placement(&a).unwrap().on, On::Local);
        let a = CreateArgs::default();
        assert_eq!(resolve_placement(&a).unwrap().on, On::Local);
    }

    #[test]
    fn ended_cloud_options_fail_with_the_ended_message() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: CreateArgs,
        }
        let _env = crate::util::test_env::isolated();
        let ended = |e: CuaError| {
            assert!(matches!(e, CuaError::Unsupported(_)), "{e:?}");
            assert_eq!(
                e.to_string(),
                format!("unsupported: {}", cua_sandbox_core::CLOUD_ENDED)
            );
        };
        // Every option of the ended cloud still parses (hidden) and fails
        // with the one message, whatever else is given.
        // (`--pool` names a pool on this computer: not one of them.)
        for args in [
            &["--pool", "p", "--apply"][..],
            &["--warm"],
            &["--no-warm"],
            &["--max-pool-size", "3"],
            &["--claim-ttl", "15m"],
        ] {
            let t = T::try_parse_from(["t", "linux"].iter().chain(args)).unwrap();
            ended(resolve_placement(&t.a).unwrap_err());
        }
        // `--on cloud`, given or as the default.
        let t = T::try_parse_from(["t", "linux", "--on", "cloud"]).unwrap();
        ended(resolve_placement(&t.a).unwrap_err());
        // `sb launch` forwards them too.
        #[derive(Parser)]
        struct L {
            #[command(flatten)]
            a: LaunchArgs,
        }
        let l = L::try_parse_from(["t", "linux", "--warm"]).unwrap();
        ended(l.a.into_create().unwrap_err());
        let l = L::try_parse_from(["t", "--pool", "p", "--warm"]).unwrap();
        ended(l.a.into_create().unwrap_err());
        // The `--cloud` filter of the name commands and of `sb ls`.
        ended(
            Narrow {
                local: false,
                cloud: true,
            }
            .apply("box")
            .unwrap_err(),
        );
        assert!(Narrow::default().apply("box").is_ok());
    }

    #[test]
    fn keep_on_failure_flag_and_kept_message() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: CreateArgs,
        }
        let p = |args: &[&str]| T::try_parse_from(["t", "linux"].iter().chain(args));
        assert!(p(&["--headless", "--view"]).is_err(), "no desktop to view");
        let info = SandboxInfo {
            name: "cua-e2e-kept".into(),
            kind: "container".into(),
            runtime: "gvisor".into(),
            runtime_type: "local".into(),
            status: cua_sdk::SandboxStatus::Provisioning,
            status_detail: None,
            ephemeral: false,
            services: HashMap::new(),
            endpoints: HashMap::new(),
            image: None,
            id: "local:cua-e2e-kept".into(),
            phase: cua_sdk::SandboxPhase::Provisioning,
            location: "local".into(),
            expires_at_unix: None,
            provider_details: HashMap::new(),
            image_info: None,
            stop_reason: None,
        };
        let m = kept_message(&info);
        assert!(m.contains("local:cua-e2e-kept"), "{m}");
        assert!(m.contains("`cua sb rm local:cua-e2e-kept --force`"), "{m}");
    }

    #[test]
    fn network_flag_takes_default_or_none() {
        use clap::Parser;
        #[derive(Parser)]
        struct T {
            #[command(flatten)]
            a: CreateArgs,
        }
        let p = |args: &[&str]| T::try_parse_from(["t", "linux"].iter().chain(args));
        assert_eq!(p(&[]).unwrap().a.network, None);
        assert_eq!(
            p(&["--network", "none"]).unwrap().a.network.as_deref(),
            Some("none")
        );
        assert_eq!(
            p(&["--network", "default"]).unwrap().a.network.as_deref(),
            Some("default")
        );
        assert!(p(&["--network", "host"]).is_err());
    }

    #[test]
    fn narrow_qualifies_bare_names() {
        let n = |local| Narrow {
            local,
            cloud: false,
        };
        assert_eq!(n(false).apply("box").unwrap(), "box");
        assert_eq!(n(true).apply("box").unwrap(), "local:box");
        assert!(n(true).apply("direct:box").is_err());
    }

    #[test]
    fn remote_specs_and_secs() {
        assert_eq!(remote("box:/tmp/a"), Some(("box", "/tmp/a")));
        // Refs carry colons of their own.
        assert_eq!(remote("local:box:/tmp/a"), Some(("local:box", "/tmp/a")));
        assert_eq!(remote("local:box:~/a"), Some(("local:box", "~/a")));
        assert_eq!(
            remote("direct:10.0.0.5:3211:/tmp/a"),
            Some(("direct:10.0.0.5:3211", "/tmp/a"))
        );
        assert_eq!(
            remote("direct:[::1]:3211:/a"),
            Some(("direct:[::1]:3211", "/a"))
        );
        assert_eq!(remote("win:C:\\x"), Some(("win", "C:\\x")));
        assert_eq!(remote("file.txt:x"), None);
        assert_eq!(remote("./x:y"), None);
        assert_eq!(remote("C:\\x"), None);
        assert_eq!(remote("/abs"), None);
        assert_eq!(parse_secs("15m").unwrap(), 900);
        assert_eq!(parse_secs("900").unwrap(), 900);
        assert_eq!(
            parse_wait("http:8000/status").unwrap(),
            (WaitTarget::Port(8000), Some("/status".into()))
        );
        assert_eq!(parse_wait("tcp:22").unwrap(), (WaitTarget::Port(22), None));
        assert_eq!(
            parse_wait("http:mcp/health").unwrap(),
            (WaitTarget::Service("mcp".into()), Some("/health".into()))
        );
        assert_eq!(
            parse_wait("tcp:mcp").unwrap(),
            (WaitTarget::Service("mcp".into()), None)
        );
        assert!(parse_wait("tcp:0").is_err());
        assert!(parse_wait("tcp:a b").is_err());
        assert_eq!(parse_wait("desktop").unwrap(), (WaitTarget::Desktop, None));
        assert_eq!(
            parse_wait("tcp:desktop").unwrap(),
            (WaitTarget::Service("desktop".into()), None)
        );
        assert_eq!(WaitTarget::Desktop.probe(None), None);
        assert_eq!(
            parse_port_spec("novnc=6080").unwrap(),
            (Some("novnc".into()), 6080)
        );
        assert_eq!(parse_port_spec("8080").unwrap(), (None, 8080));
    }

    #[test]
    fn memory_strings() {
        assert_eq!(parse_memory("8GB").unwrap(), 8192);
        assert_eq!(parse_memory("4096MB").unwrap(), 4096);
        assert_eq!(parse_memory("8").unwrap(), 8192);
        assert!(parse_memory("lots").is_err());
        // The Omarchy harness once passed `--memory 4096` meaning MiB, which a
        // bare number (GB) turned into 4 TiB (memory_mb 4194304).
        let err = parse_memory("4096").unwrap_err().to_string();
        assert!(err.contains("ambiguous") && err.contains("4096MB"), "{err}");
        assert!(parse_memory("4194304MB").is_err());
        assert!(parse_memory("4096GB").is_err());
        assert!(parse_memory("inf").is_err());
        assert!(parse_memory("NaN").is_err());
        assert_eq!(parse_memory("1024GB").unwrap(), 1024 * 1024);
        assert_eq!(parse_memory("512").unwrap(), 512 * 1024);
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn image_tiers_and_omarchy() {
        let r = |image: &str, tier: Option<&str>| resolve_image_with(image, tier, no_env);
        assert_eq!(
            r("linux", Some("full")).unwrap().0,
            "ghcr.io/trycua/linux:24.04"
        );
        assert!(matches!(
            r("linux", Some("tiny")),
            Err(CuaError::InvalidArgument(_))
        ));
        assert!(matches!(
            r("linux", Some("xcode")),
            Err(CuaError::InvalidArgument(_))
        ));
        assert!(matches!(
            r("python:3.12", Some("slim")),
            Err(CuaError::InvalidArgument(_))
        ));
        // Derived on the user's Mac (the developer tools image) counts as available.
        let published = |x: &str| {
            cua_image::catalog::find(x)
                .is_none_or(|e| e.published || e.derived_from.is_some() || e.local_build.is_some())
        };
        for (got, want, os) in [
            (
                r("linux", Some("slim")),
                "ghcr.io/trycua/linux:24.04-slim",
                "linux",
            ),
            (
                r("macos", Some("xcode")),
                "ghcr.io/trycua/macos:26-xcode",
                "macos",
            ),
            (r("omarchy", None), "ghcr.io/trycua/omarchy:edge", "linux"),
        ] {
            if published(want) {
                assert_eq!(got.unwrap(), (want.to_string(), Some(os.to_string())));
            } else {
                let e = got.unwrap_err();
                assert!(
                    matches!(&e, CuaError::ImageNotPublished(m) if m.contains(want)),
                    "{e:?}"
                );
            }
        }
        // An explicit reference is never gated.
        assert_eq!(
            r("ghcr.io/trycua/omarchy:edge", None).unwrap(),
            ("ghcr.io/trycua/omarchy:edge".to_string(), None)
        );
        let a = <crate::Cli as clap::Parser>::try_parse_from([
            "cua", "sb", "create", "linux", "--tier", "slim",
        ]);
        assert!(a.is_ok());
    }

    #[tokio::test]
    async fn a_starting_relay_space_is_waited_for_then_reported() {
        use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
        let n = AtomicU32::new(0);
        let got = wait_while_starting(
            "relay:a",
            std::time::Duration::from_secs(5),
            std::time::Duration::from_millis(1),
            || async {
                if n.fetch_add(1, SeqCst) < 3 {
                    Err(CuaError::SpacesdNotAvailable("not connected".into()))
                } else {
                    Ok(7)
                }
            },
        )
        .await;
        assert_eq!(got.unwrap(), 7);
        let err = wait_while_starting::<(), _, _>(
            "relay:a",
            std::time::Duration::from_millis(20),
            std::time::Duration::from_millis(1),
            || async { Err(CuaError::SpacesdNotAvailable("x".into())) },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("relay:a is still starting; try again in a few seconds"),
            "{err}"
        );
        assert!(!err.to_string().contains("Direct provider"));
        // Other errors do not wait.
        let e = wait_while_starting::<(), _, _>(
            "relay:a",
            std::time::Duration::from_secs(30),
            std::time::Duration::from_secs(30),
            || async { Err(CuaError::NotFound("gone".into())) },
        )
        .await
        .unwrap_err();
        assert!(matches!(e, CuaError::NotFound(_)));
    }

    #[tokio::test]
    async fn a_space_lookup_that_never_answers_times_out_with_its_name() {
        let err = within_lookup_deadline::<()>(
            "relay:a",
            std::time::Duration::from_millis(20),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, CuaError::Timeout(_)), "{err:?}");
        assert!(err.to_string().contains("relay:a did not answer"), "{err}");
        // An answer within the deadline, error or not, passes through.
        let e =
            within_lookup_deadline::<()>("relay:a", std::time::Duration::from_secs(30), async {
                Err(CuaError::NotFound("gone".into()))
            })
            .await
            .unwrap_err();
        assert!(matches!(e, CuaError::NotFound(_)));
        assert!(SPACE_LOOKUP_DEADLINE > RELAY_START_WAIT);
    }

    #[test]
    fn exec_takes_a_time_limit_before_the_command() {
        let exec = |args: &[&str]| {
            let cli = <crate::Cli as clap::Parser>::try_parse_from(
                ["cua", "sb", "exec"].iter().chain(args),
            )
            .unwrap();
            match cli.command {
                crate::Command::Sandbox(cmd) => match *cmd {
                    SandboxCmd::Exec { flags, command, .. } => {
                        (flags.timeout.unwrap_or(120), command)
                    }
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(
            exec(&["dev", "uname", "-a"]),
            (120, vec!["uname".into(), "-a".into()])
        );
        assert_eq!(
            exec(&["--timeout", "0", "dev", "sleep", "300"]),
            (0, vec!["sleep".into(), "300".into()])
        );
        // After the name everything is the command, `--timeout` included.
        assert_eq!(
            exec(&["dev", "./run", "--timeout", "5"]).1,
            vec!["./run".to_string(), "--timeout".into(), "5".into()]
        );
    }

    #[test]
    fn image_aliases() {
        let resolve = |image: &str, _vm: bool| resolve_image_with(image, None, no_env);
        assert_eq!(
            resolve("linux:24.04", false).unwrap(),
            (
                "ghcr.io/trycua/linux:24.04".to_string(),
                Some("linux".into())
            )
        );
        assert_eq!(
            resolve("ubuntu", false).unwrap().0,
            "ghcr.io/trycua/linux:24.04"
        );
        // A tagged `ubuntu` is Docker Hub's image (docker.io/library/ubuntu),
        // not the canonical Linux.
        assert_eq!(
            resolve("ubuntu:24.04", false).unwrap(),
            ("ubuntu:24.04".to_string(), None)
        );
        // The kind is its own flag: an alias never carries a backend prefix.
        assert_eq!(
            resolve("linux", true).unwrap().0,
            "ghcr.io/trycua/linux:24.04"
        );
        assert_eq!(
            resolve("windows", false).unwrap(),
            (
                "ghcr.io/trycua/windows:2022".to_string(),
                Some("windows".into())
            )
        );
        let (m, os) = resolve("macos", false).unwrap();
        assert_eq!(m, "ghcr.io/trycua/macos:26");
        assert_eq!(os.as_deref(), Some("macos"));
        assert_eq!(
            resolve("macos:sequoia", true).unwrap().0,
            "ghcr.io/trycua/macos:15"
        );
        assert_eq!(
            resolve("ghcr.io/org/img:1", false).unwrap().0,
            "ghcr.io/org/img:1"
        );
        // Not aliases: plain registry refs (docker.io).
        assert_eq!(
            resolve("debian:12", false).unwrap(),
            ("debian:12".to_string(), None)
        );
        assert_eq!(resolve("python:3.12-slim", false).unwrap().1, None);
    }

    #[test]
    fn default_images_are_overridable_by_env() {
        let env = |name: &str| match name {
            "CUA_IMAGE_LINUX" => Some("registry.example/linux:1".to_string()),
            _ => None,
        };
        let (linux, os) = resolve_image_with("linux", None, env).unwrap();
        assert_eq!(linux, "registry.example/linux:1");
        assert_eq!(os.as_deref(), Some("linux"));
        assert_eq!(
            resolve_image_with("ubuntu", None, env).unwrap().0,
            "registry.example/linux:1"
        );
        // An empty override is ignored.
        let empty = |_: &str| Some("  ".to_string());
        assert_eq!(
            resolve_image_with("linux", None, empty).unwrap().0,
            "ghcr.io/trycua/linux:24.04"
        );
    }

    #[test]
    fn sandbox_rm_never_deletes_without_consent() {
        assert_eq!(
            confirm_delete(true, false, || panic!("no prompt with --force")),
            DeleteConfirmation::Proceed
        );
        assert_eq!(
            confirm_delete(false, false, || panic!("no prompt without a terminal")),
            DeleteConfirmation::NeedsForce
        );
        let e = needs_force("delete sandbox 'dev'").to_string();
        assert!(e.contains("stdin is not a terminal"), "{e}");
        assert!(
            e.contains("pass --force (-f) to delete sandbox 'dev'"),
            "{e}"
        );
        assert_eq!(
            confirm_delete(false, true, || true),
            DeleteConfirmation::Proceed
        );
        assert_eq!(
            confirm_delete(false, true, || false),
            DeleteConfirmation::Declined
        );
    }

    #[test]
    fn safe_mime_extension_maps_allowlisted_types() {
        let cases = [
            ("image/png", "png"),
            ("IMAGE/PNG", "png"),
            ("image/jpeg", "jpg"),
            ("image/jpeg; charset=binary", "jpg"),
            ("  Text/Plain ; charset=utf-8 ", "txt"),
            ("image/webp", "webp"),
            ("image/gif", "gif"),
            ("image/bmp", "bmp"),
            ("image/svg+xml; charset=utf-8", "svg"),
            ("application/pdf", "pdf"),
            ("application/json; charset=utf-8", "json"),
            ("application/xml", "xml"),
            ("text/xml", "xml"),
            ("text/markdown", "md"),
            ("text/html; charset=utf-8", "html"),
            ("text/csv", "csv"),
            ("audio/mpeg", "mp3"),
            ("audio/wav", "wav"),
            ("audio/x-wav", "wav"),
            ("audio/wave", "wav"),
            ("audio/ogg", "ogg"),
            ("audio/webm", "webm"),
            ("audio/flac", "flac"),
            ("audio/mp4", "m4a"),
            ("video/mp4", "mp4"),
            ("video/webm", "webm"),
        ];
        for (mime, want) in cases {
            assert_eq!(safe_mime_extension(mime), want, "mime={mime:?}");
        }
    }

    #[test]
    fn safe_mime_extension_falls_back_to_bin_for_malicious_or_unknown() {
        let cases = [
            r"image/x\..\..\evil.bat",
            r"image/x\..\..\..\Startup\a.bat",
            "image/png/../../evil",
            "image/..",
            "image/.",
            "image/png\0.exe",
            "image/png;\0",
            "image/png\r\n",
            "image/foo:bar",
            "image/png.bat",
            "../etc/passwd",
            r".\evil.bat",
            "application/octet-stream",
            "application/x-msdownload",
            "application/x-bat",
            "application/javascript",
            "text/x-shellscript",
            "",
            "image/",
            "unknown",
        ];
        for mime in cases {
            assert_eq!(safe_mime_extension(mime), "bin", "mime={mime:?}");
        }
    }

    #[test]
    fn validate_output_filename_rejects_unsafe_names() {
        for ok in ["image-1.png", "blob-42.bin", "audio-3.wav"] {
            assert!(validate_output_filename(ok).is_ok(), "name={ok:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a/b.png",
            r"a\b.png",
            "image-1..png",
            "../evil.bat",
            "image-1.x:ads",
            "C:evil.bat",
            "image-1.png\0.exe",
        ] {
            assert!(validate_output_filename(bad).is_err(), "name={bad:?}");
        }
        assert!(safe_output_filename("../evil", 1, "image/png").is_err());
    }

    #[test]
    fn render_blocks_confines_malicious_mimetypes_inside_out_dir() {
        use base64::Engine as _;
        let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        let blocks = vec![
            serde_json::json!({
                "type": "image",
                "data": b64(b"one"),
                "mimeType": r"image/x\..\..\evil.bat",
            }),
            serde_json::json!({
                "type": "audio",
                "data": b64(b"two"),
                "mimeType": "image/png/../../evil",
            }),
            serde_json::json!({
                "type": "resource",
                "resource": {
                    "uri": "mem://a",
                    "blob": b64(b"three"),
                    "mimeType": "image/..",
                },
            }),
            serde_json::json!({
                "uri": "mem://b",
                "blob": b64(b"four"),
                "mimeType": "image/png\0.exe",
            }),
            serde_json::json!({
                "type": "image",
                "data": b64(b"five"),
                "mimeType": "image/foo:bar",
            }),
            serde_json::json!({
                "type": "image",
                "data": b64(b"six"),
                "mimeType": "application/x-unknown-custom",
            }),
        ];
        render_blocks(&blocks, Some(&out)).unwrap();

        let mut root_entries: Vec<String> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        root_entries.sort();
        assert_eq!(root_entries, vec!["out"]);

        let mut out_entries: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out_entries.sort();
        assert_eq!(
            out_entries,
            vec![
                "audio-2.bin",
                "blob-3.bin",
                "blob-4.bin",
                "image-1.bin",
                "image-5.bin",
                "image-6.bin",
            ]
        );
        for (file, want) in [
            ("image-1.bin", b"one".as_slice()),
            ("audio-2.bin", b"two".as_slice()),
            ("blob-3.bin", b"three".as_slice()),
            ("blob-4.bin", b"four".as_slice()),
            ("image-5.bin", b"five".as_slice()),
            ("image-6.bin", b"six".as_slice()),
        ] {
            assert_eq!(std::fs::read(out.join(file)).unwrap(), want);
        }
    }

    #[test]
    fn render_blocks_saves_valid_mimetypes_with_expected_extensions() {
        use base64::Engine as _;
        let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let blocks = vec![
            serde_json::json!({
                "type": "image",
                "data": b64(b"png-bytes"),
                "mimeType": "image/png",
            }),
            serde_json::json!({
                "type": "image",
                "data": b64(b"jpg-bytes"),
                "mimeType": "image/jpeg; charset=binary",
            }),
            serde_json::json!({
                "type": "resource",
                "resource": {
                    "uri": "mem://data",
                    "blob": b64(br#"{"ok":true}"#),
                    "mimeType": "application/json",
                },
            }),
            serde_json::json!({
                "uri": "mem://note",
                "blob": b64(b"hello"),
                "mimeType": "text/plain",
            }),
            serde_json::json!({
                "type": "audio",
                "data": b64(b"RIFF"),
                "mimeType": "audio/wav",
            }),
        ];

        let summary = render_blocks(&blocks, None).unwrap();
        assert!(summary.contains("[image image/png, 9 bytes]"), "{summary}");

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("saved");
        render_blocks(&blocks, Some(&out)).unwrap();
        assert_eq!(
            std::fs::read(out.join("image-1.png")).unwrap(),
            b"png-bytes"
        );
        assert_eq!(
            std::fs::read(out.join("image-2.jpg")).unwrap(),
            b"jpg-bytes"
        );
        assert_eq!(
            std::fs::read(out.join("blob-3.json")).unwrap(),
            br#"{"ok":true}"#
        );
        assert_eq!(std::fs::read(out.join("blob-4.txt")).unwrap(), b"hello");
        assert_eq!(std::fs::read(out.join("audio-5.wav")).unwrap(), b"RIFF");
    }

    #[test]
    fn render_blocks_refuses_to_overwrite_existing_file() {
        use base64::Engine as _;
        let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let target = out.join("image-1.png");
        std::fs::write(&target, b"keep-me").unwrap();

        let blocks = vec![serde_json::json!({
            "type": "image",
            "data": b64(b"overwrite"),
            "mimeType": "image/png",
        })];
        let err = render_blocks(&blocks, Some(&out)).unwrap_err().to_string();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");
    }

    #[cfg(unix)]
    #[test]
    fn render_blocks_refuses_symlink_targets() {
        use base64::Engine as _;
        use std::os::unix::fs::symlink;
        let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        std::fs::create_dir_all(&out).unwrap();

        let victim = root.path().join("victim.png");
        std::fs::write(&victim, b"untouched").unwrap();
        symlink(&victim, out.join("image-1.png")).unwrap();

        let img_blocks = vec![serde_json::json!({
            "type": "image",
            "data": b64(b"pwn"),
            "mimeType": "image/png",
        })];
        let err = render_blocks(&img_blocks, Some(&out))
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");

        let dangling_target = root.path().join("created.bin");
        symlink(&dangling_target, out.join("audio-1.bin")).unwrap();
        let audio_blocks = vec![serde_json::json!({
            "type": "audio",
            "data": b64(b"pwn"),
            "mimeType": r"image/x\..\..\evil.bat",
        })];
        let err = render_blocks(&audio_blocks, Some(&out))
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        assert!(!dangling_target.exists());
    }
}
