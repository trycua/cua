//! The job and node words shared by the host's runner and the coordinator.

use cua_proto::env::v1 as pb;
use serde::{Deserialize, Serialize};

/// Default CPU reservation of a job, in thousandths of a CPU.
pub const DEFAULT_MILLICPUS: u32 = 1000;
/// Default memory reservation of a job, in MiB.
pub const DEFAULT_MEMORY_MB: u64 = 1024;
/// Default time a job's command may run.
pub const DEFAULT_TIMEOUT_SECS: u32 = 600;
/// Default bytes of stdout, stderr and the result kept (each, the tail).
pub const DEFAULT_MAX_OUTPUT: u32 = 64 * 1024;
/// Most jobs in one `RunHostJobs` call.
pub const MAX_BATCH: usize = 512;
/// Largest job bundle (`HostJobSpec.bundle`, a gzip tar): sealed job specs
/// live in the pool log, so it stays small. 8 MiB fits a whole project's
/// source with its lockfile (`cua run -- CMD` ships the current directory);
/// data goes elsewhere (the run's data directory, a checkpoint store).
pub const MAX_BUNDLE: usize = 8 * 1024 * 1024;
/// The kind that runs a member in a dedicated host's own Space
/// ([`crate::machine`]): offered only by hosts set up as dedicated.
pub const KIND_MACHINE: &str = "machine";
/// The kind word of the removed native jobs (a command run on the host
/// itself, outside any Space): refused everywhere ([`process_refused`]).
pub const KIND_PROCESS: &str = "process";

/// Why a job asking for the removed `process` kind does not run.
pub fn process_refused() -> String {
    "kind \"process\" is gone: every job runs in a Space (leave the kind out: a macOS VM on a \
     Mac, a gVisor container on a shared Linux host, the machine's own Space on a dedicated \
     host)"
        .into()
}

/// A job's state on a host (`HostJob.state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostJobState {
    /// Accepted; its Space is starting or its command runs.
    Running,
    /// The command exited 0.
    Succeeded,
    /// The command exited non-zero or ran out of time.
    Failed,
    /// The host could not run it (its Space did not start, the daemon
    /// restarted mid-job). Running it again may work.
    Error,
    /// Canceled, or an attempt fenced before it arrived.
    Canceled,
}

impl HostJobState {
    /// The wire word.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Error => "error",
            Self::Canceled => "canceled",
        }
    }

    /// Parses the wire word.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => Self::Running,
            "succeeded" => Self::Succeeded,
            "failed" => Self::Failed,
            "error" => Self::Error,
            "canceled" => Self::Canceled,
            _ => return None,
        })
    }

    /// Whether the job ended.
    pub fn is_terminal(self) -> bool {
        self != Self::Running
    }
}

/// What a job runs, as the runner keeps it.
///
/// Its `Debug` names the environment's variables without their values (they
/// carry credentials) and says the bundle's size only.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// Unique id (the idempotency key on the host).
    pub job_id: String,
    /// Delivery attempt, from 1.
    pub attempt: u32,
    /// Image (empty: the canonical Linux image).
    #[serde(default)]
    pub image: String,
    /// `container`, `vm`, `microvm` or empty (auto).
    #[serde(default)]
    pub kind: String,
    /// A runtime word or empty (auto).
    #[serde(default)]
    pub runtime: String,
    /// CPU reservation in thousandths.
    pub millicpus: u32,
    /// Memory reservation in MiB.
    pub memory_mb: u64,
    /// The command.
    pub argv: Vec<String>,
    /// Its environment.
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Seconds the command may run.
    pub timeout_secs: u32,
    /// A file to return as the result.
    #[serde(default)]
    pub result_path: String,
    /// Bytes of each output kept.
    pub max_output_bytes: u32,
    /// Placement only: the host OS it needs (`linux`, `macos`, `windows`;
    /// empty: any). Never sent to the host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub os: String,
    /// Placement only: the host CPU architecture it needs (`x86_64`,
    /// `aarch64`; empty: any).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub arch: String,
    /// Placement only: the one host (or elastic provider, `modal`) it must
    /// run on; empty: any.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub on: String,
    /// Files unpacked into a member's work directory before it starts (a
    /// gzip tar, at most [`MAX_BUNDLE`]).
    #[serde(
        default,
        with = "crate::ledger::b64",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub bundle: Vec<u8>,
    /// The run it belongs to (a member's `CUA_JOB_DATA` is per run).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub run_id: String,
    /// The accelerator it needs (`gpu`: any; `apple`; `nvidia`; empty:
    /// none): matched against `HostNodeStatus.accelerators` for placement,
    /// and the host gives the member's Space that GPU.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub accelerator: String,
    /// Coordinator only: times a failed attempt (non-zero exit, out of
    /// time) runs again, with a backoff (2 s, 4 s, ... at most 60 s).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
    /// Host services the member reaches on its own loopback for its
    /// lifetime (`compat:e2b`, `compat:daytona`): the host that runs it
    /// starts each with the provider its daemon registered and refuses a
    /// name it has none for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// The account this host is shared with that delivered it (empty: the
    /// host's owner). The host sets it from the caller it verified
    /// ([`crate::NodeJobs::run_batch_shared`]): it is never on the wire.
    #[serde(skip)]
    pub shared_with: String,
}

impl std::fmt::Debug for JobSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field by name: a new one is decided on here.
        let Self {
            job_id,
            attempt,
            image,
            kind,
            runtime,
            millicpus,
            memory_mb,
            argv,
            env,
            timeout_secs,
            result_path,
            max_output_bytes,
            os,
            arch,
            on,
            bundle,
            run_id,
            accelerator,
            retries,
            services,
            shared_with,
        } = self;
        f.debug_struct("JobSpec")
            .field("job_id", job_id)
            .field("attempt", attempt)
            .field("image", image)
            .field("kind", kind)
            .field("runtime", runtime)
            .field("millicpus", millicpus)
            .field("memory_mb", memory_mb)
            .field("argv", argv)
            .field("env", &EnvNames(env))
            .field("timeout_secs", timeout_secs)
            .field("result_path", result_path)
            .field("max_output_bytes", max_output_bytes)
            .field("os", os)
            .field("arch", arch)
            .field("on", on)
            .field("bundle", &format_args!("{} bytes", bundle.len()))
            .field("run_id", run_id)
            .field("accelerator", accelerator)
            .field("retries", retries)
            .field("services", services)
            .field("shared_with", shared_with)
            .finish()
    }
}

/// An environment in a `Debug`: its variables' names, never their values.
pub struct EnvNames<'a>(pub &'a std::collections::BTreeMap<String, String>);

impl std::fmt::Debug for EnvNames<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Longest job id, run id and scheduler name.
pub const MAX_ID: usize = 200;

/// Why `id` is no job id, if it is not.
pub fn bad_id(id: &str) -> Option<String> {
    (id.trim().is_empty() || id.len() > MAX_ID || id.contains(char::is_control))
        .then(|| format!("a job needs an id of 1 to {MAX_ID} characters"))
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// What a job asks of an accelerator: `vendor[:model][:NNGB]`, for example
/// `nvidia`, `nvidia:24GB` (a GPU with 24 GB free), `nvidia:L4` or
/// `nvidia:RTX PRO 6000:40GB`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccelReq {
    /// `gpu` (any), `apple` or `nvidia`; empty: none needed.
    pub vendor: String,
    /// A word the GPU's name must contain (case does not matter); empty: any.
    pub model: String,
    /// Video memory the job needs free on one GPU (MiB); 0: not said.
    pub vram_mb: u64,
}

fn vendor_word(v: &str) -> Result<&'static str, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "gpu" | "any" | "auto" => Ok("gpu"),
        "apple" | "metal" | "mps" => Ok("apple"),
        "nvidia" | "cuda" => Ok("nvidia"),
        other => Err(format!(
            "accelerator {other:?}: use gpu (any), apple or nvidia, with an optional GPU model \
             and memory (`nvidia:L4:24GB`)"
        )),
    }
}

/// `24GB`, `24 GB`, `0.5TB` as MiB; no size at all when it is zero.
fn parse_size_mb(s: &str) -> Option<u64> {
    parse_amount_mb(s).filter(|mb| *mb > 0)
}

/// [`parse_size_mb`], where zero is an amount too (what is free of a full GPU).
fn parse_amount_mb(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mult) = if let Some(n) = s.strip_suffix("tb") {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = s.strip_suffix("gb") {
        (n, 1024.0)
    } else {
        (s.strip_suffix("mb")?, 1.0)
    };
    let v: f64 = num.trim().parse().ok()?;
    (v.is_finite() && v >= 0.0).then(|| (v * mult).ceil() as u64)
}

/// Reads an accelerator request ([`AccelReq`]); empty or `none` is no request.
pub fn parse_accelerator(a: &str) -> Result<AccelReq, String> {
    let a = a.trim();
    if a.is_empty() || a.eq_ignore_ascii_case("none") {
        return Ok(AccelReq::default());
    }
    let mut parts = a.split(':').map(str::trim);
    let vendor = vendor_word(parts.next().unwrap_or_default())?.to_string();
    let mut req = AccelReq {
        vendor,
        ..Default::default()
    };
    for p in parts {
        if p.is_empty() {
            continue;
        }
        match parse_size_mb(p) {
            Some(mb) if req.vram_mb == 0 => req.vram_mb = mb,
            Some(_) => return Err(format!("accelerator {a:?}: one memory size only")),
            None if req.model.is_empty() => req.model = p.to_string(),
            None => return Err(format!("accelerator {a:?}: one GPU model only")),
        }
    }
    Ok(req)
}

/// The canonical spelling of an accelerator request: `gpu` (any), `apple`,
/// `nvidia`, or empty (none needed), then an optional GPU model and memory
/// (`nvidia:L4:24GB`).
pub fn normalize_accelerator(a: &str) -> Result<String, String> {
    let r = parse_accelerator(a)?;
    if r.vendor.is_empty() {
        return Ok(String::new());
    }
    let mut out = r.vendor;
    if !r.model.is_empty() {
        out.push(':');
        out.push_str(&r.model);
    }
    if r.vram_mb > 0 {
        let gb = r.vram_mb.div_ceil(1024);
        out.push_str(&format!(":{gb}GB"));
    }
    Ok(out)
}

/// What a host reports of one accelerator: `vendor:name[:cores GPU]:96 GB[:80 GB free]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuWord {
    /// `apple` or `nvidia`.
    pub vendor: String,
    /// The GPU's name and the words between it and the sizes.
    pub name: String,
    /// Its memory (MiB; 0 when the host says none).
    pub total_mb: u64,
    /// Memory free now (MiB), when the host says.
    pub free_mb: Option<u64>,
}

/// Reads a host's accelerator word ([`GpuWord`]).
pub fn parse_gpu_word(w: &str) -> GpuWord {
    let mut out = GpuWord::default();
    let mut names = Vec::new();
    for (i, p) in w.split(':').enumerate() {
        let p = p.trim();
        if i == 0 {
            out.vendor = p.to_ascii_lowercase();
        } else if let Some(f) = p.strip_suffix(" free").or_else(|| p.strip_suffix("free")) {
            out.free_mb = parse_amount_mb(f);
        } else if let Some(mb) = parse_size_mb(p) {
            out.total_mb = mb;
        } else {
            names.push(p);
        }
    }
    out.name = names.join(" ");
    out
}

/// Whether one accelerator word of a host satisfies `req` (the model, and the
/// memory free on it).
fn gpu_word_fits(req: &AccelReq, w: &GpuWord) -> bool {
    if req.vendor != "gpu" && w.vendor != req.vendor {
        return false;
    }
    if !req.model.is_empty() && !w.name.to_lowercase().contains(&req.model.to_lowercase()) {
        return false;
    }
    // A host that does not say how much memory it has is taken at its word.
    // One that says nothing is free is full.
    let have = w.free_mb.or((w.total_mb > 0).then_some(w.total_mb));
    req.vram_mb == 0 || have.is_none_or(|mb| mb >= req.vram_mb)
}

/// Whether a host that reports `accelerators` satisfies `want` (a
/// [`normalize_accelerator`] word): a GPU of that vendor and model with the
/// memory free.
pub fn accelerator_fits(want: &str, accelerators: &[String]) -> bool {
    let Ok(req) = parse_accelerator(want) else {
        return false;
    };
    if req.vendor.is_empty() {
        return true;
    }
    accelerators
        .iter()
        .any(|a| gpu_word_fits(&req, &parse_gpu_word(a)))
}

/// `words` with `mb` of video memory taken off the NVIDIA GPUs that have it
/// free (the first one first): what a scheduler has already sent a host since
/// its last report.
pub fn reserve_vram(words: &[String], mb: u64) -> Vec<String> {
    if mb == 0 {
        return words.to_vec();
    }
    let mut left = mb;
    words
        .iter()
        .map(|w| {
            let g = parse_gpu_word(w);
            if g.vendor != "nvidia" || g.total_mb == 0 {
                return w.clone();
            }
            let free = g.free_mb.unwrap_or(g.total_mb);
            let take = left.min(free);
            left -= take;
            let base = match w.rsplit_once(':') {
                Some((head, tail)) if tail.trim_end().ends_with("free") => head,
                _ => w.as_str(),
            };
            format!("{base}:{} GB free", (free - take) / 1024)
        })
        .collect()
}

/// Video memory a job asks for (MiB; 0: none said).
pub fn vram_request_mb(accelerator: &str) -> u64 {
    parse_accelerator(accelerator).map_or(0, |r| r.vram_mb)
}

/// The canonical spelling of a CPU architecture (`arm64` is `aarch64`,
/// `amd64` is `x86_64`).
pub fn normalize_arch(arch: &str) -> String {
    match arch.trim().to_ascii_lowercase().as_str() {
        "arm64" | "aarch64" => "aarch64".into(),
        "amd64" | "x86_64" | "x64" => "x86_64".into(),
        other => other.to_string(),
    }
}

impl JobSpec {
    /// From the wire, with defaults applied.
    pub fn from_pb(p: &pb::HostJobSpec) -> Self {
        Self {
            job_id: p.job_id.clone(),
            attempt: p.attempt,
            image: p.image.clone(),
            kind: normalize_auto(&p.kind),
            runtime: normalize_auto(&p.runtime),
            millicpus: if p.millicpus == 0 {
                DEFAULT_MILLICPUS
            } else {
                p.millicpus
            },
            memory_mb: if p.memory_mb == 0 {
                DEFAULT_MEMORY_MB
            } else {
                p.memory_mb
            },
            argv: p.argv.clone(),
            env: p.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            timeout_secs: if p.timeout_secs == 0 {
                DEFAULT_TIMEOUT_SECS
            } else {
                p.timeout_secs
            },
            result_path: p.result_path.clone(),
            max_output_bytes: if p.max_output_bytes == 0 {
                DEFAULT_MAX_OUTPUT
            } else {
                p.max_output_bytes.min(16 * 1024 * 1024)
            },
            os: String::new(),
            arch: String::new(),
            on: String::new(),
            bundle: p.bundle.clone(),
            run_id: p.run_id.clone(),
            // One this host does not know stays as it is: `invalid` refuses
            // it, where dropping it would run the job without its GPU.
            accelerator: normalize_accelerator(&p.accelerator)
                .unwrap_or_else(|_| p.accelerator.clone()),
            retries: 0,
            services: p.services.clone(),
            shared_with: String::new(),
        }
    }

    /// To the wire.
    pub fn to_pb(&self) -> pb::HostJobSpec {
        pb::HostJobSpec {
            job_id: self.job_id.clone(),
            attempt: self.attempt,
            image: self.image.clone(),
            kind: self.kind.clone(),
            runtime: self.runtime.clone(),
            millicpus: self.millicpus,
            memory_mb: self.memory_mb,
            argv: self.argv.clone(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            timeout_secs: self.timeout_secs,
            result_path: self.result_path.clone(),
            max_output_bytes: self.max_output_bytes,
            bundle: self.bundle.clone(),
            run_id: self.run_id.clone(),
            accelerator: self.accelerator.clone(),
            services: self.services.clone(),
        }
    }

    /// Why this spec cannot run, if it cannot.
    pub fn invalid(&self) -> Option<String> {
        if let Some(why) = bad_id(&self.job_id) {
            return Some(why);
        }
        if self.attempt == 0 {
            return Some("attempts count from 1".into());
        }
        self.unrunnable()
    }

    /// Why no host runs this job whatever its id and attempt, if none does.
    /// Whoever takes a job in asks this first: a host's refusal reads as "no
    /// room here", so a job every host refuses would be offered for ever.
    pub fn unrunnable(&self) -> Option<String> {
        if self.argv.is_empty() || self.argv[0].trim().is_empty() {
            return Some("a job needs a command (argv)".into());
        }
        if self.bundle.len() > MAX_BUNDLE {
            return Some(format!(
                "a job's bundle is at most {MAX_BUNDLE} bytes (this one is {})",
                self.bundle.len()
            ));
        }
        if self.kind == KIND_PROCESS {
            return Some(process_refused());
        }
        if let Some(why) = bad_run_id(&self.run_id) {
            return Some(why);
        }
        normalize_accelerator(&self.accelerator).err()
    }
}

/// Why `run` cannot be a run's id on a host, if it cannot.
pub fn bad_run_id(run: &str) -> Option<String> {
    (run.len() > MAX_ID || run.contains(char::is_control)).then(|| {
        format!("a run id is at most {MAX_ID} characters, none of them a control character")
    })
}

/// Why this host does not run `job` for an account it is shared with, if it
/// does not: what the job asks for would act as the host's owner. Nothing
/// for the owner's own jobs.
pub fn shared_refusal(job: &JobSpec) -> Option<String> {
    if job.shared_with.is_empty() {
        return None;
    }
    if JobKind::parse(&job.kind) == Ok(JobKind::Machine) {
        return Some(
            "only this computer's owner can run jobs in its own Space (use kind container or vm)"
                .into(),
        );
    }
    if !job.services.is_empty() {
        return Some(format!(
            "this computer's job services act for its owner, so only the owner's jobs get them \
             (asked for {})",
            job.services.join(", ")
        ));
    }
    if crate::peers::GangPeers::of(job).is_some_and(|g| g.peers.len() > 1) {
        return Some(
            "a gang's members reach each other over this computer's mesh, which is its owner's: \
             only the owner can run one here"
                .into(),
        );
    }
    None
}

/// `auto` (any case) and blank are the empty word.
pub fn normalize_auto(s: &str) -> String {
    let t = s.trim().to_ascii_lowercase();
    if t == "auto" { String::new() } else { t }
}

/// What a job runs in, read from its `kind` word. The one reader of that word:
/// what checks a job (the daemon that lets a Space submit it) and what places
/// and runs it (the coordinator, the host) see the same kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JobKind {
    /// Not said: the host picks (its own Space when it is dedicated).
    Auto,
    /// A container Space.
    Container,
    /// A VM Space.
    Vm,
    /// A container image with its own kernel.
    MicroVm,
    /// A dedicated host's own Space ([`KIND_MACHINE`]).
    Machine,
}

impl JobKind {
    /// Reads a kind as [`normalize_auto`] spells it (any case, blanks around
    /// it; empty is `auto`). A word that is no kind is an error.
    pub fn parse(kind: &str) -> Result<Self, String> {
        match normalize_auto(kind).as_str() {
            "" => Ok(Self::Auto),
            "container" => Ok(Self::Container),
            "vm" => Ok(Self::Vm),
            "microvm" => Ok(Self::MicroVm),
            KIND_MACHINE => Ok(Self::Machine),
            KIND_PROCESS => Err(process_refused()),
            other => Err(format!(
                "kind {other:?}: use container, vm, microvm or machine (or leave it out)"
            )),
        }
    }
}

/// The name of the Space a job attempt runs in: unique per job and
/// attempt, a valid local Space name, and recognizable (`cj-`) so a host
/// can find the ones a crash left behind in its ledger.
pub fn space_name(job_id: &str, attempt: u32) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(job_id.as_bytes());
    format!("{JOB_SPACE_PREFIX}{}-{attempt}", &hex::encode(digest)[..16])
}

/// The Space a run was submitted from, set in a job's environment by the
/// submitting computer's daemon. The host that creates the job's Space
/// records it as a child of that Space (a real tree record on the same
/// computer, the `cua.parent` / `cua.root` / `cua.depth` labels on another),
/// so it is listed under its parent and goes with it.
pub const ENV_PARENT_SPACE: &str = "CUA_PARENT_SPACE";
/// The top-level Space of the submitter's tree ([`ENV_PARENT_SPACE`]).
pub const ENV_ROOT_SPACE: &str = "CUA_ROOT_SPACE";
/// The depth the job's Space has in that tree (its parent's plus one).
pub const ENV_TREE_DEPTH: &str = "CUA_TREE_DEPTH";

/// The submitter's network settings (JSON), for a host that does not hold
/// the parent's record: the job's Space is no more open than this.
pub const ENV_PARENT_NETWORK: &str = "CUA_PARENT_NETWORK";

/// Who submitted a run from inside a Space: the submitting computer's own id
/// and the root of the Space's tree, set by its daemon over anything the Space
/// said. A coordinator lets nobody else add to that run, and lets a submit that
/// carries it attach only to a run that carries the same.
pub const ENV_RUN_SUBMITTER: &str = "CUA_RUN_SUBMITTER";

/// Whether a job with environment `env` was submitted from inside a Space
/// ([`ENV_PARENT_SPACE`], [`ENV_RUN_SUBMITTER`], [`ENV_PARENT_NETWORK`]: a
/// daemon sets all three, any one is enough). Such a job stays on the owner's
/// own machines: a cloud spends the owner's money outside the tree's budget
/// and holds none of the Space's network rules.
pub fn from_space(env: &std::collections::BTreeMap<String, String>) -> bool {
    [ENV_PARENT_SPACE, ENV_RUN_SUBMITTER, ENV_PARENT_NETWORK]
        .iter()
        .any(|k| env.get(*k).is_some_and(|v| !v.trim().is_empty()))
}

/// Why a job from a Space ([`from_space`]) does not run on `place`.
pub fn cloud_refused(place: &str) -> String {
    format!(
        "{place} is cloud capacity, and a run started inside a Space stays on the owner's own \
         machines (ask the owner to start it outside the Space)"
    )
}

/// A short name for the job, shown in place of any id: what the agent called its app, cut to a
/// pet-name shape by [`sanitize_job_name`], else one made from the run ([`pet_name`]).
pub const ENV_JOB_NAME: &str = "CUA_JOB_NAME";

/// Label on a job's Space: it is a job (one row for it, with a JOB badge).
pub const LABEL_JOB: &str = "cua.job";
/// Label on a job's Space: the name to show.
pub const LABEL_JOB_NAME: &str = "cua.job.name";
/// Label on a job's Space: it has a GPU (the row shows a GPU icon).
pub const LABEL_JOB_GPU: &str = "cua.job.gpu";
/// Label on a job's Space: the run it belongs to (one row per run).
pub const LABEL_JOB_RUN: &str = "cua.job.run";

/// A job name in the shape of a pet name: lower case letters and digits in words joined by single
/// hyphens, at most 24 characters. `None` when nothing is left, or when it is an id (`p-train-1a2b3c4d`,
/// `cj-...`): ids are never shown.
pub fn sanitize_job_name(raw: &str) -> Option<String> {
    let mut out = String::new();
    for c in raw.trim().chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out: String = out.trim_matches('-').chars().take(24).collect();
    let out = out.trim_matches('-').to_string();
    let hex = |x: &str, n: usize| x.len() >= n && x.bytes().all(|b| b.is_ascii_hexdigit());
    let first = out.split('-').next().unwrap_or("");
    let idlike = out.split('-').any(|x| hex(x, 8))
        || (matches!(first, "p" | "l" | "cj" | "j") && out.split('-').any(|x| hex(x, 6)));
    (!out.is_empty() && !idlike).then_some(out)
}

/// A pet name (`lucky-llama`) that is the same for the same `seed`.
pub fn pet_name(seed: &str) -> String {
    use sha2::Digest;
    const ADJ: [&str; 16] = [
        "lucky", "brave", "calm", "swift", "bright", "gentle", "bold", "quiet", "merry", "keen",
        "sunny", "witty", "nimble", "steady", "cosmic", "amber",
    ];
    const ANIMAL: [&str; 16] = [
        "llama", "otter", "falcon", "panda", "koala", "heron", "lynx", "gecko", "badger", "orca",
        "ibis", "newt", "fox", "wren", "bison", "mole",
    ];
    let d = sha2::Sha256::digest(seed.as_bytes());
    format!(
        "{}-{}",
        ADJ[(d[0] & 15) as usize],
        ANIMAL[(d[1] & 15) as usize]
    )
}

/// The name a job shows: the agent's own (sanitized) or a pet name made from `seed`.
pub fn job_display_name(agent_given: Option<&str>, seed: &str) -> String {
    agent_given
        .and_then(sanitize_job_name)
        .unwrap_or_else(|| pet_name(seed))
}

/// The name prefix of every job Space ([`space_name`]).
pub const JOB_SPACE_PREFIX: &str = "cj-";

/// Whether Space `id` (`local:<name>` or a bare name) runs a cluster job.
pub fn is_job_space(id: &str) -> bool {
    let name = id.strip_prefix("local:").unwrap_or(id);
    name.strip_prefix(JOB_SPACE_PREFIX).is_some_and(|rest| {
        let mut parts = rest.splitn(2, '-');
        let hash = parts.next().unwrap_or("");
        let attempt = parts.next().unwrap_or("");
        hash.len() == 16
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && !attempt.is_empty()
            && attempt.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Milliseconds since the Unix epoch, now.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Keeps the last `max` bytes of `data`; says whether it cut.
pub fn tail(mut data: Vec<u8>, max: usize) -> (Vec<u8>, bool) {
    if data.len() <= max {
        return (data, false);
    }
    let cut = data.len() - max;
    data.drain(..cut);
    (data, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_and_round_trip() {
        let p = pb::HostJobSpec {
            job_id: "c1-7".into(),
            attempt: 2,
            kind: "AUTO".into(),
            argv: vec!["true".into()],
            ..Default::default()
        };
        let s = JobSpec::from_pb(&p);
        assert_eq!(s.kind, "");
        assert_eq!(s.millicpus, DEFAULT_MILLICPUS);
        assert_eq!(s.memory_mb, DEFAULT_MEMORY_MB);
        assert_eq!(s.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(JobSpec::from_pb(&s.to_pb()), s);
        assert_eq!(s.invalid(), None);
        assert!(
            JobSpec {
                attempt: 0,
                ..s.clone()
            }
            .invalid()
            .is_some()
        );
        assert!(
            JobSpec {
                argv: vec![],
                ..s.clone()
            }
            .invalid()
            .is_some()
        );
    }

    #[test]
    fn space_names_are_stable_per_job_and_attempt() {
        let a = space_name("c1-7", 1);
        assert_eq!(a, space_name("c1-7", 1));
        assert_ne!(a, space_name("c1-7", 2));
        assert_ne!(a, space_name("c1-8", 1));
        assert!(a.starts_with("cj-"));
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        );
        assert!(is_job_space(&a) && is_job_space(&format!("local:{a}")));
        assert!(!is_job_space("cj-notahash-1") && !is_job_space("local:research"));
    }

    #[test]
    fn a_gpu_request_names_a_model_and_the_memory_it_needs_free() {
        let pc =
            vec!["nvidia:RTX PRO 6000 Blackwell Workstation Edition:96 GB:40 GB free".to_string()];
        let l4 = vec!["nvidia:L4:24 GB".to_string()];
        assert_eq!(
            normalize_accelerator("CUDA : L4 : 24 GB").unwrap(),
            "nvidia:L4:24GB"
        );
        assert_eq!(normalize_accelerator("nvidia:16gb").unwrap(), "nvidia:16GB");
        assert!(normalize_accelerator("nvidia:16GB:24GB").is_err());
        assert!(normalize_accelerator("tpu:16GB").is_err());
        // Free memory counts, not the card's total.
        assert!(accelerator_fits("nvidia:32GB", &pc));
        assert!(!accelerator_fits("nvidia:48GB", &pc));
        assert!(accelerator_fits("gpu:24GB", &l4) && !accelerator_fits("gpu:32GB", &l4));
        // A model is a word of the name, whatever its case.
        assert!(accelerator_fits("nvidia:rtx pro", &pc) && !accelerator_fits("nvidia:L4", &pc));
        assert!(accelerator_fits("nvidia:L4:16GB", &l4));
        assert_eq!(vram_request_mb("nvidia:L4:24GB"), 24 * 1024);
        let w = parse_gpu_word("apple:M2 Max:38-core GPU:96 GB");
        assert_eq!(
            (w.vendor.as_str(), w.total_mb, w.free_mb),
            ("apple", 96 * 1024, None)
        );
        assert_eq!(w.name, "M2 Max 38-core GPU");
    }

    /// A GPU with nothing free is full, not one that says nothing.
    #[test]
    fn a_full_gpu_takes_no_job_that_needs_memory() {
        let full = vec!["nvidia:L4:24 GB:0 GB free".to_string()];
        assert_eq!(parse_gpu_word(&full[0]).free_mb, Some(0));
        assert!(!accelerator_fits("nvidia:16GB", &full));
        assert!(accelerator_fits("nvidia", &full), "no memory asked for");
        let l4 = vec!["nvidia:L4:24 GB".to_string()];
        let reserved = reserve_vram(&l4, 24 * 1024);
        assert!(!accelerator_fits("nvidia:16GB", &reserved), "{reserved:?}");
        // What is taken stays taken when more is reserved.
        let again = reserve_vram(&reserved, 1024);
        assert!(!accelerator_fits("nvidia:16GB", &again), "{again:?}");
        // One that does not say its memory is still taken at its word.
        assert!(accelerator_fits("nvidia:16GB", &["nvidia:L4".to_string()]));
        assert!(!accelerator_fits("nvidia:0GB:0GB", &[]));
    }

    /// A job's environment carries credentials: its `Debug` has the names.
    #[test]
    fn a_jobs_debug_has_no_environment_values() {
        let mut job = JobSpec {
            job_id: "j-1".into(),
            bundle: vec![7; 4096],
            ..Default::default()
        };
        job.env.insert("API_TOKEN".into(), "s3cret-value".into());
        let said = format!("{job:?}");
        assert!(!said.contains("s3cret-value"), "{said}");
        assert!(said.contains("API_TOKEN") && said.contains("j-1"), "{said}");
        assert!(said.contains("4096 bytes") && said.len() < 1000, "{said}");
    }

    /// A GPU request this host cannot read is refused, never run without one.
    #[test]
    fn an_unknown_accelerator_is_refused_not_dropped() {
        let ask = |accelerator: &str| {
            JobSpec::from_pb(&pb::HostJobSpec {
                job_id: "j".into(),
                attempt: 1,
                argv: vec!["true".into()],
                accelerator: accelerator.into(),
                ..Default::default()
            })
        };
        let why = ask("tpu:16GB").invalid().expect("refused");
        assert!(why.contains("tpu"), "{why}");
        assert_eq!(ask("CUDA").accelerator, "nvidia");
        assert_eq!(ask("CUDA").invalid(), None);
        assert_eq!(ask("").invalid(), None);
    }

    #[test]
    fn accelerators_match_by_vendor() {
        let mac = vec!["apple:M2 Max:38-core GPU:96 GB".to_string()];
        let l4 = vec!["nvidia:L4:24 GB".to_string()];
        assert!(accelerator_fits("", &[]));
        assert!(!accelerator_fits("gpu", &[]));
        assert!(accelerator_fits("gpu", &mac) && accelerator_fits("gpu", &l4));
        assert!(accelerator_fits("apple", &mac) && !accelerator_fits("apple", &l4));
        assert!(accelerator_fits("nvidia", &l4) && !accelerator_fits("nvidia", &mac));
        assert_eq!(normalize_accelerator("CUDA").unwrap(), "nvidia");
        assert_eq!(normalize_accelerator(" ").unwrap(), "");
        assert!(normalize_accelerator("tpu").is_err());
    }

    #[test]
    fn a_kind_is_read_one_way_whatever_its_case_and_blanks() {
        for (word, kind) in [
            ("", JobKind::Auto),
            ("  ", JobKind::Auto),
            ("AUTO", JobKind::Auto),
            ("Container", JobKind::Container),
            (" vm\n", JobKind::Vm),
            ("MicroVM", JobKind::MicroVm),
            ("machine", JobKind::Machine),
            ("Machine", JobKind::Machine),
            ("\tMACHINE ", JobKind::Machine),
        ] {
            assert_eq!(JobKind::parse(word), Ok(kind), "{word:?}");
            // What reaches a host is read the same.
            let wire = JobSpec::from_pb(&pb::HostJobSpec {
                kind: word.into(),
                ..Default::default()
            });
            assert_eq!(JobKind::parse(&wire.kind), Ok(kind), "{word:?}");
        }
        assert_eq!(JobKind::parse("Process"), Err(process_refused()));
        assert!(JobKind::parse("mach1ne").is_err());
    }

    #[test]
    fn bundles_are_small_and_process_is_refused() {
        let s = JobSpec {
            job_id: "j".into(),
            attempt: 1,
            argv: vec!["true".into()],
            bundle: vec![1; 10],
            run_id: "r1".into(),
            ..Default::default()
        };
        assert_eq!(s.invalid(), None);
        assert_eq!(JobSpec::from_pb(&s.to_pb()).bundle, s.bundle);
        assert_eq!(JobSpec::from_pb(&s.to_pb()).run_id, "r1");
        // The accelerator reaches the host (it sizes the member's Space and
        // gives it the GPU), spelled canonically.
        let gpu = JobSpec {
            accelerator: "gpu".into(),
            ..s.clone()
        };
        assert_eq!(JobSpec::from_pb(&gpu.to_pb()).accelerator, "gpu");
        let mut p = s.to_pb();
        p.accelerator = "CUDA".into();
        assert_eq!(JobSpec::from_pb(&p).accelerator, "nvidia");
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<JobSpec>(&json).unwrap(), s);
        assert!(
            JobSpec {
                bundle: vec![0; MAX_BUNDLE + 1],
                ..s.clone()
            }
            .invalid()
            .is_some()
        );
        assert_eq!(
            JobSpec {
                kind: KIND_PROCESS.into(),
                ..s.clone()
            }
            .invalid(),
            Some(process_refused())
        );
        for kind in ["", "vm", "container", "microvm", KIND_MACHINE] {
            assert_eq!(
                JobSpec {
                    kind: kind.into(),
                    ..s.clone()
                }
                .invalid(),
                None,
                "{kind}"
            );
        }
    }

    #[test]
    fn tails_keep_the_end() {
        assert_eq!(tail(b"abcdef".to_vec(), 3), (b"def".to_vec(), true));
        assert_eq!(tail(b"ab".to_vec(), 3), (b"ab".to_vec(), false));
    }

    #[test]
    fn a_job_shows_a_pet_style_name_and_never_an_id() {
        assert_eq!(sanitize_job_name("NCA Logo!!").as_deref(), Some("nca-logo"));
        assert_eq!(
            sanitize_job_name("  logo_grower ").as_deref(),
            Some("logo-grower")
        );
        assert_eq!(
            sanitize_job_name("a-very-long-name-that-goes-on-and-on").as_deref(),
            Some("a-very-long-name-that-go")
        );
        for id in [
            "p-train-1a2b3c4d",
            "cj-0123456789abcdef-1",
            "p-1a2b3c4d",
            "",
            "---",
            "!!!",
        ] {
            assert_eq!(sanitize_job_name(id), None, "{id}");
        }
        // Without a name of its own, a stable pet name of the run.
        let n = job_display_name(None, "p-1a2b3c4d");
        assert_eq!(n, job_display_name(Some("p-train-1a2b3c4d"), "p-1a2b3c4d"));
        assert!(n.contains('-') && !n.starts_with("p-"), "{n}");
        assert_eq!(job_display_name(Some("logo-grower"), "x"), "logo-grower");
    }

    #[test]
    fn another_accounts_job_gets_nothing_that_is_the_owners() {
        let owners = |edit: &dyn Fn(&mut JobSpec)| {
            let mut j = JobSpec::default();
            edit(&mut j);
            j
        };
        let machine = owners(&|j| j.kind = " Machine ".into());
        let service = owners(&|j| j.services = vec!["compat:x".into()]);
        for mut j in [machine, service] {
            assert_eq!(shared_refusal(&j), None, "the owner's own");
            j.shared_with = "bob".into();
            assert!(shared_refusal(&j).is_some(), "{j:?}");
        }
        let plain = owners(&|j| j.shared_with = "bob".into());
        assert_eq!(shared_refusal(&plain), None);
        // Whose a job is never comes from, or goes to, the wire.
        assert_eq!(JobSpec::from_pb(&plain.to_pb()).shared_with, "");
        assert!(!serde_json::to_string(&plain).unwrap().contains("bob"));
    }

    #[test]
    fn ids_are_bounded_and_printable() {
        assert_eq!(bad_id("p-1"), None);
        assert_eq!(bad_id(&"x".repeat(MAX_ID)), None);
        for id in ["", "  ", "a\nb", "a\0b", &"x".repeat(MAX_ID + 1)] {
            assert!(bad_id(id).is_some(), "{id:?}");
        }
    }
}
