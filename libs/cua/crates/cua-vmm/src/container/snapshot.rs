//! Memory checkpoints of gVisor containers: restore, fork and warm starts.
//!
//! Docker's own checkpoint API cannot restore a gVisor container (Docker 29
//! sets up the network namespace from the task's pid, which is 0 for a
//! restore, and refuses a checkpoint directory outside the container), so cua
//! does it with runsc itself:
//!
//! * **The runtime.** The engine registers `cua-runsc` ([`WRAPPER_RUNTIME`],
//!   [`WRAPPER_PATH`]), a small shell wrapper around runsc
//!   (`cua-runsc.sh`). A container created with the OCI annotation
//!   [`ANNOTATION_RESTORE`] starts by `runsc restore` into its freshly created
//!   sandbox instead of booting: Docker gives it a network namespace of its
//!   own first, and gVisor's netstack takes that namespace's address on
//!   restore, so a clone has its own IP. Everything else is plain runsc.
//! * **The helper.** Checkpoints are taken by `runsc checkpoint
//!   --leave-running` as root in the engine's Linux, through a small
//!   privileged runc container ([`HELPER_NAME`], an empty image mounting the
//!   host's `/` at `/host` with `bin`, `sbin`, `usr`, `lib` and `lib64`
//!   symlinked into `host/`); `docker exec` into it runs the wrapper's `cua`
//!   control commands. The checkpoint (memory, and the root filesystem
//!   writes gVisor keeps in its overlay) lives in the engine
//!   (`/var/lib/docker/cua-runsc/<home>/`); records of what it is live in
//!   this cua home (`<cua home>/runsc/`, owner-only: they hold tokens).
//! * **Identity.** A restored container is the source's memory: its
//!   cua-spacesd still accepts the source's token. Right after the restore
//!   the runtime calls spacesd `Init` with that token, installing the new
//!   Space's own token with `new_machine` (a fresh machine-seal key and
//!   machine-id, entropy mixed in, the clock stepped), and writes a fresh
//!   `/etc/machine-id` and the container's hostname itself.
//! * **Warm starts.** The first start of a configuration (image, size,
//!   ports, environment) boots cold, and a background *golden* container of
//!   the same configuration, holding a throwaway token, is booted to
//!   readiness and checkpointed. Later starts of that configuration restore
//!   it (golden secret rotated to the Space's token at once). Up to
//!   [`MAX_GOLDEN`] are kept.
//!
//! On arm64, gVisor (systrap) does not yet carry pointer-authentication
//! keys across a restore (gvisor#13542, fix pending upstream): every
//! PAC-built binary (all of Ubuntu's) dies with SIGILL after any restore.
//! Memory checkpoints are therefore only used where the engine's kernel does
//! not expose PAC to user space (x86, or arm64 booted with
//! `arm64.nopauth`); elsewhere checkpoints stay filesystem-only and starts
//! cold, and [`Support`] says why.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use bollard::Docker;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{CreateContainerOptions, CreateImageOptions};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{
    LABEL_CREATED, LABEL_HOME, LABEL_KIND, LABEL_MANAGED, LABEL_NAME, LABEL_SANDBOX, engine_err,
    is_not_found,
};
use crate::error::{Result, VmmError};
use crate::host;
use crate::types::StartSpec;

/// The engine's runtime name of the wrapper.
pub const WRAPPER_RUNTIME: &str = "cua-runsc";
/// Where the wrapper is installed in the engine's Linux.
pub const WRAPPER_PATH: &str = "/usr/local/lib/cua/cua-runsc";
/// Bumped with every change to `cua-runsc.sh`: an engine with another
/// version gets this one installed.
pub const WRAPPER_VERSION: &str = "1";
/// The OCI annotation naming the checkpoint a container restores on start.
pub const ANNOTATION_RESTORE: &str = "ai.cua.restore";
/// The privileged helper container (one per engine).
pub const HELPER_NAME: &str = "cua-runsc-helper";
/// Its image: empty but for container mount points and symlinks into `/host`
/// so both merged-`/usr` and split-`/usr` engines resolve binaries and dynamic
/// linkers without extra host bind mounts (imported, never pulled).
pub const HELPER_IMAGE: &str = "cua-vmm/helper:2";
/// The engine root bind-mounted into the helper container.
const HELPER_BIND: &str = "/:/host";
/// The OCI runtime used for the helper container (never gVisor).
const HELPER_RUNTIME: &str = "runc";
/// Memory ceiling for the helper container.
const HELPER_MEMORY_BYTES: i64 = 256 * 1024 * 1024;
/// Standard `PATH` covering merged-`/usr` and split-`/usr` layouts.
const HELPER_PATH_ENV: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Keep-alive script for the helper container: resolves `sleep` on `PATH` (so
/// both `/bin/sleep` and `/usr/bin/sleep` work) with a POSIX integer duration
/// (no `sleep infinity` requirement), stops promptly on `SIGTERM`/`SIGINT`,
/// and exits instead of spinning if `sleep` is missing or fails.
const HELPER_IDLE_SCRIPT: &str =
    "trap 'exit 0' TERM INT; while :; do sleep 3600 & wait \"$!\" || exit $?; done";
/// Golden checkpoints kept per cua home (oldest removed first).
pub const MAX_GOLDEN: usize = 4;
/// Turns warm starts off (`0`).
pub const WARM_ENV: &str = "CUA_GVISOR_WARM";
/// `CUA_GVISOR_FILES=discard` starts gVisor Spaces under the `cua-runsc`
/// wrapper again (warm starts, memory checkpoints), whose root filesystem is
/// private to the sandbox and gone after a stop. Unset, a Space keeps its files.
pub const FILES_ENV: &str = "CUA_GVISOR_FILES";
/// The environment keys that carry a Space's spacesd token.
pub const TOKEN_KEYS: [&str; 2] = ["CUA_ENV_TOKEN", "CUA_SPACESD_TOKEN"];
/// cua-spacesd's port.
pub const SPACESD_PORT: u16 = 3211;

/// The wrapper script for this release.
pub fn wrapper_script() -> String {
    render_wrapper(
        "/usr/local/bin/runsc",
        "/run/cua-runsc",
        "/var/lib/docker/cua-runsc",
    )
}

/// The wrapper with its paths: the real runsc, its per-container state
/// directory and the checkpoint directory.
fn render_wrapper(runsc: &str, state: &str, store: &str) -> String {
    include_str!("cua-runsc.sh")
        .replace("@VERSION@", WRAPPER_VERSION)
        .replace("@RUNSC@", runsc)
        .replace("@STATE@", state)
        .replace("@STORE@", store)
}

/// What an engine supports, from the wrapper's `info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Support {
    /// Memory checkpoints work: `cua-runsc` is registered and installed,
    /// and restored processes survive.
    pub memory: Result<(), String>,
    /// The engine's checkpoint directory.
    pub store: String,
    /// `runsc --version`'s first line (part of a golden key).
    pub runsc: String,
}

impl Support {
    pub(crate) fn none(why: impl Into<String>) -> Self {
        Self {
            memory: Err(why.into()),
            store: String::new(),
            runsc: String::new(),
        }
    }

    pub fn ok(&self) -> bool {
        self.memory.is_ok()
    }
}

/// Parses the wrapper's `info` output into a [`Support`].
pub fn parse_info(text: &str) -> Support {
    let kv: BTreeMap<&str, &str> = text
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
        .collect();
    let get = |k: &str| kv.get(k).copied().unwrap_or_default().to_string();
    let memory = if kv.get("version").copied() != Some(WRAPPER_VERSION) {
        Err(format!(
            "cua-runsc {} is installed, {WRAPPER_VERSION} is needed",
            get("version")
        ))
    } else if get("store").is_empty() {
        Err("cua-runsc reports no checkpoint directory".into())
    } else if get("pac") == "1" {
        Err(format!(
            "this {} engine exposes pointer authentication, which gVisor does not carry \
             across a restore yet (gvisor#13542); boot its kernel with arm64.nopauth",
            get("arch")
        ))
    } else {
        Ok(())
    };
    Support {
        memory,
        store: get("store"),
        runsc: get("runsc"),
    }
}

/// A checkpoint's record in this cua home: enough to create a container that
/// restores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapRecord {
    pub name: String,
    /// Its directory in the engine.
    pub dir: String,
    /// The engine it lives in (endpoint URI).
    pub engine: String,
    /// The image ID the source ran (the restore's lower filesystem).
    pub image_id: String,
    /// The source's container environment (`KEY=value`), token included:
    /// the restored spacesd accepts that token until it is rotated.
    pub env: Vec<String>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    /// Published guest ports.
    #[serde(default)]
    pub ports: Vec<u16>,
    pub cpus: u32,
    pub memory_mb: u64,
    /// The source's bind mounts (the repo cache, a Space's own `mounts`).
    /// gVisor refuses a restore into a container whose mounts differ from the
    /// checkpoint's, so a fork has to be created with the same ones. Records
    /// from before this field have none.
    #[serde(default)]
    pub mounts: Vec<crate::Mount>,
    /// Unix seconds.
    pub created: u64,
}

/// The mounts a container was started with ([`StartSpec::mounts`]), read back
/// from its `HostConfig.binds` (`host:guest[:ro]`). The Space's own
/// `resolv.conf` is bound at create and is not one.
pub fn mounts_of_binds(binds: &[String]) -> Vec<crate::Mount> {
    binds
        .iter()
        .filter_map(|b| {
            let mut parts = b.splitn(3, ':');
            let (host, guest) = (parts.next()?, parts.next()?);
            if host.is_empty() || !guest.starts_with('/') || guest == "/etc/resolv.conf" {
                return None;
            }
            let read_only = parts
                .next()
                .is_some_and(|o| o.split(',').any(|f| f == "ro"));
            Some(crate::Mount {
                host: std::path::PathBuf::from(host),
                guest: guest.to_string(),
                read_only,
            })
        })
        .collect()
}

impl SnapRecord {
    /// The token the restored spacesd accepts.
    pub fn token(&self) -> Option<String> {
        token_of(&self.env)
    }
}

/// The spacesd token in a `KEY=value` environment.
pub fn token_of(env: &[String]) -> Option<String> {
    env.iter().find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (TOKEN_KEYS.contains(&k) && !v.is_empty()).then(|| v.to_string())
    })
}

/// `env` (`KEY=value`) with `over`'s keys replaced or added.
pub fn merge_env(env: &[String], over: &BTreeMap<String, String>) -> Vec<String> {
    let mut out: Vec<String> = env
        .iter()
        .filter(|kv| {
            kv.split_once('=')
                .is_none_or(|(k, _)| !over.contains_key(k))
        })
        .cloned()
        .collect();
    out.extend(over.iter().map(|(k, v)| format!("{k}={v}")));
    out
}

/// Host-side records: `<cua home>/runsc/{checkpoints,golden}/<name>.json`.
pub fn records_dir(kind: &str) -> PathBuf {
    host::cua_home().join("runsc").join(kind)
}

pub fn read_record(kind: &str, name: &str) -> Option<SnapRecord> {
    let p = records_dir(kind).join(format!("{name}.json"));
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

pub fn write_record(kind: &str, rec: &SnapRecord) -> Result<()> {
    let d = records_dir(kind);
    std::fs::create_dir_all(&d)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(
            host::cua_home().join("runsc"),
            std::fs::Permissions::from_mode(0o700),
        );
    }
    let p = d.join(format!("{}.json", rec.name));
    let tmp = d.join(format!(".{}.json.tmp", rec.name));
    {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600);
        }
        let mut f = o.open(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(rec).map_err(|e| VmmError::other(e.to_string()))?)?;
    }
    std::fs::rename(tmp, p)?;
    Ok(())
}

pub fn remove_record(kind: &str, name: &str) {
    let _ = std::fs::remove_file(records_dir(kind).join(format!("{name}.json")));
}

/// Every record of `kind`, oldest first.
pub fn records(kind: &str) -> Vec<SnapRecord> {
    let Ok(rd) = std::fs::read_dir(records_dir(kind)) else {
        return vec![];
    };
    let mut v: Vec<SnapRecord> = rd
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect();
    v.sort_by_key(|r| r.created);
    v
}

/// What a golden checkpoint is keyed by: everything that shapes a Space
/// before it has an identity. `env` excludes the token.
#[allow(clippy::too_many_arguments)]
pub fn golden_key(
    image_id: &str,
    cpus: u32,
    memory_mb: u64,
    ports: &[u16],
    probes: &[u16],
    env: &BTreeMap<String, String>,
    command: Option<&Vec<String>>,
    runsc: &str,
) -> String {
    let mut ports = ports.to_vec();
    ports.sort_unstable();
    let mut probes = probes.to_vec();
    probes.sort_unstable();
    let env: BTreeMap<&String, &String> = env
        .iter()
        .filter(|(k, _)| !TOKEN_KEYS.contains(&k.as_str()))
        .collect();
    let doc = serde_json::json!({
        "v": 1,
        "wrapper": WRAPPER_VERSION,
        "image": image_id,
        "cpus": cpus,
        "memory_mb": memory_mb,
        "ports": ports,
        "probes": probes,
        "env": env,
        "command": command,
        "runsc": runsc,
    });
    let h = Sha256::digest(doc.to_string().as_bytes());
    h.iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// `n` random bytes from the OS.
pub fn random_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut b = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom")
        && f.read_exact(&mut b).is_ok()
    {
        return b;
    }
    // No /dev/urandom (Windows): hash the clock and a counter.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let c = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        out.extend_from_slice(&Sha256::digest(format!("{t}:{c}:{}", std::process::id())));
    }
    out.truncate(n);
    out
}

pub fn random_hex(n: usize) -> String {
    random_bytes(n).iter().map(|x| format!("{x:02x}")).collect()
}

/// The helper image: empty directories that Docker/runc mount into (so the
/// engine's `/etc`, `/proc`, `/sys`, `/dev`, `/tmp` and `/run` stay untouched),
/// plus relative symlinks exposing the engine host's standard binary and
/// library trees through `/host`.
///
/// Mounting only `/:/host` works on both merged-`/usr` engines (where
/// `/host/bin` -> `usr/bin` or `/usr/bin`) and split-`/usr` engines such as
/// OrbStack and Alpine (where `sleep`, `sh`, `busybox` and `ld-musl` live under
/// `/bin` and `/lib` rather than `/usr`), without bind-mounting optional paths
/// such as `/lib64` (absent on Alpine and many arm64 hosts, where Docker would
/// either fail on a read-only engine root or create an empty directory on `/`).
fn helper_tar() -> Result<Vec<u8>> {
    let mut b = tar::Builder::new(Vec::new());
    for d in ["host", "proc", "sys", "dev", "etc", "tmp", "run"] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Directory);
        h.set_mode(0o755);
        h.set_size(0);
        b.append_data(&mut h, format!("{d}/"), std::io::empty())?;
    }
    for (l, t) in [
        ("bin", "host/bin"),
        ("sbin", "host/sbin"),
        ("usr", "host/usr"),
        ("lib", "host/lib"),
        ("lib64", "host/lib64"),
    ] {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(tar::EntryType::Symlink);
        h.set_mode(0o777);
        h.set_size(0);
        b.append_link(&mut h, l, t)?;
    }
    Ok(b.into_inner()?)
}

fn helper_entrypoint() -> Vec<String> {
    vec!["sh".into(), "-c".into(), HELPER_IDLE_SCRIPT.into()]
}

fn helper_body() -> ContainerCreateBody {
    let mut labels = std::collections::HashMap::new();
    labels.insert(LABEL_MANAGED.to_string(), "true".to_string());
    labels.insert(LABEL_KIND.to_string(), "helper".to_string());
    labels.insert(LABEL_CREATED.to_string(), host::now_secs().to_string());
    labels.insert(LABEL_HOME.to_string(), super::home_tag());
    ContainerCreateBody {
        image: Some(HELPER_IMAGE.into()),
        entrypoint: Some(helper_entrypoint()),
        env: Some(vec![HELPER_PATH_ENV.into()]),
        labels: Some(labels),
        host_config: Some(HostConfig {
            runtime: Some(HELPER_RUNTIME.into()),
            privileged: Some(true),
            pid_mode: Some("host".into()),
            network_mode: Some("none".into()),
            binds: Some(vec![HELPER_BIND.into()]),
            // A ceiling for runsc's client; the checkpoint itself is
            // written by the Space's own sandbox.
            memory: Some(HELPER_MEMORY_BYTES),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn helper_exec_options(argv: &[&str]) -> CreateExecOptions<String> {
    let mut cmd: Vec<String> = vec!["chroot".into(), "/host".into()];
    cmd.extend(argv.iter().map(|s| s.to_string()));
    CreateExecOptions {
        cmd: Some(cmd),
        env: Some(vec![HELPER_PATH_ENV.into()]),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        ..Default::default()
    }
}

fn helper_image_matches(image: Option<&str>) -> bool {
    image.is_some_and(|img| {
        img == HELPER_IMAGE || img.strip_prefix("localhost/") == Some(HELPER_IMAGE)
    })
}

fn helper_bind_matches(binds: Option<&[String]>) -> bool {
    let Some([bind]) = binds else {
        return false;
    };
    if bind == HELPER_BIND {
        return true;
    }
    // Podman reports expanded mount options (e.g. `/:/host:rw,rprivate,rbind`).
    bind.strip_prefix("/:/host:")
        .is_some_and(|opts| !opts.is_empty() && !opts.split(',').any(|flag| flag == "ro"))
}

/// Whether an existing helper container matches the current image, entrypoint,
/// `PATH`, labels and host configuration. Older helpers (such as
/// `cua-vmm/helper:1` with `/usr/bin/sleep` and `/usr:/usr:ro`) return `false`
/// so [`Helper::ensure`] removes and recreates them whether they are `created`,
/// `exited` or still `running`. `LABEL_HOME` is intentionally ignored because
/// one helper container is shared per engine across `CUA_HOME`s.
fn helper_matches(inspect: &bollard::models::ContainerInspectResponse) -> bool {
    let (Some(cfg), Some(hc)) = (inspect.config.as_ref(), inspect.host_config.as_ref()) else {
        return false;
    };
    let labels_ok = cfg.labels.as_ref().is_some_and(|l| {
        l.get(LABEL_MANAGED).map(String::as_str) == Some("true")
            && l.get(LABEL_KIND).map(String::as_str) == Some("helper")
    });
    let env_ok = cfg
        .env
        .as_deref()
        .is_some_and(|env| env.iter().any(|kv| kv == HELPER_PATH_ENV));
    labels_ok
        && helper_image_matches(cfg.image.as_deref())
        && cfg.entrypoint.as_deref() == Some(helper_entrypoint().as_slice())
        && cfg.cmd.as_deref().unwrap_or_default().is_empty()
        && env_ok
        && hc.runtime.as_deref() == Some(HELPER_RUNTIME)
        && hc.privileged == Some(true)
        && hc.pid_mode.as_deref() == Some("host")
        && hc.network_mode.as_deref() == Some("none")
        && helper_bind_matches(hc.binds.as_deref())
}

/// Whether container `i`, of any version and whatever cua home made it, is a
/// Cua engine helper: labelled one, or running the helper image.
fn is_cua_helper(i: &bollard::models::ContainerInspectResponse) -> bool {
    let Some(cfg) = i.config.as_ref() else {
        return false;
    };
    let labelled = cfg
        .labels
        .as_ref()
        .is_some_and(|l| l.get(LABEL_KIND).map(String::as_str) == Some("helper"));
    let image = cfg.image.as_deref().unwrap_or_default();
    labelled
        || image
            .strip_prefix("localhost/")
            .unwrap_or(image)
            .starts_with("cua-vmm/helper:")
}

/// The id of golden container `name` when the cua home tagged `home` made it.
/// Earlier versions labelled theirs `sandbox`, less the label every sandbox
/// has.
fn owned_golden_id<'a>(
    name: &str,
    home: &str,
    i: &'a bollard::models::ContainerInspectResponse,
) -> Option<&'a str> {
    let l = i.config.as_ref()?.labels.as_ref()?;
    let get = |k: &str| l.get(k).map(String::as_str);
    let golden = match get(LABEL_KIND) {
        Some("golden") => true,
        Some("sandbox") => !l.contains_key(LABEL_SANDBOX),
        _ => false,
    };
    let ours = super::is_named(i, name)
        && golden
        && get(LABEL_NAME) == Some(name)
        && get(LABEL_MANAGED) == Some("true")
        && get(LABEL_HOME) == Some(home);
    i.id.as_deref().filter(|id| ours && !id.is_empty())
}

/// Output of a helper command.
#[derive(Debug)]
pub struct HelperOut {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// The privileged helper of one engine.
#[derive(Clone)]
pub struct Helper {
    docker: Docker,
}

impl Helper {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }

    /// Imports the helper image when it is missing.
    async fn ensure_image(&self) -> Result<()> {
        if self.docker.inspect_image(HELPER_IMAGE).await.is_ok() {
            return Ok(());
        }
        let (repo, tag) = HELPER_IMAGE
            .split_once(':')
            .unwrap_or((HELPER_IMAGE, "latest"));
        let opts = CreateImageOptions {
            from_src: Some("-".into()),
            repo: Some(repo.into()),
            tag: Some(tag.into()),
            changes: vec![
                format!(
                    "LABEL {LABEL_MANAGED}=true {LABEL_KIND}=helper {LABEL_HOME}={}",
                    super::home_tag()
                ),
                format!("ENV {HELPER_PATH_ENV}"),
            ],
            ..Default::default()
        };
        let body = bollard::body_full(helper_tar()?.into());
        let mut s = self.docker.create_image(Some(opts), Some(body), None);
        while let Some(item) = s.next().await {
            item.map_err(|e| VmmError::Engine(format!("import {HELPER_IMAGE}: {e}")))?;
        }
        Ok(())
    }

    fn start_ok(res: std::result::Result<(), bollard::errors::Error>) -> bool {
        matches!(
            res,
            Ok(())
                | Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 304,
                    ..
                })
        )
    }

    /// Removes the container `i` that holds [`HELPER_NAME`], by its id, so a
    /// concurrent upgrade that already replaced it is kept. A container that
    /// is not Cua's is refused.
    async fn remove_helper(&self, i: &bollard::models::ContainerInspectResponse) -> Result<()> {
        let Some(id) =
            i.id.as_deref()
                .filter(|id| !id.is_empty() && is_cua_helper(i))
        else {
            return Err(VmmError::Refused(format!(
                "a container named '{HELPER_NAME}' exists that Cua did not create, so Cua leaves \
                 it alone; rename or remove it so Cua can make its own"
            )));
        };
        match self
            .docker
            .remove_container(
                id,
                Some(bollard::query_parameters::RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
        {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(engine_err(e)),
        }
    }

    /// Creates and starts the helper container when it is missing, stopped or
    /// does not match the current helper specification.
    pub async fn ensure(&self) -> Result<()> {
        match self.docker.inspect_container(HELPER_NAME, None).await {
            Ok(i) if helper_matches(&i) => {
                let paused_or_restarting = i
                    .state
                    .as_ref()
                    .is_some_and(|s| s.paused == Some(true) || s.restarting == Some(true));
                if !paused_or_restarting {
                    if i.state.as_ref().and_then(|s| s.running) == Some(true) {
                        return Ok(());
                    }
                    if Self::start_ok(self.docker.start_container(HELPER_NAME, None).await) {
                        return Ok(());
                    }
                }
                self.remove_helper(&i).await?;
            }
            Ok(i) => {
                self.remove_helper(&i).await?;
                tracing::info!(
                    container = HELPER_NAME,
                    "recreating outdated engine helper container"
                );
            }
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(engine_err(e)),
        }
        self.ensure_image().await?;
        match self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(HELPER_NAME.into()),
                    platform: String::new(),
                }),
                helper_body(),
            )
            .await
        {
            Ok(_) => {}
            // Another create made it first.
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 409, ..
            }) => {}
            Err(e) => return Err(engine_err(e)),
        }
        match self.docker.start_container(HELPER_NAME, None).await {
            Ok(()) => Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 304, ..
            }) => Ok(()),
            Err(e) => Err(engine_err(e)),
        }
    }

    /// Runs `argv` as root in the engine's own filesystem (`chroot /host`).
    /// `chroot` is found on `PATH`: GNU coreutils and BusyBox/Alpine install it
    /// in `/usr/sbin`, uutils (Ubuntu 25.10 and later) in `/usr/bin`, and other
    /// split-`/usr` layouts may keep it in `/sbin` or `/bin`.
    pub async fn run(&self, argv: &[&str], timeout: Duration) -> Result<HelperOut> {
        let opts = helper_exec_options(argv);
        let fut = async {
            let created = self
                .docker
                .create_exec(HELPER_NAME, opts)
                .await
                .map_err(engine_err)?;
            let started = self
                .docker
                .start_exec(&created.id, None::<StartExecOptions>)
                .await
                .map_err(engine_err)?;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            if let StartExecResults::Attached { mut output, .. } = started {
                while let Some(msg) = output.next().await {
                    match msg.map_err(engine_err)? {
                        bollard::container::LogOutput::StdOut { message } => {
                            out.extend_from_slice(&message)
                        }
                        bollard::container::LogOutput::StdErr { message } => {
                            err.extend_from_slice(&message)
                        }
                        _ => {}
                    }
                }
            }
            let code = self
                .docker
                .inspect_exec(&created.id)
                .await
                .map_err(engine_err)?
                .exit_code
                .unwrap_or(-1);
            Ok(HelperOut {
                code,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
            })
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| VmmError::other(format!("engine helper {argv:?} timed out")))?
    }

    /// [`Self::run`], failing on a non-zero exit.
    pub async fn run_ok(&self, argv: &[&str], timeout: Duration) -> Result<String> {
        let o = self.run(argv, timeout).await?;
        if o.code != 0 {
            return Err(VmmError::other(format!(
                "{} exited {}: {}",
                argv.first().copied().unwrap_or_default(),
                o.code,
                o.stderr.trim()
            )));
        }
        Ok(o.stdout)
    }

    /// Installs the wrapper (when its version differs) and reads what the
    /// engine supports.
    pub async fn probe(&self) -> Result<Support> {
        self.ensure().await?;
        let info = self
            .run(&[WRAPPER_PATH, "cua", "info"], Duration::from_secs(20))
            .await?;
        let current = (info.code == 0).then(|| parse_info(&info.stdout));
        if let Some(s) =
            current.filter(|s| !s.memory.as_ref().is_err_and(|e| e.contains("is needed")))
        {
            return Ok(s);
        }
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(wrapper_script());
        let dir = WRAPPER_PATH
            .rsplit_once('/')
            .map(|(d, _)| d)
            .unwrap_or("/usr/local/lib/cua");
        let script = format!(
            "set -e; mkdir -p {dir}; printf %s \"$1\" | base64 -d > {WRAPPER_PATH}.new; \
             chmod 0755 {WRAPPER_PATH}.new; mv {WRAPPER_PATH}.new {WRAPPER_PATH}"
        );
        self.run_ok(
            &["/bin/sh", "-c", &script, "sh", &b64],
            Duration::from_secs(20),
        )
        .await?;
        tracing::info!(
            version = WRAPPER_VERSION,
            "installed cua-runsc in the engine"
        );
        let info = self
            .run_ok(&[WRAPPER_PATH, "cua", "info"], Duration::from_secs(20))
            .await?;
        Ok(parse_info(&info))
    }

    /// Checkpoints running container `id` into `dir` (it keeps running).
    pub async fn checkpoint(&self, id: &str, dir: &str) -> Result<()> {
        self.run_ok(
            &[WRAPPER_PATH, "cua", "checkpoint", id, dir],
            Duration::from_secs(600),
        )
        .await
        .map(drop)
    }

    /// Forgets deleted containers (the record that they were restored).
    pub async fn forget(&self, ids: &[&str]) -> Result<()> {
        let mut argv = vec![WRAPPER_PATH, "cua", "forget"];
        argv.extend_from_slice(ids);
        self.run_ok(&argv, Duration::from_secs(30)).await.map(drop)
    }

    /// Deletes checkpoint directories.
    pub async fn remove(&self, dirs: &[&str]) -> Result<()> {
        let mut argv = vec![WRAPPER_PATH, "cua", "rm"];
        argv.extend_from_slice(dirs);
        self.run_ok(&argv, Duration::from_secs(120)).await.map(drop)
    }
}

/// Gives a just-restored container `id` its own identity as Space `name`: a
/// fresh `/etc/machine-id`, its own hostname, and cua-spacesd's `Init` with
/// `new_machine` (the Space's token installed in place of `auth`, entropy,
/// the clock). `token` is `None` for an image without cua-spacesd.
pub async fn give_identity(
    docker: &Docker,
    name: &str,
    id: &str,
    spacesd: Option<String>,
    auth: Option<String>,
    token: Option<String>,
) -> Result<()> {
    // Machine-id and hostname, as root, best effort (an image may have no
    // shell); the restore keeps the source's.
    let script = "h=$(cat /etc/hostname 2>/dev/null) && [ -n \"$h\" ] && hostname \"$h\" 2>/dev/null; \
                  for f in /etc/machine-id /var/lib/dbus/machine-id; do \
                  [ -f \"$f\" ] && [ ! -L \"$f\" ] && printf '%s\\n' \"$1\" > \"$f\"; done; true";
    let machine_id = random_hex(16);
    let exec = super::DockerExec {
        docker: docker.clone(),
        container: id.to_string(),
    };
    let _ = crate::exec::GuestExec::exec(
        &exec,
        crate::exec::ExecRequest {
            script: format!("set -- {machine_id}; {script}"),
            user: Some("0".into()),
            timeout: Some(Duration::from_secs(10)),
            ..Default::default()
        },
    )
    .await;
    let (Some(url), Some(auth), Some(token)) = (spacesd, auth, token) else {
        return Ok(());
    };
    use cua_spacesd_client::pb;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let req = pb::InitRequest {
        token: if token == auth { String::new() } else { token },
        now: Some(pbjson_types::Timestamp {
            seconds: now.as_secs() as i64,
            nanos: now.subsec_nanos() as i32,
        }),
        new_machine: true,
        entropy: random_bytes(32),
        labels: [("sandbox".to_string(), name.to_string())].into(),
        ..Default::default()
    };
    // The restored spacesd is serving already; a few tries cover the moment
    // the restored netstack takes its new address.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut last = String::new();
    while tokio::time::Instant::now() < deadline {
        match cua_spacesd_client::SpacesdClient::connect_url(&url, Some(auth.clone())).await {
            Ok(c) => match c.init(req.clone()).await {
                Ok(_) => return Ok(()),
                Err(e) => last = e.to_string(),
            },
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(VmmError::other(format!(
        "the restored Space's cua-spacesd did not take its identity: {last}"
    )))
}

/// Golden checkpoints being recorded in this process (by key).
static BUILDING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Configurations whose image's cua-spacesd cannot become a new machine
/// ([`crate::identity_gate`]): they are never recorded as a golden in this
/// process, so their Spaces start cold, each with its own secrets.
static NO_GOLDEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// How long a golden container settles after it is ready, before it is
/// checkpointed (the desktop finishes drawing; a restore resumes from there).
const GOLDEN_SETTLE: Duration = Duration::from_secs(2);

/// A start that a golden checkpoint serves, or records.
#[derive(Clone, Debug)]
pub struct GoldenPlan {
    pub key: String,
    pub image_id: String,
    /// The guest port whose listener marks readiness.
    pub ready_port: u16,
    /// The recorded checkpoint, when there is one.
    pub record: Option<SnapRecord>,
}

impl SnapRecord {
    /// A [`StartSpec`] that creates a container like the record's source
    /// (its environment, command, ports and size).
    pub fn start_spec(&self, name: &str) -> StartSpec {
        let mut spec = StartSpec::new(name, crate::ImageSource::Existing)
            .cpus(self.cpus.max(1))
            .memory_mb(self.memory_mb.max(256));
        spec.env = self
            .env
            .iter()
            .filter_map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        let mut argv: Vec<String> = self.entrypoint.clone().unwrap_or_default();
        argv.extend(self.cmd.clone().unwrap_or_default());
        spec.command = (!argv.is_empty()).then_some(argv);
        spec.ports = self.ports.clone();
        spec.mounts = self.mounts.clone();
        spec
    }
}

impl super::ContainerRuntime {
    /// Whether this engine takes memory checkpoints (probed once; installs
    /// or updates the wrapper when the engine registers it).
    pub async fn support(&self) -> &Support {
        self.snap
            .get_or_init(|| async {
                match self.runtimes().await {
                    Ok(r) if r.iter().any(|x| x == WRAPPER_RUNTIME) => {}
                    Ok(_) => {
                        return Support::none(format!(
                            "the engine has no {WRAPPER_RUNTIME} runtime registered"
                        ));
                    }
                    Err(e) => return Support::none(e.to_string()),
                }
                match self.helper().probe().await {
                    Ok(s) => {
                        if let Err(why) = &s.memory {
                            tracing::info!(why, "gVisor memory checkpoints are off on this engine");
                        }
                        s
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "the engine's cua-runsc helper failed; gVisor memory checkpoints are off");
                        Support::none(e.to_string())
                    }
                }
            })
            .await
    }

    /// The engine's privileged helper ([`Helper`]).
    pub fn helper(&self) -> Helper {
        Helper::new(self.docker.clone())
    }

    /// The engine directory of checkpoint `what` (`ckpt-<name>`,
    /// `fork-<name>`, `golden-<key>`) of this cua home.
    pub(crate) fn snap_dir(sup: &Support, what: &str) -> String {
        format!("{}/{}/{what}", sup.store, super::home_tag())
    }

    /// Whether `i` runs under the wrapper (and so can be checkpointed with
    /// memory).
    pub(crate) fn under_wrapper(i: &bollard::models::ContainerInspectResponse) -> bool {
        i.host_config.as_ref().and_then(|h| h.runtime.as_deref()) == Some(WRAPPER_RUNTIME)
    }

    /// Checkpoints running container `i` (memory and root overlay) into the
    /// engine directory `what` and describes it.
    pub(crate) async fn mem_checkpoint(
        &self,
        name: &str,
        i: &bollard::models::ContainerInspectResponse,
        what: &str,
    ) -> Result<SnapRecord> {
        let sup = self.support().await.clone();
        sup.memory.clone().map_err(VmmError::other)?;
        let id =
            i.id.clone()
                .ok_or_else(|| VmmError::NotFound(name.into()))?;
        let dir = Self::snap_dir(&sup, what);
        let started = std::time::Instant::now();
        self.helper().checkpoint(&id, &dir).await?;
        tracing::info!(
            container = name,
            ms = started.elapsed().as_millis() as u64,
            "memory checkpoint"
        );
        let cfg = i.config.clone().unwrap_or_default();
        let hc = i.host_config.clone().unwrap_or_default();
        let mut env = cfg.env.clone().unwrap_or_default();
        // A Space claimed from a warm pool still carries the pool secret in
        // its container environment; its cua-spacesd holds the Space's own
        // token, which the claim stored in the token file. The restore must
        // present that one.
        if cfg
            .labels
            .as_ref()
            .is_some_and(|l| l.contains_key(super::LABEL_POOL))
        {
            let req = crate::exec::ExecRequest {
                user: Some("0".into()),
                ..crate::exec::ExecRequest::sh("cat /etc/cua/env-token")
                    .timeout(std::time::Duration::from_secs(20))
            };
            let held = match crate::exec::GuestExec::exec(&self.exec_handle(&id), req).await {
                Ok(out) if out.exit_code == 0 => {
                    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
                }
                _ => None,
            }
            .filter(|t| !t.is_empty());
            if let Some(token) = held {
                let key = TOKEN_KEYS
                    .iter()
                    .find(|k| env.iter().any(|kv| kv.starts_with(&format!("{k}="))))
                    .unwrap_or(&TOKEN_KEYS[0]);
                env = merge_env(&env, &BTreeMap::from([(key.to_string(), token)]));
            }
        }
        Ok(SnapRecord {
            name: what.to_string(),
            dir,
            engine: self.endpoint.uri.clone(),
            image_id: i.image.clone().unwrap_or_default(),
            env,
            entrypoint: cfg.entrypoint,
            cmd: cfg.cmd,
            working_dir: cfg.working_dir,
            user: cfg.user,
            ports: Self::published(i),
            cpus: (hc.nano_cpus.unwrap_or(0) / 1_000_000_000).max(1) as u32,
            memory_mb: (hc.memory.unwrap_or(0) / (1024 * 1024)).max(256) as u64,
            mounts: mounts_of_binds(hc.binds.as_deref().unwrap_or_default()),
            created: host::now_secs(),
        })
    }

    /// Creates (stopped) container `name` that restores `rec` when started.
    pub(crate) async fn create_restoring(
        &self,
        name: &str,
        rec: &SnapRecord,
        labels: std::collections::HashMap<String, String>,
    ) -> Result<()> {
        let mut spec = rec.start_spec(name);
        spec.container_runtime = Some("runsc".into());
        let _ = self
            .create(
                name,
                &rec.image_id,
                &spec,
                labels,
                None,
                Some(&rec.dir),
                super::CreateEgress::Existing { resolv_key: None },
            )
            .await?;
        Ok(())
    }

    /// The golden checkpoint that serves `spec` (a fresh start of `reference`),
    /// or `None` when warm starts do not apply to it.
    pub(crate) async fn golden_plan(
        &self,
        spec: &StartSpec,
        reference: &str,
    ) -> Option<GoldenPlan> {
        if !self.cfg.warm
            || !spec.sidecars.is_empty()
            || spec.gpu.is_some()
            || spec.restrict_network
            // An injected cua-spacesd starts cold: its upload is part of the
            // create, which a restore does not run.
            || spec.inject_spacesd.is_some()
            // A checkpoint restores its own mounts, never this start's.
            || !spec.mounts.is_empty()
            || self.group_runtime(spec).await.ok()? != "runsc"
            // A Space that keeps its files starts on plain runsc, with no
            // golden memory to restore.
            || self.keeps_files(spec).await
        {
            return None;
        }
        let sup = self.support().await;
        if !sup.ok() {
            return None;
        }
        // Ready = a TCP listener: the probes', else cua-spacesd's.
        let mut probe_ports = Vec::new();
        for p in &spec.probes {
            match p {
                crate::Probe::Tcp { port } => probe_ports.push(*port),
                _ => return None,
            }
        }
        let ready_port = match probe_ports.first() {
            Some(p) => *p,
            None if spec.ports.contains(&SPACESD_PORT)
                && TOKEN_KEYS.iter().any(|k| spec.env.contains_key(*k)) =>
            {
                SPACESD_PORT
            }
            None => return None,
        };
        let image_id = self.docker.inspect_image(reference).await.ok()?.id?;
        let key = golden_key(
            &image_id,
            spec.cpus,
            spec.memory_mb,
            &spec.ports,
            &probe_ports,
            &spec.env,
            spec.command.as_ref(),
            &sup.runsc,
        );
        let record = read_record("golden", &format!("golden-{key}"))
            .filter(|r| r.engine == self.endpoint.uri && r.image_id == image_id);
        Some(GoldenPlan {
            key,
            image_id,
            ready_port,
            record,
        })
    }

    /// Drops a golden checkpoint (its record and its directory).
    pub(crate) async fn drop_golden(&self, rec: &SnapRecord) {
        remove_record("golden", &rec.name);
        let _ = self.helper().remove(&[&rec.dir]).await;
    }

    /// Records the golden checkpoint of `plan` in the background: a
    /// container of `spec`'s configuration holding a throwaway token is
    /// booted to readiness, checkpointed and removed. One per key at a time.
    pub(crate) async fn spawn_golden(&self, spec: &StartSpec, reference: &str, plan: GoldenPlan) {
        {
            if NO_GOLDEN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&plan.key)
            {
                return;
            }
            let mut b = BUILDING.lock().unwrap_or_else(|e| e.into_inner());
            if b.contains(&plan.key) {
                return;
            }
            b.push(plan.key.clone());
        }
        let sup = self.support().await.clone();
        let engine_cpus = self.engine_cpus().await;
        let job = GoldenJob {
            docker: self.docker.clone(),
            engine: self.endpoint.uri.clone(),
            dir: Self::snap_dir(&sup, &format!("golden-{}", plan.key)),
            reference: reference.to_string(),
            spec: spec.clone(),
            plan,
            engine_cpus,
        };
        tokio::spawn(async move {
            let key = job.plan.key.clone();
            let started = std::time::Instant::now();
            match job.run().await {
                Ok(()) => tracing::info!(
                    key,
                    ms = started.elapsed().as_millis() as u64,
                    "recorded a golden gVisor checkpoint"
                ),
                Err(e) => {
                    tracing::warn!(key, error = %e, "could not record a golden gVisor checkpoint")
                }
            }
            BUILDING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|k| k != &key);
        });
    }
}

/// One golden recording ([`super::ContainerRuntime::spawn_golden`]).
struct GoldenJob {
    docker: Docker,
    engine: String,
    dir: String,
    reference: String,
    spec: StartSpec,
    plan: GoldenPlan,
    engine_cpus: i64,
}

impl GoldenJob {
    async fn run(self) -> Result<()> {
        let name = format!("cua-golden-{}", self.plan.key);
        self.remove_stale(&name).await?;
        let id = self.create(&name).await?;
        let r = self.record(&id).await;
        if let Err(e) = self.remove(&id).await {
            tracing::warn!(container = name, error = %e, "could not remove a golden container");
        }
        let rec = r?;
        write_record("golden", &rec)?;
        // Keep the newest few of this home's golden checkpoints.
        let mine: Vec<SnapRecord> = records("golden");
        if mine.len() > MAX_GOLDEN {
            let helper = Helper::new(self.docker.clone());
            for old in &mine[..mine.len() - MAX_GOLDEN] {
                remove_record("golden", &old.name);
                if old.engine == self.engine {
                    let _ = helper.remove(&[&old.dir]).await;
                }
            }
        }
        Ok(())
    }

    /// Removes container `id` and its anonymous volumes; one that is gone is fine.
    async fn remove(&self, id: &str) -> Result<()> {
        let opts = bollard::query_parameters::RemoveContainerOptions {
            force: true,
            v: true,
            ..Default::default()
        };
        match self.docker.remove_container(id, Some(opts)).await {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(engine_err(e)),
        }
    }

    /// Removes the golden container `name` an interrupted recording of this
    /// cua home left. Any other container of that name is left alone (another
    /// home may be recording the same configuration right now).
    async fn remove_stale(&self, name: &str) -> Result<()> {
        let i = match self.docker.inspect_container(name, None).await {
            Ok(i) => i,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(engine_err(e)),
        };
        match owned_golden_id(name, &super::home_tag(), &i) {
            Some(id) => self.remove(id).await,
            None => Err(VmmError::AlreadyExists(name.to_string())),
        }
    }

    /// Creates the golden container `name` and returns its id.
    async fn create(&self, name: &str) -> Result<String> {
        // The golden container's token: random, used by nothing but the
        // restore that rotates it away at once.
        let secret = random_hex(24);
        let mut spec = self.spec.clone();
        spec.name = name.to_string();
        spec.ports.clear();
        for k in TOKEN_KEYS {
            if let Some(v) = spec.env.get_mut(k) {
                *v = secret.clone();
            }
        }
        let mut body = super::create_body(
            name,
            &self.reference,
            &spec,
            Default::default(),
            WRAPPER_RUNTIME.to_string(),
        );
        // Not a sandbox: `list` and the disk view skip it. Set on the body,
        // which labels everything it makes a sandbox.
        if let Some(l) = body.labels.as_mut() {
            l.remove(super::LABEL_BACKEND);
            l.remove(LABEL_SANDBOX);
            l.insert(LABEL_KIND.to_string(), "golden".to_string());
        }
        if let Some(hc) = body.host_config.as_mut() {
            hc.nano_cpus = hc
                .nano_cpus
                .map(|n| super::cap_nano_cpus(n, self.engine_cpus));
        }
        let made = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(name.to_string()),
                    platform: String::new(),
                }),
                body,
            )
            .await
            .map_err(engine_err)?;
        super::created_id(name, made)
    }

    /// Boots golden container `id` to readiness and checkpoints it.
    async fn record(&self, id: &str) -> Result<SnapRecord> {
        self.docker
            .start_container(id, None)
            .await
            .map_err(engine_err)?;
        // Ready: the port listens inside the container.
        let deadline =
            tokio::time::Instant::now() + self.spec.ready_timeout.min(Duration::from_secs(180));
        let exec = super::DockerExec {
            docker: self.docker.clone(),
            container: id.to_string(),
        };
        loop {
            let out = crate::exec::GuestExec::exec(
                &exec,
                crate::exec::ExecRequest::sh("cat /proc/net/tcp /proc/net/tcp6 2>/dev/null")
                    .timeout(Duration::from_secs(5)),
            )
            .await;
            if let Ok(o) = out
                && crate::probe::proc_net_listens(
                    &String::from_utf8_lossy(&o.stdout),
                    self.plan.ready_port,
                ) == Some(true)
            {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(VmmError::other("the golden container never became ready"));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        // Every Space restored from it would share its cua-spacesd's
        // per-machine secrets unless that cua-spacesd renews them.
        let info = crate::exec::GuestExec::exec(
            &exec,
            crate::exec::ExecRequest {
                user: Some("0".into()),
                ..crate::exec::ExecRequest::sh(crate::identity_gate::BUILD_INFO_SCRIPT)
                    .timeout(Duration::from_secs(10))
            },
        )
        .await
        .ok()
        .and_then(|o| crate::identity_gate::revision_in(&String::from_utf8_lossy(&o.stdout)));
        if !crate::identity_gate::renews_identity(info) {
            NO_GOLDEN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(self.plan.key.clone());
            return Err(VmmError::other(format!(
                "this image's cua-spacesd (protocol revision {}) cannot become a new machine, \
                 so its Spaces start cold rather than share one snapshot's keys",
                info.map_or("unknown".to_string(), |r| r.to_string())
            )));
        }
        tokio::time::sleep(GOLDEN_SETTLE).await;
        let i = self
            .docker
            .inspect_container(id, None)
            .await
            .map_err(engine_err)?;
        Helper::new(self.docker.clone())
            .checkpoint(id, &self.dir)
            .await?;
        let mounts = mounts_of_binds(
            i.host_config
                .as_ref()
                .and_then(|h| h.binds.as_deref())
                .unwrap_or_default(),
        );
        let cfg = i.config.unwrap_or_default();
        Ok(SnapRecord {
            name: format!("golden-{}", self.plan.key),
            dir: self.dir.clone(),
            engine: self.engine.clone(),
            image_id: self.plan.image_id.clone(),
            env: cfg.env.unwrap_or_default(),
            entrypoint: cfg.entrypoint,
            cmd: cfg.cmd,
            working_dir: cfg.working_dir,
            user: cfg.user,
            ports: self.spec.ports.clone(),
            cpus: self.spec.cpus,
            memory_mb: self.spec.memory_mb,
            mounts,
            created: host::now_secs(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// gVisor refuses to restore into a container whose mounts differ from the
    /// checkpoint's, so a fork must be created with the source's (the repo
    /// cache every Space gets, a Space's own mounts), and never the Space's
    /// own resolv.conf, which each container binds for itself.
    #[test]
    fn a_checkpoint_remembers_the_sources_mounts_and_a_fork_gets_them() {
        let binds = vec![
            "/home/u/.cua/job-cache/repos:/cua/repo-cache:ro".to_string(),
            "/var/lib/cua/resolv/src.conf:/etc/resolv.conf".to_string(),
            "/data/in:/mnt/in".to_string(),
            "/data/out:/mnt/out:rw".to_string(),
            "not-a-bind".to_string(),
        ];
        let mounts = mounts_of_binds(&binds);
        assert_eq!(
            mounts,
            vec![
                crate::Mount {
                    host: "/home/u/.cua/job-cache/repos".into(),
                    guest: "/cua/repo-cache".into(),
                    read_only: true
                },
                crate::Mount {
                    host: "/data/in".into(),
                    guest: "/mnt/in".into(),
                    read_only: false
                },
                crate::Mount {
                    host: "/data/out".into(),
                    guest: "/mnt/out".into(),
                    read_only: false
                },
            ]
        );
        let rec = SnapRecord {
            name: "ck".into(),
            dir: "/d".into(),
            engine: "unix:///x".into(),
            image_id: "sha256:1".into(),
            env: vec![],
            entrypoint: None,
            cmd: None,
            working_dir: None,
            user: None,
            ports: vec![],
            cpus: 2,
            memory_mb: 2048,
            mounts: mounts.clone(),
            created: 0,
        };
        assert_eq!(rec.start_spec("fork").mounts, mounts);
        // A record from before the field has none, and still reads.
        let mut v = serde_json::to_value(&rec).unwrap();
        v.as_object_mut().unwrap().remove("mounts");
        let old: SnapRecord = serde_json::from_value(v).unwrap();
        assert!(old.mounts.is_empty());
    }

    #[test]
    fn info_parses_and_refuses_pac() {
        let ok = parse_info(&format!(
            "version={WRAPPER_VERSION}\nstore=/var/lib/docker/cua-runsc\npac=0\narch=x86_64\nrunsc=runsc version release-20260921.0\n"
        ));
        assert!(ok.ok());
        assert_eq!(ok.store, "/var/lib/docker/cua-runsc");
        assert_eq!(ok.runsc, "runsc version release-20260921.0");
        let pac = parse_info(&format!(
            "version={WRAPPER_VERSION}\nstore=/s\npac=1\narch=aarch64\n"
        ));
        assert!(pac.memory.unwrap_err().contains("arm64.nopauth"));
        let old = parse_info("version=0\nstore=/s\npac=0\n");
        assert!(old.memory.unwrap_err().contains("is needed"));
    }

    #[test]
    fn the_built_in_runtime_registers_the_wrapper() {
        let y = crate::managed::profile_yaml("aarch64", 4, 4);
        assert!(y.contains(&format!(
            "    {WRAPPER_RUNTIME}:\n      path: {WRAPPER_PATH}\n"
        )));
    }

    #[test]
    fn tokens_and_env_merge() {
        let env = vec![
            "A=1".to_string(),
            "CUA_ENV_TOKEN=old".to_string(),
            "B=x=y".to_string(),
        ];
        assert_eq!(token_of(&env).as_deref(), Some("old"));
        let over: BTreeMap<String, String> =
            [("CUA_ENV_TOKEN".to_string(), "new".to_string())].into();
        let m = merge_env(&env, &over);
        assert_eq!(m, vec!["A=1", "B=x=y", "CUA_ENV_TOKEN=new"]);
        assert_eq!(token_of(&m).as_deref(), Some("new"));
    }

    #[test]
    fn golden_key_ignores_the_token_and_the_order() {
        let mut env: BTreeMap<String, String> = [("A".to_string(), "1".to_string())].into();
        let k1 = golden_key("sha256:x", 2, 2048, &[3211, 80], &[3211], &env, None, "r1");
        env.insert("CUA_ENV_TOKEN".into(), "t".into());
        let k2 = golden_key("sha256:x", 2, 2048, &[80, 3211], &[3211], &env, None, "r1");
        assert_eq!(k1, k2);
        assert_ne!(
            k1,
            golden_key("sha256:y", 2, 2048, &[80, 3211], &[3211], &env, None, "r1")
        );
        assert_ne!(
            k1,
            golden_key("sha256:x", 2, 4096, &[80, 3211], &[3211], &env, None, "r1")
        );
        assert_ne!(
            k1,
            golden_key("sha256:x", 2, 2048, &[80, 3211], &[3211], &env, None, "r2")
        );
        env.insert("B".into(), "2".into());
        assert_ne!(
            k1,
            golden_key("sha256:x", 2, 2048, &[80, 3211], &[3211], &env, None, "r1")
        );
    }

    fn parse_helper_tar() -> BTreeMap<String, (tar::EntryType, Option<String>)> {
        let raw = helper_tar().unwrap();
        let mut archive = tar::Archive::new(&raw[..]);
        let mut entries = BTreeMap::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry
                .path()
                .unwrap()
                .to_string_lossy()
                .trim_end_matches('/')
                .to_string();
            let kind = entry.header().entry_type();
            let link = entry
                .link_name()
                .unwrap()
                .map(|p| p.to_string_lossy().into_owned());
            entries.insert(path, (kind, link));
        }
        entries
    }

    #[test]
    fn helper_image_exposes_host_trees_without_assuming_merged_usr() {
        let entries = parse_helper_tar();
        for dir in ["host", "proc", "sys", "dev", "etc", "tmp", "run"] {
            assert_eq!(
                entries.get(dir),
                Some(&(tar::EntryType::Directory, None)),
                "{dir} must be a real directory so runtime mounts never touch /host/{dir}"
            );
        }
        for (link, target) in [
            ("bin", "host/bin"),
            ("sbin", "host/sbin"),
            ("usr", "host/usr"),
            ("lib", "host/lib"),
            ("lib64", "host/lib64"),
        ] {
            assert_eq!(
                entries.get(link),
                Some(&(tar::EntryType::Symlink, Some(target.to_string()))),
                "{link} must symlink to {target}"
            );
        }
        assert_eq!(entries.len(), 12, "unexpected tar entries: {entries:?}");
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum FakeNode {
        Dir,
        File,
        Symlink(String),
    }

    /// Resolves `path` anchored at `/` (matching Linux path resolution after
    /// `pivot_root`), returning the canonical path and final node when it exists.
    fn resolve_in_root(
        fs: &BTreeMap<String, FakeNode>,
        path: &str,
    ) -> std::result::Result<Option<(String, FakeNode)>, &'static str> {
        let mut stack: Vec<String> = Vec::new();
        let mut pending: std::collections::VecDeque<String> = path
            .split('/')
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .collect();
        let mut symlinks = 0usize;
        while let Some(comp) = pending.pop_front() {
            if comp == "." {
                continue;
            }
            if comp == ".." {
                stack.pop();
                continue;
            }
            stack.push(comp);
            let cur = format!("/{}", stack.join("/"));
            match fs.get(&cur) {
                Some(FakeNode::Symlink(target)) => {
                    symlinks += 1;
                    if symlinks > 40 {
                        return Err("ELOOP");
                    }
                    stack.pop();
                    if target.starts_with('/') {
                        stack.clear();
                    }
                    let parts: Vec<String> = target
                        .split('/')
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                    for part in parts.into_iter().rev() {
                        pending.push_front(part);
                    }
                }
                Some(FakeNode::Dir) => {}
                Some(FakeNode::File) => {
                    if !pending.is_empty() {
                        return Ok(None);
                    }
                }
                None => return Ok(None),
            }
        }
        let final_path = format!("/{}", stack.join("/"));
        Ok(fs.get(&final_path).cloned().map(|n| (final_path, n)))
    }

    fn mount_host_into_helper(host_entries: &[(&str, FakeNode)]) -> BTreeMap<String, FakeNode> {
        let mut fs = BTreeMap::new();
        for (name, (kind, link)) in parse_helper_tar() {
            let node = match kind {
                tar::EntryType::Directory => FakeNode::Dir,
                tar::EntryType::Symlink => FakeNode::Symlink(link.unwrap()),
                other => panic!("unexpected entry type {other:?} for {name}"),
            };
            fs.insert(format!("/{name}"), node);
        }
        for (path, node) in host_entries {
            let rel = path.trim_start_matches('/');
            let mut prefix = String::from("/host");
            let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty()).collect();
            for dir in &parts[..parts.len().saturating_sub(1)] {
                prefix.push('/');
                prefix.push_str(dir);
                fs.entry(prefix.clone()).or_insert(FakeNode::Dir);
            }
            fs.insert(format!("/host/{rel}"), node.clone());
        }
        fs
    }

    fn look_path(fs: &BTreeMap<String, FakeNode>, name: &str) -> Option<String> {
        let path_val = HELPER_PATH_ENV.strip_prefix("PATH=").unwrap();
        for dir in path_val.split(':') {
            let candidate = format!("{dir}/{name}");
            if let Ok(Some((resolved, FakeNode::File))) = resolve_in_root(fs, &candidate) {
                return Some(resolved);
            }
        }
        None
    }

    #[test]
    fn helper_image_layout_resolves_split_and_merged_usr_trees() {
        // Split-/usr (OrbStack / Alpine arm64, no /lib64): sleep and sh live in
        // /bin as absolute symlinks to /bin/busybox; chroot uses a relative link.
        let orbstack = mount_host_into_helper(&[
            ("/bin/busybox", FakeNode::File),
            ("/bin/sh", FakeNode::Symlink("/bin/busybox".into())),
            ("/bin/sleep", FakeNode::Symlink("/bin/busybox".into())),
            (
                "/usr/sbin/chroot",
                FakeNode::Symlink("../../bin/busybox".into()),
            ),
            ("/usr/bin/test", FakeNode::Symlink("/bin/busybox".into())),
            ("/lib/ld-musl-aarch64.so.1", FakeNode::File),
        ]);
        assert_eq!(
            resolve_in_root(&orbstack, "/usr/bin/sleep"),
            Ok(None),
            "split-/usr fixture must not have /usr/bin/sleep"
        );
        for tool in ["sh", "sleep", "chroot", "test"] {
            assert_eq!(
                look_path(&orbstack, tool).as_deref(),
                Some("/host/bin/busybox"),
                "failed to resolve {tool} on split-/usr"
            );
        }
        assert_eq!(
            resolve_in_root(&orbstack, "/lib/ld-musl-aarch64.so.1"),
            Ok(Some((
                "/host/lib/ld-musl-aarch64.so.1".into(),
                FakeNode::File
            )))
        );
        assert_eq!(resolve_in_root(&orbstack, "/lib64"), Ok(None));

        // Merged-/usr with relative symlinks (Ubuntu 24.04 / Debian / Fedora x86_64).
        let ubuntu_rel = mount_host_into_helper(&[
            ("/bin", FakeNode::Symlink("usr/bin".into())),
            ("/sbin", FakeNode::Symlink("usr/sbin".into())),
            ("/lib", FakeNode::Symlink("usr/lib".into())),
            ("/lib64", FakeNode::Symlink("usr/lib64".into())),
            ("/usr/bin/dash", FakeNode::File),
            ("/usr/bin/sh", FakeNode::Symlink("dash".into())),
            ("/usr/bin/sleep", FakeNode::File),
            ("/usr/sbin/chroot", FakeNode::File),
            ("/usr/lib64/ld-linux-x86-64.so.2", FakeNode::File),
        ]);
        assert_eq!(
            look_path(&ubuntu_rel, "sh").as_deref(),
            Some("/host/usr/bin/dash")
        );
        assert_eq!(
            look_path(&ubuntu_rel, "sleep").as_deref(),
            Some("/host/usr/bin/sleep")
        );
        assert_eq!(
            look_path(&ubuntu_rel, "chroot").as_deref(),
            Some("/host/usr/sbin/chroot")
        );
        assert_eq!(
            resolve_in_root(&ubuntu_rel, "/lib64/ld-linux-x86-64.so.2"),
            Ok(Some((
                "/host/usr/lib64/ld-linux-x86-64.so.2".into(),
                FakeNode::File
            )))
        );

        // Merged-/usr with absolute symlinks and uutils chroot in /usr/bin (arm64, no /lib64).
        let merged_abs = mount_host_into_helper(&[
            ("/bin", FakeNode::Symlink("/usr/bin".into())),
            ("/sbin", FakeNode::Symlink("/usr/sbin".into())),
            ("/lib", FakeNode::Symlink("/usr/lib".into())),
            ("/usr/bin/sh", FakeNode::File),
            ("/usr/bin/sleep", FakeNode::File),
            ("/usr/bin/chroot", FakeNode::File),
            ("/usr/lib/ld-linux-aarch64.so.1", FakeNode::File),
        ]);
        assert_eq!(
            look_path(&merged_abs, "sh").as_deref(),
            Some("/host/usr/bin/sh")
        );
        assert_eq!(
            look_path(&merged_abs, "sleep").as_deref(),
            Some("/host/usr/bin/sleep")
        );
        assert_eq!(
            look_path(&merged_abs, "chroot").as_deref(),
            Some("/host/usr/bin/chroot")
        );
        assert_eq!(
            resolve_in_root(&merged_abs, "/lib/ld-linux-aarch64.so.1"),
            Ok(Some((
                "/host/usr/lib/ld-linux-aarch64.so.1".into(),
                FakeNode::File
            )))
        );

        // Split-/usr glibc x86_64 (chroot in /sbin, loader in /lib64).
        let split_glibc = mount_host_into_helper(&[
            ("/bin/sh", FakeNode::File),
            ("/bin/sleep", FakeNode::File),
            ("/sbin/chroot", FakeNode::File),
            ("/lib/x86_64-linux-gnu/libc.so.6", FakeNode::File),
            ("/lib64/ld-linux-x86-64.so.2", FakeNode::File),
        ]);
        assert_eq!(
            look_path(&split_glibc, "sh").as_deref(),
            Some("/host/bin/sh")
        );
        assert_eq!(
            look_path(&split_glibc, "sleep").as_deref(),
            Some("/host/bin/sleep")
        );
        assert_eq!(
            look_path(&split_glibc, "chroot").as_deref(),
            Some("/host/sbin/chroot")
        );
        assert_eq!(
            resolve_in_root(&split_glibc, "/lib64/ld-linux-x86-64.so.2"),
            Ok(Some((
                "/host/lib64/ld-linux-x86-64.so.2".into(),
                FakeNode::File
            )))
        );
    }

    #[test]
    fn helper_body_and_exec_use_host_root_and_path() {
        let body = helper_body();
        assert_eq!(body.image.as_deref(), Some(HELPER_IMAGE));
        assert_ne!(HELPER_IMAGE, "cua-vmm/helper:1");
        assert_eq!(
            body.entrypoint.as_deref(),
            Some(
                [
                    "sh".to_string(),
                    "-c".to_string(),
                    HELPER_IDLE_SCRIPT.to_string()
                ]
                .as_slice()
            )
        );
        assert!(!HELPER_IDLE_SCRIPT.contains("/usr/bin/sleep"));
        assert!(!HELPER_IDLE_SCRIPT.contains("infinity"));
        assert_eq!(body.cmd, None);
        assert_eq!(body.env, Some(vec![HELPER_PATH_ENV.to_string()]));
        let labels = body.labels.unwrap();
        assert_eq!(labels.get(LABEL_MANAGED).map(String::as_str), Some("true"));
        assert_eq!(labels.get(LABEL_KIND).map(String::as_str), Some("helper"));
        assert!(labels.contains_key(LABEL_CREATED));
        assert!(labels.contains_key(LABEL_HOME));
        let hc = body.host_config.unwrap();
        assert_eq!(hc.runtime.as_deref(), Some("runc"));
        assert_eq!(hc.privileged, Some(true));
        assert_eq!(hc.pid_mode.as_deref(), Some("host"));
        assert_eq!(hc.network_mode.as_deref(), Some("none"));
        assert_eq!(hc.binds, Some(vec!["/:/host".to_string()]));
        assert_eq!(hc.memory, Some(256 * 1024 * 1024));

        let exec = helper_exec_options(&["nsenter", "-t", "1", "-n", "--", "sh", "-c", "true"]);
        assert_eq!(
            exec.cmd.unwrap(),
            vec![
                "chroot", "/host", "nsenter", "-t", "1", "-n", "--", "sh", "-c", "true"
            ]
        );
        assert_eq!(exec.env, Some(vec![HELPER_PATH_ENV.to_string()]));
        assert_eq!(exec.attach_stdout, Some(true));
        assert_eq!(exec.attach_stderr, Some(true));
    }

    fn current_helper_inspect_json(id: &str, running: bool, paused: bool) -> serde_json::Value {
        serde_json::json!({
            "Id": id,
            "State": {
                "Running": running,
                "Paused": paused,
                "Restarting": false,
                "Status": if paused { "paused" } else if running { "running" } else { "exited" }
            },
            "Config": {
                "Image": HELPER_IMAGE,
                "Entrypoint": helper_entrypoint(),
                "Cmd": null,
                "Env": [HELPER_PATH_ENV, "HOSTNAME=helper"],
                "Labels": {
                    LABEL_MANAGED: "true",
                    LABEL_KIND: "helper",
                    LABEL_HOME: "other-home-tag"
                }
            },
            "HostConfig": {
                "Runtime": "runc",
                "Privileged": true,
                "PidMode": "host",
                "NetworkMode": "none",
                "Binds": ["/:/host"],
                "Memory": 0
            }
        })
    }

    fn legacy_helper_inspect_json(id: &str, running: bool) -> serde_json::Value {
        serde_json::json!({
            "Id": id,
            "State": {
                "Running": running,
                "Paused": false,
                "Restarting": false,
                "Status": if running { "running" } else { "created" }
            },
            "Config": {
                "Image": "cua-vmm/helper:1",
                "Entrypoint": ["/usr/bin/sleep", "infinity"],
                "Env": ["HOSTNAME=helper"],
                "Labels": {
                    LABEL_MANAGED: "true",
                    LABEL_KIND: "helper",
                    LABEL_HOME: "deadbeef1234"
                }
            },
            "HostConfig": {
                "Runtime": "runc",
                "Privileged": true,
                "PidMode": "host",
                "NetworkMode": "none",
                "Binds": ["/usr:/usr:ro", "/:/host"],
                "Memory": 268435456
            }
        })
    }

    fn inspect_from(v: serde_json::Value) -> bollard::models::ContainerInspectResponse {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn helper_matches_accepts_current_and_rejects_stale_configs() {
        assert!(helper_matches(&inspect_from(current_helper_inspect_json(
            "ok", true, false
        ))));

        // Empty Cmd vec, Podman localhost/ prefix, and expanded rw bind options.
        let mut podman = current_helper_inspect_json("pod", true, false);
        podman["Config"]["Cmd"] = serde_json::json!([]);
        podman["Config"]["Image"] = serde_json::json!(format!("localhost/{HELPER_IMAGE}"));
        podman["HostConfig"]["Binds"] = serde_json::json!(["/:/host:rw,rprivate,rbind"]);
        assert!(helper_matches(&inspect_from(podman)));

        // Legacy cua-vmm/helper:1.
        assert!(!helper_matches(&inspect_from(legacy_helper_inspect_json(
            "old", false
        ))));
        assert!(!helper_matches(&inspect_from(legacy_helper_inspect_json(
            "old", true
        ))));

        type Mutation = (&'static str, fn(&mut serde_json::Value));
        let mutations: [Mutation; 13] = [
            ("old image", |v| {
                v["Config"]["Image"] = serde_json::json!("cua-vmm/helper:1");
            }),
            ("untagged digest", |v| {
                v["Config"]["Image"] = serde_json::json!("sha256:abc123");
            }),
            ("old entrypoint", |v| {
                v["Config"]["Entrypoint"] = serde_json::json!(["/usr/bin/sleep", "infinity"]);
            }),
            ("non-empty cmd", |v| {
                v["Config"]["Cmd"] = serde_json::json!(["extra"]);
            }),
            ("missing PATH", |v| {
                v["Config"]["Env"] = serde_json::json!(["HOSTNAME=helper"]);
            }),
            ("legacy binds", |v| {
                v["HostConfig"]["Binds"] = serde_json::json!(["/usr:/usr:ro", "/:/host"]);
            }),
            ("read-only host bind", |v| {
                v["HostConfig"]["Binds"] = serde_json::json!(["/:/host:ro,rprivate"]);
            }),
            ("wrong runtime", |v| {
                v["HostConfig"]["Runtime"] = serde_json::json!("runsc");
            }),
            ("not privileged", |v| {
                v["HostConfig"]["Privileged"] = serde_json::json!(false);
            }),
            ("wrong pid mode", |v| {
                v["HostConfig"]["PidMode"] = serde_json::json!("");
            }),
            ("wrong network mode", |v| {
                v["HostConfig"]["NetworkMode"] = serde_json::json!("bridge");
            }),
            ("wrong kind label", |v| {
                v["Config"]["Labels"][LABEL_KIND] = serde_json::json!("sandbox");
            }),
            ("missing managed label", |v| {
                v["Config"]["Labels"].as_object_mut().unwrap().clear();
            }),
        ];
        for (label, mutate) in mutations {
            let mut v = current_helper_inspect_json("m", true, false);
            mutate(&mut v);
            assert!(
                !helper_matches(&inspect_from(v)),
                "expected mismatch for {label}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn helper_idle_script_exits_on_sigterm_and_when_sleep_missing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join("keep");
        let arg_file = dir.path().join("arg");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(&sentinel, b"1").unwrap();
        let fake_sleep = bin.join("sleep");
        std::fs::write(
            &fake_sleep,
            format!(
                "#!/bin/sh\nprintf '%s' \"$1\" > '{}'\nn=0\nwhile [ -f '{}' ] && [ \"$n\" -lt 200 ]; do /bin/sleep 0.05; n=$((n + 1)); done\n",
                arg_file.display(),
                sentinel.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_sleep, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", HELPER_IDLE_SCRIPT])
            .env_clear()
            .env("PATH", &bin)
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while !arg_file.exists() && start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&arg_file).unwrap(), "3600");
        assert!(child.try_wait().unwrap().is_none());

        let pid = i32::try_from(child.id()).unwrap();
        assert!(pid > 1);
        // SAFETY: `pid` is the live direct child spawned above.
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);

        let wait_start = std::time::Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            if wait_start.elapsed() >= Duration::from_secs(3) {
                let _ = child.kill();
                let _ = std::fs::remove_file(&sentinel);
                panic!("helper idle script did not exit promptly on SIGTERM");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = std::fs::remove_file(&sentinel);
        assert_eq!(
            status.code(),
            Some(0),
            "expected clean exit 0, got {status}"
        );

        // Without `sleep` on PATH the script must exit non-zero instead of spinning.
        let empty = dir.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", HELPER_IDLE_SCRIPT])
            .env_clear()
            .env("PATH", &empty)
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected failure when sleep missing");
    }

    #[derive(Clone, Debug)]
    struct RecordedReq {
        method: String,
        target: String,
        body: Vec<u8>,
    }

    async fn spawn_fake_docker<F>(
        handler: F,
    ) -> (Docker, std::sync::Arc<std::sync::Mutex<Vec<RecordedReq>>>)
    where
        F: Fn(&RecordedReq) -> (u16, String, Vec<u8>) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log_task = log.clone();
        let handler = std::sync::Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let log = log_task.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end = loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or_default();
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let mut content_len = 0usize;
                    let mut chunked = false;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            } else if k.eq_ignore_ascii_case("transfer-encoding")
                                && v.to_ascii_lowercase().contains("chunked")
                            {
                                chunked = true;
                            }
                        }
                    }
                    let mut rest = buf[header_end..].to_vec();
                    let body = if chunked {
                        let mut decoded = Vec::new();
                        loop {
                            let Some(crlf) = rest.windows(2).position(|w| w == b"\r\n") else {
                                let n = sock.read(&mut tmp).await.unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                rest.extend_from_slice(&tmp[..n]);
                                continue;
                            };
                            let sz_str = String::from_utf8_lossy(&rest[..crlf]);
                            let sz = usize::from_str_radix(
                                sz_str.split(';').next().unwrap_or("0").trim(),
                                16,
                            )
                            .unwrap_or(0);
                            while rest.len() < crlf + 2 + sz + 2 {
                                let n = sock.read(&mut tmp).await.unwrap_or(0);
                                if n == 0 {
                                    break;
                                }
                                rest.extend_from_slice(&tmp[..n]);
                            }
                            if sz == 0 {
                                break;
                            }
                            decoded.extend_from_slice(&rest[crlf + 2..crlf + 2 + sz]);
                            rest.drain(..crlf + 2 + sz + 2);
                        }
                        decoded
                    } else {
                        while rest.len() < content_len {
                            let n = sock.read(&mut tmp).await.unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            rest.extend_from_slice(&tmp[..n]);
                        }
                        rest.truncate(content_len);
                        rest
                    };
                    let req = RecordedReq {
                        method,
                        target,
                        body,
                    };
                    let (status, content_type, resp_body) = handler(&req);
                    log.lock().unwrap().push(req);
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let docker =
            Docker::connect_with_http(&format!("http://{addr}"), 10, bollard::API_DEFAULT_VERSION)
                .unwrap();
        (docker, log)
    }

    fn strip_api_version(target: &str) -> &str {
        if let Some(rest) = target.strip_prefix("/v")
            && let Some(idx) = rest.find('/')
            && rest[..idx].chars().all(|c| c.is_ascii_digit() || c == '.')
        {
            return &rest[idx..];
        }
        target
    }

    fn json_resp(status: u16, v: serde_json::Value) -> (u16, String, Vec<u8>) {
        (
            status,
            "application/json".into(),
            v.to_string().into_bytes(),
        )
    }

    #[tokio::test]
    async fn helper_ensure_recreates_stale_created_and_running_and_handles_races() {
        // 1. Fresh engine: imports cua-vmm/helper:2 with ENV PATH, creates, starts.
        let (docker, log) = spawn_fake_docker(|req| {
            let p = strip_api_version(&req.target);
            match (req.method.as_str(), p.split('?').next().unwrap()) {
                ("GET", "/containers/cua-runsc-helper/json") => {
                    json_resp(404, serde_json::json!({"message": "No such container"}))
                }
                ("GET", path) if path.starts_with("/images/") && path.ends_with("/json") => {
                    json_resp(404, serde_json::json!({"message": "No such image"}))
                }
                ("POST", "/images/create") => {
                    json_resp(200, serde_json::json!({"status": "sha256:helper2"}))
                }
                ("POST", "/containers/create") => {
                    json_resp(201, serde_json::json!({"Id": "new-1", "Warnings": []}))
                }
                ("POST", "/containers/cua-runsc-helper/start") => {
                    (204, "application/json".into(), vec![])
                }
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
        let reqs = log.lock().unwrap().clone();
        let methods: Vec<String> = reqs
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r.method,
                    strip_api_version(&r.target).split('?').next().unwrap()
                )
            })
            .collect();
        assert_eq!(methods[0], "GET /containers/cua-runsc-helper/json");
        assert!(methods[1].starts_with("GET /images/"));
        assert_eq!(methods[2], "POST /images/create");
        assert_eq!(methods[3], "POST /containers/create");
        assert_eq!(methods[4], "POST /containers/cua-runsc-helper/start");
        assert!(reqs[2].target.contains("tag=2"), "{}", reqs[2].target);
        assert!(reqs[2].target.contains("ENV"), "{}", reqs[2].target);
        assert_eq!(reqs[2].body, helper_tar().unwrap());
        let created: serde_json::Value = serde_json::from_slice(&reqs[3].body).unwrap();
        assert_eq!(created["Image"], HELPER_IMAGE);
        assert_eq!(
            created["HostConfig"]["Binds"],
            serde_json::json!(["/:/host"])
        );
        assert_eq!(created["Env"], serde_json::json!([HELPER_PATH_ENV]));

        // 2 & 3. Legacy cua-vmm/helper:1 (both stuck `created` on OrbStack and `running` on Ubuntu)
        // is removed by container ID without attempting to start it, then recreated.
        for (old_id, running) in [("old-created", false), ("old-running", true)] {
            let (docker, log) = spawn_fake_docker(move |req| {
                let p = strip_api_version(&req.target);
                let path = p.split('?').next().unwrap();
                match (req.method.as_str(), path) {
                    ("GET", "/containers/cua-runsc-helper/json") => {
                        json_resp(200, legacy_helper_inspect_json(old_id, running))
                    }
                    ("DELETE", d) if d == format!("/containers/{old_id}") => {
                        assert!(p.contains("force=true"), "{p}");
                        (204, "application/json".into(), vec![])
                    }
                    ("GET", ip) if ip.starts_with("/images/") && ip.ends_with("/json") => {
                        json_resp(200, serde_json::json!({"Id": "sha256:helper2"}))
                    }
                    ("POST", "/containers/create") => {
                        json_resp(201, serde_json::json!({"Id": "new-2", "Warnings": []}))
                    }
                    ("POST", "/containers/cua-runsc-helper/start") => {
                        (204, "application/json".into(), vec![])
                    }
                    other => panic!("unexpected request for {old_id}: {other:?}"),
                }
            })
            .await;
            Helper::new(docker).ensure().await.unwrap();
            let reqs = log.lock().unwrap().clone();
            let starts = reqs
                .iter()
                .filter(|r| r.method == "POST" && r.target.contains("/start"))
                .count();
            assert_eq!(starts, 1, "must not start stale {old_id} before recreating");
            assert!(
                reqs.iter()
                    .any(|r| r.method == "DELETE" && r.target.contains(old_id)),
                "must remove stale container by id {old_id}"
            );
        }

        // 4. Current matching helper already running: single inspect only.
        let (docker, log) = spawn_fake_docker(|req| {
            let path = strip_api_version(&req.target).split('?').next().unwrap();
            assert_eq!(
                (req.method.as_str(), path),
                ("GET", "/containers/cua-runsc-helper/json")
            );
            json_resp(200, current_helper_inspect_json("cur-run", true, false))
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 1);

        // 5. Current matching helper stopped: restarted in place without recreate.
        let (docker, log) = spawn_fake_docker(|req| {
            let path = strip_api_version(&req.target).split('?').next().unwrap();
            match (req.method.as_str(), path) {
                ("GET", "/containers/cua-runsc-helper/json") => {
                    json_resp(200, current_helper_inspect_json("cur-stop", false, false))
                }
                ("POST", "/containers/cua-runsc-helper/start") => {
                    (204, "application/json".into(), vec![])
                }
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
        assert_eq!(log.lock().unwrap().len(), 2);

        // 6. Current matching helper stopped whose start fails: removed and recreated.
        let start_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sc = start_calls.clone();
        let (docker, log) = spawn_fake_docker(move |req| {
            let path = strip_api_version(&req.target).split('?').next().unwrap();
            match (req.method.as_str(), path) {
                ("GET", "/containers/cua-runsc-helper/json") => {
                    json_resp(200, current_helper_inspect_json("cur-bad", false, false))
                }
                ("POST", "/containers/cua-runsc-helper/start") => {
                    if sc.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                        json_resp(
                            500,
                            serde_json::json!({"message": "OCI runtime create failed"}),
                        )
                    } else {
                        (204, "application/json".into(), vec![])
                    }
                }
                ("DELETE", "/containers/cur-bad") => (204, "application/json".into(), vec![]),
                ("GET", ip) if ip.starts_with("/images/") && ip.ends_with("/json") => {
                    json_resp(200, serde_json::json!({"Id": "sha256:helper2"}))
                }
                ("POST", "/containers/create") => {
                    json_resp(201, serde_json::json!({"Id": "cur-new", "Warnings": []}))
                }
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
        assert_eq!(start_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|r| r.method == "DELETE" && r.target.contains("cur-bad"))
        );

        // 7. Paused helper (`Running: true, Paused: true`): recreated instead of treated as running.
        let (docker, log) = spawn_fake_docker(|req| {
            let path = strip_api_version(&req.target).split('?').next().unwrap();
            match (req.method.as_str(), path) {
                ("GET", "/containers/cua-runsc-helper/json") => {
                    json_resp(200, current_helper_inspect_json("cur-paused", true, true))
                }
                ("DELETE", "/containers/cur-paused") => (204, "application/json".into(), vec![]),
                ("GET", ip) if ip.starts_with("/images/") && ip.ends_with("/json") => {
                    json_resp(200, serde_json::json!({"Id": "sha256:helper2"}))
                }
                ("POST", "/containers/create") => {
                    json_resp(201, serde_json::json!({"Id": "cur-fresh", "Warnings": []}))
                }
                ("POST", "/containers/cua-runsc-helper/start") => {
                    (204, "application/json".into(), vec![])
                }
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|r| r.method == "DELETE" && r.target.contains("cur-paused"))
        );

        // 8. Concurrent upgrade race: stale remove returns 404, create returns 409, start returns 304.
        let (docker, _) = spawn_fake_docker(|req| {
            let path = strip_api_version(&req.target).split('?').next().unwrap();
            match (req.method.as_str(), path) {
                ("GET", "/containers/cua-runsc-helper/json") => {
                    json_resp(200, legacy_helper_inspect_json("old-race", false))
                }
                ("DELETE", "/containers/old-race") => {
                    json_resp(404, serde_json::json!({"message": "No such container"}))
                }
                ("GET", ip) if ip.starts_with("/images/") && ip.ends_with("/json") => {
                    json_resp(200, serde_json::json!({"Id": "sha256:helper2"}))
                }
                ("POST", "/containers/create") => {
                    json_resp(409, serde_json::json!({"message": "Conflict"}))
                }
                ("POST", "/containers/cua-runsc-helper/start") => {
                    (304, "application/json".into(), vec![])
                }
                other => panic!("unexpected request: {other:?}"),
            }
        })
        .await;
        Helper::new(docker).ensure().await.unwrap();
    }

    /// A container of the helper's name that is not Cua's, or that has no id,
    /// is refused: nothing is removed, started or created.
    #[tokio::test]
    async fn helper_ensure_leaves_a_foreign_container_alone() {
        let foreign = || {
            let mut v = legacy_helper_inspect_json("theirs", true);
            v["Config"]["Image"] = "nginx:1".into();
            v["Config"]["Labels"] = serde_json::json!({ LABEL_MANAGED: "true" });
            v
        };
        assert!(!is_cua_helper(&inspect_from(foreign())));
        for image in ["cua-vmm/helper:1", "localhost/cua-vmm/helper:2"] {
            let mut v = foreign();
            v["Config"]["Image"] = image.into();
            assert!(is_cua_helper(&inspect_from(v)), "{image}");
        }
        for v in [foreign(), legacy_helper_inspect_json("", true)] {
            let (docker, log) = spawn_fake_docker(move |_| json_resp(200, v.clone())).await;
            let r = Helper::new(docker).ensure().await;
            assert!(matches!(r, Err(VmmError::Refused(_))), "{r:?}");
            assert!(log.lock().unwrap().iter().all(|r| r.method == "GET"));
        }
    }

    fn golden_job(docker: Docker) -> GoldenJob {
        GoldenJob {
            docker,
            engine: "test".into(),
            dir: "/nowhere".into(),
            reference: "img:1".into(),
            // A caller's kind label does not make it a sandbox or a build.
            spec: StartSpec::new("box", crate::ImageSource::Existing).label(LABEL_KIND, "build"),
            plan: GoldenPlan {
                key: "k1".into(),
                image_id: "sha256:img".into(),
                ready_port: 1,
                record: None,
            },
            engine_cpus: 1,
        }
    }

    /// Only a golden container this home left behind is removed, by its id;
    /// any other of that name stops the recording before it changes anything.
    #[tokio::test]
    async fn a_golden_recording_removes_only_its_own_container() {
        crate::host::temp_home();
        let name = "cua-golden-k1";
        let home = super::super::home_tag();
        let inspect = |name: &str, labels: serde_json::Value| {
            serde_json::json!({
                "Id": "gold-id", "Name": format!("/{name}"),
                "Config": { "Labels": labels },
            })
        };
        let labels = |kind: &str, home: &str| {
            serde_json::json!({
                LABEL_MANAGED: "true", LABEL_KIND: kind, LABEL_NAME: name, LABEL_HOME: home,
            })
        };
        let mut sandbox = labels("sandbox", &home);
        sandbox[LABEL_SANDBOX] = "true".into();
        for v in [
            inspect(name, serde_json::json!({})),
            inspect(name, labels("golden", "0123456789ab")),
            inspect(name, labels("checkpoint", &home)),
            inspect(name, sandbox),
            inspect("other", labels("golden", &home)),
        ] {
            let (docker, log) = spawn_fake_docker(move |_| json_resp(200, v.clone())).await;
            let r = golden_job(docker).run().await;
            assert!(matches!(r, Err(VmmError::AlreadyExists(_))), "{r:?}");
            let log = log.lock().unwrap();
            assert!(log.iter().all(|r| r.method == "GET"), "{log:?}");
        }

        // `sandbox` without the sandbox label is what earlier versions wrote.
        for kind in ["golden", "sandbox"] {
            let v = inspect(name, labels(kind, &home));
            let (docker, log) = spawn_fake_docker(move |req| match req.method.as_str() {
                "GET" => json_resp(200, v.clone()),
                "DELETE" => (204, "application/json".into(), vec![]),
                _ if req.target.contains("/containers/create") => {
                    json_resp(201, serde_json::json!({ "Id": "new-id", "Warnings": [] }))
                }
                // The boot fails: what was created goes again.
                _ => json_resp(500, serde_json::json!({ "message": "no" })),
            })
            .await;
            assert!(golden_job(docker).run().await.is_err());
            let log = log.lock().unwrap();
            let changes: Vec<String> = log
                .iter()
                .filter(|r| r.method != "GET")
                .map(|r| {
                    let path = strip_api_version(&r.target).split('?').next().unwrap();
                    format!("{} {path}", r.method)
                })
                .collect();
            assert_eq!(
                changes,
                [
                    "DELETE /containers/gold-id",
                    "POST /containers/create",
                    "POST /containers/new-id/start",
                    "DELETE /containers/new-id",
                ]
            );
            let made = log.iter().find(|r| r.target.contains("/create")).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&made.body).unwrap();
            let v = inspect(name, body["Labels"].clone());
            assert_eq!(body["Labels"][LABEL_KIND], "golden");
            assert_eq!(
                owned_golden_id(name, &home, &inspect_from(v)),
                Some("gold-id")
            );
        }
    }

    /// The wrapper, run against a fake runsc that records its argv.
    #[cfg(unix)]
    #[test]
    fn wrapper_restores_an_annotated_container_and_passes_the_rest_through() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let log = d.path().join("argv");
        let fake = d.path().join("runsc");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let w = d.path().join("cua-runsc");
        let state = d.path().join("state");
        std::fs::write(
            &w,
            render_wrapper(
                fake.to_str().unwrap(),
                state.to_str().unwrap(),
                d.path().join("store").to_str().unwrap(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&w, std::fs::Permissions::from_mode(0o755)).unwrap();
        let bundle = d.path().join("bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        let run = |args: &[&str]| {
            let st = std::process::Command::new(&w).args(args).status().unwrap();
            assert!(st.success(), "{args:?}");
        };
        let g = [
            "--root",
            "/r/moby",
            "--log",
            "/l/log.json",
            "--log-format",
            "json",
            "--systemd-cgroup",
        ];
        let b = bundle.to_str().unwrap();
        // Annotated: create passes through, start restores.
        std::fs::write(
            bundle.join("config.json"),
            r#"{"ociVersion":"1.2.1","annotations":{"ai.cua.restore":"/store/h/golden/k1","x":"y"}}"#,
        )
        .unwrap();
        let mut a: Vec<&str> = g.to_vec();
        a.extend(["create", "--bundle", b, "--pid-file", "/p/init.pid", "c1"]);
        run(&a);
        let mut a: Vec<&str> = g.to_vec();
        a.extend(["start", "c1"]);
        run(&a);
        // Stopped and started again (create, start): it boots.
        let mut c: Vec<&str> = g.to_vec();
        c.extend(["create", "--bundle", b, "--pid-file", "/p/init.pid", "c1"]);
        run(&c);
        run(&a);
        // Not annotated.
        std::fs::write(bundle.join("config.json"), r#"{"annotations":{}}"#).unwrap();
        let mut a: Vec<&str> = g.to_vec();
        a.extend(["create", "--bundle", b, "c2"]);
        run(&a);
        let mut a: Vec<&str> = g.to_vec();
        a.extend(["start", "c2"]);
        run(&a);
        assert_eq!(
            std::fs::read_to_string(state.join("c2.root")).unwrap(),
            "/r/moby"
        );
        let mut a: Vec<&str> = g.to_vec();
        a.extend(["delete", "--force", "c2"]);
        run(&a);
        assert!(!state.join("c2.root").exists());
        let lines: Vec<String> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        let gs = g.join(" ");
        assert_eq!(
            lines[0],
            format!("{gs} create --bundle {b} --pid-file /p/init.pid c1")
        );
        assert_eq!(
            lines[1],
            format!(
                "{gs} --restore-spec-validation=warning restore --detach --background --image-path /store/h/golden/k1 c1"
            )
        );
        assert_eq!(
            lines[2],
            format!("{gs} create --bundle {b} --pid-file /p/init.pid c1")
        );
        assert_eq!(lines[3], format!("{gs} start c1"));
        assert_eq!(lines[4], format!("{gs} create --bundle {b} c2"));
        assert_eq!(lines[5], format!("{gs} start c2"));
        assert_eq!(lines[6], format!("{gs} delete --force c2"));
    }
}
