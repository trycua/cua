//! Persistent sandbox state: `~/.cua/sandboxes/<name>.json`, in exactly the
//! JSON shape cua-sandbox's `sandbox_state.py` writes, so the Python CLI and
//! this crate can read each other's files.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, MutexGuard, Weak},
    time::{Duration, SystemTime},
};

/// Fields of a local sandbox state file (`sandbox_state.save`), in the same
/// order and with the same `null`s as the Python writer.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LocalState {
    /// Sandbox name.
    pub name: String,
    /// Runtime identifier (`qemu`, `lume`, `docker`, ...).
    pub runtime_type: String,
    /// `Image.to_dict()`.
    pub image: Value,
    /// Host to dial.
    pub host: String,
    /// Host port of the sandbox's primary API.
    pub api_port: u16,
    /// Guest port → host port (JSON object with string keys).
    pub exposed_ports: Option<BTreeMap<String, u16>>,
    /// VNC port.
    pub vnc_port: Option<u16>,
    /// QMP port.
    pub qmp_port: Option<u16>,
    /// gRPC port (Android emulator).
    pub grpc_port: Option<u16>,
    /// ADB serial.
    pub adb_serial: Option<String>,
    /// Android SDK root.
    pub sdk_root: Option<String>,
    /// Disk path.
    pub disk_path: Option<String>,
    /// Guest OS type.
    pub os_type: Option<String>,
    /// VNC display number.
    pub vnc_display: Option<i64>,
    /// Memory in MiB.
    pub memory_mb: Option<u64>,
    /// vCPU count.
    pub cpu_count: Option<u32>,
    /// Guest architecture.
    pub arch: Option<String>,
    /// `running` or `stopped`, ...
    pub status: String,
    /// ISO-8601 creation time with `+00:00`.
    pub created_at: String,
    /// Fields other writers added (preserved on rewrite). A checkpoint or a
    /// fork takes only the keys listed in `sandbox/checkpoints.rs`.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Hand-written so that the cua-spacesd token kept in `extra` never reaches a
/// log or an error text: only the names of the extra fields are shown.
impl std::fmt::Debug for LocalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is named, so a new one is decided here.
        let Self {
            name,
            runtime_type,
            image,
            host,
            api_port,
            exposed_ports,
            vnc_port,
            qmp_port,
            grpc_port,
            adb_serial,
            sdk_root,
            disk_path,
            os_type,
            vnc_display,
            memory_mb,
            cpu_count,
            arch,
            status,
            created_at,
            extra,
        } = self;
        f.debug_struct("LocalState")
            .field("name", name)
            .field("runtime_type", runtime_type)
            .field("image", image)
            .field("host", host)
            .field("api_port", api_port)
            .field("exposed_ports", exposed_ports)
            .field("vnc_port", vnc_port)
            .field("qmp_port", qmp_port)
            .field("grpc_port", grpc_port)
            .field("adb_serial", adb_serial)
            .field("sdk_root", sdk_root)
            .field("disk_path", disk_path)
            .field("os_type", os_type)
            .field("vnc_display", vnc_display)
            .field("memory_mb", memory_mb)
            .field("cpu_count", cpu_count)
            .field("arch", arch)
            .field("status", status)
            .field("created_at", created_at)
            .field("extra", &extra.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// One state file. More kinds of record may be added, so callers match
/// with a wildcard arm.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum SandboxState {
    /// Local runtime (or direct connection, `runtime_type: "direct"`).
    Local(LocalState),
}

impl SandboxState {
    /// Name.
    pub fn name(&self) -> &str {
        match self {
            SandboxState::Local(l) => &l.name,
        }
    }

    /// `runtime_type`.
    pub fn runtime_type(&self) -> &str {
        match self {
            SandboxState::Local(l) => &l.runtime_type,
        }
    }

    /// `status`.
    pub fn status(&self) -> &str {
        match self {
            SandboxState::Local(l) => &l.status,
        }
    }

    /// Sets `status`. A recorded [`STOP_REASON`] belonged to the stop
    /// before: any lifecycle change clears it. Leaving `running` counts as a
    /// stop ([`STOPS_KEY`]).
    pub(crate) fn set_status(&mut self, status: &str) {
        let stops = self.stops();
        match self {
            SandboxState::Local(l) => {
                l.status = status.into();
                if status != "running" {
                    l.extra.insert(STOPS_KEY.into(), (stops + 1).into());
                }
                l.extra.remove(STOP_REASON);
            }
        }
    }

    /// How often it was stopped or suspended ([`STOPS_KEY`]).
    pub fn stops(&self) -> u64 {
        match self {
            SandboxState::Local(l) => l.extra.get(STOPS_KEY).and_then(Value::as_u64).unwrap_or(0),
        }
    }

    /// Why it stopped without being asked to, when that was recorded.
    pub fn stop_reason(&self) -> Option<crate::StopReason> {
        match self {
            SandboxState::Local(l) => {
                serde_json::from_value(l.extra.get(STOP_REASON)?.clone()).ok()
            }
        }
    }

    /// The create attempt id that created this sandbox, if recorded.
    pub fn create_id(&self) -> Option<&str> {
        match self {
            SandboxState::Local(l) => l
                .extra
                .get(CREATE_ID_KEY)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty()),
        }
    }

    /// The sandbox's instance id ([`INSTANCE_ID_KEY`]), if recorded.
    pub fn instance_id(&self) -> Option<&str> {
        match self {
            SandboxState::Local(l) => l
                .extra
                .get(INSTANCE_ID_KEY)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty()),
        }
    }

    /// Whether this sandbox still needs its first `SystemService.Init` with
    /// `new_machine: true` ([`NEEDS_NEW_MACHINE_KEY`]).
    pub fn needs_new_machine(&self) -> bool {
        match self {
            SandboxState::Local(l) => l
                .extra
                .get(NEEDS_NEW_MACHINE_KEY)
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// State-file key: why a local sandbox stopped without being asked to
/// ([`crate::StopReason`]), until it is started again.
pub const STOP_REASON: &str = "stop_reason";

/// State-file key: how often the sandbox was stopped or suspended. What was
/// handed out for one run of it (a service credential) ends when this
/// changes, whichever process stopped it.
pub const STOPS_KEY: &str = "stops";

/// State-file key: the create attempt id ([`cua_vmm::LABEL_CREATE`]) that
/// wrote this record, so a failed or cancelled concurrent create cannot delete
/// another create's state file.
pub const CREATE_ID_KEY: &str = "create_id";

/// State-file key: the sandbox's network settings
/// ([`cua_vmm::network::NetworkSettings`]). Checkpoints keep them, so a
/// fork starts with the settings of what it was made from.
pub const NETWORK_KEY: &str = "network_settings";

/// [`cua_vmm::network::NetworkSettings`] read strictly: a field this build
/// does not know, or a missing `preset` or `custom_base` (every record has
/// both), is an error. A default in their place could be more open than what
/// was chosen.
#[derive(Deserialize)]
#[serde(remote = "cua_vmm::network::NetworkSettings", deny_unknown_fields)]
struct StrictSettings {
    preset: cua_vmm::network::NetworkPreset,
    #[serde(default)]
    localhost_ports: Vec<u16>,
    #[serde(default)]
    all_localhost_ports: bool,
    #[serde(default, with = "StrictLists")]
    custom: cua_vmm::egress::EgressPolicy,
    custom_base: cua_vmm::network::NetworkPreset,
    #[serde(default)]
    widened_by: Option<String>,
    #[serde(default)]
    via: Option<cua_vmm::network::EgressVia>,
}

/// The lists of [`StrictSettings`].
#[derive(Deserialize)]
#[serde(remote = "cua_vmm::egress::EgressPolicy", deny_unknown_fields)]
struct StrictLists {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
}

/// Whether `s` can be kept for a fork: it is valid, and `unprotected` has no
/// rules and no exit (an engine without a gateway would drop them silently).
pub(crate) fn check_network_settings(
    s: &cua_vmm::network::NetworkSettings,
) -> std::result::Result<(), String> {
    s.validate().map_err(|e| e.0)?;
    if s.preset == cua_vmm::network::NetworkPreset::Unprotected
        && (!s.custom.is_empty() || s.via.is_some())
    {
        return Err(
            "no protection takes no allow or deny list and no exit; pick another preset".into(),
        );
    }
    Ok(())
}

/// Reads kept network settings. Anything but complete, valid settings that
/// this build understands in full is an error, never the default
/// (`internet`).
pub fn parse_network_settings(
    v: &Value,
) -> std::result::Result<cua_vmm::network::NetworkSettings, String> {
    let s = StrictSettings::deserialize(v).map_err(|e| e.to_string())?;
    check_network_settings(&s)?;
    Ok(s)
}

impl LocalState {
    /// The network settings recorded with the sandbox; `None` for a state
    /// file written before they were. A record that cannot be read is an
    /// error, never the default.
    pub fn network_settings(&self) -> Result<Option<cua_vmm::network::NetworkSettings>> {
        self.extra
            .get(NETWORK_KEY)
            .map(parse_network_settings)
            .transpose()
            .map_err(|e| {
                Error::InvalidArgument(format!(
                    "the network settings recorded for {} cannot be read ({e})",
                    self.name
                ))
            })
    }
}

/// State-file key: the sandbox's instance id ([`new_instance_id`]). It names
/// this one sandbox, not its name: a sandbox deleted and made again under the
/// same name, or forked from this one, has another.
pub const INSTANCE_ID_KEY: &str = "instance_id";

/// State-file key: set to `true` when a brand-new or forked sandbox is
/// recorded, and removed once its first `SystemService.Init` succeeds or its
/// driver already reports `initialized` (for example after a warm-pool claim or
/// runtime-side memory restore). Absent on already-initialized sandboxes —
/// including records written before this key existed — so restarting them keeps
/// their machine id and machine-seal key.
pub const NEEDS_NEW_MACHINE_KEY: &str = "needs_new_machine";

/// A fresh instance id: 128 bits from a cryptographic generator, as 32
/// lowercase hex digits.
pub fn new_instance_id() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// `datetime.now(timezone.utc).isoformat()`.
pub fn python_utc_now() -> String {
    let s = humantime::format_rfc3339_micros(SystemTime::now()).to_string();
    match s.strip_suffix('Z') {
        Some(base) => format!("{base}+00:00"),
        None => s,
    }
}

/// `Image.from_registry(ref, os_type=..., kind=...).to_dict()`.
pub fn registry_image_dict(reference: &str, os_type: &str, kind: Option<&str>) -> Value {
    serde_json::json!({
        "os_type": os_type,
        "distro": "registry",
        "version": "latest",
        "kind": kind,
        "layers": [],
        "registry": reference,
    })
}

/// Why the name of `other` cannot be given to a sandbox somewhere else.
pub(crate) fn name_taken(other: &SandboxState) -> Error {
    let (name, other) = (other.name(), other.sandbox_ref());
    Error::InvalidArgument(format!(
        "the name {name:?} is taken by {other}: pick another name, or delete {other} first"
    ))
}

/// Writes `data` to a uniquely named sibling temp file created `0600` (Unix),
/// returning its path.
fn write_private_tmp(path: &Path, data: &[u8]) -> Result<PathBuf> {
    use std::io::Write as _;
    // A test must never write the user's real sandbox state.
    cua_home::guard_write(path)?;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp = path.with_file_name(format!(
        ".{file_name}.tmp.{}.{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    // On disk before the rename: a crash must not leave an empty record.
    if let Err(e) = f.write_all(data).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    drop(f);
    Ok(tmp)
}

/// Writes `data` to `path` through a temp file created `0600` (Unix), then
/// renamed, so a token in it is never readable by others, even briefly.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = write_private_tmp(path, data)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Writers in this process, before the lock file that keeps out the others.
static WRITERS: Mutex<()> = Mutex::new(());

/// Per-sandbox first-`Init` locks in this process, keyed by lock-file path.
/// Entries are weak so idle sandboxes are reclaimed automatically.
type InitLockMap = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;
static INIT_LOCKS: LazyLock<Mutex<InitLockMap>> = LazyLock::new(Default::default);

/// Held across a read and the write that depends on it (see
/// [`StateStore::exclusive`]). The file is closed, and so unlocked, first.
struct Exclusive {
    _file: std::fs::File,
    _writers: MutexGuard<'static, ()>,
}

/// Held across a sandbox's first-time `SystemService.Init` so concurrent
/// callers (in this process or another, such as the daemon and `--embedded`)
/// cannot race two `new_machine: true` calls or slip a `new_machine: false`
/// call ahead of the first rotation. The file is closed, and so unlocked, first.
pub(crate) struct InitLock {
    _file: std::fs::File,
    _local: tokio::sync::OwnedMutexGuard<()>,
}

/// The state directory (`~/.cua/sandboxes` by default).
#[derive(Clone, Debug)]
pub struct StateStore {
    dir: PathBuf,
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new(default_state_dir())
    }
}

/// `~/.cua/sandboxes` (`$CUA_HOME/sandboxes` when `CUA_HOME` is set).
pub fn default_state_dir() -> PathBuf {
    cua_home::cua_home().join("sandboxes")
}

/// The lock file of a state directory's writers (invisible to state
/// listings, which read `*.json`).
const LOCK_FILE: &str = ".lock";

/// Directory of the ephemeral-sandbox leases, inside the state directory
/// (`.ephemeral/`, invisible to state listings, which read `*.json`).
pub const LEASE_DIR: &str = ".ephemeral";

/// Directory of per-sandbox first-`Init` lock files, inside the state directory
/// (`.init/`, invisible to state listings, which read `*.json`).
const INIT_LOCK_DIR: &str = ".init";

/// The lease of an ephemeral local sandbox: which process owns it. Written
/// before the instance is created and removed when it is deleted, so an
/// instance whose owner died (a crash, a kill) is found and reaped by the
/// daemon or the next CLI run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EphemeralLease {
    /// Instance name (`cua-eph-<hex>`).
    pub name: String,
    /// Owning process.
    pub pid: u32,
    /// Unix seconds the lease was taken.
    pub created_at: u64,
    /// Create attempt id that took this lease, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub create_id: Option<String>,
}

impl StateStore {
    /// A store rooted at `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Root directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err(Error::InvalidArgument(format!(
                "invalid sandbox name {name:?}"
            )));
        }
        Ok(self.dir.join(format!("{name}.json")))
    }

    /// Keeps every other writer of this store out, in this process and in
    /// others, so a read-modify-write never puts back what one of them just
    /// replaced or removed. Readers need no lock: files are replaced
    /// atomically.
    fn exclusive(&self) -> Result<Exclusive> {
        cua_home::guard_write(&self.dir)?;
        std::fs::create_dir_all(&self.dir)?;
        let writers = WRITERS.lock().unwrap_or_else(|e| e.into_inner());
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(LOCK_FILE))?;
        file.lock()?;
        Ok(Exclusive {
            _file: file,
            _writers: writers,
        })
    }

    /// Writes (or overwrites) a state file (`indent=2`, like Python).
    /// Owner-only (`0600`): a state file can hold a spacesd token.
    pub fn save(&self, state: &SandboxState) -> Result<()> {
        let _lock = self.exclusive()?;
        self.write(state)
    }

    /// [`Self::save`], unless the file of that name records a sandbox
    /// somewhere else ([`SandboxState::shares_place`]): names are one per
    /// machine, and writing over it would lose the only record of a sandbox
    /// that still exists.
    pub(crate) fn save_in_place(&self, state: &SandboxState) -> Result<()> {
        let _lock = self.exclusive()?;
        if let Some(other) = self.load(state.name()).filter(|o| !o.shares_place(state)) {
            return Err(name_taken(&other));
        }
        self.write(state)
    }

    /// Removes the record of the sandbox `r`; one of the same name that
    /// records another sandbox stays.
    pub(crate) fn delete_ref(&self, r: &crate::SandboxRef) -> Result<()> {
        match self.load(r.name()) {
            Some(s) if s.sandbox_ref() != *r => Ok(()),
            _ => self.delete(r.name()),
        }
    }

    /// [`Self::save`] with the lock held.
    fn write(&self, state: &SandboxState) -> Result<()> {
        let path = self.path(state.name())?;
        write_private(&path, serde_json::to_string_pretty(state)?.as_bytes())
    }

    /// Writes a state file only if no file exists for `state.name()` yet.
    /// Returns `Ok(true)` if written, `Ok(false)` if a file already existed
    /// (leaving the existing file untouched).
    pub fn save_if_absent(&self, state: &SandboxState) -> Result<bool> {
        let _lock = self.exclusive()?;
        let path = self.path(state.name())?;
        let tmp = write_private_tmp(&path, serde_json::to_string_pretty(state)?.as_bytes())?;
        let linked = match std::fs::hard_link(&tmp, &path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                if path.exists() {
                    Ok(false)
                } else {
                    std::fs::rename(&tmp, &path).map(|()| true)
                }
            }
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_file(&tmp);
        linked.map_err(Into::into)
    }

    /// Makes a state file readable by its owner only (it holds a token).
    pub fn restrict(&self, name: &str) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let path = self.path(name)?;
            if path.exists() {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
        #[cfg(not(unix))]
        let _ = name;
        Ok(())
    }

    /// Loads a state file; `None` when missing or unreadable (as Python).
    pub fn load(&self, name: &str) -> Option<SandboxState> {
        let text = std::fs::read_to_string(self.path(name).ok()?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Loads the raw JSON object.
    pub fn load_raw(&self, name: &str) -> Option<Map<String, Value>> {
        let text = std::fs::read_to_string(self.path(name).ok()?).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Whether sandbox `name` still needs a first `Init` with
    /// `new_machine: true` ([`NEEDS_NEW_MACHINE_KEY`]).
    pub fn needs_new_machine(&self, name: &str) -> bool {
        self.load(name).is_some_and(|s| s.needs_new_machine())
    }

    /// Records that sandbox `name` has its machine identity: removes
    /// [`NEEDS_NEW_MACHINE_KEY`] and optionally persists `env_token` under the
    /// store lock. Skips the write when nothing changed, or when `instance_id`
    /// is `Some` and the record now belongs to a different instance (a deleted
    /// sandbox recreated under the same name).
    pub(crate) fn record_initialized(
        &self,
        name: &str,
        env_token: Option<&str>,
        instance_id: Option<&str>,
    ) -> Result<()> {
        if !self.path(name)?.exists() {
            return Ok(());
        }
        let _lock = self.exclusive()?;
        let Some(mut raw) = self.load_raw(name) else {
            return Ok(());
        };
        if let Some(want) = instance_id.filter(|id| !id.is_empty())
            && let Some(got) = raw
                .get(INSTANCE_ID_KEY)
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            && got != want
        {
            return Ok(());
        }
        let mut changed = raw.remove(NEEDS_NEW_MACHINE_KEY).is_some();
        if let Some(token) = env_token
            && raw.get("env_token").and_then(Value::as_str) != Some(token)
        {
            raw.insert("env_token".into(), Value::String(token.to_string()));
            changed = true;
        }
        if !changed {
            return Ok(());
        }
        write_private(
            &self.path(name)?,
            serde_json::to_string_pretty(&raw)?.as_bytes(),
        )
    }

    /// Clears [`NEEDS_NEW_MACHINE_KEY`] on sandbox `name` if it is currently
    /// set (lock-free no-op when already cleared).
    pub(crate) fn clear_needs_new_machine(
        &self,
        name: &str,
        instance_id: Option<&str>,
    ) -> Result<()> {
        if !self.needs_new_machine(name) {
            return Ok(());
        }
        self.record_initialized(name, None, instance_id)
    }

    fn init_lock_path(&self, name: &str) -> Result<PathBuf> {
        let _ = self.path(name)?;
        Ok(self.dir.join(INIT_LOCK_DIR).join(format!("{name}.lock")))
    }

    /// Acquires the per-sandbox first-`Init` lock without blocking a runtime
    /// worker thread across contention. Cancel-safe: dropping the future
    /// releases any acquired handle.
    pub(crate) async fn lock_init(&self, name: &str) -> Result<InitLock> {
        cua_home::guard_write(&self.dir)?;
        let lock_path = self.init_lock_path(name)?;
        let lock_dir = lock_path.parent().expect("in the init lock dir");
        std::fs::create_dir_all(lock_dir)?;
        let canonical_key = std::fs::canonicalize(lock_dir)
            .unwrap_or_else(|_| lock_dir.to_path_buf())
            .join(lock_path.file_name().expect("named lock"));
        let mutex = {
            let mut map = INIT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = map.get(&canonical_key).and_then(Weak::upgrade) {
                existing
            } else {
                map.retain(|_, v| v.strong_count() > 0);
                let created = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(canonical_key, Arc::downgrade(&created));
                created
            }
        };
        let local = mutex.lock_owned().await;
        loop {
            let mut opts = std::fs::OpenOptions::new();
            opts.create(true).truncate(false).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let file = opts.open(&lock_path)?;
            match file.try_lock() {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt as _;
                        let fd_meta = file.metadata()?;
                        match std::fs::metadata(&lock_path) {
                            Ok(path_meta)
                                if fd_meta.dev() == path_meta.dev()
                                    && fd_meta.ino() == path_meta.ino() => {}
                            Ok(_) => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                            Err(e) => return Err(e.into()),
                        }
                    }
                    return Ok(InitLock {
                        _file: file,
                        _local: local,
                    });
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    drop(file);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// Merges `fields` into an existing file (`sandbox_state.update`).
    pub fn update(&self, name: &str, fields: Map<String, Value>) -> Result<()> {
        if !self.path(name)?.exists() {
            return Ok(());
        }
        let _lock = self.exclusive()?;
        self.merge(name, fields)
    }

    /// [`Self::update`] with the lock held.
    fn merge(&self, name: &str, fields: Map<String, Value>) -> Result<()> {
        let Some(mut raw) = self.load_raw(name) else {
            return Ok(());
        };
        raw.extend(fields);
        write_private(
            &self.path(name)?,
            serde_json::to_string_pretty(&raw)?.as_bytes(),
        )
    }

    /// The instance id of sandbox `name`. One recorded without (made before
    /// ids existed, or by another writer) is given a fresh id now. `None`
    /// when there is no such sandbox.
    pub fn ensure_instance_id(&self, name: &str) -> Result<Option<String>> {
        // `Some(None)`: there is such a sandbox, without an id.
        let recorded = || match self.load(name) {
            Some(s) => Ok(Some(s.instance_id().map(str::to_string))),
            None if self.path(name)?.exists() => Err(Error::InvalidArgument(format!(
                "the record of sandbox {name:?} can't be read"
            ))),
            None => Ok(None),
        };
        match recorded()? {
            Some(None) => {}
            known => return Ok(known.flatten()),
        }
        // Read again under the lock: another caller may have given it one, or
        // the sandbox may be gone, or another one by now.
        let _lock = self.exclusive()?;
        match recorded()? {
            Some(None) => {}
            known => return Ok(known.flatten()),
        }
        let id = new_instance_id();
        let mut fields = Map::new();
        fields.insert(INSTANCE_ID_KEY.into(), Value::String(id.clone()));
        self.merge(name, fields)?;
        Ok(Some(id))
    }

    /// Changes the state of sandbox `name`, if there is one, as it is now:
    /// what another writer just changed or removed stays so.
    pub(crate) fn modify(
        &self,
        name: &str,
        change: impl FnOnce(&mut SandboxState) -> Result<()>,
    ) -> Result<()> {
        if self.load(name).is_none() {
            return Ok(());
        }
        let _lock = self.exclusive()?;
        if let Some(mut s) = self.load(name) {
            change(&mut s)?;
            self.write(&s)?;
        }
        Ok(())
    }

    /// Sets `status`.
    pub fn set_status(&self, name: &str, status: &str) -> Result<()> {
        self.modify(name, |s| {
            s.set_status(status);
            Ok(())
        })
    }

    /// Records that `name` stopped without being asked to, and why: its
    /// status becomes `stopped` and [`STOP_REASON`] says why, until the
    /// next lifecycle change.
    pub fn record_stop(&self, name: &str, reason: &crate::StopReason) -> Result<()> {
        self.modify(name, |s| {
            s.set_status("stopped");
            let SandboxState::Local(l) = s;
            l.extra
                .insert(STOP_REASON.into(), serde_json::to_value(reason)?);
            Ok(())
        })
    }

    /// Removes a state file (missing is fine).
    pub fn delete(&self, name: &str) -> Result<()> {
        let path = self.path(name)?;
        if !path.exists() {
            return Ok(());
        }
        let _lock = self.exclusive()?;
        match std::fs::remove_file(path) {
            Ok(()) => {
                if let Ok(lock) = self.init_lock_path(name) {
                    let _ = std::fs::remove_file(lock);
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Removes a state file only when its recorded `create_id` matches
    /// `create_id`. Returns `Ok(true)` if removed, `Ok(false)` if missing or
    /// owned by another create (or unlabelled).
    pub fn delete_if_create_id(&self, name: &str, create_id: &str) -> Result<bool> {
        if create_id.is_empty() {
            return Ok(false);
        }
        let path = self.path(name)?;
        if !path.exists() {
            return Ok(false);
        }
        let _lock = self.exclusive()?;
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let Ok(state) = serde_json::from_str::<SandboxState>(&text) else {
            return Ok(false);
        };
        if state.create_id() != Some(create_id) {
            return Ok(false);
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {
                if let Ok(lock) = self.init_lock_path(name) {
                    let _ = std::fs::remove_file(lock);
                }
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    fn lease_path(&self, name: &str) -> Result<PathBuf> {
        let p = self.path(name)?;
        Ok(self.dir.join(LEASE_DIR).join(p.file_name().expect("named")))
    }

    /// Records that process `pid` owns ephemeral instance `name`.
    pub fn write_lease(&self, name: &str, pid: u32) -> Result<()> {
        self.write_lease_with_create(name, pid, None)
    }

    /// Records that process `pid` owns ephemeral instance `name` for `create_id`.
    pub fn write_lease_with_create(
        &self,
        name: &str,
        pid: u32,
        create_id: Option<&str>,
    ) -> Result<()> {
        let path = self.lease_path(name)?;
        cua_home::guard_write(&path)?;
        std::fs::create_dir_all(path.parent().expect("in the lease dir"))?;
        let lease = EphemeralLease {
            name: name.into(),
            pid,
            created_at: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            create_id: create_id.filter(|id| !id.is_empty()).map(str::to_string),
        };
        write_private(&path, serde_json::to_string_pretty(&lease)?.as_bytes())
    }

    /// Loads the lease of `name`, if readable.
    pub fn load_lease(&self, name: &str) -> Option<EphemeralLease> {
        let bytes = std::fs::read(self.lease_path(name).ok()?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// Drops the lease of `name` (missing is fine).
    pub fn remove_lease(&self, name: &str) -> Result<()> {
        match std::fs::remove_file(self.lease_path(name)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Drops the lease of `name` only when its recorded `create_id` matches.
    pub fn remove_lease_if_create_id(&self, name: &str, create_id: &str) -> Result<bool> {
        if create_id.is_empty() {
            return Ok(false);
        }
        let path = self.lease_path(name)?;
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        let Ok(lease) = serde_json::from_slice::<EphemeralLease>(&bytes) else {
            return Ok(false);
        };
        if lease.create_id.as_deref() != Some(create_id) {
            return Ok(false);
        }
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Every readable lease.
    pub fn leases(&self) -> Vec<EphemeralLease> {
        let Ok(rd) = std::fs::read_dir(self.dir.join(LEASE_DIR)) else {
            return vec![];
        };
        let mut out: Vec<EphemeralLease> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|b| serde_json::from_slice(&b).ok())
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Every readable state file.
    pub fn list_all(&self) -> Vec<SandboxState> {
        let Ok(rd) = std::fs::read_dir(&self.dir) else {
            return vec![];
        };
        let mut out: Vec<SandboxState> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| std::fs::read_to_string(e.path()).ok())
            .filter_map(|t| serde_json::from_str(&t).ok())
            .collect();
        out.sort_by(|a, b| a.name().cmp(b.name()));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_is_shown_without_its_token() {
        let l: LocalState = serde_json::from_value(json!({
            "name": "a", "runtime_type": "qemu", "image": null, "host": "h",
            "api_port": 1, "status": "running", "created_at": "", "env_token": "s3cret",
        }))
        .unwrap();
        let shown = format!("{:?}", SandboxState::Local(l));
        assert!(shown.contains("env_token"), "{shown}");
        assert!(!shown.contains("s3cret"), "{shown}");
    }
    use cua_vmm::egress::EgressPolicy;
    use cua_vmm::network::{EgressVia, NetworkPreset, NetworkSettings};
    use serde_json::json;
    use std::sync::Barrier;

    #[test]
    fn complete_network_settings_read_back() {
        let custom = NetworkSettings {
            preset: NetworkPreset::Custom,
            custom: EgressPolicy {
                allow: vec!["*.example.com".into()],
                deny: vec!["10.0.0.0/8".into()],
            },
            custom_base: NetworkPreset::None,
            widened_by: Some("user@2026-10-26T12:00:00Z".into()),
            via: Some(EgressVia::ThisMachine),
            ..Default::default()
        };
        let localhost = NetworkSettings {
            preset: NetworkPreset::Localhost,
            localhost_ports: vec![5432],
            ..Default::default()
        };
        for s in [
            NetworkSettings::none(),
            NetworkSettings::internet(),
            NetworkSettings::preset(NetworkPreset::Unprotected),
            localhost,
            custom,
        ] {
            let v = serde_json::to_value(&s).unwrap();
            assert_eq!(parse_network_settings(&v), Ok(s), "{v}");
        }
    }

    #[test]
    fn network_settings_not_understood_in_full_are_an_error() {
        for (bad, why) in [
            (
                json!({"preset": "internet", "custom_base": "internet", "seal": true}),
                "unknown field `seal`",
            ),
            (
                json!({"preset": "custom", "custom_base": "internet",
                       "custom": {"deny": ["10.0.0.0/8"], "deny_ports": [22]}}),
                "unknown field `deny_ports`",
            ),
            (json!({"preset": "none"}), "missing field `custom_base`"),
            (json!({"custom_base": "none"}), "missing field `preset`"),
            (
                json!({"preset": "unprotected", "custom_base": "internet",
                       "custom": {"deny": ["10.0.0.0/8"]}}),
                "no protection takes no",
            ),
            (
                json!({"preset": "unprotected", "custom_base": "internet",
                       "via": "this-computer"}),
                "no protection takes no",
            ),
            (
                json!({"preset": "localhost", "custom_base": "internet"}),
                "needs the ports",
            ),
        ] {
            let e = parse_network_settings(&bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
    }

    fn record(name: &str, created_at: &str) -> SandboxState {
        SandboxState::Local(LocalState {
            name: name.into(),
            runtime_type: "docker".into(),
            status: "running".into(),
            created_at: created_at.into(),
            ..Default::default()
        })
    }

    #[test]
    fn concurrent_callers_agree_on_one_instance_id() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..20 {
            let name = format!("old-{round}");
            // Each caller has a store of its own, as another process would.
            let store = || StateStore::new(dir.path());
            store().save(&record(&name, "then")).unwrap();
            let start = Barrier::new(9);
            let ids: Vec<String> = std::thread::scope(|s| {
                let callers: Vec<_> = (0..8)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            store().ensure_instance_id(&name).unwrap().unwrap()
                        })
                    })
                    .collect();
                // Another writer of the same record loses nothing either.
                s.spawn(|| {
                    start.wait();
                    store().set_status(&name, "stopped").unwrap();
                });
                callers.into_iter().map(|c| c.join().unwrap()).collect()
            });
            let kept = store().load(&name).unwrap();
            assert_eq!(kept.status(), "stopped");
            assert!(
                ids.iter().all(|id| Some(id.as_str()) == kept.instance_id()),
                "{ids:?}"
            );
        }
    }

    #[test]
    fn a_sandbox_made_again_meanwhile_keeps_its_own_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = StateStore::new(dir.path());
        store.save(&record("dev", "before")).unwrap();
        // The caller saw the old record without an id and waits for the lock.
        let held = store.exclusive().unwrap();
        let caller = {
            let store = store.clone();
            std::thread::spawn(move || store.ensure_instance_id("dev"))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        // Meanwhile it is deleted and made again, with an id.
        std::fs::remove_file(store.path("dev").unwrap()).unwrap();
        let mut again = record("dev", "after");
        let SandboxState::Local(l) = &mut again;
        l.extra
            .insert(INSTANCE_ID_KEY.into(), Value::String("new".into()));
        store.write(&again).unwrap();
        drop(held);
        assert_eq!(caller.join().unwrap().unwrap().as_deref(), Some("new"));
        assert_eq!(store.load("dev").unwrap(), again);

        // Deleted for good: nothing brings it back.
        store.save(&record("gone", "before")).unwrap();
        let held = store.exclusive().unwrap();
        let caller = {
            let store = store.clone();
            std::thread::spawn(move || store.ensure_instance_id("gone"))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        std::fs::remove_file(store.path("gone").unwrap()).unwrap();
        drop(held);
        assert_eq!(caller.join().unwrap().unwrap(), None);
        assert!(store.load("gone").is_none());
    }
}
